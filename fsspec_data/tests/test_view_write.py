import gc
import io

import pyarrow as pa
import pyarrow.parquet as pq
import pytest

from fsspec_data import DEFAULT_REGISTRY, DataViewFileSystem, ManifestTable, SinkBinding, SinkDataSource
from fsspec_data.tests.test_tables import s3_store  # noqa: F401
from fsspec_data.tests.test_writable_sources import Tables

FORMATS = ["parquet", "csv", "arrow", "jsonl", "avro"]


def encode(values, format="parquet"):
    batch = pa.record_batch({"id": values}, schema=pa.schema([("id", pa.int64())]))
    return DEFAULT_REGISTRY.get(format).encode_batches([batch])


def make_view(table, **kwargs):
    class CachedTables(Tables):
        def __init__(self, table):
            super().__init__(table)
            self.invalidated = []

        def invalidate_cache(self, path=None):
            self.invalidated.append(path)

    source = SinkDataSource(CachedTables(table), {"orders": SinkBinding(table, modes={"append", "replace"})})
    return DataViewFileSystem(source=source, mapping={"table": [*FORMATS, "json"]}, **kwargs)


@pytest.fixture
def view(tmp_path):
    table = ManifestTable(tmp_path / "orders")
    batch = pa.record_batch({"id": [1, 2]})
    with table.open_writer(batch.schema) as writer:
        writer.write_batch(batch, expected_position=0, key="initial")
    return make_view(table, batch_size=1, spool_max_size=32)


def rows(view):
    return pq.read_table(io.BytesIO(view.cat_file("orders.parquet"))).column("id").to_pylist()


@pytest.mark.parametrize("format", FORMATS)
def test_replace_append_flush_close_and_cache_refresh(view, format):
    assert rows(view) == [1, 2]
    old_size = view.info("orders.parquet")["size"]
    path = f"orders.{format}"
    payload = encode([3, 4, 5], format)
    with view.open(path, "wb") as file:
        assert file.writable() and not file.readable() and not file.seekable()
        assert file.write(payload[:3]) == 3
        file.write(memoryview(payload[3:]))
        assert file.tell() == len(payload)
        assert file._buffer._rolled == (len(payload) > view.spool_max_size)
        file.flush()
        assert rows(view) == [1, 2]
        with pytest.raises(io.UnsupportedOperation):
            file.seek(0)
    assert file.closed and file.receipt.progress == 3 and not file.receipt.complete
    assert rows(view) == [3, 4, 5]
    assert view.info("orders.parquet")["size"] != old_size
    assert view.source.source.invalidated == ["orders"]
    file.close()
    assert file.commit() is file.receipt
    with pytest.raises(ValueError, match="closed"):
        file.write(b"x")
    with pytest.raises(ValueError, match="closed"):
        file.__enter__()
    with pytest.raises(ValueError, match="unresolved"):
        file.resolve()
    file = view.open(path, "ab")
    file.write(encode([6], format))
    file.close()
    assert rows(view) == [3, 4, 5, 6]


def test_context_exception_drop_and_discard_preserve_original(view):
    payload = encode([9])
    with pytest.raises(RuntimeError, match="stop"), view.open("orders.parquet", "wb") as file:
        file.write(payload)
        raise RuntimeError("stop")
    assert rows(view) == [1, 2]
    file = view.open("orders.parquet", "ab")
    file.write(payload)
    file.discard()
    file.close()
    with pytest.raises(ValueError, match="closed"):
        file.commit()
    assert rows(view) == [1, 2]
    file = view.open("orders.parquet", "wb")
    file.write(payload)
    del file
    gc.collect()
    assert rows(view) == [1, 2]


@pytest.mark.parametrize("format", FORMATS)
def test_append_retry_uses_stable_keys_positions_and_whole_input(view, format):
    path = f"orders.{format}"
    payload = encode([3, 4], format)
    for _ in range(2):
        with view.open(path, "ab", expected_position=2, key="upload") as file:
            file.write(payload)
    assert rows(view) == [1, 2, 3, 4]
    # Adding a batch to a reused upload identity cannot silently append its suffix.
    for values in ([3, 4, 5], [8, 9]):
        with pytest.raises(OSError) as failure, view.open(path, "ab", expected_position=2, key="upload") as file:
            file.write(encode(values, format))
        assert getattr(failure.value, "kind", None) == "conflict"
    with pytest.raises(OSError) as failure, view.open(path, "ab", expected_position=99, key="gap") as file:
        file.write(payload)
    assert getattr(failure.value, "kind", None) == "gap"
    assert rows(view) == [1, 2, 3, 4]


