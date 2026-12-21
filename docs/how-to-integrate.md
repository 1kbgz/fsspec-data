# How to connect a batch producer or consumer

Use an Arrow schema and bounded record batches as the boundary between `fsspec-data` and an
integrating package. Keep discovery, query planning, and rendering in the packages responsible for them.

## Declare the format and schema contract

Map backend-native values to a `pyarrow.Schema`. Describe both sides of the conversion
before reading data:

```python
from fsspec_data import DEFAULT_REGISTRY, DataFormat, InterchangeRequest, SchemaPolicy

request = InterchangeRequest(
    provided_format=DataFormat.PARQUET,
    requested_format=DataFormat.ARROW,
    provided_schema=source_schema,
    requested_schema=consumer_schema,
    policy=SchemaPolicy.COMPATIBLE,
)
plan = request.plan()
```

Choose the narrowest schema policy in the [API reference](api.md) that accepts the required
conversion.

## Pass encoded data to a consumer lazily

Iterate the plan when the consumer accepts Arrow batches:

```python
stream = plan.iter_batches(encoded, batch_size=1_024, row_limit=10_000)
try:
    for batch in stream:
        consumer.accept(batch)
finally:
    stream.cancel()
```

Set `byte_limit` to reject decoded batches once their combined Arrow memory exceeds a budget. Cancel
the stream when the consumer stops early.

## Filter a source before applying limits

Use a structured request to select rows from a file or another `DataSource`:

```python
import fsspec
from fsspec_data import FileDataSource, ScanRequest

source = FileDataSource(fsspec.filesystem("file"))
request = ScanRequest(
    columns=["customer", "amount"],
    filter={
        "op": "and",
        "filters": [
            {"op": "compare", "column": "amount", "comparison": "ge", "value": 100},
            {"op": "in", "column": "status", "values": ["new", "ready"]},
        ],
    },
)
stream = source.scan("orders.parquet", request=request, batch_size=1024, row_limit=100)
try:
    for batch in stream:
        consumer.accept(batch)
finally:
    stream.cancel()
```

