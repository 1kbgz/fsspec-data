# Manifest table reference

`ManifestTable`, `TableSnapshot`, `TableWriter`, `SinkOptions`, `BatchReceipt`,
`PublicationReceipt`, `RecoveryToken`, `OrphanCollector`, `CleanupReport`, `TableWatcher`,
`WatchBatch`, `WatchPosition`, `WatchEnd`, and `AsyncTableWatcher` are exported from `fsspec_data`. The bindings
use the Rust manifest reader and file sink. Synchronous operations release the Python GIL
during storage access and encoding/decoding. Async readers use native S3 handles or local-file
workers, with Parquet decoding on a worker.

## ManifestTable

`ManifestTable(root, *, storage_options=None, max_manifest_bytes=8388608, max_part_bytes=67108864, max_manifest_reads=256)` configures one table partition on native
local or S3 storage. Local roots accept `str` or `PathLike[str]` and are resolved to
absolute paths at construction. S3 roots use `s3://bucket/prefix`. Storage options follow
the native S3 client, including endpoint, region, credentials and anonymous access.
Each table has its own configured filesystem instance. This constructor does not use Python
fsspec objects or cross-extension filesystem registrations.

The storage backend must support durable, atomic create-if-absent and consistent reads.
Native capability support does not certify a deployment. All published generations and
their referenced parts are retained, and orphaned files are removed only by explicit cleanup.

| Method                                                                            | Result                                                                                      |
| --------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------- |
| `snapshot(generation=None)`                                                       | Validated `TableSnapshot`. `None` discovers latest publication without listing directories. |
| `open_writer(schema, *, mode="create", options=None)`                             | `TableWriter` accepting PyArrow record batches under the selected schema policy.            |
| `rewrite(*, expected_generation, schema=None, options=None)`                      | `PublicationReceipt` for the compacted or schema-migrated row table.                        |
| `orphan_collector(*, retention_seconds, max_generations=256, max_entries=100000)` | Stateful `OrphanCollector` for failed-write files.                                          |
| `recover(token, *, retry=False, options=None)`                                    | `PublicationReceipt` for a saved attempt, using its persisted descriptor.                   |

`create` requires no live table, `append` requires an incomplete table with matching schema
and partition values, and `replace` requires an existing table. Replacement creates a new
table identity and keeps earlier generations. A rewrite requires a current, published
row table and preserves row order, partition values and completion. It reads one verified
Parquet part at a time. If a schema is given, rows are converted to it under
`options.schema_policy`. A concurrent publication causes a conflict. Growing Zarr arrays
have a separate layout and do not support this operation.

Rust exposes `FileDataSink::rewrite_from(&snapshot)` on a fresh replacement writer.
The pinned snapshot must match the writer's base manifest. Cross-partition transactions
are not implemented. Writer schemas support booleans, signed/unsigned integers,
Float32/64, strings, binary, dates, timestamps, valid Time32/64 units, durations, and Decimal128.
Lists (32- or 64-bit offsets), nonempty structs, and maps can nest these types up to
32 levels deep, counting the entries struct in a map. Map keys
are required. Writers preserve entry order and duplicate keys.

`recover` checks the token's root against this table. The caller must restore the same source
and credential context. `retry=False` checks whether the attempt was published and repairs its completion
marker. `retry=True` may also resubmit the identical candidate. If the publication is not
found, recovery returns `unknown_outcome`, because an earlier request may still complete. Recovery cannot
reconstruct an attempt that failed before its candidate descriptor was stored. Passing the
original writer's options preserves its publication and recovery read limits.

`delete(*, expected_generation)` publishes an empty tombstone and returns a
`PublicationReceipt`. It accepts open and completed tables. A stale generation
raises a conflict. A missing table or a request for the tombstone generation
raises `FileNotFoundError`. A watch that encounters the deletion ends with
`WatchEnd.REPLACED`. The tombstone and prior generations remain available to
the publication and recovery code.

In Rust, `sink::prepare_delete` stages the deletion and returns a
`RecoveryToken`. Persist the token and call `sink::recover` with
`RecoveryAction::Retry` to publish it.

## TableWatcher

`table.watch(*, start=None, columns=None, batch_size=1024, poll_interval=0.1, idle_timeout=None)` returns a synchronous `TableWatcher`. The table must already be
published with row-based progress. A new watch begins with all rows of the latest
snapshot. Passing a `WatchPosition` as `start` resumes from its saved generation. The watcher
reads successive generations in order, without listing directories.