@pytest.mark.parametrize(
    "path,payload",
    [
        ("orders.parquet", b"broken parquet"),
        ("orders.csv", b"wrong\n3\n"),
        ("orders.csv", b"id\n3\nnot-an-integer\n"),
        ("orders.csv", b""),
    ],
)
def test_decode_failure_aborts_all_batches(view, path, payload):
    with pytest.raises((OSError, ValueError)), view.open(path, "wb") as file:
        file.write(payload)
    assert file.closed
    file.close()
    assert rows(view) == [1, 2]


def test_parquet_schema_mismatch_and_limits_abort(view):
    wrong = DEFAULT_REGISTRY.get("parquet").encode_batches([pa.record_batch({"other": [7]})])
    with pytest.raises(ValueError), view.open("orders.parquet", "wb") as file:
        file.write(wrong)
    with view.open("orders.csv", "wb", max_input_bytes=3) as file, pytest.raises(ValueError, match="max_input_bytes"):
        file.write(b"id\n9\n")
    with pytest.raises(ValueError, match="max_batch_bytes"), view.open("orders.csv", "wb", max_batch_bytes=1) as file:
        file.write(b"id\n9\n")
    assert rows(view) == [1, 2]


@pytest.mark.parametrize(
    "options",
    [
        {"max_input_bytes": 0},
        {"max_batch_bytes": -1},
        {"max_batch_bytes": True},
        {"key": "k"},
        {"expected_position": 2},
        {"key": "", "expected_position": 2},
        {"key": "k", "expected_position": -1},
        {"key": "k", "expected_position": True},
    ],
)
def test_invalid_options_do_not_open_destination(view, options, monkeypatch):
    monkeypatch.setattr(type(view.source.sinks["orders"].sink), "open_writer", lambda *args, **kwargs: pytest.fail("opened destination"))
    with pytest.raises(ValueError):
        view.open("orders.csv", "ab", **options)


@pytest.mark.parametrize(
    "mode,options",
    [
        ("w", {}),
        ("a", {}),
        ("xb", {}),
        ("r+b", {}),
        ("wb", {"compression": "gzip"}),
        ("wb", {"autocommit": False}),
        ("wb", {"key": "k", "expected_position": 0}),
    ],
)
def test_unsupported_write_modes(view, mode, options):
    with pytest.raises(NotImplementedError):
        view.open("orders.parquet", mode, **options)
    assert rows(view) == [1, 2]


def test_non_table_unsupported_codecs_and_converted_views(view):
    with pytest.raises(PermissionError):
        view.open("orders.schema.json", "wb")
    with pytest.raises(NotImplementedError, match="supported table codec"):
        view.open("orders.json", "wb")
    converted = make_view(view.source.sinks["orders"].sink, requested_schema=pa.schema([("id", pa.int64())]))
    with pytest.raises(NotImplementedError, match="schema-converted"):
        converted.open("orders.parquet", "wb")
    assert rows(view) == [1, 2]


def test_read_limits_do_not_truncate_written_input(view):
    limited = make_view(view.source.sinks["orders"].sink, row_limit=1, byte_limit=8)
    with limited.open("orders.parquet", "wb") as file:
        file.write(encode([3, 4, 5]))
    view.invalidate_cache()
    assert rows(view) == [3, 4, 5]


@pytest.mark.parametrize("format", FORMATS)
def test_empty_encoded_table_replaces_with_zero_rows(view, format):
    with view.open(f"orders.{format}", "wb") as file:
        file.write(encode([], format))
    assert rows(view) == []
    assert not file.receipt.complete


def test_pyarrow_writer_uses_binary_file_interface(view):
    with view.open("orders.parquet", "wb") as file:
        pq.write_table(pa.table({"id": [5, 6]}), file)
    assert rows(view) == [5, 6]


