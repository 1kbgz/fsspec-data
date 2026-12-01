import json
from uuid import uuid4

import pytest

from fsspec_data import DEFAULT_VIEW_RENDERERS, DataViewFileSystem, ViewRendererRegistry, register_view_renderer
from fsspec_data.tests.test_view import memory  # noqa: F401


def test_custom_formats_render_facets_and_remain_read_only(memory):  # noqa: F811
    registry = ViewRendererRegistry(discover_entry_points=False)
    registry.register("metadata", "pretty.txt", lambda value: f"size={value['size']}".encode())
    registry.register("schema", "txt", lambda value: ",".join(field["name"] for field in value["fields"]).encode())
    registry.register("index", "txt", lambda rows: ",".join(row["name"] for row in rows).encode())
    view = DataViewFileSystem(
        fs=memory, fo="/data", renderers=registry, mapping={"metadata": ["pretty.txt"], "schema": ["txt"], "index": ["txt", "csv"]}
    )
    assert view.cat_file("notes.txt.metadata.pretty.txt") == b"size=5"
    assert view.cat_file("orders.schema.txt") == b"id,customer"
    assert view.cat_file("nested.txt") == b"ids.parquet"
    assert b"ids.parquet" in view.cat_file("nested.csv")
    assert view.info("orders.schema.txt")["size"] == len(b"id,customer")
    for path in ("orders.schema.txt", "notes.txt.metadata.pretty.txt", "nested.txt"):
        with pytest.raises(PermissionError):
            view.pipe_file(path, b"replacement")
        with pytest.raises(PermissionError):
            view.rm_file(path)


def test_registry_replacement_retains_handles_and_isolates_local_registrations():
    registry = ViewRendererRegistry(discover_entry_points=False)
    registry.register(" Metadata ", " TXT ", lambda value: b"old")
    renderer = registry.get("metadata", "txt")
    assert renderer({}) == b"old"
    with pytest.raises(ValueError, match="already registered"):
        registry.register("metadata", "txt", lambda value: b"new")
    registry.register("metadata", "txt", lambda value: b"new", replace=True)
    assert renderer({}) == b"old"
    assert registry.get("metadata", "txt")({}) == b"new"
    assert ("metadata", "txt") in registry.names()
    assert registry.get("schema", "txt") is None
    assert ViewRendererRegistry(discover_entry_points=False).get("metadata", "txt") is None
    assert json.loads(registry.get("metadata", "json")({"size": 3})) == {"size": 3}
    registry.register("metadata", "json", lambda value: b"override")
    assert registry.get("metadata", "json")({}) == b"override"
    for facet, name in (("table", "txt"), ("metadata", "../txt")):
        with pytest.raises(ValueError):
            registry.register(facet, name, lambda value: b"")
    with pytest.raises(TypeError, match="callable"):
        registry.register("metadata", "nope", None)
    registry.register("metadata", "bad", lambda value: "not bytes")
    with pytest.raises((TypeError, OSError)):
        registry.get("metadata", "bad")({})


def test_lazy_entry_points_and_explicit_precedence(monkeypatch):
    loaded = []

    class Entry:
        def __init__(self, name):
            self.name = name

        def load(self):
            loaded.append(self.name)
            return lambda value: self.name.encode()

    monkeypatch.setattr("fsspec_data.renderers.importlib.metadata.entry_points", lambda **kw: [Entry("metadata.txt"), Entry("schema.txt")])
    registry = ViewRendererRegistry()
    assert ("metadata", "json") in registry.names()
    assert not loaded
    registry.register("schema", "txt", lambda value: b"explicit")
    assert registry.get("schema", "txt")({}) == b"explicit"
    assert not loaded
    assert registry.get("metadata", "txt")({}) == b"metadata.txt"
    assert registry.get("metadata", "txt")({}) == b"metadata.txt"
    assert loaded == ["metadata.txt"]


def test_duplicate_recursive_and_broken_entry_points_fail(monkeypatch):
    class Entry:
        name = "metadata.txt"

        def load(self):
            return registry.get("metadata", "txt")

    monkeypatch.setattr("fsspec_data.renderers.importlib.metadata.entry_points", lambda **kw: [Entry(), Entry()])
    registry = ViewRendererRegistry()
    with pytest.raises(ValueError, match="duplicate"):
        registry.get("metadata", "txt")
    monkeypatch.setattr("fsspec_data.renderers.importlib.metadata.entry_points", lambda **kw: [Entry()])
    registry = ViewRendererRegistry()
    with pytest.raises(RuntimeError, match="recursive"):
        registry.get("metadata", "txt")
    monkeypatch.setattr(Entry, "name", "no-facet")
    registry = ViewRendererRegistry()
    with pytest.raises(ValueError, match="facet.format"):
        registry.get("metadata", "txt")


def test_global_registration_and_discovery_errors_propagate(memory, monkeypatch):  # noqa: F811
    name = "custom-" + uuid4().hex
    register_view_renderer("metadata", name, lambda value: b"shared")
    view = DataViewFileSystem(fs=memory, fo="/data", mapping={"metadata": [name]})
    assert view.cat_file(f"notes.txt.metadata.{name}") == b"shared"
    assert DEFAULT_VIEW_RENDERERS.get("metadata", name)({}) == b"shared"

    class Entry:
        name = "metadata.broken"

        def load(self):
            raise RuntimeError("plugin failed")

    monkeypatch.setattr("fsspec_data.renderers.importlib.metadata.entry_points", lambda **kw: [Entry()])
    with pytest.raises(RuntimeError, match="plugin failed"):
        DataViewFileSystem(fs=memory, fo="/data", renderers=ViewRendererRegistry(), mapping={"metadata": ["broken"]})


def test_unlisted_metadata_resolves_compound_renderer_name(memory, monkeypatch):  # noqa: F811
    registry = ViewRendererRegistry(discover_entry_points=False)
    registry.register("metadata", "pretty.txt", lambda value: b"hidden metadata")
    view = DataViewFileSystem(fs=memory, fo="/data", renderers=registry, mapping={"metadata": ["pretty.txt"]})
    monkeypatch.setattr(view.source, "children", lambda path: [])
    assert view.cat_file("notes.txt.metadata.pretty.txt") == b"hidden metadata"
