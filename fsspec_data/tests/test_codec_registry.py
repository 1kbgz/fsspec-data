import importlib.metadata
import io
from uuid import uuid4

import pyarrow as pa
import pytest
from fsspec.implementations.memory import MemoryFileSystem
from pyarrow import orc

from fsspec_data import CodecCapabilities, CodecRegistry, DataFormat, DataViewFileSystem, FileDataSource
from fsspec_data.interchange import DEFAULT_REGISTRY, _rust


class OrcCodec:
    capabilities = CodecCapabilities(encode=True, decode=True, streaming=False)
    suffixes = ("orc",)
    media_type = "application/vnd.apache.orc"

    def iter_batches(self, data, *, schema=None, batch_size=1024, row_limit=None, byte_limit=None):
        table = orc.ORCFile(data).read()
        return pa.RecordBatchReader.from_batches(table.schema, table.to_batches(max_chunksize=batch_size))

    def encode_batches_to(self, batches, output, *, schema):
        # This fixture is intentionally non-streaming; the registry preserves that capability.
        encoded = pa.BufferOutputStream()
        orc.write_table(pa.Table.from_batches(list(batches), schema=schema), encoded)
        output.write(encoded.getvalue().to_pybytes())


def install(registry, name="orc", *, suffixes=("orc",), replace=False):
    registry.register(name, OrcCodec(), suffixes=suffixes, capabilities=OrcCodec.capabilities, media_type=OrcCodec.media_type, replace=replace)


def test_local_registration_roundtrip_and_limits():
    registry = CodecRegistry(discover_entry_points=False)
    install(registry)
    codec = registry.get(" ORC ")
    batch = pa.record_batch({"value": [1, 2, 3]})
    encoded = codec.encode_batches([batch])
    decoded = codec.decode_batches(encoded, columns=["value"], row_offset=1, row_limit=1, batch_size=1)
    assert decoded.batches[0].to_pydict() == {"value": [2]}
    assert codec.capabilities.streaming is False
    assert codec.media_type == OrcCodec.media_type
    assert registry.from_path("rows.ORC") == "orc"
    with pytest.raises(NotImplementedError):
        CodecRegistry(discover_entry_points=False).get("orc")
    with pytest.raises(ValueError, match="already registered"):
        install(registry)
    install(registry, suffixes=("orc.new",), replace=True)
    assert registry.from_path("rows.orc") is None
    assert registry.from_path("rows.orc.new") == "orc"


def test_entry_point_is_lazy_and_explicit_registration_wins(monkeypatch):
    loads = []

    class Entry:
        name = "orc"

        def load(self):
            loads.append(self.name)
            return OrcCodec()

    monkeypatch.setattr(importlib.metadata, "entry_points", lambda **kw: [Entry()])
    registry = CodecRegistry()
    assert {d["name"] for d in registry.descriptors()} == {"arrow", "parquet", "csv", "jsonl", "avro", "tsv", "csv.gz", "tsv.gz"}
    assert loads == []
    assert registry.get("orc").format == "orc"
    assert loads == ["orc"]
    registry.get("orc")
    assert loads == ["orc"]
    registry = CodecRegistry()
    install(registry)
    registry.get("orc")
    assert loads == ["orc"]


def test_duplicate_entry_points_and_bad_suffixes_fail(monkeypatch):
    entry = importlib.metadata.EntryPoint("orc", "unused:codec", "fsspec_data.codecs")
    monkeypatch.setattr(importlib.metadata, "entry_points", lambda **kw: [entry, entry])
    with pytest.raises(ValueError, match="duplicate"):
        CodecRegistry().get("orc")
    registry = CodecRegistry(discover_entry_points=False)
    with pytest.raises(ValueError, match="suffix"):
        install(registry, suffixes=("../orc",))
    install(registry)
    with pytest.raises(ValueError, match="suffix"):
        install(registry, "other")


def test_custom_codec_sources_and_views():
    name = "orc-" + uuid4().hex
    install(DEFAULT_REGISTRY, name, suffixes=(name,))
    batch = pa.record_batch({"value": [7, 9]})
    fs = MemoryFileSystem()
    path = f"/codec-tests/{uuid4().hex}/rows.{name}"
    fs.pipe(path, DEFAULT_REGISTRY.get(name).encode_batches([batch]))
    source = FileDataSource(fs)
    assert source.metadata(path)["complete"] is False
    assert DataFormat.from_path(path) == name
    assert source.scan(path).collect().batches[0] == batch
    view = DataViewFileSystem(fs=fs, fo=path.rsplit("/", 1)[0], mapping={"table": [name, "csv"]})
    assert view.cat("rows.csv") == b"value\n7\n9\n"
    assert DEFAULT_REGISTRY.get(name).decode_batches(view.cat(f"rows.{name}")).batches[0] == batch


