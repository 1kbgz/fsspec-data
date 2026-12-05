# Source watch reference

`DataSource.watch` reads existing and subsequent table batches with resumable positions. Nodes advertise the `watch` facet separately from `table`. Providers without it return a facet-not-supported error. Scans retain their existing finite, pinned behavior.

## Positions and requests

`SourcePosition` contains `source`, `path`, `generation` and a provider-owned JSON `cursor`. Source identity is a stable, non-secret identifier for the configured source. Positions contain no credentials and do not authorize access. Providers validate the generation and cursor on resume; a consumer must not substitute a row count for an opaque cursor.

`WatchRequest` has the same fields in Rust, Python and the C JSON protocol:

| Field              | Default | Meaning                                                      |
| ------------------ | ------- | ------------------------------------------------------------ |
| `start`            | None    | Saved `SourcePosition`, or provider-defined initial position |
| `columns`          | None    | Projected column names in order; duplicates are allowed      |
| `batch_size`       | 1024    | Maximum rows per returned batch                              |
| `max_batch_bytes`  | 64 MiB  | Maximum Arrow memory referenced by a returned batch          |
| `poll_interval_ms` | 100     | Positive polling interval in milliseconds                    |
| `idle_timeout_ms`  | None    | End after this many milliseconds without a returned batch    |

The byte limit is a returned-batch bound, not a process-memory cap. Provider reads and decoder allocations may exceed it. There is no prefetch queue in the common watch stream. Providers must honor limits before delivery.

## Python

`source.watch(path, request=WatchRequest(...))` returns an iterator with `schema`, `position`, `end_reason`, `cancel()` and `close()`. Each item is a `SourceWatchBatch` with an Arrow `batch` and the `position` immediately after it. The saved position should be persisted after the consumer has processed that batch.

`ManifestTable.as_source(path="")` exposes a single manifest table through the table, metadata and watch facets:

```python
from fsspec_data import ManifestTable, WatchRequest

source = ManifestTable("/archive/orders/0").as_source("orders")
with source.watch("orders", request=WatchRequest(idle_timeout_ms=1000)) as watcher:
    for item in watcher:
        process(item.batch)
        save_checkpoint(item.position.to_json())
    reason = watcher.end_reason
```

`SourcePosition.from_json(text)` restores a position. A registered source factory can return `(table.as_source("orders"), "orders")`; Rust and C consumers use that registration too.

Manifest watches start with the latest published snapshot, then inspect successor generations in order. A resume starts at the saved generation. The cursor retains the manifest checksum, namespace, table instance and row progress. Appends preserve the table instance. Replacement or deletion ends the watch instead of switching tables.

## End reasons and cleanup

| `WatchEnd`                      | Meaning                                            |
| ------------------------------- | -------------------------------------------------- |
| `COMPLETE` / `complete`         | The provider explicitly marked the table complete  |
| `IDLE_TIMEOUT` / `idle_timeout` | The configured idle period elapsed                 |
| `CANCELLED` / `cancelled`       | Cancellation or explicit close stopped consumption |
| `REPLACED` / `replaced`         | The watched table instance was replaced or removed |

Errors terminate the stream and preserve its last delivered position. The common native stream rejects changed source/path identity, repeated positions, schema changes and oversized batches before updating that position. Provider code validates the meaning and ordering of its cursor.

`cancel()` is thread-safe and does not wait for a pending read. `close()` requests cancellation, waits for the current call's lock, and releases the reader. Cancellation is checked again after a blocking read, before delivery. A synchronous provider must check cancellation between bounded I/O calls; an uninterruptible storage call can delay close.

This common interface is synchronous. Existing `ManifestTable.watch_async()` remains available. A provider-neutral async watch interface, array/event cursor mapping, and filesystem notification fallbacks are separate work.

## Provider implementation

Rust `DataSource::watch` returns `WatchStream`. Its `WatchReader` emits `WatchEvent::Batch(SourceWatchBatch)` or `WatchEvent::End(WatchEnd)` and implements `close`. `WatchStream::new` receives the projected schema, initial position, request and cancellation token. A resumed reader must initially report exactly the requested position. `ManifestDataSource` implements this contract using an existing `ManifestReader`.

Python providers override `watch(path, *, request=None)` and return an object with the iterator methods and properties above. `position` is a `SourcePosition`, and each item is a `SourceWatchBatch`. Exhaustion must set an explicit `WatchEnd`. `cancel()` must be safe to call concurrently with `__next__`; `close()` must be idempotent. The Rust adapter forwards cancellation without acquiring the pending read's lock and closes invalid or failed providers.

## C ABI

Source factory responses advertise `"watch": 1`. Handle layout and ABI version stay unchanged. A source without this capability returns not-supported locally, without invoking a new operation on an older provider.

| Operation            | Handle | Request                         | Response                                                                                |
| -------------------- | ------ | ------------------------------- | --------------------------------------------------------------------------------------- |
| `WATCH` (29)         | Source | `{"path": ..., "request": ...}` | Owned watch handle, projected Arrow schema, initial position as JSON                    |
| `WATCH_NEXT` (110)   | Watch  | `null`                          | `{"position": ...}` and exactly one batch in an owned Arrow C stream, or `{"end": ...}` |
| `WATCH_CANCEL` (111) | Watch  | `null`                          | Requests cancellation without taking the next-call lock                                 |
| `WATCH_CLOSE` (112)  | Watch  | `null`                          | Requests cancellation, drains the synchronous call, closes the reader                   |

Returned handles, buffers, schemas and Arrow streams are released through their producing module's callbacks. Calls on one watch are serialized except cancellation, which must remain independently callable. Cancellation forwarding uses the existing managed runtime.
