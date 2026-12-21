# Arrays and Zarr sources

## Array contract

`ArrayInfo` describes a dense, row-major array with named `dimensions`, `shape`,
`dtype`, optional per-dimension `coordinates`, and optional `chunk_shape`.
Dimensions must have unique, nonempty names. Coordinates contain one string,
boolean, or finite numeric value per index of their dimension. A scalar has shape
`[]` and one value. A shape containing zero has no values.

`ArrayBlock` contains an `ArrayInfo` and a flat Arrow array. Supported dtypes are
`bool`, signed and unsigned integers of 8, 16, 32, and 64 bits, `float32`, and
`float64`. Null values, complex numbers, timestamps, and string-valued arrays
are unsupported.

Rust sources expose `Facet::Array`, `array_info(path)`, and
`read_array(path, selection, options)`. Python sources expose `Facet.ARRAY` and
the same methods. Existing sources inherit an unsupported-facet error.
`SinkDataSource` forwards the array methods to its wrapped source.

## Selection and limits

Selections map dimension names to one of these JSON objects:

| Selection                                              | Meaning                                              |
| ------------------------------------------------------ | ---------------------------------------------------- |
| `{"kind": "all"}`                                      | All indices. Also the default for omitted dimensions |
| `{"kind": "range", "start": 0, "stop": 10, "step": 2}` | Half-open range with a positive step                 |
| `{"kind": "indices", "indices": [3, 1, 3]}`            | Indices in requested order, including duplicates     |
| `{"kind": "coordinates", "values": [100, 200]}`        | Exact coordinate matches in requested order          |

Selection preserves rank. A single selected index produces a dimension of size
one. Unknown dimensions, negative indices, out-of-bounds indices, zero or negative
steps, missing labels, and ambiguous duplicate coordinate labels are errors.
Python also accepts slices, integers, and lists of indices. Coordinate values
use exact JSON scalar equality, without implicit string or numeric coercion.

`ArrayReadOptions` defaults to `max_elements=16777216` and `max_bytes=67108864`.
Both must be positive. Limits apply to the selected output, counting boolean
values as one byte. Zarr additionally checks each encoded read and decoded chunk
against the byte limit. Coordinate reads use the same byte limit and the default
element limit, and metadata reads also use the byte limit. These limits do not bound
process memory: selection bookkeeping, Arrow buffers, metadata, and codec
allocations can require additional memory. These limits apply to both synchronous
and asynchronous reads.

## ZarrDataSource

`ZarrDataSource(source, root="")` reads a Zarr hierarchy through another source's
seekable raw files. `FileDataSource` supplies those files from an fsspec backend.
The Rust constructor takes `Arc<dyn DataSource>` and a root path. Array paths are
relative to this root, and `""` selects the root array or group. Dot path components
and backslashes are rejected.

```python
import fsspec
from fsspec_data import FileDataSource, ZarrDataSource

fs = fsspec.filesystem("s3")
source = ZarrDataSource(FileDataSource(fs), root="bucket/weather.zarr")
info = source.array_info("temperature")
block = source.read_array("temperature", {"time": slice(0, 24)})
values = block.to_numpy()
```

The native implementation uses `zarrs`, so the Python `zarr` package is not required
at runtime. It supports regular chunk grids in Zarr v3 and v3-compatible Zarr v2
metadata. Enabled codecs include bytes, Blosc, gzip, Zstandard, transpose, CRC32C,
and indexed sharding. Unsupported codecs and data types return errors.

Dimension names come from v3 `dimension_names`, v2 `_ARRAY_DIMENSIONS`, or generated
`dim_0`, `dim_1`, … names. A one-dimensional sibling array with the same name and length as a
dimension supplies its coordinate labels. Supported labels include numeric and
boolean values, Zarr v3 variable-length UTF-8 strings (`string`), and Zarr v2
strings encoded with `vlen-utf8`. The reader loads the labels before selecting
value chunks. String axes count toward the coordinate read byte limit.

Reads decode only chunks intersecting the selection, once per requested chunk.
Missing chunks produce the declared fill value. Boundary chunks retain their
stored chunk shape during decoding. Storage failures preserve their structured
error and retry flag. Invalid encoded chunks report corruption. Reads do not pin
a Zarr version or provide snapshot isolation against concurrent writes.

Groups expose `children` and `metadata`. String arrays expose their metadata. Numeric and boolean arrays expose `array`, `table`, and
`metadata`. Metadata returns Zarr attributes. Table scans materialize the array
within the default array limits before applying tabular scan operations. Column
filters on a table scan do not become array selections. For versioned local writes, see
[Append and watch measurements in Zarr](how-to-append-zarr.md).

## Asynchronous reads

`await source.read_array_async(path, selection, max_elements=..., max_bytes=..., deadline=...)`
returns an `ArrayBlock` with the same shape, order and limits as `read_array`.
The optional deadline uses the caller's asyncio loop clock. Expiration raises
`TimeoutError`. Canceling the awaiting task discards its result.

```python
block = await source.read_array_async("measurements", {"date": [2, 0], "field": slice(1, 4)})
```

Zarr runs seekable raw-file reads and chunk decoding on a managed blocking worker.
It checks cancellation between storage requests, while planning chunk selections,
and before returning the result. A blocking storage call already in progress can
finish after the Python awaiter returns. Open-ended Python slices use array metadata
to resolve the end of the axis.

Rust providers can override `DataSource::read_array_async`. The default runs a
synchronous provider on a managed worker. Python overrides receive the selection,
element and byte limits, and a deadline on their registration loop or explicit
`asyncio_loop`. Consumers can use the same source through the C registry.

## Arrow and NumPy conversion

`ArrayBlock.from_numpy` and `to_numpy` preserve shape and supported numeric dtype.
NumPy is an optional dependency, available through `fsspec-data[arrays]`.
`to_tensor` returns one Arrow record batch with one row containing an
`arrow.fixed_shape_tensor` extension. Its storage is a `FixedSizeList` of the
array's values, with shape and dimension names in extension metadata. Schema
metadata preserves coordinates. `from_tensor` rejects null tensors and nonidentity
permutations, so transposed tensors must first be made row-major.

`to_table` provides a wide tabular view: leading dimensions become rows and the
last dimension becomes columns named `__array_0`, `__array_1`, … . Scalars have
one row and one column. Zero-width arrays use an empty `__array_empty` byte
column. The `fsspec_data.array_table` schema metadata records layout version 1
and the array description. `from_table` validates this metadata and reconstructs
the array. Projection or filtering can invalidate this round trip.

`ArrayBlock.from_table(table, dimensions=["date", "asset"], value="value")`
pivots coordinate columns into a dense array. Each axis retains the coordinate
order of first appearance. The input must contain a complete Cartesian grid
with exactly one row per coordinate tuple. Missing or duplicate tuples are
errors, because no aggregation or fill is performed.

The [data registry C ABI](data-registry-c-abi.md#array-operations) transports the
same array description and Arrow tensor representation between providers.