@pytest.mark.parametrize("format", FORMATS)
def test_uncertain_publication_retains_writer_and_resolves_without_replay(s3_store, monkeypatch, format):  # noqa: F811
    table, state, _ = s3_store
    with table.open_writer(pa.schema([("id", pa.int64())])) as writer:
        writer.write_batch(pa.record_batch({"id": [1, 2]}), expected_position=0, key="initial")
    view = make_view(table)
    file = view.open(f"orders.{format}", "ab")
    file.write(encode([3, 4], format))
    token = file.recovery_token
    state["lose_ack"] = True

    def fail_refresh(path=None):
        raise OSError("cache refresh failed")

    with monkeypatch.context() as patch:
        patch.setattr(view.source.source, "invalidate_cache", fail_refresh)
        with pytest.raises(OSError) as failure:
            file.close()
    assert "cache refresh failed" in failure.value.__notes__[0]
    assert getattr(failure.value, "kind", None) == "unknown_outcome"
    assert getattr(failure.value, "write_handle", None) is file
    assert file.recovery_token == token == getattr(failure.value, "recovery_token", None)
    assert file.closed
    file.close()
    with pytest.raises(ValueError, match="resolve"):
        file.commit()
    with pytest.raises(ValueError, match="unresolved"):
        file.discard()
    state.update(lose_ack=False, hide_manifest=False)
    receipt = file.resolve()
    assert receipt.progress == 4 and receipt.recovery == token
    assert rows(view) == [1, 2, 3, 4]


@pytest.mark.parametrize("format", FORMATS)
def test_sqlite_rendered_file_replace_append_and_retry(tmp_path, format):
    db = pytest.importorskip("fsspec_db")
    if not hasattr(db, "SQLiteTableSink"):
        pytest.skip("requires fsspec-db SQLiteTableSink")
    database = str(tmp_path / "app.sqlite")
    sink = db.SQLiteTableSink(database, "orders")
    with sink.open_writer(pa.schema([("id", pa.int64())])) as writer:
        writer.write_batch(pa.record_batch({"id": [1, 2]}), expected_position=0, key="initial")
    fs = db.SQLiteDatabaseFileSystem(database=database, skip_instance_cache=True)
    path = fs.describe("main/orders").path
    source = SinkDataSource(fs, {path: SinkBinding(sink, modes={"replace", "append"})})
    view = DataViewFileSystem("main", source=source, mapping={"table": FORMATS}, batch_size=1)
    assert rows(view) == [1, 2]
    with view.open(f"orders.{format}", "wb") as file:
        file.write(encode([9], format))
    assert rows(view) == [9]
    payload = encode([10, 11], format)
    for _ in range(2):
        with view.open(f"orders.{format}", "ab", key="upload", expected_position=1) as file:
            file.write(payload)
    assert rows(view) == [9, 10, 11]
    with pytest.raises(RuntimeError), view.open(f"orders.{format}", "wb") as file:
        file.write(encode([5], format))
        raise RuntimeError("stop")
    assert rows(view) == [9, 10, 11]


def test_non_row_writer_is_aborted_before_accepting_input(view, monkeypatch):
    from fsspec_data import TableWriter

    monkeypatch.setattr(TableWriter, "progress_unit", property(lambda self: "events"))
    with pytest.raises(NotImplementedError, match="row-based"):
        view.open("orders.parquet", "wb")
    assert rows(view) == [1, 2]


def test_cache_failure_after_commit_retains_receipt_and_never_republishes(view, monkeypatch):
    def fail_refresh(path=None):
        raise OSError("cache unavailable")

    monkeypatch.setattr(view.source.source, "invalidate_cache", fail_refresh)
    file = view.open("orders.parquet", "ab")
    file.write(encode([3]))
    with pytest.raises(OSError, match="cache unavailable") as failure:
        file.close()
    assert getattr(failure.value, "publication_receipt", None) is file.receipt
    assert getattr(failure.value, "write_handle", None) is file
    file.close()
    assert file.commit() is file.receipt
    assert rows(view) == [1, 2, 3]


