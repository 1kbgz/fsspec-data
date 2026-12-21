# Append and watch measurements in Zarr

Install `fsspec-data[zarr]` and choose a local directory on a filesystem with
hard links. Describe the array with a zero-length leading dimension, along which
each write appends complete steps. Appends cannot change the dtype, trailing shape
or coordinate labels, so use `replace` to start a different dataset at the same
location.

```python
from pathlib import Path
from tempfile import TemporaryDirectory

import numpy as np
import zarr
from fsspec_data import ArrayInfo, SourcePosition, WatchEnd, WatchRequest, open_sink, open_source

with TemporaryDirectory() as directory:
    url = (Path(directory) / "prices").as_uri().replace("file:", "growing-zarr:", 1)
    layout = ArrayInfo(["time", "asset"], [0, 2], "float64", {"asset": ["IBM", "MSFT"]}, [2, 2])
    with open_sink(url, options={"layout": layout.to_dict()}).open_writer() as writer:
        writer.append(np.array([[1.0, 2.0]]), expected_position=0, key="opening")

    source, path = open_source(url)
    opening = source.snapshot()
    with source.watch(path) as watch:
        item = next(watch)
        np.testing.assert_array_equal(item.batch.column("value").to_numpy_ndarray(), [[1, 2]])
        checkpoint = item.position.to_json()

    updates = np.array([[3.0, 4.0], [5.0, 6.0]])
    with open_sink(url).open_writer(mode="append") as writer:
        writer.append(updates, expected_position=1, key="midday")
        writer.append(updates, expected_position=1, key="midday")
        writer.finish()

    request = WatchRequest(start=SourcePosition.from_json(checkpoint))
    with source.watch(path, request=request) as watch:
        received = [item.batch.column("value").to_numpy_ndarray() for item in watch]
        np.testing.assert_array_equal(np.concatenate(received), updates)
        assert watch.end_reason == WatchEnd.COMPLETE

    pinned = source.snapshot(opening.generation)
    group = zarr.open_group(pinned.path, mode="r")
    assert group["value"].shape == (1, 2)
    msft = source.read_array(path, {"asset": {"kind": "coordinates", "values": ["MSFT"]}})
    np.testing.assert_array_equal(msft.to_numpy(), [[2], [4], [6]])
```

Keep a stable key and expected position for each input batch. In this example,
positions count time steps. A watch produces one Arrow row per step, containing
a scalar for a one-dimensional array or a fixed-shape tensor for its trailing
axes. Save the position after processing the batch. If the dataset is replaced,
a resumed watch ends with `WatchEnd.REPLACED`.

Use `commit()` to publish and continue writing, `finish()` to publish the last
measurements and mark the array complete, and `abort()` to discard pending work.
Leaving the context without an error commits. Save `writer.recovery_token` before
publishing. If the outcome of a publication is uncertain, call
`source.recover(token, retry=True)` to resolve it. If the process exits during
staging, reopen the last published generation and replay the input using the same
position and key.

Open published Zarr groups read-only. A generation links unchanged chunk files
from its predecessor, so editing them with another tool can damage historical
versions. Publication writes new shape metadata, scans the previous group's files and
copies the chunks in a partial final time block. Abandoned version directories use disk
space until they are removed offline. Use the manifest-backed source to discover
published generations.

Pass a NumPy array or a named `ArrayBlock` to `append`.
Set one chunk size per dimension. For example, `chunk_shape=[8, 32, 4]` on a
`time × asset × field` array stores eight time steps for up to 32 assets and
four fields per chunk. A reader selecting a few assets can read only their tiles,
although appends still supply complete time steps. The append axis uses positional
indices, and fixed axes accept numeric, boolean, or UTF-8 string coordinates. The labels
of each string axis are stored in a variable-length UTF-8 sibling array.
`SinkOptions.memory_limit` bounds the size of an append,
its checksum column and the uncompressed chunk. NumPy, Arrow, Zarr and Parquet
can allocate additional working memory. Publication and recovery handle failures of
the writer process on local storage.

## Correct published values

Pin the generation you inspected and pass positional slices by dimension name.
For example, to correct the second asset at time positions 0 and 2 on an existing
`GrowingZarr` dataset:

