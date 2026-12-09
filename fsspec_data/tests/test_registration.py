import importlib.metadata
from dataclasses import dataclass
from uuid import uuid4

import pyarrow as pa
import pytest

from fsspec_data import (
    DataSinkRegistry,
    DataSource,
    DataSourceRegistry,
    Facet,
    Node,
    register_sink,
    register_source,
)
from fsspec_data.interchange import _rust
from fsspec_data.registration import _NativeSink, _NativeSource


class Rows(DataSource):
    def __init__(self, scope="default"):
        self.scope = scope
        self.table = pa.table({"value": [1, 2, 3]})

    def describe(self, path):
        return Node(path, [Facet.TABLE, Facet.METADATA])

    def schema(self, path):
        return self.table.schema

    def metadata(self, path):
        return {"scope": self.scope}

    def scan(self, path, **kwargs):
        return pa.RecordBatchReader.from_batches(self.table.schema, self.table.to_batches())


def entry(name, factory):
    class Entry:
        name: str
        value = "fixture:factory"

        def load(self):
            return factory

    result = Entry()
    result.name = name
    return result


def test_lazy_entry_points_explicit_precedence_and_isolation(monkeypatch):
    calls = []

    def discover(*, group):
        calls.append(group)
        return [entry(" CUSTOM ", lambda url, options: (Rows(options["scope"]), url))]

    monkeypatch.setattr(importlib.metadata, "entry_points", discover)
    registry = DataSourceRegistry()
    assert calls == []
    first, path = registry.open("custom://table", options={"scope": "first"})
    second, _ = registry.open("custom://table", options={"scope": "second"})
    assert first.metadata(path)["scope"] == "first" and second.metadata(path)["scope"] == "second"
    assert path == "custom://table"
    assert calls == ["fsspec_data.sources"]
    explicit = DataSourceRegistry()
    explicit.register("CUSTOM", lambda url, options: (Rows("explicit"), url))
    assert explicit.open("custom://x")[0].metadata("x")["scope"] == "explicit"
    assert len(calls) == 1
    with pytest.raises(ValueError, match="already registered"):
        explicit.register("custom", lambda url, options: (Rows(), url))
    explicit.register("custom", lambda url, options: (Rows("replacement"), url), replace=True)
    assert explicit.open("custom://x")[0].metadata("x")["scope"] == "replacement"


def test_duplicate_entry_points_and_provider_failures_do_not_fall_back(monkeypatch):
    monkeypatch.setattr(importlib.metadata, "entry_points", lambda **kw: [entry("dup", None), entry("DUP", None)])
    with pytest.raises(ValueError, match="duplicate"):
        DataSourceRegistry().open("dup://table")
    registry = DataSourceRegistry(discover_entry_points=False)

    def fail(url, options):
        raise PermissionError("access refused")

    registry.register("file", fail)
    with pytest.raises(PermissionError, match="access refused"):
        registry.open("file:///tmp/rows")
    with pytest.raises(NotImplementedError, match="no data sink"):
        DataSinkRegistry(discover_entry_points=False).open("file:///tmp/rows")


def test_fallback_and_reentrant_factory(tmp_path):
    path = tmp_path / "rows.csv"
    path.write_text("value\n1\n2\n")
    registry = DataSourceRegistry(discover_entry_points=False)
    source, inner = registry.open(str(path))
    assert source.scan(inner).collect().batches[0].num_rows == 2

    def factory(url, options):
        registry.register("inner", lambda url, options: (Rows(), url))
        return registry.open("inner://table")

    registry.register("outer", factory)
    assert registry.open("outer://table")[1] == "inner://table"
    with pytest.raises(NotImplementedError, match="chained"):
        registry.open("zip::file:///tmp/x")


def test_python_registration_is_visible_to_native_lookup():
    protocol = "fixture-" + uuid4().hex
    register_source(protocol, lambda url, options: (Rows(options["scope"]), "table"))
    source, path = _rust.open_registered_source(f"{protocol}://", {"scope": "native"})
    source = _NativeSource(source)
    assert source.describe(path).has(Facet.TABLE)
    assert source.metadata(path) == {"scope": "native"}
    stream = source.scan_selected(path, columns=["value"], row_offset=1, row_limit=1, batch_size=1)
    assert stream.collect().batches[0].to_pydict() == {"value": [2]}


