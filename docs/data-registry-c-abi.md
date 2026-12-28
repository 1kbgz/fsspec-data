# Data registry C ABI

Native wheels ship `libfsspec_data` in `fsspec_data/lib`. It owns the default data
registry, through which Python and native plugins share sources, sinks, codecs,
schema resolvers, converters and view renderers. Filesystem operations, including
asynchronous S3 reads, use `libfsspec` from `fsspec-rs`. The two libraries have
separate ABIs.

## Link a native client

Include `fsspec_data.h` and Arrow's `arrow/c/abi.h`. For wheel installations,
`fsspec_data.get_include()` and `pyarrow.get_include()` supply the include paths.
Use `fsspec_data.get_library_dirs()` and `fsspec_data.get_libraries()` for linking.
Keep the shared library on the runtime library search path.

```c
#include <fsspec_data.h>

int main(void) {
    if (fsspec_data_abi_version() != FSSPEC_DATA_ABI_VERSION) return 1;
    const struct fsspec_data_handle *registry = fsspec_data_registry_v1();
    if (!registry || registry->struct_size != sizeof(*registry)) return 2;
    struct fsspec_data_response out = {0};
    registry->invoke(registry->data, FSSPEC_DATA_SOURCES, (const uint8_t *)"{}", 2,
                     NULL, NULL, NULL, &out);
    int status = out.error_kind;
    fsspec_data_response_release(&out);
    return status;
}
```

The registry pointer is borrowed until the library is unloaded, so never release
it. Call `retain` if you need an owned reference. Native callers can initialize it before Python
starts. Importing `fsspec_data` installs Python entry point discovery and exposes
the same registry through the existing `fsspec_data.registry.v1` capsule.

A standalone build with `cargo build --manifest-path rust/Cargo.toml -p fsspec_data_capi`
uses an in-process filesystem registry. The wheel build enables `shared-fs` and
links to `libfsspec`. Rust consumers linking to `libfsspec_data` can call
`fsspec_data_sys::use_shared_registry()` once before registering providers.
The consumer supplies the native linker search path and library. Direct builds
(`HATCH_RS_LIBRARY_SOURCE=direct`) keep a private Rust registry and export the
capsule without a separate data library.

## Handles and ownership

A handle contains its ABI version, exact struct size, provider data, and `invoke`,
`retain`, and `release` callbacks. Version 1 requires all callbacks. Retaining a
handle returns another owned reference to the same object, and each owned reference
must be released exactly once. Registry replacement releases its reference to the previous
factory after releasing the registry lock. Existing sources and writers remain
valid.

Calls borrow UTF-8 JSON arguments and an optional child handle. Non-null Arrow
schema/array inputs transfer ownership even if the call fails, and the callback
replaces them with empty, released structures. Output storage must be empty.
A response owns its payload, child handle, Arrow schema, and Arrow stream. A caller
that moves a field out of the response must clear that field. `fsspec_data_response_release` releases
remaining fields through their original provider callbacks.

Providers support concurrent calls, but writers and raw handles serialize operations.
Callbacks must not unwind through C. Producing libraries must remain loaded until
all handles, Arrow outputs and release callbacks have been released. The Rust
exporter converts unwinding panics into errors, but builds configured to abort on
panic still abort.

## Responses

`error_kind == 0` denotes success. Errors use fsspec-rs `ErrorKind` numeric values,
a UTF-8 message in `payload`, and an explicit `retry_safe` flag. Unknown outcomes
are never marked safe to retry. If receipt serialization fails after publication,
the error is not safe to retry. No bridge operation retries a write.

Success payloads are JSON except raw `READ` responses, whose payload is bytes.
Arrow streams preserve schema metadata and own their batch buffers. Source scan
cancellation is checked between synchronous batch reads, so it cannot interrupt a
foreign callback that is already running. Errors returned while advancing an Arrow
stream follow the Arrow C stream error contract and lose their structured fsspec-rs
error category. The optional
async source operations below preserve structured errors between batches.

## Registry and factory operations

