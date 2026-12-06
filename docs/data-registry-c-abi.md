# Data registry C ABI

The version 1 header is `rust/include/fsspec_data.h`. It includes Arrow's
`arrow/c/abi.h`. Wheels install the header as `fsspec_data/include/fsspec_data.h`;
PyArrow supplies the Arrow header under `pyarrow.get_include()`. The Python extension owns the default registry and exposes a
`fsspec_data.registry.v1` capsule as `fsspec_data.fsspec_data._registry_v1`. A Rust
host can export its default registries with `registry_abi::export_registry()`.
The registry does not add Arrow or table APIs to libfsspec.

## Handles and ownership

A handle contains its ABI version, exact struct size, provider data, and `invoke`,
`retain`, and `release` callbacks. Version 1 requires all callbacks. Retaining a
handle returns another owned reference to the same object. Each owned reference
requires one release. Registry replacement releases its reference to the previous
factory after releasing the registry lock. Existing sources and writers remain
valid.

Calls borrow UTF-8 JSON arguments and an optional child handle. Non-null Arrow
schema/array inputs transfer ownership even if the call fails. The callback replaces
transferred inputs with empty, released structures. Output storage must be empty.
A response owns its payload, child handle, Arrow schema, and Arrow stream. Moving a
field requires clearing it in the response. `fsspec_data_response_release` releases
remaining fields through their original provider callbacks.

Providers support concurrent calls; writers and raw handles serialize operations.
Callbacks must not unwind through C. Producing libraries must remain loaded until
all handles, Arrow outputs and release callbacks have been released. The Rust
exporter converts unwinding panics into errors; builds configured to abort on panic
still abort.

## Responses

`error_kind == 0` denotes success. Errors use fsspec-rs `ErrorKind` numeric values,
a UTF-8 message in `payload`, and an explicit `retry_safe` flag. Unknown outcomes
are never marked safe to retry. Receipt serialization can fail after publication;
that failure is not safe to retry. No bridge operation retries a write.

Success payloads are JSON except raw `READ` responses, whose payload is bytes.
Arrow streams preserve schema metadata and own their batch buffers. Source scan
cancellation is observed between synchronous batch reads; it cannot interrupt an
in-progress foreign callback. Errors returned while advancing an Arrow stream use the Arrow C stream error
contract; they do not retain a structured fsspec-rs error category. The optional
async source operations below preserve structured errors between batches.

## Registry and factory operations

| Handle         | Operation                          | JSON arguments        | Success output                                              |
| -------------- | ---------------------------------- | --------------------- | ----------------------------------------------------------- |
| Registry       | `REGISTER_SOURCE`, `REGISTER_SINK` | `protocol`, `replace` | Null; borrowed child is a factory, retained by the registry |
| Registry       | `OPEN_SOURCE`                      | `url`, `options`      | Source handle; `{"path": "..."}`                            |
| Registry       | `OPEN_SINK`                        | `url`, `options`      | Sink handle; null                                           |
| Registry       | `SOURCES`, `SINKS`                 | `{}`                  | Sorted registered protocol names                            |
| Source factory | `CREATE`                           | `url`, `options`      | Source handle; `{"path": "..."}`                            |
| Sink factory   | `CREATE`                           | `url`, `options`      | Sink handle; null                                           |

Options are a JSON object of string keys and string values. Protocol names normalize
to lowercase. Connection instances are not cached by the data registry. Factories
receive the original URL. Discovery and factories run outside registry locks.

## Source operations

All source calls include `path`.

| Operation           | Additional arguments                                             | Success output        |
| ------------------- | ---------------------------------------------------------------- | --------------------- |
| `DESCRIBE`          | None                                                             | Node object           |
| `CHILDREN`          | None                                                             | Array of node objects |
| `METADATA`          | None                                                             | JSON metadata object  |
| `SCHEMA`            | None                                                             | Arrow schema          |
| `SCAN`              | `columns`, `row_offset`, `batch_size`, `row_limit`, `byte_limit` | Arrow stream          |
| `SCAN_REQUEST` (26) | `request`, `batch_size`, `row_limit`, `byte_limit`               | Arrow stream          |
| `OPEN_RAW`          | None                                                             | Raw-file handle       |

