# How to use data views from Rust

Use `DataViewFileSystem` when a Rust consumer needs file handles for data-source facets.
The view implements `fsspec_rs::FileSystem` and does not call Python.

## Render files in another format

Wrap an existing filesystem and select the representations to expose:

```rust
use std::sync::Arc;
use fsspec_data::{DataViewFileSystem, ViewOptions};
use fsspec_rs::{FileSystem, LocalFs};

let mut options = ViewOptions::default();
options.mapping.insert("table".into(), vec!["raw".into(), "csv".into(), "jsonl".into()]);
let view = DataViewFileSystem::from_filesystem(Arc::new(LocalFs::new()), "/data", options)?;
let csv = view.cat_file("orders.csv", None, None)?;
# Ok::<(), Box<dyn std::error::Error>>(())
```

For a source file `/data/orders.parquet`, the listing includes `orders.parquet`,
`orders.csv`, and `orders.jsonl`. Rendered readers support seeking, and encoded output spills
to a temporary file after `spool_max_size` bytes. Listings and file sizes are recomputed
on each request, and calculating a rendered file's size can require scanning its table.

Use `DataViewFileSystem::new(source, root, options)` for an `Arc<dyn DataSource>`.
The mapping accepts the same facets and forms as the Python view: table encodings,
raw bytes, metadata, schema, and directory indexes. Schema JSON uses Rust Arrow's type
names. Set `provided_schema`, `requested_schema`, `schema_policy`, and `projection` on
`ViewOptions` to convert table schemas. Converted views reject rendered table writes.

## Register a configured view

Register the view with the filesystem registry used by your application:

```rust
use fsspec_rs::FilesystemRegistry;

let mut registry = FilesystemRegistry::empty();
registry.register("dataview", view);
let (filesystem, path) = registry.url_to_fs("dataview://orders.csv", &Default::default())?;
let csv = filesystem.cat_file(&path, None, None)?;
# Ok::<(), Box<dyn std::error::Error>>(())
```

Configure storage credentials on the source before constructing the view. Registry URL
options are rejected because this factory serves an already configured source.

## Write through a bound sink

Construct a `SinkDataSource` with explicit sink bindings, then call
`DataViewFileSystem::writable(source, root, view_options, sink_options, write_options)`.
The source must implement `WritableDataSource`, and backend options keep their original
Rust type. Bind only the append and replacement modes the destination supports.

Open an existing rendered table with `OpenMode::Write` to replace it, or
`OpenMode::Append` to append the records in a complete encoded file:

```rust
use std::io::Write;
use fsspec_rs::{FileSystem, OpenMode};

let mut file = view.open("orders.csv", OpenMode::Append, None)?;
file.write_all(b"id\n3\n4\n")?;
file.commit()?;
# Ok::<(), Box<dyn std::error::Error>>(())
```

Call `commit()` explicitly. `flush()` only stages bytes, while `discard()` or dropping an
unfinished handle aborts the write. Repeating a successful commit does not publish twice. Commit keeps
the table open and never marks it complete. Raw files from `from_filesystem` retain the
underlying filesystem's behavior.

The writer accepts Parquet, CSV, Arrow IPC streams, JSONL, and Avro containers. It checks
exact destination schemas, CSV headers, unknown JSONL fields, and complete binary input.
Read limits do not truncate writes. New table creation, rendered JSON arrays, and random
writes into encoded files are unsupported. Use the backend sink directly to create tables.

`TableWriteOptions` defaults to an 8 MiB spool, 64 MiB encoded-input cap, 8 MiB decoded-batch
cap, and 1,024 rows per batch. These limits do not cover codec allocations. For append
retries, reuse `retry: Some((expected_position, key))` with identical encoded bytes, format,
and batch size. A retry with changed input fails with a conflict instead of extending the earlier write.

## Recover an uncertain publication

Use `EncodedTableFile::new(writer, format, options)` directly when the caller needs typed
receipts and recovery. Save `recovery_token()` before calling `publish()`. If publication
has an unknown outcome, keep the handle and call `resolve(RecoveryAction::Observe)` or
`resolve(RecoveryAction::Retry)`. Resolution uses the original writer without decoding or
resending batches. `receipt()` remains available if cleanup fails after publication.

A generic `Box<dyn FsFile>` does not expose those backend-specific methods. Applications
that need durable recovery should keep the typed writer and recovery token instead of automatically
reopening a file after a commit error.

A custom `WritableDataSource` returns `Arc<Self::Sink>` from `sink(path)`. It can
construct a sink when a new date or partition is requested, without storing the
sink in the source. The caller owns the returned handle and can open a create writer before
the table exists. `SinkDataSource` shares its configured bindings through `Arc`
without requiring the backend sink to implement `Clone`.
