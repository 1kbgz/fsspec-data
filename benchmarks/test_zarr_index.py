"""Measure S3 requests for a ticker selection on a paged Zarr snapshot."""

import hashlib
import json

import numpy as np
import pytest

from fsspec_data import ArrayInfo, GrowingZarr
from fsspec_data.tests.test_tables import s3_store  # noqa: F401


@pytest.mark.benchmark(group="zarr-index")
@pytest.mark.parametrize("cache", ["cold", "warm"])
def test_select_ticker(benchmark, s3_store, monkeypatch, cache):  # noqa: F811
    # Exercise multiple pages without uploading a production-sized array each round.
    monkeypatch.setattr("fsspec_data._zarr_objects._INDEX_LIMIT", 8192)
    monkeypatch.setattr("fsspec_data._zarr_objects._PAGE_TARGET", 4096)
    _, state, options = s3_store
    store = GrowingZarr("s3://test/prices", storage_options=options)
    layout = ArrayInfo(["time", "asset"], [0, 4], "int32", {"asset": ["IBM", "MSFT", "AMD", "東京"]}, [1, 1])
    data = np.tile(np.arange(4, dtype="int32"), (200, 1))
    with store.sink(layout).open_writer() as writer:
        writer.append(data, expected_position=0, key="history")
        receipt = writer.commit()
    owner = f"{receipt.recovery.generation:020}/{receipt.recovery.publication_id}"
    directory = json.loads(store._journal._native._read_zarr_object(f"{owner}/index", 8192))
    pages = {p[2] for p in directory}
    selection = {"time": [20], "asset": {"kind": "coordinates", "values": ["東京"]}}
    warm = store.snapshot(0).as_source() if cache == "warm" else None
    if warm is not None:
        warm.read_array("value", selection)

    def read():
        state["requests"] = []
        source = warm if warm is not None else store.snapshot(0).as_source()
        return source.read_array("value", selection).to_numpy().item()

    assert benchmark.pedantic(read, rounds=5, iterations=1) == 3
    requests = state["requests"]
    gets = [(key.rsplit("/", 1)[-1], size) for method, key, size in requests if method == "GET"]
    page_reads = [size for key, size in gets if key in pages]
    if cache == "cold":
        assert 0 < len(page_reads) < len(pages)
    else:
        assert not page_reads
    value_chunks = {hashlib.sha256(v.tobytes()).hexdigest() for v in data[0].astype("<i4")}
    value_reads = [key for key, _ in gets if key in value_chunks]
    assert value_reads == [hashlib.sha256(data[0, 3:4].astype("<i4").tobytes()).hexdigest()]
    benchmark.extra_info.update(
        requests=len(requests),
        gets=len(gets),
        response_bytes=sum(size for _, size in gets),
        value_chunk_gets=len(value_reads),
        index_pages=len(pages),
        index_page_gets=len(page_reads),
        index_page_bytes=sum(page_reads),
    )
