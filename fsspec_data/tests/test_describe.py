import io
from types import SimpleNamespace
from typing import ClassVar

import fsspec
import pyarrow as pa
import pyarrow.parquet as pq
import pytest

from fsspec_data import DataFormat, DataSource, Facet, FacetNotSupportedError, FileDataSource, Node


@pytest.fixture
def files():
    fs = fsspec.filesystem("memory")
    fs.store.clear()
    fs.pseudo_dirs.clear()
    fs.pseudo_dirs.append("")
    fs.pipe_file("/data/orders.csv", b"id,customer\n1,a\n2,b\n")
    fs.pipe_file("/data/notes.txt", b"hello")
    buffer = io.BytesIO()
    pq.write_table(pa.table({"id": [7, 8]}), buffer)
    fs.pipe_file("/data/nested/ids.parquet", buffer.getvalue())
    return FileDataSource(fs)


def rows(stream):
    return sum(batch.num_rows for batch in stream)


def test_files_describe_directories_tables_and_other_files(files):
    children = files.children("/data")
    assert [(node.path, node.facets, node.native_format) for node in children] == [
        ("/data/nested", {Facet.CHILDREN, Facet.METADATA}, None),
        ("/data/notes.txt", {Facet.RAW, Facet.METADATA}, None),
        ("/data/orders.csv", {Facet.TABLE, Facet.RAW, Facet.METADATA}, DataFormat.CSV),
    ]
    assert files.describe("/data/orders.csv") == children[2]
    assert files.metadata("/data/notes.txt")["size"] == 5
    assert "size" not in files.metadata("/data/nested")


@pytest.mark.parametrize("suffix", ["CSV", "ndjson", "arrow", "avro"])
def test_standalone_table_state_uses_only_file_info(tmp_path, monkeypatch, suffix):
    path = tmp_path / f"records.{suffix}"
    path.write_bytes(b"")
    fs = fsspec.filesystem("file")

    def unexpected_read(*args, **kwargs):
        pytest.fail("table metadata read file contents")

    monkeypatch.setattr(fs, "open", unexpected_read)
    monkeypatch.setattr(fs, "cat_ranges", unexpected_read)
    state = FileDataSource(fs).metadata(str(path))
    assert state["complete"] is False
    assert state["modified"] == state["mtime"] == path.stat().st_mtime
    assert state["size"] == 0
    assert {"num_rows", "num_rows_exact", "generation", "progress"}.isdisjoint(state)


@pytest.mark.parametrize(("hint", "complete"), [(True, True), ("true", True), ("false", False), ("unknown", False)])
def test_file_info_completion_applies_only_to_tables(files, monkeypatch, hint, complete):
    info = files.fs.info
    monkeypatch.setattr(files.fs, "info", lambda path: dict(info(path), complete=hint))
    assert files.metadata("/data/orders.csv")["complete"] is complete
    assert files.metadata("/data/notes.txt")["complete"] == hint
    assert files.metadata("/data/nested")["complete"] == hint


def test_files_read_tables_by_native_format(files):
    assert files.schema("/data/orders.csv").names == ["id", "customer"]
    assert rows(files.scan("/data/orders.csv")) == 2
    assert files.schema("/data/nested/ids.parquet").names == ["id"]
    assert rows(files.scan("/data/nested/ids.parquet", row_limit=1)) == 1

    with pytest.raises(FacetNotSupportedError) as error:
        files.schema("/data/notes.txt")
    assert error.value.facet is Facet.TABLE
    with files.open_raw("/data/notes.txt") as raw:
        assert raw.read() == b"hello"


def test_csv_schemas_are_inferred_from_complete_sample_records(files):
    files.sample_size = 14
    assert files.schema("/data/orders.csv").names == ["id", "customer"]


def test_data_format_from_path():
    assert DataFormat.from_path("a/b.PQ") is DataFormat.PARQUET
    assert DataFormat.from_path("a/b.ndjson") is DataFormat.JSONL
    assert DataFormat.from_path("a.d/b") is None
    assert DataFormat.from_path("notes.txt") is None