def test_native_first_lookup_discovers_python_entry_point(monkeypatch):
    protocol = "entry-" + uuid4().hex
    from fsspec_data import DEFAULT_SOURCES

    monkeypatch.setattr(DEFAULT_SOURCES, "_entry_points", None)
    monkeypatch.setattr(importlib.metadata, "entry_points", lambda **kw: [entry(protocol, lambda url, options: (Rows(), "from-entry"))])
    source, path = _rust.open_registered_source(f"{protocol}://", {})
    assert path == "from-entry"
    assert _NativeSource(source).schema(path) == pa.schema([("value", pa.int64())])


def test_explicit_registration_wins_during_entry_point_publication(monkeypatch):
    protocol = "race-" + uuid4().hex
    registry = DataSourceRegistry(_shared=True)
    monkeypatch.setattr(importlib.metadata, "entry_points", lambda **kw: [entry(protocol, lambda url, options: (Rows("entry"), "table"))])
    register = _rust.register_data_factory

    def concurrent_registration(kind, name, factory, replace):
        register(kind, name, lambda url, options: (Rows("explicit"), "table"), False)
        return register(kind, name, factory, replace)

    monkeypatch.setattr(_rust, "register_data_factory", concurrent_registration)
    source, path = registry.open(f"{protocol}://table")
    assert source.metadata(path) == {"scope": "explicit"}


@dataclass
class Receipt:
    progress: int
    complete: bool = False


class Writer:
    progress_unit = "rows"

    def __init__(self, schema):
        self.schema = schema
        self.recovery_token = {"publication": "fixture"}
        self.position = 0
        self.events = []

    def write_batch(self, batch, *, expected_position, key):
        assert expected_position == self.position
        self.position += batch.num_rows
        self.events.append(key)
        return Receipt(self.position)

    def flush(self):
        self.events.append("flush")

    def commit(self):
        self.events.append("commit")
        return Receipt(self.position)

    def finish(self):
        self.events.append("finish")
        return Receipt(self.position, True)

    def abort(self):
        self.events.append("abort")

    def close(self):
        self.events.append("close")

    def resolve(self, *, retry=False):
        self.events.append(("resolve", retry))
        return Receipt(self.position)


class Sink:
    def open_writer(self, schema, *, mode, options):
        assert options == {"limit": 10}
        self.writer = Writer(schema)
        return self.writer


def test_python_sink_through_native_lookup_preserves_contract():
    sink = Sink()
    protocol = "sink-" + uuid4().hex
    register_sink(protocol, lambda url, options: sink)
    native = _NativeSink(_rust.open_registered_sink(f"{protocol}://", {}))
    batch = pa.record_batch({"value": [1, 2]})
    with native.open_writer(batch.schema, options={"limit": 10}) as writer:
        assert writer.write_batch(batch, expected_position=0, key="first") == {"progress": 2, "complete": False}
        assert writer.schema == batch.schema
        assert writer.position == 2
        assert writer.progress_unit == "rows"
        assert writer.recovery_token == {"publication": "fixture"}
        writer.flush()
    assert sink.writer.events == ["first", "flush", "commit", "close"]
    assert "finish" not in sink.writer.events


def test_registered_manifest_sink_applies_writer_policy(tmp_path):
    from fsspec_data import ManifestTable, SchemaPolicy, SinkOptions

    table = ManifestTable(tmp_path)
    schema = pa.schema([("id", pa.int64())])
    with table.open_writer(schema):
        pass
    protocol = "manifest-" + uuid4().hex
    register_sink(protocol, lambda url, options: table)
    sink = _NativeSink(_rust.open_registered_sink(f"{protocol}://orders", {}))
    narrow = pa.record_batch({"id": pa.array([17], type=pa.int32())})
    with sink.open_writer(narrow.schema, mode="append", options=SinkOptions(schema_policy=SchemaPolicy.COMPATIBLE)) as writer:
        assert writer.schema == schema
        receipt = writer.write_batch(narrow, expected_position=0, key="order")
    with sink.open_writer(schema, mode="append") as writer:
        assert writer.write_batch(pa.record_batch([[17]], schema=schema), expected_position=0, key="order") == receipt
    assert table.snapshot().progress == 1