def test_native_lookup_loads_python_codec_entry_point(monkeypatch):
    name = "orc-" + uuid4().hex

    class Entry:
        def load(self):
            return OrcCodec()

    entry = Entry()
    entry.name = name
    monkeypatch.setattr(DEFAULT_REGISTRY, "_entries", {name: [entry]})
    assert _rust.select_codec(None, name)[2] is False
    assert DEFAULT_REGISTRY.get(name).format == name


def test_codec_output_is_closed_after_callback():
    class RetainingCodec(OrcCodec):
        def encode_batches_to(self, batches, output, *, schema):
            self.output = output
            super().encode_batches_to(batches, output, schema=schema)

    implementation = RetainingCodec()
    registry = CodecRegistry(discover_entry_points=False)
    registry.register("retain", implementation, suffixes=("retain",), capabilities=implementation.capabilities)
    codec = registry.get("retain")
    codec.encode_batches_to([pa.record_batch({"value": [1]})], io.BytesIO())
    with pytest.raises(OSError, match="closed"):
        implementation.output.write(b"extra")


def test_replacement_preserves_existing_codec_handle():
    class BrokenCodec(OrcCodec):
        def encode_batches_to(self, batches, output, *, schema):
            raise ValueError("replacement encoder")

    registry = CodecRegistry(discover_entry_points=False)
    install(registry)
    previous = registry.get("orc")
    registry.register("orc", BrokenCodec(), suffixes=("orc",), capabilities=OrcCodec.capabilities, replace=True)
    batch = pa.record_batch({"value": [1]})
    assert previous.decode_batches(previous.encode_batches([batch])).batches[0] == batch
    with pytest.raises(Exception, match="replacement encoder"):
        registry.get("orc").encode_batches([batch])


def test_custom_codec_writes_to_bound_table(tmp_path):
    from fsspec_data import ManifestTable, SinkBinding, SinkDataSource

    name = "write-orc-" + uuid4().hex
    install(DEFAULT_REGISTRY, name, suffixes=(name,))
    table = ManifestTable(tmp_path / "table")
    batch = pa.record_batch({"value": [1, 2]})
    with table.open_writer(batch.schema) as writer:
        writer.write_batch(batch, expected_position=0, key="seed")
    from fsspec_data.tests.test_writable_sources import Tables

    source = SinkDataSource(Tables(table), {"orders": SinkBinding(table, modes=("replace", "append"))})
    view = DataViewFileSystem(source=source, mapping={"table": [name]})
    replacement = pa.record_batch({"value": [8, 9]})
    with view.open(f"orders.{name}", "wb") as file:
        file.write(DEFAULT_REGISTRY.get(name).encode_batches([replacement]))
    decoded = table.snapshot().scan().collect()
    assert pa.Table.from_batches(decoded.batches).to_pydict() == {"value": [8, 9]}


def test_entry_point_publication_race_uses_explicit_registration(monkeypatch):
    name = "race-" + uuid4().hex
    registry = CodecRegistry()
    entry = type("Entry", (), {"name": name, "load": lambda self: OrcCodec()})()
    monkeypatch.setattr(importlib.metadata, "entry_points", lambda **kw: [entry])
    publish = _rust.register_codec

    def concurrent(native, descriptor, implementation, replace):
        publish(native, descriptor, implementation, False)
        publish(native, descriptor, implementation, replace)

    monkeypatch.setattr(_rust, "register_codec", concurrent)
    assert registry.get(name).format == name


def test_recursive_discovery_reports_error(monkeypatch):
    registry = CodecRegistry()
    entry = type("Entry", (), {"name": "recursive", "load": lambda self: registry.get("recursive")})()
    monkeypatch.setattr(importlib.metadata, "entry_points", lambda **kw: [entry])
    with pytest.raises(RuntimeError, match="recursive codec"):
        registry.get("recursive")


def test_encode_only_codec_does_not_advertise_file_table():
    from fsspec_data import Facet

    name = "encode-only-" + uuid4().hex
    DEFAULT_REGISTRY.register(name, OrcCodec(), suffixes=(name,), capabilities=CodecCapabilities(True, False, False))
    fs = MemoryFileSystem()
    path = f"/codec-tests/file.{name}"
    fs.pipe(path, b"unreadable format")
    source = FileDataSource(fs)
    assert not source.describe(path).has(Facet.TABLE)
    assert "complete" not in source.metadata(path)
    with pytest.raises(NotImplementedError):
        DEFAULT_REGISTRY.get(name).decode_batches(b"invalid")