class Catalog(DataSource):
    """A data catalog: ``category/team/datasets/{name}`` datasets with tags at every level."""

    tags: ClassVar[dict[str, dict[str, str]]] = {
        "": {"owner": "platform"},
        "finance": {"steward": "cfo"},
        "finance/rates": {"team": "rates"},
        "finance/rates/datasets": {},
        "finance/rates/datasets/curves": {"refresh": "daily"},
    }
    curves = pa.table({"tenor": ["1y", "5y", "10y"]})

    def describe(self, path):
        path = path.strip("/")
        if path not in self.tags:
            raise FileNotFoundError(path)
        if path.endswith("datasets/curves"):
            return Node(path, [Facet.TABLE, Facet.METADATA])
        return Node(path, [Facet.CHILDREN, Facet.METADATA])

    def children(self, path):
        path = path.strip("/")
        return [self.describe(key) for key in self.tags if key and key.rpartition("/")[0] == path]

    def schema(self, path):
        return self.curves.schema

    def scan(self, path, *, batch_size=1024, row_limit=None, byte_limit=None):  # ty: ignore[incompatible-method-override]  # legacy provider
        return iter(self.curves.to_batches())

    def metadata(self, path):
        return self.tags[path.strip("/")]


def test_a_catalog_backend_describes_metadata_at_every_level():
    catalog = Catalog()
    assert catalog.describe("/").has("children")
    assert catalog.metadata("/") == {"owner": "platform"}

    [curves] = catalog.children("finance/rates/datasets")
    assert curves.has(Facet.TABLE) and not curves.has(Facet.RAW)
    assert catalog.metadata(curves.path) == {"refresh": "daily"}
    assert rows(catalog.scan(curves.path)) == 3
    with pytest.raises(FacetNotSupportedError):
        catalog.open_raw(curves.path)


def test_facets_a_source_does_not_implement_raise_facet_not_supported():
    class Bare(DataSource):
        def describe(self, path):
            return Node(path, [])

    source = Bare()
    assert source.describe("x").facets == frozenset()
    calls = [
        (Facet.CHILDREN, source.children),
        (Facet.TABLE, source.schema),
        (Facet.TABLE, source.scan),
        (Facet.RAW, source.open_raw),
        (Facet.METADATA, source.metadata),
    ]
    for facet, call in calls:
        with pytest.raises(FacetNotSupportedError) as error:
            call("x")
        assert error.value.facet is facet
        assert str(error.value) == f"x has no {facet.value} facet"
    with pytest.raises(NotImplementedError):
        DataSource().describe("x")


@pytest.mark.parametrize("count", [0, 10_000])
def test_parquet_metadata_reads_only_footer(files, monkeypatch, count):
    path = "/data/count.parquet"
    buffer = io.BytesIO()
    pq.write_table(pa.table({"id": pa.array(range(count), type=pa.int64())}), buffer, row_group_size=1000)
    data = buffer.getvalue()
    files.fs.pipe_file(path, data)
    footer_size = int.from_bytes(data[-8:-4], "little") + 8
    original = files.fs.cat_ranges
    calls = []

    def record(paths, starts, ends, **kwargs):
        calls.extend(zip(starts, ends))
        return original(paths, starts, ends, **kwargs)

    monkeypatch.setattr(files.fs, "cat_ranges", record)
    state = files.metadata(path)
    assert calls and all(-footer_size <= start < 0 and end is None for start, end in calls)
    assert state["num_rows"] == count and state["num_rows_exact"] is True
    assert state["complete"] is False and "generation" not in state
    assert state["size"] == len(data) and "modified" not in state
    assert "num_rows" not in files.metadata("/data/orders.csv")


def test_parquet_metadata_rejects_unreadable_footer(files, monkeypatch):
    files.fs.pipe_file("/data/broken.parquet", b"invalid footer")
    with pytest.raises(ValueError):
        files.metadata("/data/broken.parquet")

    def fail(*args, **kwargs):
        raise PermissionError("footer unavailable")

    monkeypatch.setattr(files.fs, "cat_ranges", fail)
    with pytest.raises(PermissionError, match="footer unavailable"):
        files.metadata("/data/nested/ids.parquet")


def test_parquet_metadata_includes_local_modification_time(tmp_path):
    path = tmp_path / "orders.parquet"
    pq.write_table(pa.table({"id": [1]}), path)
    state = FileDataSource(fsspec.filesystem("file")).metadata(str(path))
    assert state["modified"] == state["mtime"] == path.stat().st_mtime