Each iteration returns `WatchBatch(batch, position)`. Its position describes progress
after that batch. The watcher also exposes the selected Arrow `schema`, last returned
`position`, and `end_reason`. Before the first batch, `position` is the starting checkpoint.
A position records the source location, namespace/table identity, generation, manifest
checksum, progress and progress unit. Serialize it with `to_json()` and parse it with
`WatchPosition.from_json(text)`. A position contains no credential options, so reopening
a source still requires authorization. The source location includes the protocol, resolved
path (including the S3 bucket), and explicit S3 endpoint/region options. Resuming requires
the same location configuration.

`columns` preserves requested order, duplicates and empty projections. `batch_size` bounds
rows per batch and must be positive. `poll_interval` is a finite positive number of seconds.
`idle_timeout` is a finite nonnegative number of seconds, or `None` to wait indefinitely.
A timeout of zero returns the available rows and ends the watch when no successor has been
published. Positive timeouts
measure time since the last returned batch, including consumer processing time, and are
checked when a successor is absent. They are not storage request deadlines.

After iteration ends, `end_reason` is one of:

| Value                   | Meaning                                                      |
| ----------------------- | ------------------------------------------------------------ |
| `WatchEnd.COMPLETE`     | All rows of a complete generation were returned.             |
| `WatchEnd.IDLE_TIMEOUT` | No successor was available before the idle timeout.          |
| `WatchEnd.CANCELLED`    | Cancellation was observed.                                   |
| `WatchEnd.REPLACED`     | A successor changed the table identity or deleted the table. |

`cancel()` and `close()` request cancellation, and context exit calls `close()`. Cancellation
wakes the watcher and is checked between reads, but it cannot interrupt a synchronous storage
call. Property access and iteration are serialized on the watcher, but cancellation can be
requested from another thread. Errors propagate and terminate iteration without setting an end reason
or advancing the last returned checkpoint. A resumed watch can retry from that checkpoint.

The watcher verifies encoded parts before decoding and skips parts before the saved progress.
On filesystems with native watches, including local and memory, a path notification
wakes the watcher to check the next manifest before the polling interval expires.
A second check immediately after subscribing catches commits made during setup.
The watcher still polls on a timer in case events are missed or unavailable.
S3 watches check the next manifest directly without listing directories.
Only a validated successor can advance a watch.

Use `watch_async` for asynchronous iteration. A standalone scan stays pinned to the generation it opened and does not advance.
The Rust equivalents are `watch::ManifestWatcher`, `WatchOptions`, `WatchPosition`,
`WatchBatch`, and `WatchEnd`. Rust callers must provide a stable non-secret source label.

## Asynchronous reads

- `await table.snapshot_async(generation=None, *, deadline=None)` returns a `TableSnapshot`.
- `await snapshot.scan_async(*, columns=None, row_offset=0, batch_size=1024, row_limit=None, byte_limit=None, max_batch_bytes=67108864, read_chunk_size=1048576, deadline=None)` returns `AsyncDecodedBatchStream`.
- `await table.watch_async(*, start=None, columns=None, batch_size=1024, poll_interval=0.1, idle_timeout=None, max_batch_bytes=67108864, read_chunk_size=1048576, deadline=None)` returns `AsyncTableWatcher`.

Async scans and watchers support `async for`, async context management and `await aclose()`.
Watch batches, positions and terminal reasons mean the same as in the synchronous API.
Concurrent calls to `anext` on one iterator raise `RuntimeError`. Closing during a pending
request cancels it and suppresses undelivered rows without advancing the Python checkpoint.
Errors terminate iteration and preserve the last delivered checkpoint.

`deadline` is an absolute `asyncio` loop time and covers discovery, reads, decoding and time
between batch requests. When it expires, the call raises `TimeoutError`. The deadline is
separate from a watch's idle timeout. Task cancellation raises `asyncio.CancelledError`.
`aclose` waits for pending I/O and decoder cleanup, and cleanup continues even if the task
awaiting `aclose` is canceled. A local system
call or decoder computation cannot be forcibly interrupted, so cleanup can exceed a deadline.
Dropping an iterator requests cancellation. Call `aclose` for deterministic cleanup.

