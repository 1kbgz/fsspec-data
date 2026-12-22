# Source watch reference

`DataSource.watch` reads existing and subsequent table batches with resumable positions. Nodes advertise the `watch` facet separately from `table`. Providers without the facet return a facet-not-supported error. Scans retain their existing finite, pinned behavior.

## Positions and requests

`SourcePosition` contains `source`, `path`, `generation` and a provider-owned JSON `cursor`. Source identity is a stable, non-secret identifier for the configured source. Positions contain no credentials and do not authorize access. Providers validate the generation and cursor on resume. A consumer must not substitute a row count for an opaque cursor.

In Python, pass `poll_interval` and `idle_timeout` in seconds, as for
`ManifestTable.watch`. Positive fractions round up to the next whole millisecond.
The legacy `*_ms` arguments and saved JSON use milliseconds. Give each interval in
only one unit. An idle timeout of zero checks for available work and ends immediately
when idle.

The stored fields shared by Python, Rust and the C JSON protocol are:

| Field              | Default | Meaning                                                      |
| ------------------ | ------- | ------------------------------------------------------------ |
| `start`            | None    | Saved `SourcePosition`, or provider-defined initial position |
| `columns`          | None    | Projected column names in order. Duplicates are allowed      |
| `batch_size`       | 1024    | Maximum rows per returned batch                              |
| `max_batch_bytes`  | 64 MiB  | Maximum Arrow memory referenced by a returned batch          |
| `poll_interval_ms` | 100     | Positive polling interval in milliseconds                    |
| `idle_timeout_ms`  | None    | End after this many milliseconds without a returned batch    |

The byte limit applies to each returned batch and does not cap process memory. Provider reads and decoder allocations may exceed it. There is no prefetch queue in the common watch stream. Providers must honor limits before delivery.

## Python

`source.watch(path, request=WatchRequest(...))` returns an iterator with `schema`, `position`, `end_reason`, `cancel()` and `close()`. Each item is a `SourceWatchBatch` with an Arrow `batch` and the `position` immediately after it. The saved position should be persisted after the consumer has processed that batch.

`ManifestTable.as_source(path="")` exposes a single manifest table through the table, metadata and watch facets:

```python
from fsspec_data import ManifestTable, WatchRequest

source = ManifestTable("/archive/orders/0").as_source("orders")
with source.watch("orders", request=WatchRequest(idle_timeout=1.0)) as watcher:
    for item in watcher:
        process(item.batch)
        save_checkpoint(item.position.to_json())
    reason = watcher.end_reason
```

`SourcePosition.from_json(text)` restores a position. A registered source factory can return `(table.as_source("orders"), "orders")`, and Rust and C consumers can use the same registration.

Manifest watches start with the latest published snapshot, then inspect successor generations in order. A resume starts at the saved generation. The cursor records the manifest checksum, namespace, table instance and row progress. Appends keep the same table instance, while replacement or deletion ends the watch instead of switching tables.

## End reasons and cleanup

| `WatchEnd`                      | Meaning                                            |
| ------------------------------- | -------------------------------------------------- |
| `COMPLETE` / `complete`         | The provider explicitly marked the table complete  |
| `IDLE_TIMEOUT` / `idle_timeout` | The configured idle period elapsed                 |
| `CANCELLED` / `cancelled`       | Cancellation or explicit close stopped consumption |
| `REPLACED` / `replaced`         | The watched table instance was replaced or removed |

Errors terminate the stream and preserve its last delivered position. The common native stream rejects changed source/path identity, repeated positions, schema changes and oversized batches before updating that position. Provider code validates the meaning and ordering of its cursor.

`cancel()` is thread-safe and does not wait for a pending read. `close()` requests cancellation, waits for the current call's lock, and releases the reader. Cancellation is checked again after a blocking read, before delivery. A synchronous provider must check cancellation between bounded I/O calls, because an uninterruptible storage call can delay close.

`source.watch_async(path, request=WatchRequest(...), deadline=None)` returns an
`AsyncSourceWatcher` with the same batches, positions, schema and end reasons. It
supports `async for`, `async with`, `cancel()` and `await aclose()`. `deadline` is
an absolute time from `asyncio.get_running_loop().time()`, covering opening, reads
and time between requests. Expiration raises `TimeoutError`. Explicit cancellation
ends with `CANCELLED`, while canceling the awaiting Python task raises
`asyncio.CancelledError`. Neither advances the last delivered position.

```python
async with await source.watch_async("orders", request=WatchRequest(start=saved)) as watcher:
    async for item in watcher:
        await process(item.batch)
        save_checkpoint(item.position.to_json())
```

