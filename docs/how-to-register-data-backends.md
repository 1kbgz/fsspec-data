# How to register data backends

## Open a source or sink by URL

```python
from fsspec_data import open_source, open_sink

source, path = open_source("db+sqlite://app.db/main/orders")
rows = source.scan(path)
sink = open_sink("db+sqlite://app.db/main/orders")
```

Install a provider package with the corresponding entry points. SQLite providers are
in fsspec-db, and Kafka providers are in fsspec-kafka. Their registration support must be
installed before these URL factories are available.

Pass connection settings separately from writer options:

```python
sink = open_sink(
    "kafka://orders",
    options={"bootstrap.servers": "rp:9092", "metadata_topic": "orders-state"},
)
with sink.open_writer(schema, mode="append", options={"max_batch_bytes": 8 * 1024 * 1024}) as writer:
    writer.write_batch(batch, expected_position=writer.position, key="import-42")
```

The Kafka sink uses a logical topic URL, without a partition, window, or encoding
suffix. Its data and metadata topics must satisfy the Kafka sink's existing setup
requirements. Source URLs retain the filesystem's partition and window syntax.

## Inspect connection options before opening

Ask the source or sink registry for the model for a protocol. Lookup can import
an entry point but does not open the connection. `None` means the selected
provider has no Python model. An empty dataclass means it takes no connection
options.

```python
from dataclasses import fields

from fsspec_data import DEFAULT_SINKS, DEFAULT_SOURCES

source_model = DEFAULT_SOURCES.storage_options_type("growing-zarr")
if source_model is not None:
    assert fields(source_model) == ()

options = {"anon": True, "region": "us-east-1"}
sink_model = DEFAULT_SINKS.storage_options_type("growing-zarr+s3")
if sink_model is not None:
    assert "layout" in {field.name for field in fields(sink_model)}
    sink_model(**options)
```

Pass the original `options` dictionary to `open_sink` or `open_source`. Omit
settings you want the provider to choose. Omit `layout` or pass `None` from
Python to read it from an existing publication. The S3 model uses
Python booleans and numbers. Native S3 factories also accept their existing
string forms, such as `"true"` for `anon` and `"0"` for `max_retries`.

With Pydantic v2 installed, `TypeAdapter(model).json_schema()` returns JSON
Schema for a model. Fields such as an already-open filesystem still require a
Python object. Without Pydantic, the dataclasses validate options in Python.

Explicit registrations take precedence over entry points, including when an
explicit factory supplies no model. `replace=True` makes the replacement's
metadata visible. Only an unregistered source falls back to the filesystem
class's option model.

## Register Python factories

A source factory receives the complete URL and a connection-options dictionary. It
returns a `DataSource` and a path in that source's namespace. A sink factory receives
the same arguments and returns a configured `DataSink`.

```python
from fsspec_data import register_source, register_sink
from my_package import MySource, MySink


def source_factory(url, options):
    source = MySource(**options)
    return source, url.removeprefix("records://")


def sink_factory(url, options):
    return MySink(url.removeprefix("records://"), **options)


register_source("records", source_factory)
register_sink("records", sink_factory)
```

Use `replace=True` to replace an existing registration. For an isolated registry,
construct `DataSourceRegistry()` or `DataSinkRegistry()` and call its `register` and
`open` methods. Set `discover_entry_points=False` to disable package discovery.

To publish a model, set `factory.storage_options_type` to its dataclass. If the
same factory serves protocols with different options, set
`factory.storage_options_type_for_protocol` to a callable that takes a protocol
and returns the corresponding dataclass or `None`.

## Publish package entry points

Add factories to your package's `pyproject.toml`:

```toml
[project.entry-points."fsspec_data.sources"]
records = "my_package.providers:source_factory"

[project.entry-points."fsspec_data.sinks"]
records = "my_package.providers:sink_factory"
```

Lookup imports the matching entry point only when no factory is registered.
Explicit registrations take precedence. If more than one entry point matches a
protocol without an explicit registration, lookup raises an error. Provider import
and connection errors propagate instead of triggering a filesystem fallback.

Unregistered source protocols use fsspec's filesystem lookup and `FileDataSource`.
A filesystem that already implements `DataSource` retains that implementation.
Sinks have no filesystem fallback: byte-write support does not imply positioned,
idempotent table writes. `protocols()` lists registrations without importing entry
points.