The following optional operations extend v1 without changing handle layouts.
`GET_FACTORY` takes `[kind, protocol]` for a source or sink and returns an
optional factory handle without discovery. The host can supply a child handle
with `SET_DISCOVERY` and null arguments. Its `DISCOVER` callback takes
`[kind, name, key]` and returns null. Kinds are `source`, `sink`, `codec`, `format`,
`provider`, `converter` and `renderer`. For converters, `name` and `key` are the
source and target types. For renderers, they are the facet and name. Other kinds
use an empty `key`.
`IS_REGISTERED` accepts the same triple for codecs, schema formats and providers,
converters and renderers. It checks explicit registrations without discovery.
For schema providers and converters, `"builtin": true` registers a fallback that
explicit entries and discovered providers can override.

To discover a factory's connection schema, call `SOURCES` with
`{"capabilities":true}`. If the owner returns `{"storage_options_schema":1}`,
call `STORAGE_OPTIONS_SCHEMA` (124) with `[kind, protocol]`. The response is a
JSON Schema string or `null`. The query follows factory lookup precedence,
including lazy discovery. A legacy owner returns the usual source protocol list.

A factory can publish its schema by adding
`"storage_options_schema":{"version":1,"schema":"..."}` to
`REGISTER_SOURCE` or `REGISTER_SINK`. `schema` is a JSON-encoded string.
Legacy owners ignore the extra registration field.

| Handle         | Operation                          | JSON arguments        | Success output                                        |
| -------------- | ---------------------------------- | --------------------- | ----------------------------------------------------- |
| Registry       | `REGISTER_SOURCE`, `REGISTER_SINK` | `protocol`, `replace` | Null. The registry retains the borrowed factory child |
| Registry       | `OPEN_SOURCE`                      | `url`, `options`      | Source handle; `{"path": "..."}`                      |
| Registry       | `OPEN_SINK`                        | `url`, `options`      | Sink handle; null                                     |
| Registry       | `SOURCES`, `SINKS`                 | `{}`                  | Sorted registered protocol names                      |
| Source factory | `CREATE`                           | `url`, `options`      | Source handle; `{"path": "..."}`                      |
| Sink factory   | `CREATE`                           | `url`, `options`      | Sink handle; null                                     |

Options are a JSON object of string keys and string values. Protocol names are
normalized to lowercase. The data registry does not cache connection instances. Factories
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
are `children`, `table`, `array`, `raw`, and `metadata`, and `writable` lists a
subset of `facets`. Formats use fsspec-data's codec names. `columns`, `row_limit`,
and `byte_limit` accept null. `row_offset` must be nonnegative and `batch_size` must
be positive. Rows are selected before output limits are applied. Batches with an
empty schema keep their row counts.

### Structured scan negotiation

`OPEN_SOURCE` and source-factory `CREATE` responses may include optional capability
metadata alongside `path`:

```json
{"path": "orders", "scan_request": {"version": 1, "literal_types": ["date", "timestamp", "decimal"]}}
```

This metadata does not change the version 1 handle layout. If `scan_request` is absent,
null, or has an unknown capability version, the consumer uses the existing `SCAN`
operation and filters on the host. Malformed version 1 metadata is an error. Missing
`literal_types` means the provider accepts no typed literals, and unknown literal tags
do not enable any features in the consumer.

