import asyncio
import io
from dataclasses import replace

import pyarrow as pa
import pyarrow.parquet as pq
import pytest

from fsspec_data import DataSink, DataSource, DataViewFileSystem, Facet, ManifestTable, Node, RecoveryToken, SinkBinding, SinkDataSource


class Tables(DataSource):
    """A small catalog backed by real manifest tables for publication tests."""

    def __init__(self, table):
        self.table = table

    def describe(self, path):
        if path == "":
            return Node("", [Facet.CHILDREN, Facet.METADATA])
        if path == "denied":
            raise PermissionError(path)
        if path == "notes":
            return Node(path, [Facet.RAW])
        if path not in {"orders", "alias", "other"}:
            raise FileNotFoundError(path)
        self.table.snapshot()
        return Node("orders" if path == "alias" else path, [Facet.TABLE, Facet.METADATA])

    def children(self, path):
        try:
            return [self.describe("orders"), self.describe("other"), self.describe("notes")]
        except FileNotFoundError:
            return []

    def schema(self, path):
        return self.table.snapshot().schema

    def scan(self, path, **options):
        return self.table.snapshot().scan(**options)

    def metadata(self, path):
        return {"kind": "catalog"}

    def open_raw(self, path):
        return io.BytesIO(b"notes")


@pytest.fixture
def bound(tmp_path):
    table = ManifestTable(tmp_path / "orders")
    binding = SinkBinding(table, modes={"create", "append"})
    source = SinkDataSource(Tables(table), {"orders": binding})
    return source, binding, table


def test_binding_preserves_backend_writer_receipts_and_restart_retries(bound):
    source, binding, table = bound
    batch = pa.record_batch({"id": [1, 2]})
    assert source.children("") == []
    with pytest.raises(FileNotFoundError):
        source.describe("orders")
    assert source.sink("orders") is binding
    assert isinstance(binding, DataSink)
    with binding.open_writer(batch.schema) as writer:
        receipt = writer.write_batch(batch, expected_position=0, key="first")
        token = writer.recovery_token
        assert writer.position == 2
        assert isinstance(token, RecoveryToken)
        with pytest.raises(FileNotFoundError):
            table.snapshot()
    assert table.snapshot().num_rows == 2
    with source.sink("orders").open_writer(batch.schema, mode="append") as writer:
        assert writer.write_batch(batch, expected_position=0, key="first") == receipt
        assert writer.position == 2
        writer.write_batch(batch, expected_position=2, key="second")
        assert writer.finish().complete
    assert table.snapshot().num_rows == 4
    assert source.schema("orders") == batch.schema
    assert sum(batch.num_rows for batch in source.scan("orders")) == 4
    assert source.metadata("") == {"kind": "catalog"}
    assert source.open_raw("notes").read() == b"notes"


def test_writable_markers_use_canonical_paths_and_do_not_mutate_source(bound):
    source, binding, _ = bound
    with binding.open_writer(pa.schema([("id", pa.int64())])):
        pass
    node = source.describe("alias")
    assert node.path == "orders" and node.writable == {Facet.TABLE}
    assert not source.source.describe("orders").writable
    assert source.sink("alias") is binding
    assert {node.path: node.writable for node in source.children("")} == {"orders": {Facet.TABLE}, "other": set(), "notes": set()}
    assert replace(node, writable=()).writable == frozenset()
    assert hash(node)
    with pytest.raises(ValueError, match="also be offered"):
        Node("notes", [Facet.RAW], writable=[Facet.TABLE])
    with pytest.raises(TypeError):
        source.sinks["other"] = binding
    with pytest.raises(NotImplementedError):
        source.sink("other")
    with pytest.raises(NotImplementedError):
        source.sink("missing")
    with pytest.raises(NotImplementedError):
        source.sink("notes")
    with pytest.raises(PermissionError):
        source.sink("denied")
    with pytest.raises(NotImplementedError):
        DataSource().sink("orders")
    # A new wrapper only advertises its own explicit table bindings.
    assert not SinkDataSource(source, {}).describe("orders").writable