## Register a Rust factory

```rust
use std::sync::Arc;
use fsspec_data::{DataSource, DataSourceRegistry, FileDataSource};
use fsspec_rs::{FsOptions, MemoryFs};

fn main() -> fsspec_data::Result<()> {
    let registry = DataSourceRegistry::new();
    registry.register("records", |_url: &str, _options: &FsOptions| {
        Ok((Arc::new(FileDataSource::new(Arc::new(MemoryFs::new())))
            as Arc<dyn DataSource>, "rows.csv".into()))
    }, false)?;
    let (source, path) = registry.open("records://rows", &FsOptions::new())?;
    Ok(())
}
```

Use `register_source` and `register_sink` for process-default registration. A Rust
sink factory returns `RegisteredSink::new(typed_sink, parse_options)`. The parsing
callback converts a JSON document to the backend's typed writer options before
opening a writer. Batch and publication receipts must implement `Serialize`.
`RegisteredWriter::recovery_token()` returns a serialization result, while backend
APIs keep their original token types.

## Inspect a Rust factory's connection options

Implement `storage_options_schema` on a factory to publish a JSON Schema.
`DataSourceRegistry::storage_options_schema` and
`DataSinkRegistry::storage_options_schema` return `Ok(None)` when no schema is
available. Discovery follows registry precedence and does not call `open`.

```rust
use std::sync::Arc;
use fsspec_data::{DataSource, DataSourceFactory, DataSourceRegistry, FileDataSource, OpenedSource};
use fsspec_rs::{FsOptions, MemoryFs};

fn open_records(_url: &str, _options: &FsOptions) -> fsspec_data::Result<OpenedSource> {
    let source = FileDataSource::new(Arc::new(MemoryFs::new()));
    Ok((Arc::new(source) as Arc<dyn DataSource>, "rows.csv".into()))
}

struct Records;

impl DataSourceFactory for Records {
    fn open(&self, url: &str, options: &FsOptions) -> fsspec_data::Result<OpenedSource> {
        open_records(url, options)
    }

    fn storage_options_schema(&self) -> Option<&str> {
        Some(r#"{"type":"object","additionalProperties":false}"#)
    }
}

fn main() -> fsspec_data::Result<()> {
    let registry = DataSourceRegistry::new();
    registry.register("records", Records, false)?;
    assert!(registry.storage_options_schema("records")?.is_some());

    registry.register("records", open_records, true)?;
    assert!(registry.storage_options_schema("records")?.is_none());
    Ok(())
}
```

To inspect the process-default or installed shared registry from Rust, call
`fsspec_data::registry_abi::storage_options_schema("source", protocol)` or pass
`"sink"` for a sink. In Python, `DEFAULT_SOURCES.storage_options_schema(protocol)`
and `DEFAULT_SINKS.storage_options_schema(protocol)` return the decoded native
schema or `None`. Older registry owners and providers may have no schema to
return. The schema describes the typed connection settings. `FsOptions` still
passes connection values as strings.

## Share registrations from an extension module

A Rust extension linked to `libfsspec_data` can call
`fsspec_data_sys::use_shared_registry()` once at startup. This also works in a
native process without Python.

For a Python extension using the existing capsule interface, obtain the
`_registry_v1` capsule from `fsspec_data.fsspec_data`, validate its name
`fsspec_data.registry.v1`, and pass its borrowed `Handle` to the unsafe
`registry_abi::install_shared_registry`. Install it once, before registering
factories. Keep provider libraries loaded while their callbacks are reachable.

Registration and lookup through the Rust free functions then use the shared
data registry. Local Rust registries remain independent. Python factories
are callable from Rust, including factories discovered from entry points. Arrow
schemas and batches cross this interface through Arrow C structures. Connection
options use string keys and values, and dynamic writer options and receipts use JSON.
Python factories called directly from Python retain their native options and
receipt objects. A Python sink used through Rust must also accept JSON-compatible
writer options and expose serializable receipts and recovery tokens.

The [C ABI reference](data-registry-c-abi.md) specifies ownership and operations.
`integration/registry-extension` demonstrates a separately linked Rust provider and
a native data view using a Python-only provider.
