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
