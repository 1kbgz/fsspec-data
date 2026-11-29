import gc
import io

import pyarrow as pa
import pyarrow.parquet as pq
import pytest

from fsspec_data import DEFAULT_REGISTRY, DataViewFileSystem, ManifestTable, SinkBinding, SinkDataSource
from fsspec_data.tests.test_tables import s3_store  # noqa: F401
from fsspec_data.tests.test_writable_sources import Tables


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
    return DataViewFileSystem(source=source, mapping={"table": ["parquet", "csv", "jsonl"]}, **kwargs)


@pytest.fixture
def view(tmp_path):
    table = ManifestTable(tmp_path / "orders")
    batch = pa.record_batch({"id": [1, 2]})
    with table.open_writer(batch.schema) as writer:
        writer.write_batch(batch, expected_position=0, key="initial")
    return make_view(table, batch_size=1, spool_max_size=32)


def rows(view):
    return pq.read_table(io.BytesIO(view.cat_file("orders.parquet"))).column("id").to_pylist()


@pytest.mark.parametrize("format", ["parquet", "csv"])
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


def test_append_retry_uses_stable_keys_positions_and_whole_input(view):
    payload = encode([3, 4])
    for _ in range(2):
        with view.open("orders.parquet", "ab", expected_position=2, key="upload") as file:
            file.write(payload)
    assert rows(view) == [1, 2, 3, 4]
    # Adding a batch to a reused upload identity cannot silently append its suffix.
    for values in ([3, 4, 5], [8, 9]):
        with pytest.raises(OSError) as failure, view.open("orders.parquet", "ab", expected_position=2, key="upload") as file:
            file.write(encode(values))
        assert getattr(failure.value, "kind", None) == "conflict"
    with pytest.raises(OSError) as failure, view.open("orders.parquet", "ab", expected_position=99, key="gap") as file:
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
    with pytest.raises(NotImplementedError, match="Parquet and CSV"):
        view.open("orders.jsonl", "wb")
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


def test_empty_encoded_table_replaces_with_zero_rows(view):
    with view.open("orders.parquet", "wb") as file:
        file.write(encode([]))
    assert rows(view) == []
    assert not file.receipt.complete


def test_pyarrow_writer_uses_binary_file_interface(view):
    with view.open("orders.parquet", "wb") as file:
        pq.write_table(pa.table({"id": [5, 6]}), file)
    assert rows(view) == [5, 6]


def test_uncertain_publication_retains_writer_and_resolves_without_replay(s3_store, monkeypatch):  # noqa: F811
    table, state, _ = s3_store
    with table.open_writer(pa.schema([("id", pa.int64())])) as writer:
        writer.write_batch(pa.record_batch({"id": [1, 2]}), expected_position=0, key="initial")
    view = make_view(table)
    file = view.open("orders.parquet", "ab")
    file.write(encode([3, 4]))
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


def test_sqlite_rendered_file_replace_append_and_retry(tmp_path):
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
    view = DataViewFileSystem("main", source=source, mapping={"table": ["parquet", "csv"]}, batch_size=1)
    assert rows(view) == [1, 2]
    with view.open("orders.parquet", "wb") as file:
        file.write(encode([9]))
    assert rows(view) == [9]
    for _ in range(2):
        with view.open("orders.csv", "ab", key="upload", expected_position=1) as file:
            file.write(b"id\n10\n11\n")
    assert rows(view) == [9, 10, 11]
    with pytest.raises(RuntimeError), view.open("orders.parquet", "wb") as file:
        file.write(encode([5]))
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