def test_mode_rejection_precedes_any_backend_effect():
    class Destination:
        def open_writer(self, *args, **kwargs):
            pytest.fail("unsupported modes must not reach the backend")

    binding = SinkBinding(Destination(), modes={"append"})
    with pytest.raises(NotImplementedError, match="create"):
        binding.open_writer(pa.schema([]))
    with pytest.raises(NotImplementedError, match="replace"):
        binding.open_writer(pa.schema([]), mode="replace")
    with pytest.raises(ValueError):
        SinkBinding(Destination(), modes=[])
    with pytest.raises(ValueError):
        SinkBinding(Destination(), modes=["overwrite"])  # ty: ignore[invalid-argument-type]


def test_view_resolves_typed_sink_and_enforces_bound_modes(bound):
    source, binding, table = bound
    batch = pa.record_batch({"id": [1, 2]})
    with binding.open_writer(batch.schema) as writer:
        writer.write_batch(batch, expected_position=0, key="first")
    view = DataViewFileSystem(source=source)
    assert view.resolve("orders.parquet").node.writable == {Facet.TABLE}
    assert view.sink("orders.parquet") is binding
    before = view.info("orders.parquet")["size"]
    with view.sink("orders.parquet").open_writer(batch.schema, mode="append") as writer:
        writer.write_batch(batch, expected_position=2, key="second")
    view.invalidate_cache()
    assert before > 0
    assert pq.read_table(io.BytesIO(view.cat_file("orders.parquet"))).num_rows == 4
    for path in ["orders.metadata.json", "orders.schema.json", "other.parquet", "notes", ""]:
        with pytest.raises(PermissionError):
            view.sink(path)
    with pytest.raises(NotImplementedError, match="replace"):
        view.open("orders.parquet", "wb")
    with pytest.raises(NotImplementedError):
        view.sink("orders.parquet").open_writer(batch.schema, mode="replace")
    assert table.snapshot().num_rows == 4


def test_selection_and_async_options_reach_original_source_unchanged():
    calls = []
    sentinel = object()

    class Pushdown(DataSource):
        def scan_columns(self, path, columns, **options):
            calls.append((path, columns, options))
            return sentinel

        def scan_selected(self, path, **options):
            calls.append((path, options))
            return sentinel

        async def scan_async(self, path, **options):
            calls.append((path, options))
            return sentinel

    source = SinkDataSource(Pushdown(), {})
    assert source.scan_columns("orders", ["b", "a", "b"], batch_size=3, row_limit=2, byte_limit=17) is sentinel
    assert calls.pop() == ("orders", ["b", "a", "b"], {"batch_size": 3, "row_limit": 2, "byte_limit": 17})
    assert source.scan_selected("orders", columns=[], row_offset=5, batch_size=3, row_limit=2, byte_limit=17) is sentinel
    assert calls.pop() == ("orders", {"columns": [], "row_offset": 5, "batch_size": 3, "row_limit": 2, "byte_limit": 17})
    assert asyncio.run(source.scan_async("orders", columns=["a"], row_offset=2, deadline=123)) is sentinel
    path, options = calls.pop()
    assert path == "orders" and options["columns"] == ["a"] and options["row_offset"] == 2 and options["deadline"] == 123
    assert options["max_batch_bytes"] == options["max_range_bytes"] == 64 * 1024 * 1024


def test_view_native_table_alias_uses_same_binding(bound):
    source, binding, _ = bound
    with binding.open_writer(pa.schema([("id", pa.int64())])):
        pass

    class NativeTables(Tables):
        def describe(self, path):
            node = super().describe(path)
            if node.has(Facet.TABLE):
                return Node(node.path, [Facet.TABLE, Facet.RAW], "csv")
            return node

    source = SinkDataSource(NativeTables(source.source.table), {"orders": binding})
    view = DataViewFileSystem(source=source)
    assert view.resolve("orders").facet == "raw"
    assert view.sink("orders") is view.sink("orders.parquet") is binding
