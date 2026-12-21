# Interchange API reference

## `DataViewFileSystem`

View of a [data source](#data-sources) registered as the `dataview` protocol. It renders
each node's facets as files, so ordinary fsspec tools and mounts can read a backend's rows and
metadata. Open a view with an outer path and the wrapped URL, such as
`dataview://orders.parquet::s3://bucket/data`, or construct it directly.

Constructor parameters:

- `fo: str`: the root of the view on the wrapped filesystem: a directory, or a single
  object whose renderings make up the view.
- `target_protocol: str | None` and `target_options: dict | None`: build the wrapped
  filesystem.
- `fs: AbstractFileSystem | None`: an existing wrapped filesystem. If it is a `DataSource`,
  the view uses its `describe`. Otherwise the view wraps it in `FileDataSource`.
- `source: DataSource | None`: a data source to view directly instead of a filesystem.
- `mapping`: the forms to show for each facet. Defaults to `DEFAULT_MAPPING`.
- `renderers: ViewRendererRegistry | None`: registry for metadata, schema, and index
  forms. Defaults to `DEFAULT_VIEW_RENDERERS`. See [view renderers](view-renderers.md).
- `provided_schema`: the schema used to decode CSV and JSONL sources instead of inferring
  one, and against which self-describing sources are checked. It can be a `pyarrow.Schema`,
  nested schema options, or a schema reference.
- `requested_schema`: the output schema, in the same forms. Defaults to the source schema.
- `schema_policy: SchemaPolicy | str`: reconciliation policy. Defaults to `exact`.
- `renames`, `defaults`, `drop`, `casts`: field operations passed to
  [`plan_schema`](#plan_schemaprovided_schema-requested_schema-policy--renamesnone-defaultsnone-dropnone-castsnone).
- `batch_size: int`, `row_limit: int | None`, `byte_limit: int | None`: limits on the
  batches read from each table. `batch_size` defaults to `1024`.
- `spool_max_size: int`: rendered bytes kept in memory before spilling to a temporary file.
  Defaults to 8 MiB.

The schema options apply to every table the view converts, and a table's schema file shows
the converted schema. The view's `converts` property is true when any schema option is set.
With any of them set, a conversion to the source's own format replaces the native file of
the same name. After a table is converted, `provided_schema_provenance`
and `requested_schema_provenance` describe the resolved schema sources without exposing
storage options.

Raw files are writable when the view has a wrapped filesystem. Opening a raw file with
`"wb"`, `"ab"`, or `"xb"` opens the node's path on the wrapped filesystem, and `rm_file`
removes it. A new name under a directory of the view maps to the same name under that
directory's node, including parents the view does not list, such as a new key prefix in a
`kafka+records` topic. The wrapped filesystem decides whether it can create them. Closing a
written file clears the view's cached listings and sizes. Removing a rendered file or writing
metadata, schema, or index entries raises `PermissionError`. Table renderings using the built-in codecs
accept [encoded writes](#encoded-table-writes) when the logical node has an explicit sink
binding. A view built from a `source` alone can use these bindings but cannot write raw bytes.

Nested schema options have a `fields` list. Each field has `name`, `type`, and optional
`nullable` keys. String types use PyArrow aliases such as `int64`, `string`, and
`timestamp[ms]`. Schema references can be `SchemaRef` values, URL strings, or mappings with
`url`, optional `format`, and optional `storage_options`. See
[Schema and converter reference](resources.md).

`fs`, `target_protocol`, and `source` are mutually exclusive.

`DEFAULT_MAPPING` is
`{"table": ["raw", "parquet"], "raw": ["raw"], "metadata": ["json"], "schema": ["json"], "index": ["json"]}`.
A mapping shows only the facets listed in it. For a node named `N` (a table's native suffix is
dropped, so `orders.csv` gives `orders`):

| Facet      | Forms                                                     | Rendered as                                       |
| ---------- | --------------------------------------------------------- | ------------------------------------------------- |
| children   | always                                                    | directory `N/`                                    |
| `table`    | `raw`, `arrow`, `parquet`, `csv`, `jsonl`, `avro`, `json` | `N.parquet`, ... (`raw` keeps the native file)    |
| `raw`      | `raw`                                                     | the file unchanged, for nodes that are not tables |
| `metadata` | `json`                                                    | `N.metadata.json`                                 |
| `schema`   | `json`                                                    | `N.schema.json`, for tables                       |
| `index`    | the table forms except `raw`                              | `N.json`, ..., for containers that are not tables |

A table format equal to the node's native format is not repeated when `raw` is listed. The
root's metadata and index use an empty name: `.metadata.json` and `.json`. An index has one
row per child with its `name` and metadata. A schema file holds `fields`, each with `name`,
PyArrow `type`, and `nullable`, the same shape accepted for a requested schema. `json` forms
are indented JSON, and a table rendered as `json` is a list of row objects.

Two nodes that render the same name in one directory raise `ValueError` when the directory is
listed. A name not returned by any listing is resolved by describing the node that would
produce it, so unlisted backend paths still open.

`ls` reports `None` as the size of files that are not rendered yet, and `info` renders a file
to find its size. Listings are cached on the instance until `invalidate_cache()` is called.
Instances are not shared between calls.

### `resolve(path)`

Returns the `ViewEntry` rendered at a view path: `name`, the source `node`, `facet` (`children`,
`table`, `raw`, `metadata`, `schema`, or `index`), `form` (`dir`, `raw`, or a format), and
`url`, the node's URL on the wrapped filesystem when the view wraps one.

## `DataFormat`

Identifies an interchange encoding. Values are `arrow`, `parquet`, `csv`, `jsonl`, and
`avro`. `arrow` is an Arrow IPC stream, `jsonl` is line-delimited JSON records, and `avro`
is an Avro object container file.

## `SchemaPolicy`

Controls schema reconciliation.

| Value        | Behavior                                                                 |
| ------------ | ------------------------------------------------------------------------ |
| `exact`      | Requires equal names, order, Arrow types, and nullability.               |
| `projection` | Selects or reorders fields without casts or nullable narrowing.          |
| `compatible` | Preserves field order and permits lossless casts and nullable widening.  |
| `coerce`     | Preserves field order and applies casts registered by the coercion core. |

Compatible casts are signed and unsigned integer widening, unsigned-to-signed integer casts
where the target has more bits, float widening, UTF-8 to large UTF-8, date32 to date64, and
null to a requested type. Coercion additionally supports primitive numeric conversions,
large UTF-8 to UTF-8, and conversions between primitive numeric or boolean types and
strings.

Coercions are classified as `safe`, `lossy`, or `runtime_checked`. Nullable-to-required
coercion performs a runtime null check. Nested-type coercions are not registered.

## `FieldMapping`

Describes one output field.

Attributes:

- `source_index: int`: index in the provided schema.
- `target_index: int`: index in the requested schema.
- `cast: str | None`: `safe`, `lossy`, `runtime_checked`, or `None`.
- `check_nulls: bool`: whether execution must reject null input values.

## `FieldAddition`

Describes one output field filled with a constant instead of a provided field.

Attributes:

- `target_index: int`: index in the requested schema.
- `value: pyarrow.Array`: one value of the requested field type, or one null.

## `CodecCapabilities`

Describes operations supported by a codec.

Attributes:

- `encode: bool`: accepts Arrow record batches and produces encoded bytes.
- `decode: bool`: accepts encoded bytes and produces Arrow record batches.
- `streaming: bool`: consumes and produces record batches without requiring an Arrow table.

## `DecodedBatches`

Contains buffered decoded output.

Attributes:

- `schema: pyarrow.Schema`: decoded schema.
- `batches: tuple[pyarrow.RecordBatch, ...]`: decoded batches in order.

## `DecodedBatchStream`

Iterates lazily over decoded `pyarrow.RecordBatch` values.

Attributes:

- `schema: pyarrow.Schema`: decoded schema.

Methods:

### `cancel()`

Cancels the stream. The next iteration raises `RuntimeError`, and later iterations stop.

### `collect()`

Consumes the stream and returns `DecodedBatches`.

## `Codec`

Represents a registered format codec.

Attributes:

- `format: DataFormat`: encoding handled by the codec.
- `capabilities: CodecCapabilities`: supported operations.

### `encode_batches(batches, *, schema=None)`

Returns encoded `bytes` for Arrow record batches. `schema` is required when `batches` is
empty. All batches must match the encoding schema.

Raises `TypeError` for non-Arrow inputs and `ValueError` for missing or mismatched schemas.

### `encode_batches_to(batches, output, *, schema=None)`

Consumes an iterable of Arrow record batches and writes encoded data to a binary file-like
`output`. Returns `None` and leaves `output` open. `schema` is required when `batches` is
empty. All batches must match the encoding schema.

Raises `TypeError` for non-Arrow batches or a non-schema `schema`, `ValueError` for missing
or mismatched schemas, and `OSError` when the output writer fails.

### `iter_batches(data, *, schema=None, batch_size=1024, row_limit=None, byte_limit=None, columns=None, row_offset=0)`

Returns `DecodedBatchStream`.

Parameters:

- `data: bytes | bytearray | memoryview | BinaryIO`: encoded input. File-like inputs must
  return `bytes` from `read`, and Parquet inputs must also support `seek`.
- `schema: pyarrow.Schema | None`: required for CSV and JSONL and optional for Arrow IPC
  and Parquet.
- `batch_size: int`: maximum rows yielded in one batch. Must be greater than zero.
- `row_offset: int`: nonnegative number of source rows to skip before applying output limits.
- `row_limit: int | None`: maximum total rows yielded. The last batch is sliced as needed.
- `byte_limit: int | None`: maximum cumulative Arrow array memory referenced by yielded
  batches. Exceeding it raises `ValueError`.

`columns: Sequence[str] | None` selects top-level fields by name. `None` returns all
fields, and an empty sequence returns zero-column batches with their row counts preserved.
Requested order and duplicate names are preserved, including nested fields selected by
their top-level name. Unknown names raise `ValueError`. Schema and field metadata are
preserved. Parquet reads only the selected column chunks, and other codecs project decoded
batches. Row and byte limits apply after skipping rows and projecting columns. An offset
at or beyond the end, or a zero row limit, returns an empty stream with its selected schema.

Parquet selects only row groups intersecting the requested row interval, then applies the
remaining offset and limit inside the decoder. Metadata is still read, but excluded row groups
and column chunks are not. Boundary row groups may read complete column chunks. Other
formats skip decoded rows. This selection does not include predicate or page-index pruning.

### `decode_batches(...)`

Calls `iter_batches(...)`, consumes the stream, and returns `DecodedBatches`. Parameters and
errors match `iter_batches`.

### `infer_schema(sample, *, max_records=None, truncated=False)`

Returns a `pyarrow.Schema` inferred from the start of an encoded source, for decoding CSV or
JSONL without a provided schema. `max_records` limits how many records are read. Set
`truncated` when `sample` is the first bytes of a larger source. Inference then ignores
the partial record after the last newline.

CSV inference reads a header row and infers integers, floats, booleans, dates, timestamps,
and strings. JSONL inference also infers lists and nested objects. Later records may not
fit an inferred schema, in which case decoding raises `ValueError`. Other formats raise
`ValueError`. Arrow IPC and Parquet files store their own schema. Rust exposes the same operation
as `Codec::infer_schema(sample, max_records, truncated)`.

## Rust `CodecReader`

A marker trait for reader-backed encoded input. Implementations provide `Read + Seek + Send`.

`Codec::decode_reader` accepts a boxed `CodecReader`. The built-in Arrow IPC, Parquet, CSV,
and JSONL codecs decode directly from the reader. The default implementation for other
codecs buffers the reader and calls `decode_stream`, preserving compatibility with existing
`Codec` implementations.

Parquet decoding uses seekable range reads because file metadata and column chunks may be
located at different offsets.

`Codec::decode_reader_columns(reader, schema, columns, options, cancellation)` accepts a
`&[String]` of top-level names with the same selection semantics as Python `columns`.
The default implementation projects decoded batches. The Parquet implementation selects
column chunks before decoding. Existing `decode_reader` implementations remain valid.

`Codec::decode_reader_selected(reader, schema, &selection, options, cancellation)` adds
row-offset selection. `ScanSelection { columns: Option<Vec<String>>, row_offset: usize }`
defaults to all columns and offset zero. `StreamOptions.row_limit` limits rows after the
offset. Existing codecs inherit a fallback through `decode_reader` or
`decode_reader_columns`, and Parquet prunes row groups and applies the offset and limit while
decoding.
Both existing Parquet entry points also push their row limit into the decoder.

`DecodedStream::new_with_offset(schema, source, options, cancellation, row_offset)`
skips decoded rows before enforcing output limits. Cancellation is checked while skipping,
and skipped rows do not count toward row or byte limits.

## Rust `CodecWriter`

A resumable encoded-output session returned by `Codec::start_writer`.

Methods:

- `write_batch(&mut self, batch: &RecordBatch)`: validates the batch against the session
  schema and submits it to the format writer.
- `finish(self: Box<Self>)`: writes the format footer and consumes the session. The borrowed
  sink remains owned by the caller.

Arrow IPC, Parquet, CSV, JSONL, and Avro codecs support resumable writers.

Arrow IPC makes encoded batch bytes available to the sink during `write_batch`. The Parquet
writer accepts batches incrementally but may buffer its output until `finish`.

`Codec::encode_stream` uses the same writer session for all five codecs.

Python `Codec.encode_batches_to` uses an owned writer session backed by the supplied binary
file object.

### `Codec::start_writer(schema, output)`

Borrows a `Write + Send` sink and returns a writer session with the same lifetime. This form
supports scoped encoding while preserving direct access to the sink after `finish`.

### `Codec::start_owned_writer(schema, output)`

Takes a boxed `Write + Send` sink and returns a writer session without a borrowed lifetime.
This form supports storing the writer in a long-lived file or stream object. Shared or
cloneable sinks allow the caller to observe output while the session owns its sink handle.

## `CodecRegistry`

### `get(format)`

Returns the registered `Codec` for a `DataFormat` or its string value. Raises `ValueError`
for unknown values and `NotImplementedError` when a known format has no registered codec.

`DEFAULT_REGISTRY` contains Arrow IPC stream, Parquet, CSV, JSONL, and Avro codecs.

Arrow IPC preserves input batch boundaries up to `batch_size`. Parquet preserves schema and
row order but may select different output batch boundaries. CSV writes a header row. CSV
and JSONL require an explicit decode schema because neither encoding stores a complete
Arrow schema. Avro files store their schema in the file header.

## Rust Avro values

`AvroValueDecoder` decodes individual Avro values, such as message payloads, rather than
container files. `AvroValueDecoder::new(schema, framing, batch_size)` takes the reader
schema as Avro JSON. `AvroFraming::Unframed` expects bare datums written with that schema.
`AvroFraming::Confluent(writers)` expects the Confluent wire format and holds the writer
schema for each schema ID. Values written with older writer schemas resolve to the reader
schema. `push(value)` decodes exactly one value, and `flush()` returns every row pushed
since the previous flush.

`AvroValueEncoder::new(schema, schema_id)` encodes each row of a batch as one value. With a
schema ID the values use the Confluent wire format, and without one they are bare datums.
`schema()` returns the Arrow schema required for rows, which is also the schema to which values
decode.

`avro_arrow_schema(schema)` returns the Arrow schema to which values with an Avro schema
decode. Python exposes it through the `avro-schema` schema format.

## `InterchangeRequest`

Describes one planned conversion.

Attributes:

- `provided_format: DataFormat`: source encoding.
- `requested_format: DataFormat`: target encoding.
- `provided_schema`: source schema, as a PyArrow schema or a schema reference.
- `requested_schema`: target schema, as a PyArrow schema or a schema reference.
- `policy: SchemaPolicy`: reconciliation policy.
- `renames`, `defaults`, `drop`, `casts`: optional field operations passed to `plan_schema`.
- `schema_resolvers: SchemaResolverRegistry | None`: resolvers for schema references.
  `DEFAULT_SCHEMA_RESOLVERS` is used when it is `None`.

Schema references are `SchemaRef` values, URL strings, or mappings with `url`, `format`, and
`storage_options`, as accepted by `DataViewFileSystem`.

### `plan()`

Resolves schema references, validates registered source and target codecs, and returns
`InterchangePlan`. Resolution may read the schema documents, but planning reads no source data.

## `InterchangePlan`

Represents a validated format and schema conversion.

Attributes:

- `provided_schema: pyarrow.Schema`: schema accepted as input.
- `requested_schema: pyarrow.Schema`: schema produced as output.
- `policy: SchemaPolicy`: applied schema policy.
- `mappings: tuple[FieldMapping, ...]`: ordered field mappings.
- `additions: tuple[FieldAddition, ...]`: requested fields filled with constants.
- `provided_format: DataFormat`: source encoding.
- `requested_format: DataFormat`: target encoding.
- `provided_schema_provenance`, `requested_schema_provenance`: `SchemaProvenance` of each
  schema when the plan came from `InterchangeRequest.plan()`, otherwise `None`.

### `apply_table(table)`

Returns a `pyarrow.Table` with mappings, casts, and null checks applied.

### `apply_batch(batch)`

Returns a `pyarrow.RecordBatch` with mappings, casts, and null checks applied.

Both methods raise `ValueError` when the input schema differs from `provided_schema`, a
runtime null check fails, or a runtime-checked cast fails.

### `iter_batches(data, *, batch_size=1024, row_limit=None, byte_limit=None)`

Returns `PlannedBatchStream`. It decodes `provided_format` lazily and applies the schema plan
to each batch. Limits apply to decoded input batches.

### `convert(data, *, batch_size=1024, row_limit=None, byte_limit=None)`

Consumes `iter_batches`, encodes `requested_format`, and returns `bytes`. This method is an
explicit buffering adapter.

## `PlannedBatchStream`

Iterates lazily over planned `pyarrow.RecordBatch` values. `schema` is the requested schema.
`cancel()` cancels the underlying decoded stream.

## `plan_schema(provided_schema, requested_schema, policy, *, renames=None, defaults=None, drop=None, casts=None)`

Returns an Arrow-to-Arrow `InterchangePlan` without reading data.

Field operations:

- `renames: Mapping[str, str]`: provided field name to requested field name.
- `defaults: Mapping[str, Any]`: requested field name to a constant. The constant is cast to
  the requested type while planning. `None` adds an all-null field, which must be nullable.
- `drop: Sequence[str]`: provided fields to remove.
- `casts: Mapping[str, str]`: requested field name to the most permissive cast allowed for
  that field, in order `safe`, `runtime_checked`, `lossy`. It replaces the policy's limit
  for that field: `compatible` allows `safe`, `coerce` allows `lossy`, and `projection`
  allows no cast.

Without field operations, fields are matched as described for each policy. With any field
operation, fields are matched by name after renames, every provided field must be used or
listed in `drop` unless the policy is `projection`, and `exact` is rejected. A requested
field with both a matching provided field and a default is an error.

Raises `TypeError` for non-PyArrow schemas and `ValueError` when schemas violate the selected
policy, require an unregistered or disallowed cast, or field operations conflict.

```python
import pyarrow as pa

from fsspec_data import SchemaPolicy, plan_schema

provided = pa.schema([pa.field("id", pa.int32(), nullable=False)])
requested = pa.schema([pa.field("id", pa.int64(), nullable=True)])
plan = plan_schema(provided, requested, SchemaPolicy.COMPATIBLE)
```

```python
provided = pa.schema([pa.field("customer_number", pa.int64()), pa.field("legacy", pa.bool_())])
requested = pa.schema([pa.field("customer_id", pa.int64()), pa.field("region", pa.string())])
plan = plan_schema(
    provided,
    requested,
    "compatible",
    renames={"customer_number": "customer_id"},
    defaults={"region": "us"},
    drop=["legacy"],
)
```

## Data sources

`DataSource` is the contract a backend implements so its nodes can be rendered as files. It
exists as a Python base class and a Rust trait with shared read operations. `describe(path)`
returns a `Node` with its `path`, a set of `Facet`s, and a `native_format` when the node's raw
bytes already encode its rows. Its `writable` facets default to empty. `describe` also resolves
paths that no listing returns.

| Facet      | Method            | Returns                                                      |
| ---------- | ----------------- | ------------------------------------------------------------ |
| `CHILDREN` | `children(path)`  | child `Node`s, without encoded aliases                       |
| `TABLE`    | `schema(path)`    | the Arrow schema                                             |
| `TABLE`    | `scan(path, ...)` | a `DecodedBatchStream` (Rust: `DecodedStream`)               |
| `RAW`      | `open_raw(path)`  | a binary file object (Rust: `CodecReader`) over native bytes |
| `METADATA` | `metadata(path)`  | a JSON-compatible mapping (Rust: `Metadata`)                 |

Any node may offer metadata, including directories and the root. A method for a facet the
node does not offer raises `FacetNotSupportedError` (Rust: returns
`InterchangeError::FacetNotSupported`). Rust facet names are `Children`, `Table`, `Raw`, and
`Metadata`. Python `scan(path, *, request=None, batch_size=1024, row_limit=None, byte_limit=None)`
reads a finite stream. For asynchronous reads use `await source.scan_async(path, request=request)`
and iterate the result in an async context manager. File and S3 Parquet readers support
`max_range_bytes` and `read_chunk_size`. Registered and worker-backed source scans
reject non-default values for these physical I/O controls. They accept `max_batch_bytes`
as a bound on returned batches. Rust `scan` takes `StreamOptions` and a `CancellationToken`.

### Structured scan requests

`ScanRequest(*, columns=None, row_offset=0, filter=None)` copies a JSON-compatible filter
and column list. Its properties return immutable values or copies.

```python
from fsspec_data import ScanRequest

request = ScanRequest(columns=["timestamp", "value"], row_offset=100_000)
stream = source.scan("events.parquet", request=request, row_limit=1_000)
```

The returned stream applies the complete query in this order:

1. Evaluate the filter and keep only rows for which it is true.
1. Skip `row_offset` matching rows.
1. Project `columns`, preserving order, duplicates and empty projections.
1. Apply output row and byte limits.

Filter-only columns are read but excluded from projected output. `columns=None` retains
all columns. Existing `scan`, `scan_columns`, `scan_selected`, `ScanSelection` and
`StreamOptions` signatures and meanings are unchanged. In particular, `scan_selected`
continues to skip source rows, while a filtered `ScanRequest` skips matching rows.

Filters use these JSON shapes:

| Operation     | Expression                                                                |
| ------------- | ------------------------------------------------------------------------- |
| Compare       | `{"op": "compare", "column": "amount", "comparison": "ge", "value": 100}` |
| Membership    | `{"op": "in", "column": "status", "values": ["new", "ready"]}`            |
| Null test     | `{"op": "is_null", "column": "amount"}`                                   |
| Non-null test | `{"op": "is_not_null", "column": "amount"}`                               |
| Conjunction   | `{"op": "and", "filters": [expression, expression]}`                      |
| Disjunction   | `{"op": "or", "filters": [expression, expression]}`                       |

Comparisons are `eq`, `ne`, `lt`, `le`, `gt` and `ge`. A range is a conjunction of
comparisons. An empty `and` is true, and an empty `or` or `in` is false. Comparisons with
null yield unknown, and `and`/`or` use three-valued logic. Rows that evaluate to unknown are
excluded. Null literals in comparisons or membership tests are rejected. Use `is_null` or
`is_not_null` to test for nulls.

Comparisons support signed/unsigned Arrow integers, booleans, float64 and UTF-8 strings
(including large and view arrays). Literals must match the column's type and range.
There is no string-to-number or boolean-to-integer coercion. Integer literals used with
float64 must be within ±2^53. Float64 follows ordinary IEEE comparisons: signed zeros
are equal, NaN compares unequal to finite values, and ordered NaN comparisons are false.
NaN/infinite literals are rejected. Strings use binary ordering without locale collation.
Dates, timestamps and decimals use typed JSON literals described below.
Float32, time-of-day, duration, interval, binary, dictionary and nested comparisons are not
yet supported, though null tests work on these types. Unsupported expressions/types and missing or ambiguous
filter fields raise `ValueError` before iteration, even when the output row limit is zero.
Source errors propagate, and schema changes between batches fail the scan.

Typed literals are JSON objects in the `value` of a comparison or the `values` of `in`:

| Column type                                     | Literal example                                                                     | Rules                                                                                                                                                           |
| ----------------------------------------------- | ----------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Date32 / Date64                                 | `{"type": "date", "value": "2026-12-04"}`                                           | Valid calendar date in `YYYY-MM-DD` form. Date64 literals represent midnight.                                                                                   |
| Timestamp                                       | `{"type": "timestamp", "value": 1796342400000000, "unit": "us", "timezone": "UTC"}` | Signed 64-bit epoch ticks. Unit is `s`, `ms`, `us` or `ns`. The timezone label must equal the column's label. Omit it or use `null` for a timezone-free column. |
| Decimal32 / Decimal64 / Decimal128 / Decimal256 | `{"type": "decimal", "value": "12.3400"}`                                           | Fixed-point string with an optional sign. No exponent, whitespace, NaN, infinity or JSON floating-point value.                                                  |

Timestamp units may differ when rescaling is exact and fits the column's range. There is
no wall-clock parsing or timezone conversion. Bind literals to the source's decoded schema,
because Parquet may normalize timestamp units and timezone metadata when reading a file.
Decimal literals must fit the column's precision and scale without rounding, including
negative scales. Extra trailing zeros are accepted. Typed literals are not coerced into
strings or numeric columns. Invalid literals fail when opening the scan, even with a zero
row limit.

`ScanRequest.literal_types` is a frozen set of supported typed-literal tags: `date`,
`timestamp` and `decimal`. Adapters can check this attribute before using typed literals
with older installations. Rust accepts the same JSON through `FilterExpr` serde values.

Native Parquet file scans use row-group statistics to skip groups that cannot match.
Signed-integer, boolean, exact UTF-8, date, timestamp and decimal bounds support pruning.
Temporal bounds must match the decoded units: DATE days convert to Date64 milliseconds,
while annotated INT64 timestamps require the same unit as the decoded column. Unannotated
INT64 Date64 columns use milliseconds. Groups with INT96 timestamps or mismatched timestamp
units are not pruned.
Decimal bounds require matching precision and scale, valid signed values, and exact bounds.
INT32, INT64, BYTE_ARRAY and FIXED_LEN_BYTE_ARRAY decimal storage follow the
[Parquet logical type encoding](https://github.com/apache/parquet-format/blob/master/LogicalTypes.md#decimal).
Decimal byte bounds longer than 32 bytes are ignored. Known null counts can prune null tests
and all-null groups. A group with missing, deprecated, inexact or unsupported bounds
is not pruned, and float and unsigned bounds are conservatively ignored. An `and` can prune
a group when any child cannot match, and an `or` prunes only when no child can match. Rows
in groups that are not pruned always receive the full filter check. Statistics pruning does
not count as complete evaluation of a filter.

Filtered scans load optional page indexes and use `RowSelection` to skip pages within
the remaining groups. Page pruning supports signed-integer, boolean, date, timestamp and decimal
bounds, plus known null counts. Decimal pages support INT32, INT64 and full-width
FIXED_LEN_BYTE_ARRAY bounds. Variable-length decimal page bounds are ignored because page
indexes cannot certify their exactness. String, float and unsigned page bounds are ignored.
Missing indexes fall back to row-group pruning. Conjunctions intersect the possible row ranges, and disjunctions
take their union, including when columns have different page boundaries.

The decoder reads predicate columns first and evaluates the complete filter with
Parquet's `RowFilter`. It then decodes output columns for matching rows. Offset indexes
allow it to avoid fetching output pages with no matches. Filter-only columns are not
included in output decoding. A column used by both the filter and projection may be
decoded twice. Output offsets and limits count matching rows, and unfiltered scans do
not load page indexes.

Default source and codec implementations evaluate filters locally. Registered codecs
keep their own decoding behavior, and the built-in Parquet optimization is used only while
the built-in codec is selected. Sink-bound sources delegate structured scans to their
wrapped source. Shared C ABI source handles negotiate structured-scan support and forward
supported filters. For older providers the host applies the filter exactly. Unsupported
typed terms stay in the residual filter, which runs before the offset and limits. See the
[C ABI contract](data-registry-c-abi.md#structured-scan-negotiation). Async Parquet and manifest snapshot scans
accept the same requests through the APIs below.
Consumer adapters can translate their predicates into requests without changing source
registration.

Rust exports `ScanRequest`, `FilterExpr` and `Comparison`. Requests use the same serde
representation. `DataSource::scan_request(path, &request, options, cancellation)` executes
the request. `Codec::decode_reader_request` accepts a seekable reader, optional schema,
request, options and cancellation. `ParquetCodec::decode_ranges_request` accepts the same
range callback as `decode_ranges`. `ScanRequest::validate` checks a full input schema.
`ScanRequest::apply` performs local filtering over an unrestricted `DecodedStream`.
Callers of `apply` must not apply row/byte limits or discard filter columns upstream.

### Filter acceptance and residuals

`FilterPlan(filter, accepts)` partitions a structured filter. `accepts(expression)` returns
`True` only when the backend can evaluate the complete expression exactly. The plan's
`accepted` and `residual` properties return copied expressions or `None`. Inputs are copied,
and callback exceptions propagate. Planning validates expression syntax but not source field
types, which are checked when the scan opens.

When the callback rejects a nonempty `and`, planning recursively partitions its children.
An `or` is accepted or rejected as a complete expression. Empty junctions retain their
boolean meaning. `filter=None` produces two `None` values without calling `accepts`.
Rust provides the same operation as `FilterExpr::partition(&accepts) -> FilterPlan`.

The backend applies `accepted` exactly. The consumer applies `residual` before the original
request's offset, final projection, row limit or byte limit. Columns used by the residual
must remain in the backend output. Statistics pruning and Kafka offset bounds are hints,
so their predicates must remain residual unless a later exact check runs at the backend.
A plan does not execute filters or modify a scan's limits automatically.

`FileDataSource(fs, sample_size=1048576)` describes any fsspec filesystem (Rust:
`FileDataSource::new(fs)` over an `fsspec_rs` filesystem, with a public `sample_size` field).
Directories have `CHILDREN` and `METADATA`. Files have `RAW` and `METADATA`, plus `TABLE` when
`DataFormat.from_path` recognizes the suffix. CSV and JSONL schemas are inferred from the
first `sample_size` bytes. Python metadata is the filesystem's `info()` without `name` and
`type`, and without `size` for directories. Values that are not JSON scalars become strings.
Rust metadata holds `size` for files, `created` and `mtime` in seconds since the Unix epoch
when known, and the filesystem's extra fields as strings.

Standalone files with a decodable table format, including registered codecs,
report `complete=False` unless the filesystem supplies a `complete` attribute
of boolean true or the string `"true"`. When a modification time is available,
`modified` is returned alongside the filesystem attributes. Directories and
raw-only files expose their filesystem metadata.

For the built-in Parquet codec, `metadata(path)` reads the footer and returns
`num_rows` and `num_rows_exact=True`, including for zero-row files. Fetch and
decoding errors propagate to the caller. Other codecs use file information
alone. Metadata lookup does not scan records or estimate counts from file size.

Parquet scans read footer metadata by suffix, then fetch selected column chunks or pages
for each selected row group. Filtered scans also read available page indexes. No data
chunks are fetched until iteration starts. Column order, duplicate columns, row offsets
and output limits retain their scan semantics.
Coalescing may also fetch bytes in gaps between selected chunks. Output byte limits do
not bound compressed row-group buffers.

Rust file sources use `FileSystem::read_ranges`. Python file sources use the typed
`read_ranges` API when available, otherwise fsspec's `cat_ranges(..., on_error="raise")`.
With a validator from the first footer read, subsequent footer and data requests use
`Match` against that validator. Native S3 therefore rejects object changes during a scan.
Python propagates the filesystem's `ConflictError`, and Rust returns
`InterchangeError::Operation`. Results already yielded before a later conflict remain
visible to the caller. Sources without validators provide no snapshot guarantee.

Fetching remains synchronous to callers. Parquet's batch-range interface delegates
request concurrency and size limits to the filesystem. Cancellation stops subsequent
fetches and batches but does not interrupt a synchronous request already in progress.
`Codec.iter_batches` with a file-like object retains its existing seekable-reader path.

`DataFormat.from_path(path)` (Rust: `DataFormat::from_path`) maps `.arrow`, `.ipc`,
`.parquet`, `.pq`, `.csv`, `.jsonl`, `.ndjson`, and `.avro` to a format and returns `None` for
anything else.

## Writable source bindings

`Node.writable` is the set of facets with explicitly supported writes. Existing constructors
leave it empty. Python accepts `Node(path, facets, native_format=None, *, writable=())` and
requires writable facets to also appear in `facets`. Rust `Node::new` initializes an empty
`BTreeSet`, and Rust struct literals must provide the new `writable` field. A marker describes
backend support, not permissions, deployment certification, or whether a mode can succeed
against the current table state.

`SinkBinding(sink, *, modes)` binds an existing `DataSink` to a nonempty subset of `create`,
`append`, and `replace`. `modes` is immutable. `open_writer(schema, mode="create", options=None)`
rejects undeclared modes before calling the backend and otherwise returns the backend's
writer unchanged. Options, receipts, recovery tokens, and error objects retain their concrete
types. The underlying configured sink remains available as `binding.sink` for backend-specific
operations such as recovery after reopening.

`SinkDataSource(source, sinks)` adds explicit table sink bindings to a read source. `sinks`
maps canonical logical node paths to `SinkBinding` objects and is copied into an immutable
mapping. The adapter adds `Facet.TABLE` to a described table's `writable` set only when that
canonical path has a binding. It replaces inherited table write markers with its own bindings
and preserves other facet markers. Reads, selection pushdown, and asynchronous scan options
delegate directly to the original source.

`source.sink(path)` returns the configured binding without opening a writer. Existing nodes
must offer a table facet. Aliases resolve through `describe(path)` to the canonical node path.
For a missing path, only an exact binding can open a create writer. Bound but unpublished
paths are not added to read listings. Permission and backend failures propagate and are not
treated as missing destinations. Unbound paths raise `NotImplementedError`, and the base
Python `DataSource.sink` also raises `NotImplementedError`.

Rust provides `SinkBinding<S>`, with `modes()` and `inner()` accessors, and
`SinkDataSource<S>::new(Arc<dyn DataSource>, BTreeMap<String, SinkBinding<S>>)`. The optional
`WritableDataSource` trait has an associated `Sink: DataSink` and `sink(path)` method. The
read-only `DataSource` trait remains object-safe, so Rust callers keep a typed writable source
to open writers with backend-specific options and receipts. A Rust binding rejects unsupported
modes with an `OperationError` whose kind is `ErrorKind::NotSupported`. A catalog uses one concrete sink type. Heterogeneous
sink erasure and registry dispatch are separate APIs.

`DataViewFileSystem.sink(view_path)` resolves a table rendering, or a native raw alias of a
table, to the source's configured sink. The logical table must advertise `Facet.TABLE` in
`Node.writable`. Metadata, schema, index, directory, and unbound entries raise `PermissionError`.
This method only returns a sink. It does not decode encoded-file writes or apply the view's schema
conversions and read limits to input batches. Input schemas and positions belong to the logical
destination. Rendered-file `open(..., "wb")` and `open(..., "ab")` use the encoded write contract below.

A returned writer is the backend's original object, so publication does not invalidate read
caches automatically. Refresh the view and any backend caches before reading after publication,
including uncertain outcomes. Keep the writer and recovery token when a publication raises,
because bindings do not retry, reopen, or abort an uncertain commit on the caller's behalf.

See [use a table sink through a data view](how-to-bind-sinks.md) for a SQLite example. There is
no protocol factory or automatic inference of transactional table writes from filesystem
`open`/`pipe_file` methods.

## Encoded table writes

`DataViewFileSystem.open(path, "wb" | "ab", **options)` returns an `EncodedTableFile` for an
existing Arrow IPC, Parquet, CSV, JSONL, or Avro table rendering whose logical node advertises
a writable table facet.
`wb` opens the bound sink in `replace` mode, and `ab` opens it in `append` mode. Unsupported sink
modes fail before accepting input. Each handle accepts one complete encoded file. Append
decodes that file and appends its rows. It does not concatenate Parquet bytes or CSV headers.
New logical destinations must first be created through their configured sink.

The handle stages sequential binary writes, spilling to a temporary file before a write
would exceed the view's `spool_max_size`. It decodes batches on `commit()` or `close()` and
publishes once after decoding succeeds. `flush()` only flushes staged bytes. A direct
`with view.open(...)` commits on clean exit and discards on an exception. Garbage collection
also discards buffered input. Publication calls `commit`, never `finish`, so the table remains open.

The generic `fsspec.open(...)` / `fsspec.core.OpenFile` wrapper calls `close()` without forwarding
context exceptions, so it can publish even when its surrounding block fails. Exception-driven
abort requires the direct binary handle from `view.open(...)`. Text/compression wrappers,
update/exclusive modes, and `autocommit=False` / fsspec transactions are unsupported for
rendered table writes. Existing raw-file operations retain their backend behavior.

The logical destination schema is captured when opening the writer. Embedded schemas in
Parquet, Arrow IPC streams, and Avro object container files must match it through an exact
schema plan. CSV requires a UTF-8 header matching destination field names and order and
decodes values with the destination schema. JSONL uses that schema with strict field checking:
unexpected fields, including inside structs and lists, fail instead of being discarded.
Missing nullable fields become null, and missing or null non-nullable fields fail. The ordinary
JSONL read codec retains its existing permissive field selection behavior. A rendered `.json`
array is not a JSONL codec and does not accept writes. Arrow IPC file-format input is not an
IPC stream, and trailing bytes after an IPC stream are rejected. Avro uploads validate block
counts, sizes, and sync markers before decoding. An incomplete final block fails even if the
ordinary Avro read decoder would accept it as end of file. Schema-converted views
reject writes because their read transformations are not inverted. View `row_limit` and `byte_limit`
do not truncate input. The view's positive `batch_size` controls decoding.

Additional `open` keyword arguments:

| Argument            | Default                   | Meaning                                                                  |
| ------------------- | ------------------------- | ------------------------------------------------------------------------ |
| `max_input_bytes`   | 64 MiB                    | Maximum encoded bytes accepted by one handle.                            |
| `max_batch_bytes`   | 8 MiB                     | Maximum Arrow buffer size for a decoded/planned batch before submission. |
| `key`               | Generated UUID            | Application upload identity. Explicit keys require `expected_position`.  |
| `expected_position` | Writer's opening position | Starting row position. Explicit positions require `key`.                 |
| `sink_options`      | `None`                    | Backend options passed unchanged to `open_writer`.                       |

Limits and `spool_max_size` must be positive integers. Input overflow or decoding/schema/batch
errors abort pending work. Backend writer limits still apply. Arrow/codec internal allocations
can exceed the batch limit before the decoded batch is checked, so these limits do not cap total
process memory. Seek/update writes and non-row progress units are unsupported.

For an append retry after reopening, `key`, `expected_position`, encoded bytes, format, and
`batch_size` must remain identical. Derived batch keys include the complete input digest and
batch segmentation. Changed nonempty retries at the original position conflict instead of
appending an extra suffix. Empty uploads produce no batch receipts. Replacement retries use
the original writer's recovery operation, and `wb` rejects explicit key/position pairs.

The handle exposes `key`, `expected_position`, the original `writer`, `recovery_token`, and
`receipt` (initially `None`). A successful `commit()` returns the backend publication receipt,
and repeated commits return the same receipt. `close()` is idempotent. `discard()` aborts buffered
input but cannot discard an unresolved publication. A failed publication attaches `write_handle`
and `recovery_token` to the original exception. The handle stops accepting bytes and retains
its writer. `resolve(retry=False)` delegates to that writer without decoding or resending input,
and `retry=True` requests the backend's recovery retry. No automatic replay occurs.

Publication and uncertain outcomes clear view caches and call `source.invalidate_cache(path)`.
Python `DataSource` provides a default no-op cache hook. `SinkDataSource` forwards it to the
wrapped source, and `FileDataSource` forwards it to its filesystem. Cached sources must implement this hook. A cleanup/cache failure after a
successful publication exposes `publication_receipt` and `write_handle` on the exception.
The handle remains committed and cannot publish again. Direct writers obtained from `sink()`
still require caller-managed cache refresh.

See [write table files through a data view](how-to-write-view-files.md).

## Shared sink interfaces

`DataSink` represents a configured destination for one logical table. `DataWriter` represents
an opened write session. Both names are exported from Python `fsspec_data` and the Rust crate.

Python defines structural protocols: `DataSink[Options, Writer]` and
`DataWriter[BatchReceipt, PublicationReceipt, RecoveryToken]`. Implementations need no base
class or registration. `ManifestTable` satisfies `DataSink[SinkOptions, TableWriter]`, and its
existing `TableWriter` satisfies the writer protocol. A runtime `isinstance` check tests
only the interface shape. It does not certify idempotency, durability, or backend correctness.

Rust defines traits with the corresponding associated types. `DataSink::open_writer(schema, mode, options)` returns the backend's writer. `ManifestTableSink::new(fs, root)` binds the
existing filesystem and table root and implements `DataSink<Options = SinkOptions, Writer = FileDataSink>`. `FileDataSink` implements `DataWriter`, and its existing constructor and inherent
methods remain available. Trait objects require explicit associated types.

Options, receipts, and recovery tokens retain their backend types. A database implementation
need not manufacture a manifest generation or checksum. Existing `SinkOptions`, `BatchReceipt`,
`PublicationReceipt`, and `RecoveryToken` describe the manifest backend. See the
[manifest table reference](manifest-tables.md) for their fields.

| Writer operation         | Contract                                                                                                                                                               |
| ------------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `schema`                 | Accepted Arrow schema. Rust uses a method. Python uses a property.                                                                                                     |
| `progress_unit`          | Unit of positions, independent of output row counts. Manifest writers use `"rows"`.                                                                                    |
| `position`               | Accepted progress, including unpublished work; not a durable checkpoint.                                                                                               |
| `write_batch`            | Requires expected position and retry key. Exact retries do not duplicate data. Forward positions raise gap, conflicting positions or key/payload reuse raise conflict. |
| `flush`                  | Stage pending data without publication or completion.                                                                                                                  |
| `commit`                 | Publish accepted work and keep the writer/table open.                                                                                                                  |
| `finish`                 | Publish accepted work, mark the table complete, and close the writer.                                                                                                  |
| `abort` / `close` / drop | Discard pending work. Earlier successful commits remain visible. Closing never marks completion.                                                                       |
| `recovery_token`         | Backend token for the current publication attempt, obtained before commit/finish. It changes after successful publication and contains no credentials.                 |
| `resolve`                | Observe or retry the same uncertain publication. Rust takes `RecoveryAction`. Python takes `retry=False`.                                                              |

Unsupported modes/options must fail before writes. A Python writer's clean context exit
commits and closes, and an exceptional exit aborts. Unknown publication outcomes preserve recovery
information and must not be treated as proof that publication failed. Recovery tokens and
successful receipts have separate purposes: tokens resolve attempts, while receipts establish
committed progress. Generic code must retain the concrete writer or return its token when a
publication fails. It must not silently reopen and append the same work.

These interfaces are synchronous. Backend sink implementations can be attached through the
explicit source bindings above. Schema evolution and the data-sink C ABI remain separate.

## Rust manifest snapshots

`fsspec_data::manifest` provides version-one JSON manifests and a synchronous snapshot
reader. This module has no Python binding or publication API. It reads encoded parts
and leaves row decoding and schema reconciliation to the codecs.

### `Manifest`

`Manifest::encode()` validates and serializes a manifest. `Manifest::decode(bytes)` parses
and validates one stored document. `validate()` checks the same local invariants without
serialization. Parent comparisons require `ManifestReader`.

The version-one fields are:

| Fields                                  | Meaning                                                                                                |
| --------------------------------------- | ------------------------------------------------------------------------------------------------------ |
| `format_version`                        | Must be `1`.                                                                                           |
| `namespace_id`, `table_id`              | Partition history and table-instance identities.                                                       |
| `generation`, `parent`                  | Unsigned generation and optional previous generation with its `sha256`. Generation zero has no parent. |
| `publication_id`, `kind`                | Publication identity and `create`, `append`, `replace`, `finish`, `delete`, or `cleanup`.              |
| `schema`, `partition_values`            | Arrow schema and a map of partition names to JSON values.                                              |
| `complete`, `deleted`                   | Completion and tombstone state.                                                                        |
| `num_rows`, `progress_unit`, `progress` | Total visible rows and separate logical write progress.                                                |
| `parts`                                 | Ordered, complete list of visible encoded parts.                                                       |
| `receipts`                              | Batch receipts introduced by this publication. Earlier receipts remain in earlier manifests.           |

The schema uses Arrow 60's serde JSON representation, including field and schema metadata.
Unknown fields in manifest, parent, part, span, and receipt objects are rejected.
Namespace, table, publication, and progress-unit identifiers contain 1–128 ASCII letters,
digits, underscores, or hyphens.

A `Part` has `key`, `size`, `sha256`, `num_rows`, `progress: {start, end}`, `encoding`, and
`options`. Keys have the form `parts/<generation>/<publication_id>/<filename>` relative to
the partition root. Generations use 20 decimal digits. Filenames contain 1–128 ASCII
letters, digits, underscores, hyphens, or periods, excluding `.` and `..`. These checks
reject absolute paths and traversal syntax, but filesystem symlinks remain the caller's
responsibility. Part size must be positive. Supported encoding names are `parquet`,
`arrow`, `csv`, `jsonl`, and `avro`. Options are retained as JSON values without interpretation.

Part progress spans are half-open, contiguous from zero, and end at the manifest's
`progress`. Their row counts sum to `num_rows`. With `progress_unit = "rows"`, each span's
length must equal its row count. Other units keep progress separate from rows.

A `BatchReceipt` has `key`, `progress: {start, end}`, and `fingerprint`. Keys contain
1–256 UTF-8 bytes and are unique within the document. Receipt spans cover the progress
introduced by a publication, independently of part boundaries. Cleanup publications have
no receipts. The reader does not search historical receipts for duplicate keys.

`Checksum::of(bytes)` computes SHA-256. Checksums serialize as 64 lowercase hexadecimal
digits. Parent checksums refer to the exact stored manifest bytes, so equivalent JSON with
different whitespace has a different checksum. Re-encoding a parsed manifest is not a
canonical byte representation. Batch fingerprints identify logical requests and are
separate from encoded part checksums.

### `ManifestReader::new(fs, root, limits)`

Accepts a `SharedFileSystem`, partition root, and `ReadLimits`. The filesystem instance is
retained by snapshots. Readers do not share a global cache or serialize credentials.

The store must retain immutable parts and a consecutive sequence of immutable manifests
starting at zero, with consistent reads of missing keys. The reader assumes these
properties but does not certify backend durability or create-if-absent behavior.

### `ManifestReader::read(selection)`

`Selection::Generation(g)` selects that exact generation.
`Selection::Latest` probes generation keys and uses binary search to locate the newest
manifest. It rechecks the missing successor before returning. Under concurrent
publication, the snapshot was latest at that final missing-key read. Discovery uses
logarithmically many probes when no writer is publishing.

Manifest keys are `manifests/<20-digit-generation>/manifest.json` beneath the root. The
reader does not list directories or consult `_SUCCESS`. Unlisted parts are invisible.
Opening a snapshot reads metadata only. It validates generation zero, each selected or
probed manifest, and its immediate parent's checksum and state transition. It does not
audit the full historical chain or detect arbitrary gaps outside those probes.

Append and finish preserve the table identity, schema, progress unit, and existing part
prefix, and require an incomplete parent. Finish marks the table complete. Replacement
changes the table identity. Delete creates an empty tombstone with a new table identity,
and a create after a tombstone starts another table identity. Cleanup preserves table state.
Old parts may only be inherited unchanged from the immediate parent.

A selected tombstone returns a snapshot with `deleted = true` and no parts. Replacements
and later publications do not change snapshots already returned.

### `Snapshot`

`manifest()` returns the frozen metadata. `checksum()` returns the SHA-256 of its original
stored bytes. `read_part(index)` returns one complete encoded part after verifying its
size and SHA-256. It does not read other parts or decode rows.

`Snapshot::with_part_cache(cache_bytes)` enables sharing of verified encoded parts between
scans of that snapshot and its Rust clones. Python exposes the same option as
`ManifestTable.snapshot(..., cache_bytes=0)` and `snapshot_async(..., cache_bytes=0)`.
Zero, the default, disables caching. Separately opened snapshots have separate caches,
even for the same generation, filesystem or root. No cache crosses a source or credential
context. Reconfiguring a Rust snapshot creates a new cache for that snapshot.

Concurrent requests for the same part use one producer. It reads the complete part and
checks its size and SHA-256 before sharing bytes. Successful bytes can be reused without
another storage read. Read or checksum failures are removed after their consumers finish. Each scan retains
its own filter, projection, offset, limits and decoder. Decoded results are not shared.

The byte budget includes pending reads and cached encoded buffers still used by decoders.
Each admitted part reserves its size plus one byte for detecting excess content. A part
larger than the budget fails before I/O. Idle entries are evicted in insertion order when
space is needed, with at most 1,024 entries. If active buffers consume the budget, another
part waits. An unfinished scan can retain a buffer until it advances or is dropped. An async
scan can also release it through `aclose()`. Exhausted iterators release decoder resources.
Decoder allocations, returned batches, copies from Rust `read_part`, metadata, temporary I/O
chunks and transport allocations are outside this budget, so it is not a process memory cap.

Cancellation and deadlines apply independently to each consumer, including waits for space.
The producer uses the initiating scan's read chunk size, with its own cancellation token
and no consumer deadline. The final departing consumer cancels and drains an unfinished
producer, including file close. Blocking local I/O cannot be interrupted during a read.

### Filtered snapshot scans

`Snapshot::scan_request(request, stream_options, cancellation)` and
`Snapshot::scan_request_async(request, stream_options, async_options, cancellation)` accept
`ScanRequest` by value. Python `TableSnapshot.scan` and `scan_async` accept it through
`request=`. When `request` is supplied, columns and the offset come from it, so combining
it with `columns` or a nonzero `row_offset` raises `ValueError`.

Filtering runs first, and a single matching-row offset and output limit then apply across
all listed parts.
A filtered scan cannot skip a part using its unfiltered row count. Each fetched part is
still read in full and verified against its manifest size and checksum before decoding.
The optional snapshot cache shares verified full parts, without sharing decoded results or
using unchecked ranges. Manifest statistics are not used for pruning. Encoded-part
limits still apply. Async scans preserve deadlines,
cancellation, demand-driven output and per-batch byte checks. Watches do not accept filters.

Python snapshot streams expose `identity` on both synchronous and async scans. It includes
the configured `ManifestTable` source token, root, namespace ID, table ID, generation,
manifest checksum, request and output limits. Equal requests using the same filesystem
instance and publication compare equal. Synchronous snapshots and local async snapshots
reuse the `ManifestTable` filesystem. Each async S3 snapshot creates its own client and
source token, since its resolved credentials may differ. New source instances, generations,
replacement tables or different requests compare differently. Identity remains available
after close and does not enable sharing by itself. Other synchronous sources may leave
`DecodedBatchStream.identity` as `None`.

Rust `Snapshot::scan_identity(source_identity, &request, stream_options)` constructs the
same key using a source token supplied by the caller. `ScanIdentity::for_request(source, path, snapshot, &request, options, backend_options)` tags structured filter semantics as
`fsspec-data/1`. Object keys are canonicalized, but array order remains significant. Existing
`ScanIdentity::new` retains its provider-defined filter contract.

### `ReadLimits` and errors

Defaults are 8 MiB for `max_manifest_bytes`, 64 MiB for `max_part_bytes`, and 256 for
`max_manifest_reads`. All must be positive. Manifest reads cannot exceed the version-one
8 MiB format limit, and `max_part_bytes` must be less than `usize::MAX`. The request budget
includes parent reads and missing-key probes.

Reads consume at most the applicable encoded byte limit plus one byte to detect excess
input. These limits do not bound backend prefetching, parsed metadata memory, transport
request duration, or process-wide memory. Part limits are checked against declared size
before opening the part.

Methods return `fsspec_rs::OperationError`. Missing selected generations return `NotFound`.
Malformed metadata, invalid transitions, observed missing parents, missing referenced
parts, and part size/checksum mismatches return `Corrupt`. Unsupported format versions or
encodings return `NotSupported`. Invalid limits, oversized documents, parts exceeding the
configured limit, and invalid part indices return `Invalid`. Exhausting the discovery
request budget returns `Timeout`. Reader-generated errors have `retry_safe = false`.
Permission and transport failures propagate and never count as missing generations.

## Rust Parquet part writer

`fsspec_data::parts::ParquetPartWriter` encodes Arrow batches into complete Parquet files.
`new(schema, limits, consume)` accepts a nonempty Arrow schema, `PartLimits`, and a
synchronous `FnMut(EncodedPart) -> Result<()>` consumer. Completed parts are passed to the
consumer in row order without copying their bytes. The writer keeps one unfinished part
and no queue of completed parts.

`EncodedPart` contains `bytes: Vec<u8>`, `num_rows: u64`, and `sha256: Checksum`. Each part
has one row group and preserves the input schema, including metadata. Encoding uses
Parquet's default compression and dictionary settings.

### Operations

- `write_batch(&RecordBatch)` accepts a batch with exactly the configured schema. It checks
  input allocation size before encoding, processes at most 1,024 rows between encoder
  memory checks, and emits parts when their estimated encoded size reaches the target or
  encoder memory reaches half the remaining budget. Empty batches emit no parts.
- `flush()` emits the current part and leaves the encoder open. Repeated flushes without
  new rows emit no files.
- `finish(self)` emits remaining rows and closes the encoder.
- `abort(self)` and dropping the writer discard the unfinished part. Neither calls the
  consumer for that part.

These operations do not publish manifests, write storage objects, or mark a table complete.
The consumer is responsible for staging and cleanup. Previously emitted parts remain its responsibility,
including when a later batch or consumer call fails. A batch can span multiple parts, so its
emission is not atomic.

### `PartLimits`

`target_part_bytes` defaults to 8 MiB. It is a rotation goal before footer overhead, not
an exact file size. A row slice can exceed the target. Memory pressure can produce smaller
parts. `memory_limit` defaults to 64 MiB. Configuration requires
`0 < target_part_bytes < memory_limit`.

The accounting budget combines the current input arrays' reported allocation sizes,
encoded output capacity, and `ArrowWriter::memory_size()`. Input accounting includes
backing buffer capacity retained by slices, so shared buffers may be counted more than once.
Input batches are not retained between calls. A previously buffered part may be emitted
before the next input is encoded to make room within the budget.

Output growth is capped at the budget remaining after charging input and the reported
encoder estimate. The pre-flush estimate remains charged while writing the final pages
and footer. Exceeding the output limit fails without passing a partial file to the
consumer. Consumers that retain parts must enforce their own limits.

Parquet reports estimated encoder memory after allocation. Internal allocations can
exceed the budget before a check, and its estimate does not cover all schema, footer,
I/O-buffer, and temporary allocations. This API therefore limits input/output buffers
and checks estimated encoder usage. It does not guarantee a hard total-memory or RSS
limit. It does not retry failed encoding with smaller row slices.

### Errors

Schema mismatches return `InterchangeError::InputSchema`. Configuration, input limits,
encoder-budget checks, and Parquet encoding failures return an `OperationError` with
kind `Invalid` and `retry_safe = false`. Consumer errors propagate unchanged.

Schema and input-limit errors leave previously buffered rows intact. An error after
encoding starts, including a consumer or footer failure, drops the current part and
permanently fails the writer. Subsequent writes, flushes, and finish return `Invalid`.
The caller must discard the unpublished attempt's staged parts before replaying it.

## Rust file data sink

`fsspec_data::sink::FileDataSink` stages immutable Parquet parts and publishes version-one
manifests. Each writer handles one partition. Python exposes the writer through
`ManifestTable.open_writer`.

### Opening a writer

`FileDataSink::open(fs, root, mode, schema, options)` accepts a `SharedFileSystem`, partition
root, `WriteMode`, Arrow schema, and `SinkOptions`.

- `Create` requires an unused or tombstoned path and starts a new table identity at position
  zero. Recreation advances the existing generation sequence.
- `Append` requires an incomplete table with the `rows` progress unit. The requested
  input schema must satisfy the writer policy against the stored schema.
- `Replace` requires an existing table and starts a new table identity at position zero.
  The previous table remains visible until publication succeeds.

`SinkOptions.schema_policy` controls how manifest writers convert incoming batches.
Create and replace take the target schema from `open_writer`. Append takes it from the
published table. In all modes the writer reports the target schema.

| Policy       | Accepted input                                                                              |
| ------------ | ------------------------------------------------------------------------------------------- |
| `exact`      | Identical Arrow schema, including metadata (default).                                       |
| `projection` | Columns selected and reordered by name, with matching types. Extra columns are dropped.     |
| `compatible` | Same names and order, with safe casts such as Int32 to Int64.                               |
| `coerce`     | Same names and order, with supported conversions including lossy casts and checked parsing. |

The policies follow the interchange planner's nullability rules. An input or converted
batch that exceeds the writer's memory limit is rejected before acceptance. Large casts
run in slices. Arrow conversion and concatenation can allocate temporary buffers.

`SinkOptions.parts` configures the Parquet encoder's `PartLimits`.
`max_manifest_bytes` defaults to 8 MiB and cannot exceed the manifest format limit.
`max_history_reads` defaults to 256 and bounds the generations examined for one retry-key
lookup. Validating a generation may also read its parent and generation zero.
`partition_values` defaults to an empty map and must match an existing partition.
All limits must be positive, the target part size must be below the part memory limit,
and the part memory limit must be less than `usize::MAX`.

Supported columns are Boolean, signed/unsigned integers, Float32/Float64, Utf8/LargeUtf8,
Binary/LargeBinary, Date32/Date64, Timestamp, valid Time32/Time64 units, Duration, and
Decimal128. List, LargeList, nonempty Struct, and Map can contain these types and each
other up to 32 levels deep (including a map's entries struct). This keeps the schema
within the manifest reader's JSON nesting limit. Map entries must be non-null key/value
structs with a required key. Other types
return `NotSupported`. Schema changes require replacement.

The source must advertise `io_capabilities().write_missing`. Correct publication also
requires atomic, durable create-if-absent, immutable objects, and consistent reads of
missing keys. The flag does not certify deployment guarantees. Local integration and
fault-injection tests do not certify AWS S3, on-premises S3, NFS, or power-loss behavior.

### Batches and positions

`write_batch(expected_position, key, batch)` returns a `BatchReceipt`. Keys contain 1–256
UTF-8 bytes. Batches must be nonempty. The writer fingerprints the converted values
and target schema, so equivalent inputs return the same receipt when replayed.

Pending and published receipts are checked before comparing positions. The same key,
position, and logical content return the original receipt without writing again. A changed
request with the same key returns `Conflict`. A new key ahead of accepted progress returns
`Gap`, and one behind it returns `Conflict`. Keys belong to one table identity and remain
available through its retained manifest history.

`position()` reports accepted progress, which includes unpublished rows. Only a successful
`PublicationReceipt` authorizes checkpointing upstream progress. The receipt includes the
published generation and identity in `recovery`, the manifest `sha256`, `progress`,
`num_rows`, `complete`, and an optional `marker_error`.

Metadata capacity is checked before accepting a new receipt, reserving 1 KiB per possible
new part (one per encoder row slice, plus one previously buffered part). Reservations are
conservative and can reject a batch whose actual encoding would use less metadata.
Schema, position, key, input-limit, history-read, and metadata-preflight errors leave
pending work unchanged. Encoding or staging failure makes the writer unusable, and the caller
must replay the unpublished attempt with a new writer.

### Publication and close

- `flush()` finishes and stages parts without making them visible.
- `commit()` publishes pending rows with `complete = false`, then allocates the next attempt
  and leaves the writer open. An empty commit on an existing instance returns its last
  receipt without a new generation. Initial empty Create/Replace publishes an empty table.
- `finish()` publishes with `complete = true` and closes the writer. Repeating a resolved
  finish returns its receipt.
- `abort()` and `close()` discard pending encoder state and close the writer. Earlier
  commits remain visible. Both return `UnknownOutcome` while publication is unresolved.
- Drop performs no publication or deletion. A previously submitted request may still
  complete after the writer is dropped.

Parts use `parts/<generation>/<publication_id>/<part_number>.parquet` keys. Creation is
conditional and followed by an exact-byte read check. A manifest is submitted only after
the parts and immutable attempt descriptor are stored and verified. Competing writers
use the same generation key, and a writer that loses to a different valid manifest returns
`Conflict`.

After a complete manifest is published, the sink writes that generation's `_SUCCESS`.
Marker failure is returned separately as `PublicationReceipt.marker_error` because publication
has already succeeded. There is no mutable root `_SUCCESS` marker.

### Recovery

`recovery_token()` returns a serializable `RecoveryToken` containing the partition root,
namespace, table identity, target generation, and publication ID. The caller must persist
it with the source configuration before commit/finish, and persist the newly allocated
token before the next publication. Tokens contain no credentials.

`resolve(action)` resumes an unresolved live writer. After restart,
`recover(fs, &token, &options, action)` uses the same source and credential context.
`RecoveryAction::Observe` checks the target without resubmitting it.
`RecoveryAction::Retry` may submit only the original bytes to the original key using
create-if-absent. Both attempt `_SUCCESS` repair after observing a completed publication.
Standalone recovery returns a publication receipt, and further writes require reopening.

The immutable descriptor at `parts/<generation>/<publication_id>/candidate` contains the
ASCII header `fsspec-data/candidate/1` followed by a newline, the 64-character lowercase
SHA-256 and another newline, then the exact manifest JSON bytes. Recovery checks the hash,
identity, parent, and newly staged parts before resubmission. It checks for a different
winner before loading a possibly collected losing descriptor.

Missing data after an ambiguous publication request returns `UnknownOutcome`, since a
request can complete later. The writer freezes its candidate and rejects new batches,
commit/finish, and abort until resolved. An ambiguous descriptor write submits no manifest
and fails the writer. That writer can close safely. Its persisted descriptor, if it later
appears, can only publish through an explicit recovery retry.

### Fingerprint version one

Batch fingerprints hash logical values with SHA-256 before Parquet encoding. The byte
protocol starts with `fsspec-data/batch/1` and a NUL byte, then the expected position,
length-prefixed UTF-8 `rows`, row count, and column count. Integers used as counts, lengths,
and positions are unsigned 64-bit little-endian.

Schema metadata comes next, followed by each field in schema order: length-prefixed UTF-8
name, length-prefixed Arrow 60 serde JSON scalar type (compact JSON with UTF-8 strings),
one nullability byte, and field metadata. Metadata is a count followed by key/value
UTF-8 byte strings sorted by key, each with a length prefix.

Values follow column by column, in row order. Each has a validity byte: zero for null,
one for valid. Nulls have no payload. Booleans use one byte, and numeric, temporal, decimal,
and floating-point values use their native-width little-endian representation. Floating
point retains signed zero and NaN payload bits. Strings and binary values use a 64-bit
length followed by their bytes. Array offsets, unused null storage, and buffer padding
are excluded. Rust and independent Python reference code check shared fixtures in
`rust/tests/fixtures/batch_fingerprints.json`.

### Fingerprints for nested batches

Schemas containing a List, LargeList, Struct or Map use the prefix `fsspec-data/batch/2`
followed by NUL. Scalar-only schemas keep version one, including when a writer reopens
a table and retries a previously acknowledged batch.

Version two keeps the field and value order above. For a nested field, its type begins
with the length-prefixed UTF-8 name `List`, `LargeList`, `Struct` or `Map` (without JSON
quotes). Lists then encode their child field. Structs encode the field count followed by
each child field in schema order. Maps encode one byte for the Arrow sorted-keys flag
(0 or 1), then the entries field. Child fields use the same encoding recursively,
including names, nullability and metadata.

A valid list or map value encodes its element count followed by each element, including
its validity byte. A map element is a key/value struct. Map order and duplicate keys
are significant. A valid struct encodes its child values in schema order. A null parent
ends at its validity byte. An empty collection includes a zero count.

### Limits and retained objects

Part encoding retains the estimated-memory limitation documented for `ParquetPartWriter`.
Manifest and descriptor reads are bounded individually. Storage adapters may allocate
additional upload/readback buffers, and this API does not impose a hard total-memory limit
across the encoder, metadata copies, and backend. Historical receipt searches have a
read budget and no process-global cache.

Abort, failure, and recovery never delete parts or descriptors. Published history remains
readable. Reclaiming orphan attempts requires a separate collector that proves their
publication slots are permanently occupied and observes retention. Generic automatic
retries are disabled for sink-generated errors (`retry_safe = false`).

## Rust asynchronous Parquet scans

`ParquetCodec::decode_async(file, selection, options, cancellation).await` returns an
`AsyncDecodedStream` implementing `futures::Stream<Item = Result<RecordBatch>>`. This is a
Rust API. Python callers use the async APIs below.

The method takes ownership of a seekable `fsspec_rs::AsyncFsFile`. It supports the core
async handles and C ABI handles wrapped by `fsspec_sys`. The provider must preserve a
consistent object across reads. Native fsspec-rs S3 handles pin the ETag and size.
An object replacement returns the provider's structured conflict error.

`ScanSelection` selects top-level columns, including requested order and duplicates,
and a source row offset. `AsyncScanOptions::stream` supplies batch size, output row limit,
and cumulative output byte limit. Selection skips unneeded row groups and column chunks.
Schema metadata is preserved, including for an empty column selection.

`ParquetCodec::decode_async_request(file, request, options, cancellation).await` accepts
`ScanRequest` by value. It uses the same row-group/page pruning and predicate-first
decoding as synchronous scans, then applies matching-row offset, projection and limits.
Filter-only columns are fetched but excluded from output. Input range limits include
these columns, while output byte limits apply after filtering and projection.
Cancellation and deadlines are checked while skipping batches with no matches.

Additional `AsyncScanOptions` fields:

| Field             | Default | Meaning                                                                                                                                                     |
| ----------------- | ------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `max_range_bytes` | 64 MiB  | Aggregate compressed ranges per fetch, including footer and page indexes; checked before allocation or I/O. Larger requests fail with `RangeLimitExceeded`. |
| `max_batch_bytes` | 64 MiB  | Maximum projected output batch; checked after decoding with Arrow's `get_array_memory_size`. Larger batches fail with `ByteLimitExceeded`.                  |
| `read_chunk_size` | 1 MiB   | Maximum individual file read. Must fit the provider's read limit and byte budget. Native S3 reserves twice this amount for result and staging buffers.      |
| `deadline`        | `None`  | Absolute `std::time::Instant` covering metadata loading, reads, decoding and idle time between consumer polls. Expiry returns `StreamDeadlineExceeded`.     |

Each scan uses one worker thread for Parquet metadata parsing and batch decoding. File I/O
uses the provider's async implementation and runtime. The caller needs no Tokio runtime.
One consumer request produces at most one batch, and the worker does not prefetch another
batch while the consumer is idle. Separate scans do not share reads or buffers.

Compressed row-group data, parsed metadata, a temporary file-read buffer and a decoded
batch can coexist. These limits are not a total memory cap. Parquet's internal allocations,
provider transport allocations, and batches retained by callers are outside these limits.
The batch limit detects excessive output after allocation but does not prevent it.

`CancellationToken::cancel()` wakes pending reads and idle scans. Cancellation drops the
pending I/O future and returns `StreamCancelled`. Decoding already running on the worker
finishes its current poll before the cancellation or deadline is observed. No subsequent
batch is delivered after cancellation is observed.

EOF, errors, cancellation and dropping the stream close the owned file. Dropping the
initialization future also requests cleanup. `stream.close().await` cancels the scan and
waits for provider cleanup, including after EOF or a scan error. Cleanup is not cut short
by the scan deadline and can wait for the provider. Normal EOF waits for cleanup and
reports a close error. An earlier scan error takes precedence during iteration.

## Python asynchronous Parquet scans

`await scan_parquet_async(url, **options)` returns an `AsyncDecodedBatchStream` with an
Arrow `schema` and async iteration yielding `pyarrow.RecordBatch` values. This API reads
`s3://bucket/key` and `s3-rs://bucket/key` through native fsspec-rs handles by default.
Passing `fs=` uses that configured Python filesystem's `open_async` instead.

`await source.scan_async(path, **options)` provides the same selection, limits and stream
contract on `DataSource`. The base implementation raises `NotImplementedError`.
`FileDataSource` supports Parquet paths through its filesystem's `open_async` and does not
call synchronous `describe`, `info` or `open`. Other source implementations can override
`scan_async` to resolve their own table paths.

`request=ScanRequest(...)` supplies a structured filter, output columns and matching-row
offset. It cannot be combined with `columns` or a nonzero `row_offset`, and mixing them
raises `ValueError` before storage is opened. `request` must be a `ScanRequest` instance.
Output limits and execution budgets remain separate keyword arguments. `S3ParquetSource`,
`FileDataSource` and `SinkDataSource` forward the request to their async scan implementation.

Options:

| Parameter         | Default | Meaning                                                                                                                                                                                          |
| ----------------- | ------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `fs`              | `None`  | Configured filesystem with an async `open_async(path, mode="rb")`. Mutually exclusive with `storage_options`; supplied by `FileDataSource`.                                                      |
| `storage_options` | `None`  | Flat fsspec-rs S3 options, such as `anon`, `region`, `endpoint_url`, `key`, `secret` and `token`. Values are strings, booleans or numbers. Environment and credential defaults follow fsspec-rs. |
| `columns`         | `None`  | Top-level column names in output order. Duplicates and an empty selection are supported.                                                                                                         |
| `row_offset`      | `0`     | Source rows to skip before applying output limits.                                                                                                                                               |
| `batch_size`      | `1024`  | Maximum rows per batch. Must be positive.                                                                                                                                                        |
| `row_limit`       | `None`  | Maximum output rows. Zero produces no batches.                                                                                                                                                   |
| `byte_limit`      | `None`  | Cumulative Arrow batch memory limit after selection.                                                                                                                                             |
| `max_range_bytes` | 64 MiB  | Aggregate compressed row-group or footer range limit, checked before allocation.                                                                                                                 |
| `max_batch_bytes` | 64 MiB  | Single projected batch limit, checked after decoding.                                                                                                                                            |
| `read_chunk_size` | 1 MiB   | Maximum individual file read; positive and at most 8 MiB.                                                                                                                                        |
| `deadline`        | `None`  | Absolute deadline in `asyncio.get_running_loop().time()` units. Includes opening the file, metadata, reads, decoding and idle consumer time.                                                     |

Buffer accounting and decoder allocation limits follow the
[Rust async scan contract](#rust-asynchronous-parquet-scans). Each one-shot native S3 scan has its own
filesystem, file and I/O context. The native context uses the fsspec-rs defaults of 64
operations, 64 MiB of buffered I/O and an 8 MiB maximum read. S3 reserves both output and
staging capacity. Decode work runs on the Rust scan worker. PyO3 connects Rust futures to
the calling asyncio loop, without using Python executor threads for waits.

With `fs=`, the scan owns the opened file and leaves the filesystem open. The file must
provide a cached nonnegative integer `size`, awaitable `read(n)` returning at most `n`
bytes, `seek(offset, 0)`, and awaitable `aclose()` or `close()`. Seeking may be asynchronous
or update a cached cursor synchronously without I/O. Calls run on the opening task's
asyncio loop with its captured context variables. Pending calls are canceled and awaited
before closing the file. The opener is responsible for cleaning up partially opened files
if opening fails or is canceled. Providers must preserve the file's size and contents
throughout a scan, using immutable objects or version checks. Provider caches and internal
allocations are outside the scan's buffer limits. There is no synchronous I/O fallback.

`AsyncDecodedBatchStream` supports `async for`, `async with`, and `await stream.aclose()`.
It permits one pending batch request. Overlapping `__anext__` calls raise `RuntimeError`.
The producer does not prefetch another batch while the consumer is idle. Breaking out of
`async for` requires `aclose()` or an enclosing `async with` to wait for cleanup.

EOF and scan errors close the stream. Task cancellation during opening or iteration
cancels native work and raises `asyncio.CancelledError`. `aclose()` cancels pending work,
waits for owned resources to close and is safe to repeat. Cleanup continues if its
awaiter is canceled, and another `aclose()` waits for that same cleanup. Cleanup is not cut
short by the scan deadline. Dropping the stream requests native cancellation without
waiting for cleanup.

Deadlines raise `TimeoutError`, and buffer limit failures raise `ValueError`. Storage errors
use standard Python exceptions, including `FileNotFoundError`, `PermissionError`,
`ConnectionError`, `TimeoutError` and `OSError`. Storage exceptions retain fsspec-rs's
`kind` string and `retry_safe` flag. Object replacement raises `OSError` with
`kind == "conflict"`. Python provider exceptions preserve their original type and attributes.
A consumer exception takes precedence over cleanup errors during
context-manager exit.

## Configured S3 Parquet sources

`S3ParquetSource(bucket, storage_options=None, cache_bytes=64 * 1024 * 1024)` holds one native S3 client, I/O context
and opaque source token. Options follow `scan_parquet_async`. Configuration is read when
the source is constructed, so mutating the input mapping or environment does not rebuild its
client. Create a new source when changing configuration or effective authorization.

`await source.scan_async(path, **options)` implements the `DataSource` async scan contract
for Parquet. Other data-source operations are unsupported. Paths may be object keys or
`s3://`/`s3-rs://` URLs in the configured bucket. A bucket prefix in a key remains part of
that key. Selection, limits and deadlines match `scan_parquet_async`. Each scan has its own
file and cancellation state. Native admission and I/O byte budgets are shared by the
source's context, while decoder limits apply per scan.

Use the source within one asyncio loop. It supports `async with` and `await source.aclose()`.
Closing cancels and drains its pending opens and scans, clears shared ranges, then closes the client and context.
Repeated close waits for the same cleanup, including after cancellation of a close waiter.
New scans on a closed source raise `RuntimeError`. Closing or canceling a single scan
leaves the source and other scans usable.

Native S3 streams expose a read-only `identity: ScanIdentity`. It includes the source token,
the opened handle's normalized object key, pinned ETag and size, actual columns/row offset,
batch/row/byte limits, the structured filter and its semantic version, and Parquet codec. Metadata comes from the opened handle without
another network request. Network reads continue to check ETag and size, and identity does not replace
those checks or claim S3 version-ID pinning. Resume positions remain null. Deadlines and
execution buffer limits remain per scan. Different filters have distinct logical identities,
while overlapping raw byte ranges may still be shared safely.

Matching requests on one configured source compare equal. Separate source instances and
one-shot helper calls have distinct source tokens, even with identical options. Identity
remains available after stream close. Python file providers return `identity is None`.

### Shared ranges and memory limits

Configured sources share raw byte ranges by normalized object key, pinned ETag and size
within that source's credential context. Different selections may reuse the same raw bytes,
but their decoders, output ordering, limits and logical identities remain independent. Every
new scan opens its own handle and performs HEAD, including when its data is cached.
Separate sources never share ranges. One-shot helpers and Python file providers use their
existing independent reads.

`cache_bytes` bounds the combined reservations for pending fetches and retained shared
data. Zero disables sharing and caching. Completed, unused ranges are evicted in least
recently used order. Reads wait for capacity when entries are in use. Logical reads larger
than the budget are split. Entry count is capped at 1024, with at most eight active fetches.
The native I/O context separately budgets output/staging buffers. Per-consumer copies,
decoder allocations, metadata and transport internals are outside `cache_bytes`, so it is
not a process memory limit.

A 1 ms dispatch window lets pending overlapping or adjacent ranges combine without reading
gaps. Combined fetches are at most 8 MiB and must fit the shared budget. Once a fetch has
started, later requests reuse the covered portion and fetch only missing segments. Each
consumer still receives at most its `read_chunk_size` per file read. Coalescing can add
latency for a cold, low-latency workload. Setting `cache_bytes=0` gives a baseline for comparison.

Cancellation or a deadline removes only that consumer. The last consumer cancels an
unfinished fetch and waits for its cleanup. Other consumers can continue using a fetch
started with the canceled scan's handle. Failed reads are not retained for subsequent
reuse. Source shutdown drains pending work and releases cached data. Cached bytes remain
part of the originally opened snapshot. Cache misses use its conditional handle, so data
from a replacement cannot be mixed into that snapshot.

## Scan identity

Rust and Python export `SourceIdentity` and `ScanIdentity`. They are immutable equality
and hash keys for resolved scan requests. These types do not execute scans, cache results,
or share reads. Native S3 scans construct them from the opened handle as described above.
Other providers require explicit integration.

`SourceIdentity::new()` in Rust, or `SourceIdentity()` in Python, creates an opaque token
for one source configuration and credential context. Retain the token for requests in that
context. A different configuration, tenant, credential set or effective authorization
requires a new token, even when it uses the same filesystem object. Tokens contain no
credentials and have no serialization contract. They are intended for in-process use.

Python construction:

```python
from fsspec_data import ScanIdentity, SourceIdentity

source = SourceIdentity()
identity = ScanIdentity(
    source,
    "orders",
    snapshot={"namespace_id": "warehouse", "table_id": "orders-uuid", "generation": 7},
    columns=["order_id", "amount"],
    row_offset=100,
    row_limit=500,
)
```

The snapshot must describe the version actually pinned by the provider. Manifest snapshots
include namespace ID, table ID and generation, because a generation number alone cannot distinguish
replacement tables. Object snapshots can use a provider-checked version ID or ETag. The
constructor does not verify a snapshot against storage. A missing or null snapshot gives
each construction a distinct identity, so a mutable path cannot match an earlier request
by default. Copying or cloning an existing identity preserves it.

| Python parameter  | Default  | Identity meaning                                                                                                                  |
| ----------------- | -------- | --------------------------------------------------------------------------------------------------------------------------------- |
| `source`          | Required | Opaque source and credential scope.                                                                                               |
| `path`            | Required | Exact path; no protocol stripping, case folding or path normalization.                                                            |
| `snapshot`        | `None`   | Provider-defined JSON description of the pinned version. Null disables matching independently constructed requests.               |
| `columns`         | `None`   | Ordered column names, including duplicates. All columns (`None`) differs from no columns (`[]`).                                  |
| `row_offset`      | `0`      | Rows skipped before output limits.                                                                                                |
| `batch_size`      | `1024`   | Positive maximum rows per batch; affects batch boundaries.                                                                        |
| `row_limit`       | `None`   | Output row limit. Zero differs from no limit.                                                                                     |
| `byte_limit`      | `None`   | Cumulative output byte limit.                                                                                                     |
| `filter`          | `None`   | Provider-defined JSON predicate; compared without interpretation or execution.                                                    |
| `start_position`  | `None`   | Provider-defined JSON resume position, including its source/version context where applicable.                                     |
| `backend_options` | `None`   | Additional result-affecting settings, including schema and codec options. Credentials belong to the source scope, not this value. |

JSON object key order is ignored recursively. Arrays, column order, duplicates, strings and
JSON types remain significant. Filters are not rewritten for semantic equivalence.
Order-sensitive settings, such as schema field order, must be represented as arrays.
Python accepts JSON scalars, lists and dictionaries with string keys. Integers must fit signed or
unsigned 64 bits and floats must be finite. Other inputs are rejected without coercion.
Inputs are copied, so later mutation cannot change an identity already used as a key.

Rust construction uses `ScanIdentity::new(source, path, snapshot, selection, options, filter, start_position, backend_options)`: `selection` is `ScanSelection`, `options` is
`StreamOptions`, and the snapshot, filter, position and backend options are `serde_json::Value`.
Rust and Python use the same comparison implementation. Debug/repr output omits request
contents, including paths and predicate values. Hash values are not persistent IDs.

Cancellation, deadlines and execution buffer limits remain per consumer. Equal logical
identities do not authorize sharing cancellation state, bypassing a consumer's limits,
or skipping authorization and version checks. These execution rules must be enforced
separately by any future read-sharing implementation.

## Document renderers

`DataViewFileSystem(renderers=registry)` uses a local `ViewRendererRegistry` for
metadata, schema, and index forms. Omit `renderers` to use `DEFAULT_VIEW_RENDERERS`.
Registered forms extend the default forms above, and table forms use `CodecRegistry`.
See the [renderer reference](view-renderers.md) for callbacks and entry points.

## Registered-source async scans

`await source.scan_async(path, request=..., batch_size=1024, row_limit=None, byte_limit=None, max_batch_bytes=67108864, deadline=None)` returns an
`AsyncDecodedBatchStream`. Selection also accepts `columns` and `row_offset`,
subject to the existing restrictions on combining them with `request`.
`deadline` uses the caller's asyncio loop time. `aclose()` and the async context
manager cancel pending reads and wait for cleanup. A stream requests one batch at
a time, and concurrent `anext` calls fail. Canceling one stream does not cancel others.

The base `DataSource` implementation runs synchronous scans on managed blocking
workers. An override can return an async iterator with `schema` and `aclose`.
Python providers used through Rust or the C registry register on their running
asyncio loop, or expose that loop as `asyncio_loop`. Their async methods and cleanup
run on that loop. The loop must remain running until its scans close. Synchronous
providers do not need an asyncio loop in their registration context.

Rust adds `DataSource::scan_async(self: Arc<Self>, path, request, SourceScanOptions, CancellationToken)`. It returns an `AsyncSourceStream`, with
`schema`, `next().await`, and `close().await`. The default uses the synchronous
`scan_request` implementation on the fsspec-rs managed runtime's blocking pool.
Providers can construct a stream from an `AsyncBatchReader` whose `next` and
`close` methods return executor-independent boxed futures. Dropping a read future
terminates delivery, and `close` must drain outstanding provider work. Reader destruction
must initiate cleanup without blocking.

`SourceScanOptions` contains `stream: StreamOptions`, `max_batch_bytes` and an
optional `Instant` deadline. Providers apply the complete request before limits.
Returned batches must preserve the opening schema and fit `batch_size` and
`max_batch_bytes`. The latter checks Arrow memory after allocation and excludes
provider allocations and batches retained by the consumer. No batches are prefetched.
A legacy callback cannot be interrupted, so draining close can wait for that call.
The C operations and ownership rules are in the [registry reference](data-registry-c-abi.md#asynchronous-source-scans).
