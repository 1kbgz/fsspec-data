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


@pytest.mark.benchmark(group="parquet-page-filtering")
@pytest.mark.parametrize("page_index", [False, True], ids=["without-page-index", "with-page-index"])
@pytest.mark.parametrize("execution", ["decoder", "after-decode"])
def test_filtered_parquet_pages(benchmark, tmp_path, page_index, execution):
    rows = 100_000
    path = tmp_path / "pages.parquet"
    pq.write_table(
        pa.table({"id": range(rows), "payload": [f"{row:08d}" + "x" * 120 for row in range(rows)]}),
        path,
        row_group_size=rows,
        data_page_size=8192,
        write_batch_size=128,
        write_page_index=page_index,
        use_dictionary=False,
    )
    source = FileDataSource(fsspec.filesystem("file"))
    request = ScanRequest(columns=["payload"], filter={"op": "compare", "column": "id", "comparison": "ge", "value": rows - 100})

    def scan():
        if execution == "decoder":
            batches = source.scan_request(str(path), request)
        else:
            import pyarrow.compute as pc

            batches = (batch.filter(pc.call_function("greater_equal", [batch["id"], pa.scalar(rows - 100)])) for batch in source.scan(str(path)))
        return sum(batch.num_rows for batch in batches)

    assert benchmark(scan) == 100
    benchmark.extra_info.update(rows=rows, row_groups=1, page_index=page_index, execution=execution)


@pytest.mark.benchmark(group="parquet-typed-page-pruning")
@pytest.mark.parametrize("page_index", [False, True], ids=["without-page-index", "with-page-index"])
@pytest.mark.parametrize("kind", ["date", "timestamp", "decimal"])
def test_typed_parquet_pages(benchmark, tmp_path, kind, page_index):
    import datetime

    rows = 100_000
    values = pa.array(range(rows))
    if kind == "date":
        values = values.cast(pa.int32()).cast(pa.date32())
        literal = {"type": "date", "value": (datetime.date(1970, 1, 1) + datetime.timedelta(days=rows - 100)).isoformat()}
    elif kind == "timestamp":
        values = values.cast(pa.timestamp("ns"))
        literal = {"type": "timestamp", "value": rows - 100, "unit": "ns"}
    else:
        values = values.cast(pa.decimal128(30, 2))
        literal = {"type": "decimal", "value": str(rows - 100)}
    path = tmp_path / "typed.parquet"
    pq.write_table(
        pa.table({"value": values, "row": range(rows)}),
        path,
        row_group_size=rows,
        data_page_size=8192,
        write_batch_size=128,
        write_page_index=page_index,
        use_dictionary=False,
    )
    source = FileDataSource(fsspec.filesystem("file"))
    request = ScanRequest(columns=["row"], filter={"op": "compare", "column": "value", "comparison": "ge", "value": literal})

    def scan():
        return sum(batch.num_rows for batch in source.scan_request(str(path), request))

    assert benchmark(scan) == 100
    benchmark.extra_info.update(rows=rows, row_groups=1, kind=kind, page_index=page_index)