Async watches request one batch at a time, with no prefetch. Concurrent `anext`
calls fail. Cancellation stops delivery promptly, and `aclose()` waits for provider
cleanup, including outstanding blocking calls. Dropping a watcher starts
cleanup without waiting for it. A canceled close can be awaited again to finish cleanup.
The batch byte limit does not count provider allocations and batches retained by callers.

Manifest sources use [path notifications](manifest-tables.md) when the filesystem
supports them. Local and memory filesystems provide these events. Without events,
the watcher checks the next generation at the requested interval.
Array/event cursor mapping is not included.

## Provider implementation

Rust `DataSource::watch` returns `WatchStream`. Its `WatchReader` emits `WatchEvent::Batch(SourceWatchBatch)` or `WatchEvent::End(WatchEnd)` and implements `close`. `WatchStream::new` receives the projected schema, initial position, request and cancellation token. A resumed reader must initially report exactly the requested position. `ManifestDataSource` implements this contract using an existing `ManifestReader`.

Python providers override `watch(path, *, request=None)` and return an object with the iterator methods and properties above. `position` is a `SourcePosition`, and each item is a `SourceWatchBatch`. Exhaustion must set an explicit `WatchEnd`. `cancel()` must be safe to call concurrently with `__next__`, and `close()` must be idempotent. The Rust adapter forwards cancellation without acquiring the pending read's lock and closes invalid or failed providers.

Rust providers can override `DataSource::watch_async` and return
`AsyncWatchStream::new(schema, reader, position, request, deadline, cancellation)`.
`AsyncWatchReader` returns the same `WatchEvent` values through futures and has an
async `close`. Dropping a read future must stop delivery. `close` drains pending
work, and the provider's `Drop` must initiate cleanup without blocking. Consumer
code can use `AsyncWatchStream::open` to enforce cancellation and deadlines during
opening. The default source implementation runs synchronous watch calls on managed
blocking workers. Manifest sources use the native async manifest reader.

Python async providers override `watch_async(path, *, request, deadline)` and return
an async iterator with `schema`, `position`, `end_reason` and `aclose()`. Registered
providers run on their registration's asyncio loop, or on their explicit
`asyncio_loop`. Provider cleanup runs on that loop too. Synchronous Python providers
need no new methods. For example, Kafka's synchronous watch adapter works through
the managed fallback.

## C ABI

Source factory responses advertise `"watch": 1`. Handle layout and ABI version stay unchanged. A source without this capability returns not-supported locally, without invoking a new operation on an older provider.

| Operation            | Handle | Request                         | Response                                                                                |
| -------------------- | ------ | ------------------------------- | --------------------------------------------------------------------------------------- |
| `WATCH` (29)         | Source | `{"path": ..., "request": ...}` | Owned watch handle, projected Arrow schema, initial position as JSON                    |
| `WATCH_NEXT` (110)   | Watch  | `null`                          | `{"position": ...}` and exactly one batch in an owned Arrow C stream, or `{"end": ...}` |
| `WATCH_CANCEL` (111) | Watch  | `null`                          | Requests cancellation without taking the next-call lock                                 |
| `WATCH_CLOSE` (112)  | Watch  | `null`                          | Requests cancellation, drains the synchronous call, closes the reader                   |

Returned handles, buffers, schemas and Arrow streams are released through their producing module's callbacks. Calls on one watch are serialized except cancellation, which must remain independently callable. Cancellation forwarding uses the existing managed runtime.

Source factories advertise `"async_watch": 1` for asynchronous watches. Without it,
consumers adapt the synchronous watch capability on managed workers. Providers
without either capability receive no watch calls.

`WATCH_ASYNC` (113) accepts `{"path": ..., "request": ..., "timeout_ms": ...}`
and returns an operation handle. Taking its result returns an owned async watch
handle, projected Arrow schema and initial position JSON. The optional timeout is
a nonnegative duration from submission, including time between batch requests.

Async watch handles accept `ASYNC_NEXT` (101) and `ASYNC_CLOSE` (102). Their operation
handles use the existing state, take, cancel, subscribe, drain and notification
[protocol](data-registry-c-abi.md#asynchronous-source-scans). Taking a next result
returns `{"position": ...}` with one owned Arrow batch, or `{"end": ...}`. Consumers
should persist only the positions of processed batches. Taking a close result
confirms that provider cleanup has completed. Releasing the last watch reference
requests cancellation. Releasing an operation reference does not cancel it.

Foreign executors can schedule work through notification callbacks. Native exports
use the fsspec-rs managed dispatcher. The C ABI layout and version are unchanged.
