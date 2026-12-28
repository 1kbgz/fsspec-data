import pickle
from dataclasses import dataclass, fields
from importlib.metadata import EntryPoint

import fsspec
import pyarrow as pa
import pytest
from fsspec_rs import LocalFileSystem

from fsspec_data import (
    DEFAULT_SINKS,
    DEFAULT_SOURCES,
    DataSinkRegistry,
    DataSource,
    DataSourceRegistry,
    DataViewFileSystem,
    FileDataSource,
    S3ParquetSource,
    ZarrDataSource,
)
from fsspec_data._zarr_objects import PinnedZarrFiles
from fsspec_data.growing_zarr import GrowingZarr


@dataclass
class ExampleOptions:
    name: str


def test_registry_precedence_and_replacement(monkeypatch):
    def unopened(url, options):
        pytest.fail("discovery opened a connection")

    def entry_points(*, group):
        return [EntryPoint("file-rs", f"{__name__}:ExampleOptions", group)]

    monkeypatch.setattr("importlib.metadata.entry_points", entry_points)
    for registry in (DataSourceRegistry(), DataSinkRegistry()):
        assert registry.storage_options_type(" FILE-RS ") is None
        unopened.storage_options_type = ExampleOptions
        registry.register("file-rs", unopened, replace=True)
        assert registry.storage_options_type("file-rs") is ExampleOptions
        registry.register("file-rs", lambda *_: pytest.fail("factory invoked"), replace=True)
        assert registry.storage_options_type("file-rs") is None


def test_only_sources_fall_back_to_filesystems(monkeypatch):
    sources = DataSourceRegistry(discover_entry_points=False)
    sinks = DataSinkRegistry(discover_entry_points=False)
    monkeypatch.setattr(LocalFileSystem, "storage_options_type", None, raising=False)
    assert sources.storage_options_type("file-rs") is None
    monkeypatch.setattr(LocalFileSystem, "storage_options_type", ExampleOptions, raising=False)
    assert sources.storage_options_type("file-rs") is ExampleOptions
    assert sources.storage_options_type("local-rs") is ExampleOptions
    assert sinks.storage_options_type("file-rs") is None
    assert sources.storage_options_type("unregistered-backend") is None
    assert sources.storage_options_schema("file-rs") is None
    assert DEFAULT_SINKS.storage_options_schema("unregistered-backend") is None


def test_builtin_source_models_keep_connection_objects():
    fs = fsspec.filesystem("memory")
    assert FileDataSource.storage_options_type(fs=fs).fs is fs
    source = FileDataSource(fs)
    assert ZarrDataSource.storage_options_type(source=source).source is source
    with pytest.raises((TypeError, ValueError)):
        S3ParquetSource.storage_options_type(bucket="bucket", cache_bytes=True)
    options = S3ParquetSource.storage_options_type(bucket="bucket", storage_options={"secret": "private-value"})
    assert "private-value" not in repr(options)


def test_pydantic_option_schemas_support_live_objects():
    pydantic = pytest.importorskip("pydantic", minversion="2")
    classes = (
        DataViewFileSystem,
        FileDataSource,
        GrowingZarr,
        PinnedZarrFiles,
        S3ParquetSource,
        ZarrDataSource,
    )
    for cls in classes:
        model = cls.storage_options_type
        schema = pydantic.TypeAdapter(model).json_schema()
        assert set(schema["properties"]) == {item.name for item in fields(model)}
    for registry in (DEFAULT_SOURCES, DEFAULT_SINKS):
        for protocol in ("growing-zarr", "growing-zarr+s3"):
            model = registry.storage_options_type(protocol)
            schema = pydantic.TypeAdapter(model).json_schema()
            assert set(schema["properties"]) == {item.name for item in fields(model)}
    model = fsspec.get_filesystem_class("dataview").storage_options_type
    fs = fsspec.filesystem("memory")
    arrow_schema = pa.schema([("value", pa.int64())])
    options = model(fs=fs, provided_schema=arrow_schema)
    assert options.fs is fs
    assert options.provided_schema is arrow_schema
    with pytest.raises(pydantic.ValidationError):
        model(fs={"protocol": "memory"})


def test_view_options_keep_nested_values_and_live_source(tmp_path):
    fs = fsspec.filesystem("memory")
    nested = {"token": object()}
    model = DataViewFileSystem.storage_options_type
    assert model(target_options=nested).target_options["token"] is nested["token"]
    assert "token" not in repr(model(target_options=nested))

    source = DataSource()
    assert model(source=source).source is source
    view = DataViewFileSystem(source=source, max_paths=7)
    assert view.source is source
    assert view.storage_options == {"source": source, "max_paths": 7}
    assert view.dircache.max_paths == 7
    assert DataViewFileSystem(fo=tmp_path, fs=fs).fs is fs
    cached = DataViewFileSystem(target_protocol="file-rs", target_options={"auto_mkdir": True})
    assert cached.fs.auto_mkdir
    for restored in (pickle.loads(pickle.dumps(cached)), fsspec.AbstractFileSystem.from_json(cached.to_json())):
        assert restored.fs.auto_mkdir
        assert restored.storage_options == cached.storage_options
    for invalid in ("5", None, True):
        with pytest.raises((TypeError, ValueError)):
            model(batch_size=invalid)
    with pytest.raises((TypeError, ValueError)) as exc:
        model(mapping={"table": "private-value"})
    assert "private-value" not in str(exc.value)
    with pytest.raises((TypeError, ValueError)):
        model(fs=fs, source=source)