The limit counts only matching rows. The filter can use `status`, but it is omitted from
output because it is not in `columns`. Set `row_offset` on the request to skip matching rows. See the
[request reference](api.md#structured-scan-requests) for supported scalar types and
null behavior.

For a custom source, keep its existing scan methods: the inherited `scan_request`
validates the schema, requests required columns, and evaluates the filter locally.
Override `scan_request` only when the backend can preserve the complete request's
semantics. Apply residual predicates before any offset or limit. Skipping Parquet row
groups that cannot match is not enough to satisfy the filter.

## Split backend and local filtering

Use `FilterPlan` when implementing a source that can execute only part of a filter:

```python
from fsspec_data import FilterPlan

plan = FilterPlan(request.filter, backend.accepts_exact_filter)
backend_filter = plan.accepted
local_filter = plan.residual
```

Validate the original request against the source schema first. Send `backend_filter`
to the backend, and keep the columns needed by `local_filter` in the backend output. Apply the
local filter before the request's row offset, final projection and output limits.
Return `False` from `accepts_exact_filter` for an expression that can only narrow a read,
such as a Parquet statistics check. See the
[planning contract](api.md#filter-acceptance-and-residuals) for conjunction and disjunction rules.

## Produce encoded output

Call `convert` when the consumer requires one encoded byte buffer:

```python
encoded_arrow = plan.convert(encoded, batch_size=1_024)
```

`convert` buffers its encoded result. Use `iter_batches` for incremental scans, previews,
and database reads.

Write an encoded stream directly to a binary file when the consumer does not need one byte
buffer:

```python
with open("result.arrow", "wb") as output:
    DEFAULT_REGISTRY.get(DataFormat.ARROW).encode_batches_to(
        plan.iter_batches(encoded),
        output,
        schema=plan.requested_schema,
    )
```

For native resource conversions and entry-point registration, see
[How to convert Xarray and Zarr resources](how-to-convert-resources.md).
For the Rust codec boundary, see [How to integrate Rust batch streams](how-to-rust.md).

## Read S3 Parquet without blocking asyncio

Use `scan_parquet_async` when the consumer already runs in an asyncio loop. Await opening
the scan, then use its async context manager to close the file when iteration ends early:

```python
import asyncio

from fsspec_data import scan_parquet_async


async def consume():
    stream = await scan_parquet_async(
        "s3://bucket/orders.parquet",
        columns=["order_id", "amount"],
        batch_size=4096,
        deadline=asyncio.get_running_loop().time() + 30,
    )
    async with stream:
        async for batch in stream:
            print(batch.num_rows)


asyncio.run(consume())
```

For an S3-compatible endpoint, pass flat options such as
`storage_options={"endpoint_url": "http://minio:9000", "region": "us-east-1"}`.
Credentials are resolved from fsspec-rs options and environment defaults.

Cancel the consuming asyncio task to stop pending reads. If you manage the stream without
an async context manager, await `stream.aclose()` in a `finally` block. See the
[async scan reference](api.md#python-asynchronous-parquet-scans) for buffer limits, deadline
semantics and supported protocols.

## Scan through a configured async filesystem

Pass your existing filesystem to `FileDataSource` when it supports `open_async`. Call this
function from the loop used by that filesystem:

```python
from fsspec_data import FileDataSource


async def consume(fs, path):
    source = FileDataSource(fs)
    async with await source.scan_async(path, columns=["order_id", "amount"]) as stream:
        async for batch in stream:
            print(batch.num_rows)
```

Alternatively, call `await scan_parquet_async(path, fs=fs, columns=["order_id", "amount"])`.
Keep the filesystem open until its scans finish. The scan closes its own file and uses
the filesystem's existing credentials and configuration. Sync-only filesystems raise
`NotImplementedError`. Check the [file provider contract](api.md#python-asynchronous-parquet-scans)
when implementing an async filesystem.

## Reuse a native S3 source across scans

Keep a `S3ParquetSource` open when repeated scans should use the same client and credential
context. Read `stream.identity` to compare requests after the source has opened and pinned
the object:

```python
from fsspec_data import S3ParquetSource


async def consume():
    async with S3ParquetSource("bucket") as source:
        async with await source.scan_async("orders.parquet", columns=["order_id"]) as first:
            identity = first.identity
            async for batch in first:
                print(batch.num_rows)
        async with await source.scan_async("orders.parquet", columns=["order_id"]) as second:
            print(second.identity == identity)
```

The comparison is true when the pinned ETag/size and request are unchanged. Scans on
the same source share raw byte ranges but decode their results independently. Recreate
the source after changing credentials or effective permissions. See the [source reference](api.md#configured-s3-parquet-sources) for ownership,
shared I/O budgets and shutdown behavior.

Set `cache_bytes` on the source to bound pending and retained shared data:

```python
source = S3ParquetSource("bucket", cache_bytes=16 * 1024 * 1024)
```

Use `cache_bytes=0` to disable sharing and compare request counts. Install the `develop`
extra and run the local S3-compatible pytest-benchmark suite:

```bash
python -m pytest benchmarks --benchmark-json=benchmark.json
```

The four cases compare cold and warm scans with caching enabled and disabled. Each round
uses a fresh source, and warm-cache setup runs outside the timed region. The benchmark checks
row counts and checksums. HEAD/GET counts and transferred bytes for each measured round
are stored in `extra_info.requests_per_round` alongside standard pytest-benchmark timing
results, so benched can import the JSON. Local timing includes decoding, HTTP server and
coalescing overhead, so measure latency on your deployment.

## Filter an asynchronous scan

Pass a `ScanRequest` to use the same filtering order as a synchronous scan:

```python
from fsspec_data import ScanRequest, scan_parquet_async

request = ScanRequest(
    columns=["order_id"],
    row_offset=10,
    filter={"op": "compare", "column": "amount", "comparison": "ge", "value": 100},
)
async with await scan_parquet_async(
    "s3://warehouse/orders.parquet", request=request, row_limit=50
) as batches:
    async for batch in batches:
        consume(batch)
```

Put columns and offsets in the request, and pass output limits and execution budgets to
the scan call. The offset skips ten matching rows. Parquet scans fetch filter columns and
skip row groups and indexed pages whose statistics prove there are no matches.
They evaluate predicate columns before decoding output columns for matching rows. For
repeated scans with shared raw reads, pass the same request to a configured
`S3ParquetSource.scan_async`.
Use the async context manager to drain pending reads when stopping early.

### Filter timestamp and decimal columns

Use typed literals to preserve nanoseconds and decimal digits. Read the column types from
`source.schema(path)` so the timestamp timezone matches the decoded schema:

```python
from fsspec_data import ScanRequest

request = ScanRequest(
    columns=["order_id"],
    filter={
        "op": "and",
        "filters": [
            {
                "op": "compare",
                "column": "created_at",
                "comparison": "ge",
                "value": {"type": "timestamp", "value": 1796342400000000000, "unit": "ns", "timezone": "UTC"},
            },
            {"op": "compare", "column": "amount", "comparison": "ge", "value": {"type": "decimal", "value": "100.00"}},
        ],
    },
)
for batch in source.scan("orders.parquet", request=request):
    consume(batch)
```

This example requires a UTC timestamp column and a decimal `amount` column. Conversion to
the column's unit or scale must be exact. See the [typed literal rules](api.md#structured-scan-requests)
for supported types and validation.