def test_parquet_scan_batches_selected_column_ranges(files, monkeypatch):
    table = pa.table({"id": range(12), "name": [f"row-{row}" for row in range(12)], "unused": range(12)})
    buffer = io.BytesIO()
    pq.write_table(table, buffer, row_group_size=4)
    files.fs.pipe_file("/data/ranges.parquet", buffer.getvalue())
    metadata = pq.read_metadata(buffer)
    calls = []
    cat_ranges = files.fs.cat_ranges

    def record(paths, starts, ends, **kwargs):
        calls.append(list(zip(starts, ends)))
        return cat_ranges(paths, starts, ends, **kwargs)

    def no_open(*args, **kwargs):
        pytest.fail("Parquet scan opened a sequential reader")

    monkeypatch.setattr(files, "open_raw", no_open)
    monkeypatch.setattr(files.fs, "cat_ranges", record)
    stream = files.scan_selected("/data/ranges.parquet", columns=["name", "id", "name"], row_offset=5, row_limit=2)
    assert calls and all(start < 0 for call in calls for start, _ in call)
    calls.clear()
    result = stream.collect()
    assert pa.Table.from_batches(result.batches, schema=result.schema).equals(table.slice(5, 2).select(["name", "id", "name"]))
    expected = []
    for index in (0, 1):
        column = metadata.row_group(1).column(index)
        start = column.dictionary_page_offset if column.has_dictionary_page else column.data_page_offset
        expected.append((start, start + column.total_compressed_size))
    assert calls == [expected]


def test_parquet_range_scan_cancel_stops_data_fetches(files, monkeypatch):
    calls = []
    original = files.fs.cat_ranges

    def record(*args, **kwargs):
        calls.append(args)
        return original(*args, **kwargs)

    monkeypatch.setattr(files.fs, "cat_ranges", record)
    stream = files.scan("/data/nested/ids.parquet")
    calls.clear()
    stream.cancel()
    with pytest.raises(RuntimeError, match="cancelled"):
        next(stream)
    assert calls == []


def test_parquet_range_scan_preserves_fetch_exception(files, monkeypatch):
    class FetchConflict(OSError):
        pass

    stream = files.scan("/data/nested/ids.parquet")

    def fail(*args, **kwargs):
        raise FetchConflict("object changed")

    monkeypatch.setattr(files.fs, "cat_ranges", fail)
    with pytest.raises(FetchConflict, match="object changed"):
        next(stream)


def test_parquet_scan_uses_typed_ranges_when_available(files, monkeypatch):
    calls = []
    original = files.fs.cat_ranges

    def read_ranges(path, ranges, *, condition):
        assert condition is None
        calls.append(ranges)
        starts, ends = zip(*ranges)
        data = original([path] * len(ranges), list(starts), list(ends), on_error="raise")
        return SimpleNamespace(data=tuple(data), validator=None)

    def no_fallback(*args, **kwargs):
        pytest.fail("typed range reads fell back to cat_ranges")

    monkeypatch.setattr(files.fs, "read_ranges", read_ranges, raising=False)
    monkeypatch.setattr(files.fs, "cat_ranges", no_fallback)
    assert rows(files.scan("/data/nested/ids.parquet")) == 2
    assert calls[0] == [(-8, None)]
    assert any(start >= 0 for ranges in calls for start, _ in ranges)


@pytest.mark.parametrize("path", ["/data/orders.csv", "/data/nested/ids.parquet"])
def test_file_column_selection_preserves_rows_with_no_columns(files, path):
    stream = files.scan_columns(path, [], batch_size=1, row_limit=1, byte_limit=0)
    assert stream.schema.names == []
    batches = list(stream)
    assert [batch.num_rows for batch in batches] == [1]
    assert batches[0].num_columns == 0


def test_file_column_selection_order_duplicates_and_unknown_names(files):
    stream = files.scan_columns("/data/orders.csv", ["customer", "id", "customer"])
    assert stream.schema.names == ["customer", "id", "customer"]
    batch = next(stream)
    assert batch.column(0).to_pylist() == ["a", "b"]
    assert batch.column(1).to_pylist() == [1, 2]
    assert batch.column(2).equals(batch.column(0))
    with pytest.raises(ValueError, match="missing"):
        files.scan_columns("/data/orders.csv", ["missing"])