def test_abort_failure_preserves_original_exception(view, monkeypatch):
    from fsspec_data import TableWriter

    abort = TableWriter.abort

    def fail_abort(self):
        abort(self)
        raise OSError("abort acknowledgement lost")

    monkeypatch.setattr(TableWriter, "abort", fail_abort)
    with pytest.raises(RuntimeError, match="original") as failure, view.open("orders.parquet", "wb") as file:
        file.write(encode([9]))
        raise RuntimeError("original")
    assert "abort acknowledgement lost" in failure.value.__notes__[0]
    assert rows(view) == [1, 2]


def test_empty_append_position_mismatch_is_rejected(view):
    with (
        pytest.raises(ValueError, match="empty input expected_position"),
        view.open("orders.parquet", "ab", key="empty", expected_position=0) as file,
    ):
        file.write(encode([]))
    assert rows(view) == [1, 2]


def test_direct_binary_context_aborts_where_generic_fsspec_wrapper_only_closes(view):
    from fsspec.core import OpenFile

    # fsspec.OpenFile does not forward the context exception to the actual file.
    # Direct view.open is required for commit/abort context semantics.
    with pytest.raises(RuntimeError), OpenFile(view, "orders.parquet", "ab") as file:
        file.write(encode([3]))
        raise RuntimeError("wrapper closes the file")
    assert rows(view) == [1, 2, 3]


def test_text_reads_remain_available(view):
    with view.open("orders.csv", "rt") as file:
        assert file.read() == "id\n1\n2\n"


def test_bound_file_source_refreshes_cached_backend_metadata():
    from fsspec import AbstractFileSystem

    from fsspec_data import FileDataSource

    class CachedFilesystem(AbstractFileSystem):
        size = 1
        cached = None

        def info(self, path, **kwargs):
            if self.cached is None:
                self.cached = {"name": path, "type": "file", "size": self.size}
            return self.cached

        def invalidate_cache(self, path=None):
            self.cached = None

    fs = CachedFilesystem(skip_instance_cache=True)
    source = SinkDataSource(FileDataSource(fs), {})
    assert source.metadata("orders.csv")["size"] == 1
    fs.size = 2
    assert source.metadata("orders.csv")["size"] == 1
    source.invalidate_cache("orders.csv")
    assert source.metadata("orders.csv")["size"] == 2


@pytest.mark.parametrize("format", ["arrow", "avro"])
def test_embedded_write_schema_rejects_unexpected_fields(view, format):
    payload = DEFAULT_REGISTRY.get(format).encode_batches([pa.record_batch({"other": [3]})])
    with pytest.raises(ValueError), view.open(f"orders.{format}", "wb") as file:
        file.write(payload)
    assert rows(view) == [1, 2]


@pytest.mark.parametrize(
    "payload",
    [
        b'{"id":3}\n{"id":4,"extra":5}\n',
        b'{"id":3}\n{"id":"not an integer"}\n',
        b'{"id":3}\n{"id":',
        b'{"id":3}\ngarbage',
    ],
)
def test_jsonl_write_rejects_lossy_or_malformed_input(view, payload):
    with pytest.raises(ValueError), view.open("orders.jsonl", "wb") as file:
        file.write(payload)
    assert rows(view) == [1, 2]


def test_jsonl_strict_writes_preserve_permissive_projection_reads(view):
    schema = pa.schema([("id", pa.int64())])
    payload = b'{"id":3,"extra":4}\n'
    decoded = DEFAULT_REGISTRY.get("jsonl").decode_batches(payload, schema=schema)
    assert pa.Table.from_batches(decoded.batches).to_pylist() == [{"id": 3}]
    with pytest.raises(ValueError), view.open("orders.jsonl", "ab") as file:
        file.write(payload)
    assert rows(view) == [1, 2]


