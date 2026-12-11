# How to read partitions from live and archived tables

Give `PartitionUnion` one catalog per source. A catalog maps a partition name to
a function that opens its latest immutable table snapshot. Use the catalog
provided by each member, including partitions available on only one member.
For manifest tables the opener is the bound `table.snapshot` method.

```python
from datetime import date
from pathlib import Path
from tempfile import TemporaryDirectory

import pyarrow as pa
from fsspec_data import DatePin, ManifestTable, PartitionUnion

def publish(path, prices, complete=False):
    table = ManifestTable(path)
    batch = pa.record_batch({"price": prices})
    with table.open_writer(batch.schema) as writer:
        writer.write_batch(batch, expected_position=0, key="prices")
        if complete:
            writer.finish()
    return table.snapshot

with TemporaryDirectory() as directory:
    root = Path(directory)
    catalogs = {
        "live": {
            "2026-01-01": publish(root / "live-01", [100]),
            "2026-01-02": publish(root / "live-02", [103]),
        },
        "archive": {
            "2026-01-01": publish(root / "archive-01", [101, 102], complete=True),
        },
    }
    source = PartitionUnion(catalogs)
    assert [n.path for n in source.children("")] == ["2026-01-01", "2026-01-02"]
    prices = source.scan("2026-01-01")
    assert prices.resolution.member == "archive"
    assert next(prices).to_pydict() == {"price": [101, 102]}

    # Use the live feed for January 1 even after its archive is complete.
    pinned = PartitionUnion(catalogs, pins=[DatePin("live", date(2026, 1, 1), date(2026, 1, 2))])
    assert pinned.resolve("2026-01-01").reason == "date_pin"
    assert next(pinned.scan("2026-01-01")).to_pydict() == {"price": [100]}
```

Put your preferred member first. The first complete candidate wins. If all
candidates are incomplete, the first candidate wins. A date pin selects its
member regardless of completeness and uses an exclusive end date. Pins require
`YYYY-MM-DD` partition names and disjoint ranges.

Listing the union uses the supplied catalog keys and opens no snapshots. The
first successful resolution of each partition selects its generation. Subsequent
scans of that partition use the same snapshot. To see new members, partitions
or publications, construct a new union with updated catalogs. Different
partitions can resolve at different times. To reopen a specific saved manifest
generation, supply an opener such as `lambda: table.snapshot(generation=3)`
for that catalog entry.

Read `stream.resolution` in Python or decode the JSON under
`fsspec_data.partition_resolution` in Arrow schema metadata. Both identify the
partition, member, generation, completeness and selection reason. The annotation
is present on empty results and projected batches. The union reserves this
metadata key. Use non-secret member labels.

A missing partition on its pinned member raises `FileNotFoundError`. If an
opener needed to select a member fails, the partition read raises that error.
If a selected member fails during a scan, the caller receives the failure.
Other partitions can still be read. Register a configured union with the
[shared data-source registry](how-to-register-data-backends.md) to read it
from a Rust extension.

## Discover daily manifests and scan a date range

Store each day's manifest table under its ISO date, for example
`s3://prices/archive/2026-01-01`. Open the member roots together. Pass a
configured `ManifestTable` for a member that needs storage options.

```python
from datetime import date
from fsspec_data import DatePin, ManifestDataset, ManifestTable, ScanRequest

prices = ManifestDataset(
    {"live": "/data/prices/live", "archive": ManifestTable("s3://prices/archive")},
    start=date(2026, 1, 1),
    stop=date(2026, 2, 1),
    pins=[DatePin("live", date(2026, 1, 30), date(2026, 2, 1))],
)
days = prices.metadata("rows")["partitions"]
stream = prices.scan("rows", request=ScanRequest(columns=["price", "_partition", "_member", "_generation"]))
for batch in stream:
    print(batch.to_pylist())
```

The start date is inclusive and the stop date is exclusive. Discovery lists
immediate directories under each root. A date becomes visible after its first
manifest is published. Deleted tables and abandoned parts are invisible.
Construct a new dataset to discover new dates or see corrections.

Scan `rows` for all selected days in ascending date order, or scan a date by
name for its original table. Each combined row identifies its date, member and
generation. The combined scan pins its selected snapshots before reading
parts. Its Arrow schema records the selection in
`fsspec_data.partition_resolutions`, including when you project out the origin
columns. Offsets and limits apply across dates after filtering.

Use a filter on `_partition` to prune dates and a filter on a table column to
filter the selected snapshots. By default the first published day in the window supplies the
Arrow schema. Pass the stored columns’ schema with `schema=` to skip that
lookup and read empty intervals with the same types. Stored schemas
must agree and leave the three origin column names available.