def test_source_column_selection_fallback_limits_and_cancellation():
    source = Catalog()
    path = "finance/rates/datasets/curves"
    stream = source.scan_columns(path, [], byte_limit=0, batch_size=1, row_limit=2)
    assert [batch.num_rows for batch in stream] == [1, 1]
    stream = source.scan_columns(path, ["tenor", "tenor"], batch_size=1)
    assert stream.schema.names == ["tenor", "tenor"]
    assert next(stream).column(0).to_pylist() == ["1y"]
    stream.cancel()
    with pytest.raises(RuntimeError, match="cancel"):
        next(stream)
    with pytest.raises(ValueError, match="missing"):
        source.scan_columns(path, ["missing"])


def test_parquet_selection_preserves_nested_columns_and_metadata(files):
    table = pa.table({"id": [1, 2], "details": [{"name": "a", "count": 3}, {"name": "b", "count": 4}]})
    table = table.replace_schema_metadata({b"source": b"test"})
    buffer = io.BytesIO()
    pq.write_table(table, buffer)
    files.fs.pipe_file("/data/nested.parquet", buffer.getvalue())
    stream = files.scan_columns("/data/nested.parquet", ["details", "id", "details"])
    expected = table.select(["details", "id", "details"])
    assert stream.schema.equals(expected.schema, check_metadata=True)
    actual = pa.Table.from_batches(list(stream))
    assert actual.equals(expected, check_metadata=True)


@pytest.mark.parametrize("format", [DataFormat.ARROW, DataFormat.PARQUET])
@pytest.mark.parametrize("file_like", [False, True])
def test_codec_column_selection_bytes_and_readers(format, file_like):
    from fsspec_data import DEFAULT_REGISTRY

    codec = DEFAULT_REGISTRY.get(format)
    batch = pa.record_batch({"id": [1, 2], "payload": ["x" * 1000, "y" * 1000]})
    encoded = codec.encode_batches([batch])
    data = io.BytesIO(encoded) if file_like else encoded
    result = codec.decode_batches(data, columns=["id"], byte_limit=3000)
    assert result.schema.names == ["id"]
    assert [value for batch in result.batches for value in batch.column(0).to_pylist()] == [1, 2]


@pytest.mark.parametrize("cancel_fails", [False, True])
@pytest.mark.parametrize("row_offset", [None, 1])
def test_column_selection_cancels_source(cancel_fails, row_offset):
    class CancellableBatches:
        schema = Catalog.curves.schema

        def __init__(self):
            self.batches = iter(Catalog.curves.to_batches())
            self.cancelled = False

        def __iter__(self):
            return self

        def __next__(self):
            return next(self.batches)

        def cancel(self):
            self.cancelled = True
            if cancel_fails:
                raise RuntimeError("source cancellation failed")

    class CancellableCatalog(Catalog):
        def scan(self, path, **options):
            self.stream = CancellableBatches()
            return self.stream

    source = CancellableCatalog()
    if row_offset is None:
        stream = source.scan_columns("finance/rates/datasets/curves", ["tenor"], batch_size=1)
    else:
        stream = source.scan_selected("finance/rates/datasets/curves", columns=["tenor"], row_offset=row_offset, batch_size=1)
    assert next(stream).column(0).to_pylist() == (["1y"] if row_offset is None else ["5y"])
    if cancel_fails:
        with pytest.raises(RuntimeError, match="source cancellation failed"):
            stream.cancel()
    else:
        stream.cancel()
    assert source.stream.cancelled
    with pytest.raises(RuntimeError, match="batch stream was cancelled"):
        next(stream)


