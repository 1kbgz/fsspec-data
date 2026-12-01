from types import SimpleNamespace

import pyarrow as pa
import pytest

import fsspec_data.schema as schema_module
from fsspec_data import Converter, ConverterRegistry, SchemaDocument, SchemaProvenance, SchemaRef, SchemaResolverRegistry
from fsspec_data.schema import SCHEMA_FORMAT_ENTRY_POINT_GROUP, SCHEMA_PROVIDER_ENTRY_POINT_GROUP


def document(reference):
    assert reference.storage_options == {"token": {"nested": "secret"}}
    return SchemaDocument(b"value", "test-schema", SchemaProvenance(reference.url, "test-schema", "catalog", "id", "v1"))


def test_named_schema_provider_decoder_and_snapshot():
    registry = SchemaResolverRegistry(discover_entry_points=False)
    registry.register(" Test-Schema ", lambda data: pa.schema([(data.decode(), pa.int64())]))
    registry.register_provider("catalog", document)
    selected = registry.decoder("test-schema")
    reference = SchemaRef("catalog://table", format="test-schema", storage_options={"token": {"nested": "secret"}})
    resolved = registry.resolve(reference)
    assert resolved.schema.names == ["value"]
    assert resolved.provenance.identifier == "id"
    assert resolved.provenance.version == "v1"
    with pytest.raises(ValueError, match="already registered"):
        registry.register("test-schema", lambda _: pa.schema([]))
    with pytest.raises(ValueError, match="already registered"):
        registry.register_provider("catalog", document)
    registry.register("test-schema", lambda _: pa.schema([]), replace=True)
    assert selected(b"old").names == ["old"]
    assert registry.resolve(reference).schema.names == []
    assert registry.formats() == ("test-schema",)
    assert registry.providers() == ("catalog",)


def test_schema_entry_points_are_lazy_and_explicit_wins(monkeypatch):
    loaded = []

    def entry(name, implementation):
        return SimpleNamespace(name=name, load=lambda: loaded.append(name) or implementation)

    groups = {
        SCHEMA_FORMAT_ENTRY_POINT_GROUP: [entry("test-schema", lambda data: pa.schema([(data.decode(), pa.int64())])), entry("unrelated", object())],
        SCHEMA_PROVIDER_ENTRY_POINT_GROUP: [entry("catalog", document)],
    }
    monkeypatch.setattr(schema_module.importlib.metadata, "entry_points", lambda *, group: groups[group])
    registry = SchemaResolverRegistry()
    assert registry.formats() == ()
    assert registry.providers() == ()
    assert loaded == []
    reference = SchemaRef("catalog://table", storage_options={"token": {"nested": "secret"}})
    assert registry.resolve(reference).schema.names == ["value"]
    assert loaded == ["catalog", "test-schema"]
    registry.resolve(reference)
    assert loaded == ["catalog", "test-schema"]
    explicit = SchemaResolverRegistry()
    explicit.register("test-schema", lambda _: pa.schema([]))
    assert explicit.decoder("test-schema")(b"").names == []
    assert loaded == ["catalog", "test-schema"]


def test_duplicate_schema_entry_points_fail_without_import(monkeypatch):
    entry = SimpleNamespace(name="duplicate", load=lambda: pytest.fail("must not load ambiguous entry point"))
    monkeypatch.setattr(schema_module.importlib.metadata, "entry_points", lambda **_: [entry, entry])
    with pytest.raises(ValueError, match="duplicate"):
        SchemaResolverRegistry().decoder("duplicate")


def test_explicit_converter_skips_discovery_and_selected_handler_survives_replacement(monkeypatch):
    monkeypatch.setattr(schema_module.importlib.metadata, "entry_points", lambda **_: pytest.fail("explicit route must not discover"))
    registry = ConverterRegistry()
    registry.register(Converter("model", "store", lambda *args, **kwargs: "old"))
    selected = registry.get("model", "store")
    registry.register(Converter("model", "store", lambda *args, **kwargs: "new"), replace=True)
    assert selected.convert(object()) == "old"
    assert registry.convert("model", "store", object()) == "new"
    assert registry.routes() == (("model", "store"),)