A scan fetches parts only on demand. It holds one encoded part at a time, capped by the
table's `max_part_bytes`, plus transport read chunks and decoder/output allocations.
`read_chunk_size` must be positive and at most 8 MiB. `max_batch_bytes` must be positive
and is checked after decoding/projection. Each iterator allows one outstanding batch request,
and there is no background batch prefetch. These limits apply per scan and do not cap total
process memory. Caller-retained batches and Parquet internal allocations are not capped.

Each part's full size and SHA-256 are verified before any of its rows are returned. Schema
and row-count checks also match synchronous scans. No range/predicate pushdown or physical
read sharing is provided for manifest parts. Snapshots from `snapshot_async` use native
async S3 reads, and snapshots from `snapshot` use their existing synchronous filesystem on the
scan worker. Local reads use a worker in both cases. Closing one scan leaves its snapshot
and other scans usable.

Rust provides `ManifestReader::read_async`, `Snapshot::scan_async`, `AsyncTableScan`,
`AsyncManifestWatcher` and `AsyncTableOptions` in `async_tables`. `ManifestReader::new_async`
borrows an `fsspec_rs::async_files::AsyncFilesystem`, so the caller must keep the
filesystem and its context alive and close them after readers finish. Existing `ManifestReader::new` uses synchronous
storage on a worker. Rust `next().await` returns `Result<Option<_>>`, `close().await` drains
cleanup, and cancellation uses `CancellationToken`. Rust deadlines use `std::time::Instant`.

## SinkOptions

| Field                | Default | Meaning                                                                  |
| -------------------- | ------- | ------------------------------------------------------------------------ |
| `target_part_bytes`  | 8 MiB   | Part rotation target, excluding possible footer/encoding overshoot.      |
| `memory_limit`       | 64 MiB  | Input/output buffer accounting plus estimated Parquet encoder memory.    |
| `max_manifest_bytes` | 8 MiB   | Encoded publication metadata cap, at most 8 MiB.                         |
| `max_history_reads`  | 256     | History reads allowed while checking an earlier retry key.               |
| `partition_values`   | `{}`    | JSON-compatible partition metadata. Must match on append or replacement. |

The target must be positive and smaller than the memory limit. Oversized inputs or encoded
parts fail without publishing partial rows. Internal Parquet and transport allocations can
exceed accounted memory, so `memory_limit` does not bound process RSS. Parquet is the only
writer encoding. Progress is measured in rows and stored separately from `num_rows`.

## TableWriter

`TableWriter` implements the shared `DataWriter` protocol, and its `progress_unit` is `"rows"`.

| Member                                          | Behavior                                                                           |
| ----------------------------------------------- | ---------------------------------------------------------------------------------- |
| `schema`                                        | Input Arrow schema.                                                                |
| `position`                                      | Accepted rows, including pending work.                                             |
| `recovery_token`                                | Current publication attempt. Persist before each publication.                      |
| `write_batch(batch, *, expected_position, key)` | Returns `BatchReceipt`. Identical retries are acknowledged without encoding twice. |
| `flush()`                                       | Stages completed parts without publishing a manifest.                              |
| `commit()`                                      | Publishes pending work and keeps the writer/table open.                            |
| `finish()`                                      | Publishes and marks complete. Repeated successful finish returns its receipt.      |
| `resolve(*, retry=False)`                       | Resolves an uncertain publication and updates this writer's state.                 |
| `abort()` / `close()`                           | Discards pending work, preserving earlier commits.                                 |

Keys must contain 1–256 UTF-8 bytes. Batches must be nonempty. An unexpected forward
position raises `gap`. Overlapping positions, mismatched retry payloads or competing
publishers raise `conflict`. Retry history is scoped to the table identity and bounded by
`max_history_reads`.

When the `with` block exits normally, the writer commits and closes without marking the
table complete. If the block raises, the writer aborts. If the abort fails, the original
exception is kept with a cleanup note attached. Dropping a
writer never publishes. An uncertain publication blocks further writes and abort until it
is resolved. Publication errors expose `recovery_token` as well as structured error attributes.

`BatchReceipt` contains `key`, `start`, `end`, and a batch `fingerprint`.
`PublicationReceipt` contains `recovery`, manifest `sha256`, committed `progress`, `num_rows`,
`complete`, and optional `marker_error` (`kind`, `message`). A marker failure does not undo
successful publication. Only publication receipts establish committed progress.