@pytest.mark.parametrize("row_offset,row_limit", [(0, None), (0, 0), (1, 1), (3, 4), (4, 4), (7, 3), (11, 20), (12, None), (100, 3)])
@pytest.mark.parametrize("columns", [None, [], ["name", "id", "name"]])
def test_parquet_selected_scan_matches_table_slice(files, row_offset, row_limit, columns):
    table = pa.table({"id": range(12), "name": [f"row-{row}" for row in range(12)]})
    table = table.replace_schema_metadata({"source": "row-selection"})
    buffer = io.BytesIO()
    pq.write_table(table, buffer, row_group_size=4)
    files.fs.pipe_file("/data/rows.parquet", buffer.getvalue())
    stream = files.scan_selected("/data/rows.parquet", columns=columns, row_offset=row_offset, row_limit=row_limit, batch_size=2)
    batches = list(stream)
    assert all(batch.num_rows <= 2 for batch in batches)
    actual = pa.Table.from_batches(batches, schema=stream.schema)
    expected = table.slice(row_offset, row_limit)
    if columns is not None:
        expected = expected.select(columns)
    assert actual.equals(expected, check_metadata=True)


@pytest.mark.parametrize("path", ["/data/orders.csv", "/data/nested/ids.parquet"])
def test_selected_scan_preserves_existing_limits(files, path):
    original = files.scan(path).collect()
    expected = pa.Table.from_batches(original.batches, schema=original.schema).slice(1, 1)
    selected = files.scan_selected(path, row_offset=1, row_limit=1).collect()
    assert pa.Table.from_batches(selected.batches, schema=selected.schema).equals(expected)
    stream = files.scan_selected(path, row_offset=1, row_limit=1, columns=[], byte_limit=0)
    assert rows(stream) == 1


def test_selected_scan_falls_back_to_existing_backend_signature():
    class ExistingCatalog(Catalog):
        def scan(self, path, *, batch_size=1024, row_limit=None, byte_limit=None):
            assert row_limit is None
            assert byte_limit is None
            return super().scan(path, batch_size=batch_size, row_limit=row_limit, byte_limit=byte_limit)

    source = ExistingCatalog()
    stream = source.scan_selected("finance/rates/datasets/curves", columns=["tenor", "tenor"], row_offset=1, row_limit=1, batch_size=1)
    batch = next(stream)
    assert batch.column(0).to_pylist() == ["5y"]
    assert batch.column(1).to_pylist() == ["5y"]
    assert list(stream) == []


@pytest.mark.parametrize("data_kind", ["bytes", "reader"])
def test_codec_row_selection_skips_parquet_data_ranges(data_kind):
    from fsspec_data import DEFAULT_REGISTRY

    table = pa.table({"id": range(12), "name": [f"row-{row}" for row in range(12)]})
    buffer = io.BytesIO()
    pq.write_table(table, buffer, row_group_size=4)
    encoded = buffer.getvalue()
    metadata = pq.ParquetFile(io.BytesIO(encoded)).metadata

    class RecordingReader(io.BytesIO):
        def __init__(self, data):
            super().__init__(data)
            self.reads = []

        def read(self, size=-1):
            start = self.tell()
            result = super().read(size)
            self.reads.append((start, self.tell()))
            return result

    reader = RecordingReader(encoded)
    data = encoded if data_kind == "bytes" else reader
    decoded = DEFAULT_REGISTRY.get("parquet").decode_batches(data, columns=["id"], row_offset=5, row_limit=2)
    assert pa.Table.from_batches(decoded.batches, schema=decoded.schema).equals(table.slice(5, 2).select(["id"]))
    if data_kind == "reader":
        assert reader.reads
        for group in range(3):
            for column in range(2):
                if group == 1 and column == 0:
                    continue
                chunk = metadata.row_group(group).column(column)
                start = chunk.dictionary_page_offset if chunk.has_dictionary_page else chunk.data_page_offset
                end = start + chunk.total_compressed_size
                assert all(read_end <= start or read_start >= end for read_start, read_end in reader.reads)


def test_native_row_skipping_can_be_cancelled_from_python_thread():
    import threading

    from fsspec_data import DEFAULT_REGISTRY

    count = 4_000_000
    batch = pa.record_batch([pa.repeat(1, count)], names=["id"])
    codec = DEFAULT_REGISTRY.get("arrow")
    encoded = codec.encode_batches([batch], schema=batch.schema)
    stream = codec.iter_batches(encoded, row_offset=count - 1, row_limit=1, batch_size=1)
    cancel = threading.Timer(0.01, stream.cancel)
    cancel.start()
    try:
        with pytest.raises(RuntimeError, match="cancelled"):
            next(stream)
    finally:
        cancel.cancel()
        cancel.join(timeout=5)
    assert not cancel.is_alive()
