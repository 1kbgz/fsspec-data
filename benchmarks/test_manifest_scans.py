"""Measure filtered scans across checksum-verified manifest parts."""

import asyncio

import pyarrow as pa
import pytest

from fsspec_data import ManifestTable, ScanRequest


@pytest.mark.benchmark(group="manifest-filter-scan")
@pytest.mark.parametrize("asynchronous", [False, True], ids=["sync", "async"])
@pytest.mark.parametrize("cache_bytes", [0, 2 * 1024 * 1024], ids=["uncached", "cached"])
def test_filtered_manifest_scan(benchmark, tmp_path, asynchronous, cache_bytes):
    table = ManifestTable(tmp_path / "events")
    schema = pa.schema([("id", pa.int64()), ("value", pa.int64())])
    with table.open_writer(schema) as writer:
        for start in range(0, 10_000, 1_000):
            batch = pa.record_batch([pa.array(range(start, start + 1_000))] * 2, schema=schema)
            writer.write_batch(batch, expected_position=start, key=str(start))
            writer.flush()
    snapshot = table.snapshot(cache_bytes=cache_bytes)
    request = ScanRequest(columns=["value"], row_offset=10, filter={"op": "compare", "column": "id", "comparison": "ge", "value": 9_000})

    async def scan_async():
        async with await snapshot.scan_async(request=request, row_limit=100) as stream:
            return sum([batch.num_rows async for batch in stream])

    def scan():
        if asynchronous:
            return asyncio.run(scan_async())
        return sum(batch.num_rows for batch in snapshot.scan(request=request, row_limit=100))

    assert benchmark(scan) == 100
    benchmark.extra_info.update(rows=10_000, parts=10, matching_offset=10, output_rows=100, asynchronous=asynchronous, cache_bytes=cache_bytes)
