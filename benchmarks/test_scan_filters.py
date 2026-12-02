"""Compare identical filtered scans with and without row-group statistics."""

import fsspec
import pyarrow as pa
import pyarrow.parquet as pq
import pytest

from fsspec_data import FileDataSource, ScanRequest


@pytest.mark.benchmark(group="parquet-filter-pruning")
@pytest.mark.parametrize("statistics", [False, True], ids=["without-statistics", "with-statistics"])
def test_filtered_parquet_scan(benchmark, tmp_path, statistics):
    rows = 100_000
    path = tmp_path / "events.parquet"
    pq.write_table(pa.table({"id": range(rows), "value": range(rows)}), path, row_group_size=1_000, write_statistics=statistics)
    source = FileDataSource(fsspec.filesystem("file"))
    request = ScanRequest(columns=["value"], filter={"op": "compare", "column": "id", "comparison": "ge", "value": rows - 100})

    def scan():
        return sum(batch.num_rows for batch in source.scan_request(str(path), request))

    assert benchmark(scan) == 100
    benchmark.extra_info.update(rows=rows, row_groups=100, statistics=statistics)