A node has `path`, `facets`, `writable`, and nullable `native_format`. Facet names
are `children`, `table`, `array`, `raw`, and `metadata`; writable facets are a subset of
facets. Formats use fsspec-data's codec names. Scan columns and row/byte limits
accept null; `row_offset` is nonnegative and `batch_size` is positive. Selection
precedes output limits. Empty schemas retain their row counts.

### Structured scan negotiation

`OPEN_SOURCE` and source-factory `CREATE` responses may include optional capability
metadata beside `path`:

```json
{"path": "orders", "scan_request": {"version": 1, "literal_types": ["date", "timestamp", "decimal"]}}
```

This metadata does not change the version 1 handle layout. Absent or null `scan_request`
and unknown capability versions select the existing `SCAN` operation with host-side
filtering. Malformed version 1 metadata is an error. Missing `literal_types` means no
typed literals; unknown literal tags do not enable features in the consumer.

Capability version 1 promises exact structured filtering with the
[ScanRequest semantics](api.md#structured-scan-requests), including null/NaN behavior.
`SCAN_REQUEST` takes the complete request under `request`: `columns`, `row_offset`,
and `filter`. The batch size and row/byte limits are separate arguments. The provider
applies the full filter, then matching-row offset, projection and output limits. It
must retain duplicate/empty projections and validate invalid requests even for zero
output. It may split pushdown internally with `FilterPlan`, but must evaluate its
residual before offset and limits. Statistics pruning alone is not exact execution.

The Rust adapter partitions filters using the advertised typed-literal support. It
forwards supported AND terms and retains unsupported terms locally. An OR expression
is forwarded only if all its terms are supported. When a residual remains, the remote
request includes its required columns, has zero offset and no row/byte output limits.
The host applies the residual before the original offset, projection and limits.
If no term can be forwarded, it uses `SCAN` and evaluates the complete filter locally.

No capability probes or scan retries occur. An advertised operation that fails remains
an error; it is not retried through local filtering. Opening errors preserve kind and
retry flags. Errors while advancing the stream retain the Arrow C stream limitations
above. Cancellation is checked before opening a scan and between batch reads; it cannot
interrupt a synchronous foreign callback. Dropping the stream releases its provider
resources through the Arrow release callback.

Current Rust exporters advertise these capabilities and dispatch to
`DataSource::scan_request`. The default trait implementation provides exact local
filtering. Python registered providers receive their `ScanRequest` object through their
`scan_request` override or inherited implementation. Python consumers of native sources
use the same C bridge. Re-exporting an older source remains valid because the intervening
host implements the local fallback.

## Array operations

Source-factory `CREATE` and registry `OPEN_SOURCE` responses may advertise
`"array": 1` beside `path`. This adds operations without changing the version 1
handle layout. Consumers must not call these operations when the capability is
absent or unrecognized. Current exporters implement the operations by invoking
`DataSource::array_info` and `read_array`; sources without an array facet return
an unsupported-facet error.

| Operation         | JSON arguments                 | Success output                                   |
| ----------------- | ------------------------------ | ------------------------------------------------ |
| `ARRAY_INFO` (27) | `path`                         | ArrayInfo JSON                                   |
| `READ_ARRAY` (28) | `path`, `selection`, `options` | Arrow stream containing exactly one tensor batch |

`selection` and `options` follow the [array reference](arrays.md). `ArrayInfo`
contains dimensions, shape, dtype, coordinates, and nullable chunk shape.
`READ_ARRAY` returns the selected shape and coordinates through a single
`arrow.fixed_shape_tensor` column with one row. The schema's `fsspec_data.array`
metadata contains the selected `ArrayInfo`. Nulls, dtype/shape mismatches,
nonidentity tensor permutations, and extra or missing batches are errors.
Output limits are checked by both the exporter and importing adapter. Stream
ownership follows the existing Arrow release rules.

Factories can also advertise `"async_array": 1`. `READ_ARRAY_ASYNC` (114)
accepts the same fields as `READ_ARRAY` plus optional `timeout_ms` from
submission. It returns an operation handle. Taking the result returns a stream
with one tensor batch. The operation supports the same cancel, notification
and drain calls as an [async scan](#asynchronous-source-scans). A consumer
can adapt an older provider with `"array": 1` by calling `READ_ARRAY` on a
blocking worker.

## Sink and writer operations

`OPEN_WRITER` takes an Arrow schema and JSON `mode` (`create`, `append`, `replace`)
and `options`. It returns a writer handle, its Arrow schema, and writer state.
Writer state is a JSON object with `position`, `progress_unit`, `recovery_token`,
and `value`. `value` is the operation's backend receipt, or null for a void call.
Receipts and recovery tokens retain backend fields.

| Operation        | Inputs                                                | Result value                                |
| ---------------- | ----------------------------------------------------- | ------------------------------------------- |
| `WRITER_STATE`   | `{}`                                                  | Null                                        |
| `WRITE_BATCH`    | Arrow struct array/schema; `expected_position`, `key` | Batch receipt                               |
| `FLUSH`          | `{}`                                                  | Null; stages without publishing             |
| `COMMIT`         | `{}`                                                  | Publication receipt; writer remains open    |
| `FINISH`         | `{}`                                                  | Publication receipt; table becomes complete |
| `ABORT`, `CLOSE` | `{}`                                                  | Null; discard unpublished work              |
| `RESOLVE`        | `retry` boolean                                       | Publication receipt                         |

Every successful writer operation returns state. Releasing an unfinished writer
uses the backend's drop/close behavior and must discard pending work. It never
finishes a table. Positions cached by a foreign adapter represent its last observed
provider state; after an error it attempts a state read without replaying the
operation.

## Raw-file operations

`READ` takes nonnegative `size`; the Rust exporter transfers at most 1 MiB per
call. `SEEK` takes `whence` (`start`, `current`, `end`) and `offset`, returning an
unsigned absolute byte position. Start offsets are unsigned; current/end offsets
are signed. Releasing the handle closes the owned reader.

## Codec operations

These operations extend the version 1 dispatch table without changing handle
layout. Older registry providers reject the new operation numbers. Codecs require
a host that supports them.

| Handle       | Operation                 | Arguments and inputs                                                                      | Success output                                       |
| ------------ | ------------------------- | ----------------------------------------------------------------------------------------- | ---------------------------------------------------- |
| Registry     | `REGISTER_CODEC` (7)      | `replace`; borrowed codec child                                                           | Null                                                 |
| Registry     | `GET_CODEC` (8)           | `name`                                                                                    | Owned codec handle                                   |
| Registry     | `CODECS` (9)              | `{}`                                                                                      | Installed descriptors, without discovery             |
| Registry     | `CODEC_FROM_PATH` (11)    | `path`                                                                                    | Format name or null, with discovery                  |
| Codec        | `CODEC_INFO` (60)         | `{}`                                                                                      | Descriptor plus `builtin`, `options`, and `encoding` |
| Codec        | `DECODE` (61)             | `batch_size`, `row_limit`, `byte_limit`; borrowed raw reader; optional transferred schema | Arrow stream                                         |
| Codec        | `INFER_SCHEMA` (62)       | `max_records`, `truncated`; borrowed raw sample reader                                    | Arrow schema                                         |
| Codec        | `START_CODEC_WRITER` (63) | Borrowed output child; transferred schema                                                 | Owned codec-writer handle                            |
| Codec        | `CONFIGURE_CODEC` (65)    | JSON option object                                                                        | Owned configured codec handle                        |
| Codec writer | `WRITE_BATCH` (41)        | Transferred batch schema and array                                                        | Null                                                 |
| Codec writer | `FINISH` (44)             | `{}`                                                                                      | Null                                                 |
| Output       | `WRITE` (64)              | `bytes`, a JSON byte array of at most 64 KiB                                              | Written byte count                                   |
| Output       | `FLUSH` (42)              | `{}`                                                                                      | Null                                                 |

Descriptors follow the [codec registry reference](codec-registry.md). The
`builtin` flag preserves built-in table-write validation across the bridge.
Reader and output children are borrowed during creation; a provider retains them
if needed after the call. Codec writers serialize calls and release unfinished
encoder state on drop without finishing it. Encoded byte transfers are bounded
per callback; Arrow batches retain their existing ownership rules. Native codec
objects, streams and writers remain valid when their registration is replaced.

## Schema and converter operations

These operations retain ABI version 1. Older hosts reject unsupported operation
numbers. Shared registration must be installed before registering providers.

| Handle    | Operation                       | Arguments and child                               | Output                                                   |
| --------- | ------------------------------- | ------------------------------------------------- | -------------------------------------------------------- |
| Registry  | `REGISTER_SCHEMA_FORMAT` (70)   | `name`, `replace`; borrowed decoder               | Null                                                     |
| Registry  | `GET_SCHEMA_FORMAT` (71)        | `name`                                            | Owned decoder                                            |
| Registry  | `SCHEMA_FORMATS` (72)           | `{}`                                              | Installed names                                          |
| Registry  | `REGISTER_SCHEMA_PROVIDER` (73) | `name`, `replace`; borrowed provider              | Null                                                     |
| Registry  | `GET_SCHEMA_PROVIDER` (74)      | `name`                                            | `true` with owned provider, or `false` without a handle  |
| Registry  | `SCHEMA_PROVIDERS` (75)         | `{}`                                              | Installed protocols                                      |
| Registry  | `REGISTER_CONVERTER` (76)       | `source`, `target`, `replace`; borrowed converter | Null                                                     |
| Registry  | `GET_CONVERTER` (77)            | `source`, `target`                                | Owned converter                                          |
| Registry  | `CONVERTERS` (78)               | `{}`                                              | Arrays of `[source, target]`                             |
| Decoder   | `DECODE_SCHEMA` (80)            | `{}`; borrowed raw reader                         | Arrow schema                                             |
| Provider  | `FETCH_SCHEMA` (81)             | `url`, nullable `format`, `options`               | Raw document reader, plus JSON `format` and `provenance` |
| Converter | `CONVERT` (82)                  | `source`, `target`, `options`                     | Null                                                     |

Converter endpoints are objects with `url` and `options`. Provider and converter
option maps contain strings. `provenance` contains `source`, `format`, `provider`,
nullable `identifier`, and nullable `version`. Options are scoped to each endpoint;
source credentials are not reused for targets. This interface does not transport
filesystem instances or arbitrary Python objects; adapters reject those inputs.
Decoder, provider, and converter handles retain the selected implementation across
replacement. Calls can overlap and implementations must be thread safe.

`CODEC_INFO.encoding` is `{ "format": name, "options": {...} }`; named encodings
report their underlying codec here. `CONFIGURE_CODEC` produces an independent
handle. Old codec providers can omit configuration metadata for unconfigured
codecs and reject `CONFIGURE_CODEC`.

## View renderer operations

These operations extend version 1 without changing handle or response layouts.
Hosts built before this extension reject them as unsupported.

| Operation                   | Handle   | Input                                             | Result                                          |
| --------------------------- | -------- | ------------------------------------------------- | ----------------------------------------------- |
| 90 `REGISTER_VIEW_RENDERER` | Registry | `facet`, `name`, `replace`; renderer child handle | Null                                            |
| 91 `GET_VIEW_RENDERER`      | Registry | `facet`, `name`                                   | `true` and retained renderer handle, or `false` |
| 92 `VIEW_RENDERERS`         | Registry | Empty object                                      | Installed `[facet, name]` pairs                 |
| 93 `RENDER_VIEW`            | Renderer | JSON facet payload                                | Raw reader handle containing output bytes       |

The facets are `metadata`, `schema`, and `index`. Payloads match the
[renderer reference](view-renderers.md). A renderer supports concurrent calls;
returned raw readers serialize reads and seeks. Rendering completes before the
reader is returned. No filesystem handles, Arrow objects, or arbitrary Python
objects cross this interface. Handles retain the selected implementation across
registry replacement. Output and error ownership follow the common rules above.

## Asynchronous source scans

Source factories advertise `"async_scan": 1` beside `path`. Missing or unknown
versions use the synchronous adapter on managed blocking workers. Existing handle
and response layouts are unchanged. Async capability version 1 requires the complete
`ScanRequest` semantics, including typed literals and exact filtering before limits.
An unsupported request returns an error; consumers do not retry it synchronously.

| Handle       | Operation               | Arguments                                                                                   | Result                                                                                         |
| ------------ | ----------------------- | ------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------- |
| Source       | `SCAN_ASYNC` (100)      | `path`, `request`, `batch_size`, `row_limit`, `byte_limit`, `max_batch_bytes`, `timeout_ms` | Operation handle; taking its result returns a scan handle and Arrow schema                     |
| Scan         | `ASYNC_NEXT` (101)      | null                                                                                        | Operation handle; result has `{"end":true}` or `{"end":false}` and a single-batch Arrow stream |
| Scan         | `ASYNC_CLOSE` (102)     | null                                                                                        | Operation handle; completion waits for scan cleanup                                            |
| Operation    | `ASYNC_STATE` (103)     | null                                                                                        | `{"state":0/1/2,"quiescent":bool}`; pending, ready, or taken                                   |
| Operation    | `ASYNC_TAKE` (104)      | null                                                                                        | The owned result, once; pending or repeated takes fail                                         |
| Operation    | `ASYNC_CANCEL` (105)    | null                                                                                        | Requests cancellation of the associated scan                                                   |
| Operation    | `ASYNC_SUBSCRIBE` (106) | null; child notification handle                                                             | Registers one notification, including after completion                                         |
| Operation    | `ASYNC_DRAIN` (107)     | null                                                                                        | Operation handle that completes after the original operation and its notification finish       |
| Notification | `ASYNC_READY` (108)     | null                                                                                        | Notification only; consumer takes the result from the original operation                       |

Start, state, take, cancel, subscribe, drain, and notification callbacks must return
without blocking. Providers retain the notification handle and invoke it once on
completion, outside the subscribing call. A notification callback may schedule work
on a foreign event loop. Providers may run their scans on their own executor. Native
exports reuse the fsspec-rs managed dispatcher and operation lifetime contract.

`timeout_ms` is a nonnegative duration from scan submission, or null; it includes
opening, reads, and time between requests. Each scan has independent cancellation.
There is one outstanding batch request per scan; concurrent requests fail. A batch
must match the opening schema and fit both `batch_size` and `max_batch_bytes`.
The byte bound covers Arrow batch memory, checked after allocation. Provider
allocations and batches retained by callers are outside that bound. There is no
prefetch queue. Output row/byte limits follow the synchronous scan contract.

Errors opening or advancing a scan use the structured response fields, preserving
`error_kind` and `retry_safe`. Batch responses contain no deferred provider I/O;
consuming their Arrow stream only transfers the returned batch. All response fields
and release callbacks must support transfer between threads.

Cancellation stops delivery. `ASYNC_CLOSE` cancels a pending read and waits for
provider cleanup; it is idempotent. `ASYNC_DRAIN` waits for an operation, not for
closing the scan. Releasing an operation reference does not cancel it. Releasing the
last scan reference initiates cleanup; callers requiring completed cleanup await
`ASYNC_CLOSE` before release. Cancellation of close or drain does not interrupt
cleanup. A legacy blocking callback cannot be interrupted, and
closing its adapter waits for it to return. Caller cancellation during opening
initiates cleanup but may precede completion of a legacy callback.

Asynchronous watches use the same operation handles. See the [source watch reference](source-watches.md#c-abi) for capability negotiation and cursor responses.