```python
before = dataset.snapshot()
receipt = dataset.write_region(
    {"time": slice(0, 3, 2), "asset": slice(1, 2)},
    np.array([[4.25], [6.25]], dtype=before.layout.dtype),
    expected_generation=before.generation,
)
after = dataset.snapshot(receipt.recovery.generation)
```

Use a NumPy array with the exact shape and dtype of the region. Omitted dimensions
select their full extent. A slice on any dimension can use a positive integer stride. Bounds
must fall inside the published extent and select at least one position.
For irregular positions, pass a list on any axis. For example,
`{"time": [9, 2, 7], "asset": [4, 1]}` expects a 3 × 2 array. Its first row
updates time 9 at assets 4 and 1 in that order. Each list must contain distinct,
in-bounds, nonnegative integers. Lists and slices can be combined.

The correction preserves shape, coordinates and completion status. Pinned readers
can still read the old values. A watch on the old table ends with
`WatchEnd.REPLACED`, so start a fresh watch to consume the corrected data.

If another writer publishes first, inspect the latest generation before retrying.
If publication raises an error of kind `unknown_outcome`, use
`dataset.recover(error.recovery_token, retry=True)` to resolve it.
Each correction copies the affected chunks and rewrites the row checksum journal.
Local generations share untouched chunks through hard links, and S3 generations
reference the existing blobs for those chunks. A correction reads all trailing tiles for
the affected time blocks to verify complete row checksums.

## Publish to S3

Pass an S3 URL to `GrowingZarr` and use the same writer, snapshot and watch methods.
`storage_options` accepts the native manifest table's S3 options, including
`region`, `endpoint_url` and credentials. The source and sink registries accept
`growing-zarr+s3://bucket/prefix` with those options.

```python
from fsspec_data import GrowingZarr

dataset = GrowingZarr("s3://measurements/prices", storage_options={"region": "us-east-1"})
with dataset.sink(layout).open_writer() as writer:
    writer.append(np.array([[1.0, 2.0]]), expected_position=0, key="first")
generation = dataset.snapshot().generation
group = dataset.snapshot(generation).open_group()
```

Each writer stores a new blob under a key made from the generation, the writer's publication ID, and the blob's SHA-256. Each generation has an immutable index.
Appending stages changed files in a local temporary directory. If the previous generation
ends partway through a time block, the writer downloads its trailing-axis tiles before extending it. Full chunks and
coordinate objects are shared across generations. Publication creates the journal manifest
after the blobs and index are durable. Reopen a generation through `open_group()` or
`as_source()`. On S3, a snapshot's `path` identifies its index.

Indexes up to 8 MiB use a flat key map. For larger indexes, the writer records the first
key, last key and SHA-256 of each page in a checksummed directory, targeting 256 KiB
per page. The directory and individual pages each have an 8 MiB limit.

Opening a snapshot fetches the directory and the pages containing the group and value
array metadata. A selection fetches additional pages for its coordinate and chunk keys.
The snapshot caches the four most recently used pages. Writers, full listings and orphan
collection still traverse the complete index. Cleanup verifies the published key ranges and
page checksums before deleting objects.

Upgrade readers and collectors before publishing the first generation with page ranges.
New readers can also open flat indexes and older paged indexes containing only hashes.

Staging requires local disk space for objects changed since
the last commit, plus temporary space for the exclusive upload of one blob. Uploads use
5 MiB parts, so a blob larger than one part needs an endpoint that honors create-if-absent
when a multipart upload completes. For a custom endpoint, set `conditional_multipart=True`
in `storage_options` only after verifying that it does. Readers discover generations through the journal.

To reclaim unused S3 objects, keep a collector alive between sweeps:

```python
collector = dataset.orphan_collector(retention_seconds=24 * 60 * 60)
collector.collect()  # Start the retention clock for unused objects.
# After retention, inspect the eligible keys, then delete them.
candidates = collector.collect().eligible
removed = collector.collect(dry_run=False).deleted
```

After a generation is published, the collector can reclaim a losing writer's objects.
For a successful write with a checksummed index, it can also reclaim intermediate
chunks and metadata superseded between flush and commit. Each sweep reads the published
indexes through the latest generation and protects the blobs they reference.
A missing or invalid index stops the sweep before deletion and resets the retention clock.

The collector preserves open generations, successful writes from older versions that
published no index checksum, and legacy shared blobs. Pinned snapshots stay readable.