def test_pinned_zarr_options_do_not_convert_live_handle():
    handle = object()
    model = PinnedZarrFiles.storage_options_type
    assert [item.name for item in fields(model)] == ["native", "generation", "publication"]
    assert model(native=handle, generation=0, publication="saved").native is handle
    with pytest.raises((TypeError, ValueError)):
        model(native=handle, generation=True, publication="saved")


def test_view_model_validates_mapping_forms():
    model = DataViewFileSystem.storage_options_type
    with pytest.raises(ValueError, match="unknown facet"):
        model(mapping={"invalid": ["raw"]})
    with pytest.raises(ValueError, match="unknown forms"):
        model(mapping={"metadata": ["invalid"]})
    assert model(mapping={"table": ("raw",)}).mapping == {"table": ("raw",)}


def test_view_constructor_accepts_legacy_iterables():
    drop = {"unneeded"}
    fs = fsspec.filesystem("memory")
    view = DataViewFileSystem(fs=fs, mapping={"table": {"raw"}}, drop=drop)
    assert view.mapping == {"table": ["raw"]}
    assert view.drop is drop


def test_growing_zarr_models_follow_protocol_and_kind():
    assert fields(DEFAULT_SOURCES.storage_options_type("growing-zarr")) == ()
    local = DEFAULT_SINKS.storage_options_type("growing-zarr")
    source = DEFAULT_SOURCES.storage_options_type("growing-zarr+s3")
    sink = DEFAULT_SINKS.storage_options_type("growing-zarr+s3")
    assert [item.name for item in fields(local)] == ["layout"]
    assert "bucket" not in {item.name for item in fields(source)}
    assert "layout" not in {item.name for item in fields(source)}
    assert {item.name for item in fields(sink)} == {item.name for item in fields(source)} | {"layout"}
    options = sink(key="user", secret="private-value")
    assert options.secret == "private-value"
    assert "private-value" not in repr(options)
    with pytest.raises((TypeError, ValueError)) as exc:
        source(anon="false", secret="private-value")
    assert "private-value" not in str(exc.value)
    if hasattr(exc.value, "json"):
        assert "private-value" not in exc.value.json()
    with pytest.raises((TypeError, ValueError)):
        local(layout=3)


@pytest.mark.parametrize(
    "options",
    [
        {"max_retries": -1},
        {"connect_timeout": 0},
        {"request_timeout": float("inf")},
        {"profile": "default", "anon": True},
        {"key": "missing-secret"},
    ],
)
def test_growing_zarr_rejects_invalid_s3_options(options):
    model = DEFAULT_SOURCES.storage_options_type("growing-zarr+s3")
    with pytest.raises(ValueError):
        model(**options)


def test_s3_parquet_rejects_invalid_bucket_and_cache():
    model = S3ParquetSource.storage_options_type
    with pytest.raises(ValueError, match="bucket"):
        model(bucket="bucket/prefix")
    with pytest.raises(ValueError, match="cache_bytes"):
        model(bucket="bucket", cache_bytes=-1)


def test_growing_zarr_factory_keeps_native_wire_options_and_layout(tmp_path):
    layout = {"dimensions": ["time"], "shape": [0], "chunk_shape": [2], "dtype": "int64"}
    url = tmp_path.as_uri().replace("file:", "growing-zarr:", 1)
    local = DEFAULT_SINKS.open(url, options={"layout": layout})
    assert local.layout.dtype == "int64"
    options = {"anon": "1", "max_retries": "0", "connect_timeout": 0.5, "region": "us-east-1", "endpoint_url": "http://localhost:1"}
    remote = DEFAULT_SINKS.open("growing-zarr+s3://bucket/prefix", options={**options, "layout": layout})
    assert remote.layout == local.layout
    source, path = DEFAULT_SOURCES.open("growing-zarr+s3://bucket/prefix", options=options)
    assert source.root == "s3://bucket/prefix"
    assert path == "value"


def test_sink_null_layout_infers_publication(tmp_path):
    layout = {"dimensions": ["time"], "shape": [0], "chunk_shape": [2], "dtype": "int64"}
    url = tmp_path.as_uri().replace("file:", "growing-zarr:", 1)
    sink = DEFAULT_SINKS.open(url, options={"layout": layout})
    with sink.open_writer() as writer:
        writer.finish()
    inferred = DEFAULT_SINKS.open(url, options={"layout": None})
    assert inferred.layout == sink.layout


@pytest.mark.parametrize("root", ["https://example.test/store", "s3://", "s3://bucket/prefix?query"])
def test_growing_zarr_root_model_rejects_unsupported_urls(root):
    for constructor in (GrowingZarr.storage_options_type, GrowingZarr):
        with pytest.raises(ValueError):
            constructor(root=root)