`RecoveryToken` contains `root`, `namespace_id`, `table_id`, `generation`, and `publication_id`.
`to_json()` and `from_json(text)` support persistence. Tokens contain no credentials and
must be paired with the original storage configuration.

## TableSnapshot

Read-only properties expose `schema`, `generation`, `num_rows`, `progress`, `complete`,
`metadata`, and `state`. `metadata` returns an independent dictionary of the validated
manifest, including identity, partition values, parts and receipts. A snapshot keeps its filesystem and selected
generation even after its parent `ManifestTable` is released.

`state` returns an independent dictionary with `generation`, `num_rows`, `num_rows_exact`,
`complete`, `progress`, and `progress_unit`. Manifest row counts are exact. Progress is
separate from row counts even when its unit is `rows`. Partition values appear as singleton
`distinct.<column>` lists. Unavailable modification times and other distinct values are omitted.
`complete` is read from the manifest and does not depend on `_SUCCESS`. Rust exposes `Snapshot::state()`.

`scan(*, columns=None, row_offset=0, batch_size=1024, row_limit=None, byte_limit=None)` returns
`DecodedBatchStream`. Output preserves part order and requested column order, including
duplicates and empty projections. Offset and limits apply across parts. Only Parquet parts without encoding options are
supported. To apply the offset, the reader currently skips whole parts that end before it
and then slices decoded rows. This API does not perform range or predicate pushdown. Rust exposes the same reader through `Snapshot::scan()`.

Each requested part is read in full within `max_part_bytes`, verified against its SHA-256 and
size, then checked for matching Parquet schema and row count. Files not listed in the manifest are ignored.
Later parts are fetched only as iteration reaches them. A zero row limit reads no parts.
`byte_limit` bounds the total Arrow bytes emitted and does not cover internal decoder
allocations. Cancellation stops iteration but cannot interrupt a synchronous read already
in progress.

Storage/publication errors expose `kind` and `retry_safe` using the existing native error
mapping. Not found, already exists, permission, timeout, unavailable and invalid map to Python
built-ins, while `conflict`, `gap`, `corrupt` and `unknown_outcome` use `OSError` with those
attributes. Scan option validation and output-limit errors behave as they do in
`DecodedBatchStream`.

## OrphanCollector

`collect(*, dry_run=True)` returns a `CleanupReport` with `generation` (published cleanup
boundary, or `None` for an unpublished table), `pending` (observed orphan files awaiting
retention), `eligible` (relative keys past retention), and `deleted` (keys removed this
sweep). Dry runs update observations but leave `deleted` empty. If an object is already gone
during deletion, it is ignored and does not appear in `deleted`.

Retention must be positive and finite. It is measured on the collector's monotonic clock
from when the collector observes a file. Writer and store timestamps are not used. Changed size/modification metadata, a missing listing entry,
a failed sweep, or a new collector resets the relevant observations. Observations are
kept in memory and tied to this filesystem instance and table root.

Before deletion, cleanup validates the complete manifest chain from zero through its
boundary and protects winning candidate descriptors and parts referenced by any generation.
It lists `parts/<generation>/<attempt>/<filename>`. For S3 growing Zarr tables, it also
lists the `zarr/` directory of losing attempts and recognizes the index and SHA-256 blob
names. Future generations, manifests, completion markers, directories, symlinks and
malformed keys are not removed. Only protocol-compliant writers may manage the namespace.
Replacing published manifests, changing part contents, introducing filesystem aliases, and
independent lifecycle deletion all break that contract. Historical pruning and
multipart-upload cleanup are not supported.

`max_generations` bounds the number of historical manifests. Discovery has the reader's
256-request default limit. The table's `max_manifest_bytes` bounds each encoded manifest.
`max_entries` separately bounds protected keys and total entries returned across listings.
It does not limit transport or process memory, because a filesystem can allocate a complete
listing before returning it. Exceeding a limit raises `invalid` before deletion. Read,
validation, or listing errors also prevent deletion. A deletion error propagates after any
earlier successful deletions, and the sweep can be repeated.

Rust exposes the equivalent `cleanup::{OrphanCollector, CleanupLimits, CleanupReport}`.
`OrphanCollector::new` accepts a shared filesystem, root, retention `Duration`, and limits.
`collect(dry_run)` requires mutable access.