@pytest.mark.parametrize(
    "schema,payload",
    [
        (pa.schema([("item", pa.struct([("id", pa.int64())]))]), b'{"item":{"id":1,"extra":2}}\n'),
        (pa.schema([("items", pa.list_(pa.struct([("id", pa.int64())])))]), b'{"items":[{"id":1,"extra":2}]}\n'),
        (pa.schema([pa.field("id", pa.int64(), nullable=False)]), b"{}\n"),
        (pa.schema([pa.field("id", pa.int64(), nullable=False)]), b'{"id":null}\n'),
    ],
)
def test_jsonl_write_decoder_rejects_nested_extra_fields_and_required_nulls(schema, payload):
    from fsspec_data.interchange import _rust

    _, stream = _rust.decode_jsonl_write(io.BytesIO(payload), schema, 1)
    with pytest.raises(ValueError):
        list(stream)


def test_jsonl_nullable_fields_can_be_absent(view):
    with view.open("orders.jsonl", "ab") as file:
        file.write(b'{}\n{"id":3}\n')
    assert rows(view) == [1, 2, None, 3]


@pytest.mark.parametrize("format", ["arrow", "avro"])
@pytest.mark.parametrize("damage", ["truncate", "trailing"])
def test_binary_write_rejects_incomplete_or_trailing_input(view, format, damage):
    payload = encode([3, 4], format)
    payload = payload[:-10] if damage == "truncate" else payload + b"garbage"
    with pytest.raises((ValueError, OSError)), view.open(f"orders.{format}", "wb") as file:
        file.write(payload)
    assert rows(view) == [1, 2]


@pytest.mark.parametrize("format", ["arrow", "jsonl", "avro"])
def test_additional_formats_enforce_decoded_batch_bound(view, format):
    with pytest.raises(ValueError, match="max_batch_bytes"), view.open(f"orders.{format}", "wb", max_batch_bytes=1) as file:
        file.write(encode([3, 4], format))
    assert rows(view) == [1, 2]


@pytest.mark.parametrize("suffix", [b"\x80", b"\x02\x02", b"\x01\x00", b"\x00\x01", b"\xff" * 10, b"\x02" + b"\xfe" + b"\xff" * 8 + b"\x01"])
def test_avro_write_rejects_invalid_block_framing_after_valid_records(view, suffix):
    with pytest.raises((OSError, ValueError)), view.open("orders.avro", "wb") as file:
        file.write(encode([3, 4], "avro") + suffix)
    assert rows(view) == [1, 2]


def test_avro_write_rejects_bad_sync_marker(view):
    payload = bytearray(encode([3, 4], "avro"))
    payload[-1] ^= 1
    with pytest.raises(OSError, match="sync marker"), view.open("orders.avro", "wb") as file:
        file.write(payload)
    assert rows(view) == [1, 2]


def test_avro_write_accepts_multiple_complete_blocks(view):
    payload = encode([3, 4], "avro")
    header_size = payload.index(payload[-16:]) + 16
    with view.open("orders.avro", "wb") as file:
        file.write(payload + payload[header_size:])
    assert rows(view) == [3, 4, 3, 4]


def test_avro_write_accepts_compressed_blocks(view):
    import zlib

    def avro_bytes(value):
        size = len(value) << 1
        encoded = bytearray()
        while size > 127:
            encoded.append((size & 127) | 128)
            size >>= 7
        return bytes(encoded) + bytes([size]) + value

    schema = b'{"type":"record","name":"row","fields":[{"name":"id","type":["null","long"]}]}'
    sync = b"0123456789abcdef"
    header = b"Obj\x01\x04" + avro_bytes(b"avro.schema") + avro_bytes(schema)
    header += avro_bytes(b"avro.codec") + avro_bytes(b"deflate") + b"\x00" + sync
    compressor = zlib.compressobj(wbits=-15)
    block = compressor.compress(b"\x02\x06\x02\x08") + compressor.flush()
    with view.open("orders.avro", "wb") as file:
        file.write(header + b"\x04" + avro_bytes(block) + sync)
    assert rows(view) == [3, 4]


@pytest.mark.parametrize("count", [0, 1, 3])
def test_avro_record_count_mismatch_aborts_write(view, count):
    payload = bytearray(encode([3, 4], "avro"))
    block_start = payload.index(payload[-16:]) + 16
    assert payload[block_start] == 4
    payload[block_start] = count * 2
    with pytest.raises((ValueError, OSError)), view.open("orders.avro", "wb") as file:
        file.write(payload)
    assert rows(view) == [1, 2]
