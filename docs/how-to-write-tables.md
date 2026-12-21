# How to write and read saved table versions

Use `ManifestTable` to publish Parquet batches and reopen a saved version. Install
`fsspec-data` and use a new local directory for this example. For S3, replace the path
with `s3://bucket/prefix` and pass `storage_options` to the constructor. The store must
provide atomic create-if-absent and consistent reads. Certifying a deployment is a
separate step from using this API.

## Publish batches

```python
import pyarrow as pa
from fsspec_data import ManifestTable

table = ManifestTable("events")
first = pa.record_batch({"value": [10, 20]})

with table.open_writer(first.schema) as writer:
    writer.write_batch(first, expected_position=0, key="request-1")

saved = table.snapshot()
assert saved.num_rows == 2
assert not saved.complete
```

A clean context exit commits the data and closes the writer. If the block raises an
exception, the writer aborts its unpublished work, but earlier commits remain visible.
When retrying a batch, reuse its request key and original expected position. The writer
acknowledges an identical retry without appending the batch twice.

## Append and finish

```python
from fsspec_data import SinkOptions

second = pa.record_batch({"value": pa.array([30], type=pa.int32())})
options = SinkOptions(schema_policy="compatible")
with table.open_writer(second.schema, mode="append", options=options) as writer:
    assert writer.schema == first.schema
    writer.write_batch(second, expected_position=2, key="request-2")
    receipt = writer.finish()

assert receipt.complete
assert receipt.progress == 3
```

The example widens the producer's Int32 column to the table's Int64 type. To accept
reordered columns with matching types, use `schema_policy="projection"`. A failed
conversion leaves the position and retry key available for a corrected batch.

Use `commit()` for intermediate checkpoints and `finish()` when the table is complete.
After a successful publication, save `PublicationReceipt.progress` as your checkpoint.
`writer.position` also counts unpublished rows, so it is not a durable checkpoint. A
complete table rejects appends. `mode="replace"` starts new table contents and keeps the
old saved versions.

## Read a saved version

```python
old = table.snapshot(saved.generation)
latest = table.snapshot()

old_rows = [batch.to_pydict() for batch in old.scan()]
new_rows = [batch.to_pydict() for batch in latest.scan(columns=["value"], row_offset=1)]

assert old_rows == [{"value": [10, 20]}]
assert sum(batch.num_rows for batch in latest.scan()) == 3
```

A snapshot stays pinned to its version when later publications arrive. A scan reads
only the parts listed in the manifest, one at a time, and verifies each checksum before
decoding. Set `max_part_bytes` when constructing the table to cap encoded part reads.
Use `batch_size`, `row_limit`, and `byte_limit` to bound scan output. These options do
not cap memory allocated by the decoder. To stop early, cancel the scan with
`stream.cancel()`.

## Watch appended rows and save a checkpoint

Read existing rows and wait for later commits with `watch()`. Save each position
after processing its batch:

```python
from pathlib import Path
from fsspec_data import WatchEnd, WatchPosition

checkpoint = Path("watch-position.json")
start = WatchPosition.from_json(checkpoint.read_text()) if checkpoint.exists() else None

with table.watch(start=start, columns=["value"], idle_timeout=30) as watcher:
    for item in watcher:
        print(item.batch.to_pydict())
        checkpoint.write_text(item.position.to_json())
    reason = watcher.end_reason

if reason == WatchEnd.REPLACED:
    print("Table replaced; start a new watch when ready to read the replacement.")
```