Capability version 1 promises exact structured filtering with the
[ScanRequest semantics](api.md#structured-scan-requests), including null/NaN behavior.
`SCAN_REQUEST` takes the complete request under `request`: `columns`, `row_offset`,
and `filter`. The batch size and row/byte limits are separate arguments. The provider
applies the full filter first, then the offset over matching rows, then projection and
output limits. It must keep duplicate and empty projections, and it must reject invalid
requests even when they would produce no output. It may split pushdown internally with
`FilterPlan`, but it must evaluate the residual filter before applying the offset and
limits. Pruning by statistics alone does not count as exact execution.

The Rust adapter partitions filters using the advertised typed-literal support. It
forwards supported AND terms and keeps unsupported terms to evaluate locally. An OR
expression is forwarded only if all its terms are supported. When a residual remains,
the remote request includes the columns required by the residual, with zero offset and
no row or byte output limits.
The host applies the residual before the original offset, projection and limits.
If no term can be forwarded, it uses `SCAN` and evaluates the complete filter locally.

The adapter does not probe capabilities or retry scans. If an advertised operation
fails, the error is returned and the scan is not retried with local filtering. Errors
from opening a scan keep their kind and retry flag. Errors while advancing the stream
have the Arrow C stream limitations described above. Cancellation is checked before
opening a scan and between batch reads, but it cannot interrupt a synchronous foreign
callback. Dropping the stream releases its provider
resources through the Arrow release callback.

Current Rust exporters advertise these capabilities and dispatch to
`DataSource::scan_request`. The default trait implementation provides exact local
filtering. Providers registered from Python receive the `ScanRequest` object through their
`scan_request` override or the inherited implementation. Python consumers of native sources
use the same C bridge. Re-exporting an older source remains valid because the intervening
host implements the local fallback.

## Array operations

Source-factory `CREATE` and registry `OPEN_SOURCE` responses may advertise
`"array": 1` alongside `path`. This adds operations without changing the version 1
handle layout. Consumers must not call these operations when the capability is
absent or unrecognized. Current exporters implement the operations by invoking
`DataSource::array_info` and `read_array`, and sources without an array facet return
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
Both the exporter and the importing adapter check output limits. Stream
ownership follows the existing Arrow release rules.

Factories can also advertise `"async_array": 1`. `READ_ARRAY_ASYNC` (114)
accepts the same fields as `READ_ARRAY` plus an optional `timeout_ms`, measured
from submission. It returns an operation handle. Taking the result returns a stream
with one tensor batch. The operation supports the same cancel, notification
and drain calls as an [async scan](#asynchronous-source-scans). A consumer
can adapt an older provider with `"array": 1` by calling `READ_ARRAY` on a
blocking worker.

## Sink and writer operations

`OPEN_WRITER` takes an Arrow schema and JSON `mode` (`create`, `append`, `replace`)
and `options`. It returns a writer handle, its Arrow schema, and writer state.
Writer state is a JSON object with `position`, `progress_unit`, `recovery_token`,
and `value`. `value` is the operation's backend receipt, or null for a void call.
Receipts and recovery tokens preserve backend-specific fields.

| Operation        | Inputs                                                | Result value                                |
| ---------------- | ----------------------------------------------------- | ------------------------------------------- |
| `WRITER_STATE`   | `{}`                                                  | Null                                        |
| `WRITE_BATCH`    | Arrow struct array/schema; `expected_position`, `key` | Batch receipt                               |
| `FLUSH`          | `{}`                                                  | Null. Stages without publishing             |
| `COMMIT`         | `{}`                                                  | Publication receipt. Writer remains open    |
| `FINISH`         | `{}`                                                  | Publication receipt. Table becomes complete |
| `ABORT`, `CLOSE` | `{}`                                                  | Null. Discards unpublished work             |
| `RESOLVE`        | `retry` boolean                                       | Publication receipt                         |

Every successful writer operation returns state. Releasing an unfinished writer
uses the backend's drop/close behavior and must discard pending work without
finishing the table. A foreign adapter caches the last provider position it observed.
After an error, it tries to read the state again without replaying the operation.

## Raw-file operations

`READ` takes a nonnegative `size`, and the Rust exporter transfers at most 1 MiB per
call. `SEEK` takes `whence` (`start`, `current`, `end`) and `offset`, and returns an
unsigned absolute byte position. Offsets from `start` are unsigned, and offsets from
`current` or `end` are signed. Releasing the handle closes the owned reader.

## Codec operations

These operations extend the version 1 dispatch table without changing handle
layout. Older registry providers reject the new operation numbers, so codecs require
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
Reader and output children are borrowed only for the creating call, so a provider
that needs them afterward must retain them. Codec writers serialize calls and release
unfinished encoder state on drop without finishing it. Each callback transfers a
bounded number of encoded bytes, and Arrow batches keep their existing ownership rules. Native codec
objects, streams and writers remain valid when their registration is replaced.

## Schema and converter operations

These operations extend ABI version 1. Older hosts reject unsupported operation
numbers. Install the shared registry before registering providers.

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
nullable `identifier`, and nullable `version`. Options apply only to their own endpoint,
so source credentials are not reused for targets. This interface does not pass
filesystem instances or arbitrary Python objects, and adapters reject those inputs.
Decoder, provider, and converter handles keep using the implementation they were
created with when its registration is replaced. Calls can overlap, so implementations
must be thread safe.

`CODEC_INFO.encoding` is `{ "format": name, "options": {...} }`, and named encodings
report their underlying codec there. `CONFIGURE_CODEC` produces an independent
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
[renderer reference](view-renderers.md). A renderer supports concurrent calls,
and the raw readers it returns serialize reads and seeks. Rendering completes before the
reader is returned. Filesystem handles, Arrow objects, and arbitrary Python
objects are not passed across this interface. Handles keep using the implementation
they were created with when the registry entry is replaced. Output and error ownership follow the common rules above.

## Asynchronous source scans

Source factories advertise `"async_scan": 1` alongside `path`. If the capability is
missing or has an unknown version, consumers run the synchronous adapter on managed
blocking workers. Existing handle
and response layouts are unchanged. Async capability version 1 requires the complete
`ScanRequest` semantics, including typed literals and exact filtering before limits.
An unsupported request returns an error, and consumers do not retry it synchronously.

| Handle       | Operation               | Arguments                                                                                   | Result                                                                                         |
| ------------ | ----------------------- | ------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------- |
| Source       | `SCAN_ASYNC` (100)      | `path`, `request`, `batch_size`, `row_limit`, `byte_limit`, `max_batch_bytes`, `timeout_ms` | Operation handle. Taking its result returns a scan handle and Arrow schema                     |
| Scan         | `ASYNC_NEXT` (101)      | null                                                                                        | Operation handle. Result has `{"end":true}` or `{"end":false}` and a single-batch Arrow stream |
| Scan         | `ASYNC_CLOSE` (102)     | null                                                                                        | Operation handle. Completion waits for scan cleanup                                            |
| Operation    | `ASYNC_STATE` (103)     | null                                                                                        | `{"state":0/1/2,"quiescent":bool}`; pending, ready, or taken                                   |
| Operation    | `ASYNC_TAKE` (104)      | null                                                                                        | The owned result, once. Pending or repeated takes fail                                         |
| Operation    | `ASYNC_CANCEL` (105)    | null                                                                                        | Requests cancellation of the associated scan                                                   |
| Operation    | `ASYNC_SUBSCRIBE` (106) | null; child notification handle                                                             | Registers one notification, including after completion                                         |
| Operation    | `ASYNC_DRAIN` (107)     | null                                                                                        | Operation handle that completes after the original operation and its notification finish       |
| Notification | `ASYNC_READY` (108)     | null                                                                                        | Notification only. Consumer takes the result from the original operation                       |

Start, state, take, cancel, subscribe, drain, and notification callbacks must return
without blocking. Providers retain the notification handle and invoke it once on
completion, outside the subscribing call. A notification callback may schedule work
on a foreign event loop. Providers may run their scans on their own executor. Native
exports reuse the fsspec-rs managed dispatcher and operation lifetime contract.

`timeout_ms` is null or a nonnegative duration measured from scan submission. It
covers opening, reads, and time between requests. Each scan has independent
cancellation. A scan allows one outstanding batch request, and concurrent requests fail. A batch
must match the opening schema and fit both `batch_size` and `max_batch_bytes`.
The byte bound applies to Arrow batch memory and is checked after allocation. Provider
allocations and batches retained by callers are outside that bound. There is no
prefetch queue. Output row/byte limits follow the synchronous scan contract.

Errors opening or advancing a scan use the structured response fields, preserving
`error_kind` and `retry_safe`. Batch responses contain no deferred provider I/O,
so consuming their Arrow stream only transfers the returned batch. All response fields
and release callbacks must support transfer between threads.

Cancellation stops delivery. `ASYNC_CLOSE` is idempotent. It cancels a pending
read and waits for provider cleanup. `ASYNC_DRAIN` waits for an operation to finish
and does not wait for the scan to close. Releasing an operation reference does not
cancel it. Releasing the last scan reference starts cleanup, so callers that need
cleanup to finish should await `ASYNC_CLOSE` before releasing the scan. Cancellation of close or drain does not interrupt
cleanup. A legacy blocking callback cannot be interrupted, and
closing its adapter waits for it to return. If the caller cancels during opening,
cleanup starts, but a legacy callback may still be running when cancellation completes.

Asynchronous watches use the same operation handles. See the [source watch reference](source-watches.md#c-abi) for capability negotiation and cursor responses.