Reopen the same table and pass the saved position to resume after a restart. If duplicate
side effects are unacceptable, make processing and checkpoint storage durable together.
For an incomplete table, use an idle timeout or call `watcher.cancel()` from another thread
to stop waiting. See the [watch reference](manifest-tables.md#tablewatcher) for end reasons and limits.

## Recover an uncertain publication

Persist the current recovery token before each `commit()` or `finish()`. The token changes
after successful publication. The token does not contain credentials, so store it with the
table URL and the configuration needed to reopen that source.

```python
from pathlib import Path
from fsspec_data import RecoveryToken

pending = ManifestTable("recoverable-events")
writer = pending.open_writer(first.schema)
writer.write_batch(first, expected_position=0, key="request-1")
Path("pending.json").write_text(writer.recovery_token.to_json())
receipt = writer.commit()
writer.close()

# The same recovery call works after restarting the process.
token = RecoveryToken.from_json(Path("pending.json").read_text())
receipt = ManifestTable("recoverable-events").recover(token)
```

If `recover(token)` reports `error.kind == "unknown_outcome"`, the request may still complete.
Use `table.recover(token, retry=True)` to resubmit the exact saved candidate. If you changed the
default limits, pass the original `SinkOptions` as `options=`. With a live writer, use
`writer.resolve(retry=True)` so its in-memory state also advances. Retrying recovery does
not append rows again. If a competing writer published first, recovery raises `conflict`.

`finish()` may return a successful receipt with `marker_error` when the manifest was published
but `_SUCCESS` could not be written. The table is still complete, and `table.recover(receipt.recovery)`
retries the marker repair. See [manifest table reference](manifest-tables.md) for limits,
error attributes, and recovery behavior.

## Delete a table and keep its saved versions

For an existing table at `archived-events`, pass the generation you intend to retire.
A successful deletion publishes a tombstone, after which readers looking up the current
table receive `FileNotFoundError`.
Readers pinned to an earlier generation can finish their scans.

```python
archive = ManifestTable("archived-events")
to_retire = archive.snapshot()
archive.delete(expected_generation=to_retire.generation)
old = archive.snapshot(to_retire.generation)
assert old.num_rows == to_retire.num_rows
```

If a writer commits first, inspect the new generation before deciding whether
to delete it. If the publication outcome is unknown, pass the error's
`recovery_token` to `archive.recover`. To reuse the path, open a writer with
`mode="create"` and the original partition values. The new table starts at row
zero and continues the generation sequence.

## Remove files left by failed writes

Create one collector and keep it between scheduled sweeps. Choose how long to keep
failed-write files before deleting them. This example uses one day:

```python
collector = table.orphan_collector(retention_seconds=24 * 60 * 60)
report = collector.collect()
print(report.pending, report.eligible)

# Reuse the same collector on later scheduled runs.
# After retention, inspect eligible keys before enabling deletion.
report = collector.collect(dry_run=False)
print(report.deleted)
```

The first sweep starts the retention clock for each orphan found. Dry runs track
retention but delete nothing, and recreating the collector restarts the clock. Keep using the same table
path and storage configuration, and reserve its namespace for table writers.

Only files targeting an already published generation can be removed. If a failed writer
was targeting the next generation, its files wait until another writer publishes that
generation. Cleanup never publishes a generation itself. Saved versions, their parts,
and winning recovery descriptors remain available, including versions before replacement.

If validation or listing fails, correct the reported error and repeat the sweep. A deletion
failure can remove some eligible files and leave others. Repeating the sweep is safe and
restarts retention for the remaining files. See [cleanup limits](manifest-tables.md#orphancollector)
when a table exceeds the default history or entry budget.

## Check publication and cleanup on a deployment

Run the `fsspec-rs` create-if-absent conformance suite first. Then use a disposable
prefix for the table checks:

```bash
export FSSPEC_TABLE_TEST_URL='s3://test-bucket/publication-checks'
export FSSPEC_TABLE_TEST_OPTIONS='{"region": "us-east-1"}'
pytest fsspec_data/tests/test_cleanup.py -k deployment
```

For an S3-compatible server, include `endpoint_url` and configure credentials for that
server. For an NFS mount, set the URL to an absolute mounted directory and omit S3 options.
The test creates a unique table directory, checks two competing writers, replaces the table,
collects the losing writer's files, reopens a saved version, and checks recovery. Published
test tables stay under the prefix, so remove the prefix when finished.

Record the client and server versions, endpoint configuration, and mount options with the
results. Also test interrupted requests and server restarts on the intended deployment,
because passing these client checks does not establish power-loss durability or cross-host NFS
visibility. Local or simulated results do not certify another store.

## Accept a sink in a batch producer

Annotate the destination with `DataSink` when its configuration is supplied by a caller.
Pass its writer to producer code through `DataWriter`. Leave recovery handling to the caller,
which knows the backend's token type:

```python
from pathlib import Path
import pyarrow as pa
from fsspec_data import DataSink, DataWriter, ManifestTable, SinkOptions, TableWriter


def stage_rows(
    writer: DataWriter[object, object, object],
    batch: pa.RecordBatch,
    *,
    position: int,
    key: str,
) -> None:
    if writer.progress_unit != "rows":
        raise ValueError("This producer requires row positions")
    writer.write_batch(batch, expected_position=position, key=key)


sink: DataSink[SinkOptions, TableWriter] = ManifestTable("producer-events")
records = pa.record_batch({"value": [1, 2, 3]})
with sink.open_writer(records.schema) as writer:
    Path("producer-attempt.json").write_text(writer.recovery_token.to_json())
    stage_rows(writer, records, position=0, key="request-1")
```

Use the same position, key, and batch when retrying a write. If publication fails with an
unknown outcome, resolve the saved attempt using the backend's recovery API before opening
another writer. See [recover an uncertain publication](#recover-an-uncertain-publication)
and the [shared sink reference](api.md#shared-sink-interfaces).

## Read and watch without blocking an event loop

Use `snapshot_async` to discover a saved version, then `scan_async` to consume it.
Run this code inside an async function or a notebook with top-level `await`:

```python
import asyncio
from fsspec_data import ManifestTable

table = ManifestTable("events")
deadline = asyncio.get_running_loop().time() + 30
snapshot = await table.snapshot_async(deadline=deadline)
async with await snapshot.scan_async(batch_size=1024, deadline=deadline) as batches:
    async for batch in batches:
        print(batch.to_pydict())
```

Use `generation=` on `snapshot_async` to pin an older publication. For S3, pass
`s3://bucket/prefix` and `storage_options=` to `ManifestTable`.

To filter a saved version before applying a limit, pass a structured request:

```python
from fsspec_data import ScanRequest

request = ScanRequest(
    columns=["value"],
    row_offset=5,
    filter={"op": "compare", "column": "value", "comparison": "gt", "value": 10},
)
async with await snapshot.scan_async(request=request, row_limit=100) as batches:
    async for batch in batches:
        print(batch.to_pydict())
```

The offset and limit count only matching rows, across all parts. Use the same request
with `snapshot.scan(request=request)` for synchronous reads. To compare `stream.identity`
between scans, run them from the same snapshot. Local snapshots on one `ManifestTable`
also compare consistently across sync and async scans. Each async S3
snapshot has a separate client and source identity.
Part checksums are verified even when a filter excludes all rows in a fetched part.

To consume later publications, use `watch_async`. Save a position after processing
its batch, and supply it as `start=` when resuming:

```python
from pathlib import Path
from fsspec_data import WatchPosition

checkpoint = Path("watch-position.json")
start = WatchPosition.from_json(checkpoint.read_text()) if checkpoint.exists() else None
async with await table.watch_async(start=start, idle_timeout=10) as watcher:
    async for item in watcher:
        print(item.batch.to_pydict())
        checkpoint.write_text(item.position.to_json())
print(watcher.end_reason)
```

Inspect `end_reason` before restarting a watch. If it is `WatchEnd.REPLACED`, the old position
does not apply, so decide whether to start a new watch on the replacement table. A deadline
raises `TimeoutError`, and task cancellation raises `asyncio.CancelledError`. In either
case, resume from the last position saved after successful processing. Use an async context manager or await
`aclose()` when stopping early so outstanding reads finish cleanup.

Set `max_part_bytes` on the table to bound encoded parts and `max_batch_bytes` on the
scan/watch to reject large decoded batches. See the [async reference](manifest-tables.md#asynchronous-reads)
for allocation and cancellation limits.

## Compact parts or migrate a schema

Use `rewrite` when many small Parquet parts make a row table expensive to scan.
Pin the generation you intend to replace and choose a target part size in bytes.

```python
before = table.snapshot()
receipt = table.rewrite(
    expected_generation=before.generation,
    options=SinkOptions(target_part_bytes=8 * 1024 * 1024),
)
assert receipt.num_rows == before.num_rows
assert receipt.complete == before.complete
```

To migrate the same rows, pass a target Arrow schema and a write policy. For
example, convert an integer column named `value` to Float64 with an explicit cast:

```python
receipt = table.rewrite(
    expected_generation=receipt.recovery.generation,
    schema=pa.schema([("value", pa.float64())]),
    options=SinkOptions(schema_policy="coerce"),
)
```

The rewrite reads parts in order and publishes once. A conversion failure leaves
the previous generation visible. If another writer publishes first, inspect its
generation before retrying. For an unknown publication outcome, pass the error's
`recovery_token` to `table.recover`.

Old generations keep their original parts, so compaction preserves pinned reads
and uses additional storage. The replacement has a new table identity, so take new watch
checkpoints for it. Producer retry keys from the old table apply only to the old
identity.
