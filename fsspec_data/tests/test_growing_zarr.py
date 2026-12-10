import os
import subprocess
import sys
from concurrent.futures import ThreadPoolExecutor
from threading import Barrier

import numpy as np
import pyarrow as pa
import pytest
import zarr

from fsspec_data import ArrayBlock, ArrayInfo, GrowingZarr, SinkOptions, SourcePosition, WatchEnd, WatchRequest


def layout(dtype="int64"):
    return ArrayInfo(["time", "asset"], [0, 2], dtype, {"asset": [10, 20]}, [2, 2])


def test_published_chunks_coordinates_and_resume(tmp_path):
    dataset = GrowingZarr(tmp_path)
    sink = dataset.sink(layout())
    values = np.arange(12).reshape(6, 2).astype("int64")
    writer = sink.open_writer()
    assert writer.progress_unit == "time"
    receipt = writer.append(ArrayBlock.from_numpy(values[:3], dimensions=["time", "asset"]), expected_position=0, key="first")
    assert writer.append(values[:3], expected_position=0, key="first") == receipt
    published = writer.commit()
    pinned = dataset.snapshot()
    with dataset.watch() as watcher:
        first = next(watcher)
        checkpoint = SourcePosition.from_json(first.position.to_json())
        np.testing.assert_array_equal(first.batch.column(0).to_numpy_ndarray(), values[:3])
    writer.close()

    with sink.open_writer(mode="append") as writer:
        assert writer.append(values[:3], expected_position=0, key="first") == receipt
        assert writer.commit() == published
        writer.append(values[3:], expected_position=3, key="rest")
        writer.flush()
        assert dataset.snapshot() == pinned
        complete = writer.finish()
        assert writer.finish() == complete

    latest = dataset.snapshot()
    assert latest.complete and latest.progress == 6
    assert dataset.snapshot(published.recovery.generation) == pinned
    for snap, expected in [(pinned, values[:3]), (latest, values)]:
        group = zarr.open_group(snap.path, mode="r")
        np.testing.assert_array_equal(group["value"][:], expected)
        np.testing.assert_array_equal(group["asset"][:], [10, 20])
        block = snap.as_source().read_array("value")
        np.testing.assert_array_equal(block.to_numpy(), expected)
        assert block.info.coordinates["asset"] == (10, 20)
    assert os.path.samefile(pinned.path / "value/c/0/0", latest.path / "value/c/0/0")
    assert not os.path.samefile(pinned.path / "value/c/1/0", latest.path / "value/c/1/0")
    with GrowingZarr(tmp_path).watch(request=WatchRequest(start=checkpoint, batch_size=2)) as resumed:
        received = [item.batch.column(0).to_numpy_ndarray() for item in resumed]
        np.testing.assert_array_equal(np.concatenate(received), values[3:])
        assert resumed.end_reason == WatchEnd.COMPLETE
    assert dataset.recover(complete.recovery) == complete


def test_ticker_coordinates_persist_across_appends(tmp_path):
    dataset = GrowingZarr(tmp_path)
    tickers = ["IBM", "東京", "ABC\0"]
    info = ArrayInfo(["time", "asset"], [0, 3], "int64", {"asset": tickers}, [2, 2])
    sink = dataset.sink(info)
    with sink.open_writer() as writer:
        writer.append(np.arange(3).reshape(1, 3), expected_position=0, key="open")
    pinned = dataset.snapshot()
    with sink.open_writer(mode="append") as writer:
        writer.append(np.arange(3, 6).reshape(1, 3), expected_position=1, key="close")
    selection = {"asset": {"kind": "coordinates", "values": ["ABC\0", "東京"]}}
    for snapshot, expected in [(pinned, [[2, 1]]), (dataset.snapshot(), [[2, 1], [5, 4]])]:
        assert snapshot.open_group()["asset"][:].tolist() == tickers
        assert snapshot.as_source().read_array("value", selection).to_numpy().tolist() == expected


def test_utf8_coordinate_bytes_count_toward_writer_limit(tmp_path):
    info = ArrayInfo(["time", "asset"], [0, 2], "uint8", {"asset": ["東" * 64, "京" * 64]}, [1, 2])
    with pytest.raises(ValueError, match="coordinates exceed"):
        GrowingZarr(tmp_path).sink(info).open_writer(options=SinkOptions(target_part_bytes=128, memory_limit=256))


def test_process_exit_after_staging_and_retry(tmp_path):
    dataset = GrowingZarr(tmp_path)
    dataset.sink(layout()).open_writer().commit()
    crashed = subprocess.run(
        [
            sys.executable,
            "-c",
            """
import os, sys, numpy as np
from fsspec_data import GrowingZarr
dataset = GrowingZarr(sys.argv[1])
writer = dataset.sink(dataset.snapshot().layout).open_writer(mode="append")
writer.append(np.array([[11, 22]], dtype="int64"), expected_position=0, key="measurement")
writer.flush()
os._exit(7)
""",
            str(tmp_path),
        ],
        check=False,
    )
    assert crashed.returncode == 7
    assert dataset.snapshot().progress == 0
    with dataset.sink(layout()).open_writer(mode="append") as retry:
        retry.append(np.array([[11, 22]], dtype="int64"), expected_position=0, key="measurement")
    np.testing.assert_array_equal(dataset.read_array("value").to_numpy(), [[11, 22]])


def test_publishers_race_and_replacement_ends_watch(tmp_path):
    dataset = GrowingZarr(tmp_path)
    sink = dataset.sink(layout())
    with sink.open_writer() as writer:
        writer.append(np.array([[1, 2]], dtype="int64"), expected_position=0, key="base")
    pinned = dataset.snapshot()
    barrier = Barrier(2)

    def publish(n):
        writer = sink.open_writer(mode="append")
        writer.append(np.array([[n, n]], dtype="int64"), expected_position=1, key=str(n))
        barrier.wait(timeout=10)
        try:
            return writer.commit(), n
        except OSError as exc:
            assert exc.kind == "conflict"
            return None, n

    with ThreadPoolExecutor(2) as pool:
        results = list(pool.map(publish, [3, 4]))
    [(winner, n)] = [result for result in results if result[0]]
    assert dataset.snapshot().generation == winner.recovery.generation
    np.testing.assert_array_equal(dataset.read_array("value").to_numpy(), [[1, 2], [n, n]])
    np.testing.assert_array_equal(pinned.as_source().read_array("value").to_numpy(), [[1, 2]])
    with dataset.watch() as watch:
        pos = next(watch).position
        while pos.cursor["progress"] < 2:
            pos = next(watch).position
    with dataset.sink(layout("float32")).open_writer(mode="replace") as replacement:
        replacement.append(np.array([[0, 1]], dtype="float32"), expected_position=0, key="base")
    with dataset.watch(request=WatchRequest(start=pos)) as resumed:
        assert list(resumed) == []
        assert resumed.end_reason == WatchEnd.REPLACED


def test_failed_append_and_abort_leave_published_values_intact(tmp_path, monkeypatch):
    dataset = GrowingZarr(tmp_path)
    sink = dataset.sink(layout())
    values = np.ones((1, 2), dtype="int64")
    with sink.open_writer() as writer:
        writer.append(values, expected_position=0, key="first")
    with pytest.raises(RuntimeError, match="abort"), sink.open_writer(mode="append") as pending:
        pending.append(values, expected_position=1, key="second")
        raise RuntimeError("abort")
    original = zarr.Array.append

    def fail(array, *args, **kwargs):
        original(array, *args, **kwargs)
        raise OSError("failed during staging")

    monkeypatch.setattr(zarr.Array, "append", fail)
    pending = sink.open_writer(mode="append")
    with pytest.raises(OSError, match="staging"):
        pending.append(values, expected_position=1, key="second")
    with pytest.raises((OSError, ValueError)):
        pending.commit()
    assert dataset.snapshot().progress == 1
    np.testing.assert_array_equal(dataset.read_array("value").to_numpy(), values)


def test_positions_layout_and_bounds(tmp_path):
    dataset = GrowingZarr(tmp_path)
    sink = dataset.sink(layout())
    with sink.open_writer(options=SinkOptions(target_part_bytes=4096, memory_limit=1024 * 1024)) as writer:
        values = np.ones((1, 2), dtype="int64")
        writer.append(values, expected_position=0, key="first")
        for position, key, expected in [(0, "first", "conflict"), (0, "other", "conflict"), (2, "other", "gap")]:
            with pytest.raises(OSError) as err:
                writer.append(values + 1, expected_position=position, key=key)
            assert err.value.kind == expected
        with pytest.raises(ValueError, match="limit"):
            writer.append(np.ones((65536, 2), dtype="int64"), expected_position=1, key="big")
        with pytest.raises(ValueError, match="dtype"):
            writer.append(values.astype("float32"), expected_position=1, key="wrong")
    with pytest.raises(OSError) as err:
        dataset.sink(layout("float32")).open_writer(mode="append")
    assert err.value.kind == "conflict"
    with pytest.raises(ValueError, match="max_batch_bytes"):
        dataset.watch(request=WatchRequest(max_batch_bytes=1))
    with dataset.watch(request=WatchRequest(columns=[], batch_size=1)) as watch:
        batch = next(watch).batch
        assert batch.num_rows == 1 and batch.num_columns == 0


def test_arrow_tensor_slice_and_checksums(tmp_path):
    dataset = GrowingZarr(tmp_path)
    sink = dataset.sink(layout())
    writer = sink.open_writer()
    dtype = sink.schema.field(0).type
    flat = pa.array(range(8), type=pa.int64())
    array = pa.ExtensionArray.from_storage(dtype, pa.FixedSizeListArray.from_arrays(flat, 2))
    writer.write_batch(pa.record_batch([array.slice(1, 2)], schema=sink.schema), expected_position=0, key="slice")
    writer.finish()
    np.testing.assert_array_equal(dataset.read_array("value").to_numpy(), [[2, 3], [4, 5]])
    zarr.open_array(dataset.snapshot().path / "value", mode="r+")[0, 0] = -1
    with dataset.watch() as watch:
        before = watch.position
        with pytest.raises(OSError, match="checksums"):
            next(watch)
        assert watch.position == before


def test_watch_preserves_float_bits_in_fill_chunks(tmp_path):
    dataset = GrowingZarr(tmp_path)
    sink = dataset.sink(ArrayInfo(["time"], [0], "float64", chunk_shape=[2]))
    values = np.array([-0.0, -0.0, np.nan, -0.0])
    with sink.open_writer() as writer:
        writer.append(values[:1], expected_position=0, key="open")
        writer.commit()
        writer.append(values[1:], expected_position=1, key="rest")
        writer.finish()
    with dataset.watch() as watch:
        result = np.concatenate([item.batch.column(0).to_numpy() for item in watch])
    np.testing.assert_array_equal(result.view("uint64"), values.view("uint64"))


@pytest.mark.parametrize(
    ("dimensions", "shape", "chunks", "coords", "reason"),
    [
        (["time"], [1], [1], {}, "empty leading dimension"),
        (["time", "asset"], [0, 2], None, {}, "requires a chunk shape"),
        (["time"], [0], [1], {"time": []}, "positional coordinates"),
        (["time", "Value"], [0, 2], [2, 2], {}, "dimension names"),
        (["time", "asset"], [0, 2], [2, 2], {"asset": [1, "B"]}, "cannot share an axis"),
    ],
)
def test_invalid_append_layout_leaves_destination_unpublished(tmp_path, dimensions, shape, chunks, coords, reason):
    dataset = GrowingZarr(tmp_path)
    with pytest.raises(ValueError, match=reason):
        dataset.sink(ArrayInfo(dimensions, shape, "int64", coords, chunks))
    with pytest.raises(FileNotFoundError):
        dataset.snapshot()


def test_tiled_writer_budgets_padded_chunk_and_preserves_layout(tmp_path):
    dataset = GrowingZarr(tmp_path)
    info = ArrayInfo(["time", "asset"], [0, 2], "int64", chunk_shape=[4, 8])
    sink = dataset.sink(info)
    with pytest.raises(ValueError, match="chunk or coordinates exceed"):
        sink.open_writer(options=SinkOptions(target_part_bytes=128, memory_limit=200))
    with sink.open_writer() as writer:
        writer.append(np.ones((1, 2), dtype="int64"), expected_position=0, key="first")
    different = ArrayInfo(["time", "asset"], [0, 2], "int64", chunk_shape=[4, 1])
    with pytest.raises(OSError) as error:
        dataset.sink(different).open_writer(mode="append")
    assert error.value.kind == "conflict"
    np.testing.assert_array_equal(dataset.snapshot().open_group()["value"][:], [[1, 1]])


def test_registered_source_exposes_published_array_and_watch(tmp_path):
    from fsspec_data import Facet, open_sink, open_source

    url = tmp_path.as_uri().replace("file:", "growing-zarr:", 1)
    with pytest.raises(ValueError, match="connection options"):
        open_source(url, options={"endpoint": "remote"})
    with pytest.raises(ValueError, match="layout option"):
        open_sink(url, options={"endpoint": "remote"})
    with pytest.raises(ValueError, match="absolute/path"):
        open_source("growing-zarr://remote/path")

    with open_sink(url, options={"layout": layout().to_dict()}).open_writer() as writer:
        writer.append(np.array([[1, 2]], dtype="int64"), expected_position=0, key="first")
    source, path = open_source(url)
    assert source.describe(path).facets == {Facet.ARRAY, Facet.WATCH}
    assert source.array_info(path).shape == (1, 2)
    for lookup in [source.describe, source.array_info, source.read_array, source.watch]:
        with pytest.raises(FileNotFoundError):
            lookup("missing")
    with pytest.raises(ValueError, match="watch columns"):
        source.watch(path, request=WatchRequest(columns=["missing"]))
    with source.watch(path) as watch:
        watch.cancel()
        assert list(watch) == [] and watch.end_reason == WatchEnd.CANCELLED


@pytest.mark.parametrize("complete", [False, True])
def test_region_preserves_pinned_values_and_chunk_links(tmp_path, complete):
    dataset = GrowingZarr(tmp_path)
    values = np.arange(14, dtype="int64").reshape(7, 2)
    with dataset.sink(layout()).open_writer() as writer:
        writer.append(values, expected_position=0, key="base")
        if complete:
            writer.finish()
    pinned = dataset.snapshot()
    with dataset.watch() as watch:
        checkpoint = next(watch).position
    patch = np.full((3, 1), -1, dtype=values.dtype)
    region = {"asset": slice(1, 2), "time": slice(3, 6)}
    receipt = dataset.write_region(region, patch, expected_generation=pinned.generation)
    assert receipt.progress == 7 and receipt.complete == complete
    expected = values.copy()
    expected[3:6, 1:2] = patch
    latest = dataset.snapshot()
    np.testing.assert_array_equal(pinned.open_group()["value"][:], values)
    np.testing.assert_array_equal(latest.as_source().read_array("value").to_numpy(), expected)
    for i in range(4):
        key = f"value/c/{i}/0"
        assert os.path.samefile(pinned.path / key, latest.path / key) == (i in (0, 3))
    with dataset.watch(request=WatchRequest(batch_size=7)) as watch:
        np.testing.assert_array_equal(next(watch).batch.column(0).to_numpy_ndarray(), expected)
    if not complete:
        with dataset.watch(request=WatchRequest(start=checkpoint)) as resumed:
            assert list(resumed) == [] and resumed.end_reason == WatchEnd.REPLACED
        with dataset.sink(layout()).open_writer(mode="append") as writer:
            writer.append(values[:1], expected_position=7, key="another")
        np.testing.assert_array_equal(latest.open_group()["value"][:], expected)
    with pytest.raises(OSError) as error:
        dataset.write_region(region, patch, expected_generation=pinned.generation)
    assert getattr(error.value, "kind", None) == "conflict"


@pytest.mark.parametrize("stride", [2, 9])
def test_strided_correction_spans_journal_parts_and_shares_skipped_chunks(tmp_path, stride):
    dataset = GrowingZarr(tmp_path)
    info = ArrayInfo(["time", "asset", "side"], [0, 5, 3], "int64", chunk_shape=[4, 5, 3])
    values = np.arange(29 * 5 * 3, dtype="int64").reshape(29, 5, 3)
    with dataset.sink(info).open_writer() as writer:
        for start in range(0, len(values), 7):
            writer.append(values[start : start + 7], expected_position=start, key=str(start))
            writer.flush()
        writer.finish()
    old = dataset.snapshot()
    selection = (slice(3, 29, stride), slice(1, 5, 2), slice(None, None, 2))
    expected = values.copy()
    patch = -values[selection]
    expected[selection] = patch
    dataset.write_region(dict(zip(info.dimensions, selection)), patch, expected_generation=old.generation)
    latest = dataset.snapshot()
    np.testing.assert_array_equal(old.open_group()["value"][:], values)
    np.testing.assert_array_equal(latest.open_group()["value"][:], expected)
    with dataset.watch(request=WatchRequest(batch_size=6)) as watch:
        actual = np.concatenate([item.batch.column(0).to_numpy_ndarray() for item in watch])
    np.testing.assert_array_equal(actual, expected)
    changed = {row // 4 for row in range(len(values))[selection[0]]}
    for chunk in range(8):
        key = f"value/c/{chunk}/0/0"
        assert os.path.samefile(old.path / key, latest.path / key) == (chunk not in changed)


@pytest.mark.parametrize("positions", [[9, 2, 7], slice(1, 8, 3)])
def test_indexed_corrections_use_caller_order_on_each_axis(tmp_path, positions):
    dataset = GrowingZarr(tmp_path)
    info = ArrayInfo(["time", "asset", "side"], [0, 5, 3], "int64", chunk_shape=[2, 5, 3])
    values = np.arange(165, dtype="int64").reshape(11, 5, 3)
    with dataset.sink(info).open_writer() as writer:
        for i in range(0, 11, 4):
            writer.append(values[i : i + 4], expected_position=i, key=str(i))
            writer.flush()
        writer.finish()
    before = dataset.snapshot()
    times = np.arange(11)[positions]
    patch = -1 - np.arange(12, dtype="int64").reshape(3, 2, 2)
    expected = values.copy()
    expected[np.ix_(times, [4, 1], [0, 2])] = patch
    dataset.write_region({"time": positions, "asset": [4, 1], "side": slice(None, None, 2)}, patch, expected_generation=before.generation)
    after = dataset.snapshot()
    np.testing.assert_array_equal(after.open_group()["value"][:], expected)
    np.testing.assert_array_equal(before.open_group()["value"][:], values)
    with dataset.watch(request=WatchRequest(batch_size=4)) as watch:
        np.testing.assert_array_equal(np.concatenate([item.batch.column(0).to_numpy_ndarray() for item in watch]), expected)
    for chunk in range(6):
        key = f"value/c/{chunk}/0/0"
        assert os.path.samefile(before.path / key, after.path / key) == (chunk not in times // 2)


def test_invalid_regions_leave_generation_unchanged(tmp_path):
    dataset = GrowingZarr(tmp_path)
    values = np.ones((2, 2), dtype="int64")
    with dataset.sink(layout()).open_writer() as writer:
        writer.append(values, expected_position=0, key="base")
    pinned = dataset.snapshot()
    for selection, replacement in [
        ({"unknown": slice(None)}, values),
        ({"time": [1, 1]}, values),
        ({"asset": [0, 2]}, values),
        ({"time": [False, 1]}, values),
        ({"time": []}, values[:0]),
        ({"time": slice(0, 3)}, values),
        ({"time": slice(1, 1)}, values),
        ({"time": slice(None, None, 2)}, values),
        ({"time": slice(None, None, 0)}, values),
        ({"time": slice(None, None, -1)}, values),
        ({"asset": slice(None, None, 1.5)}, values),
        ({}, values[:1]),
        ({}, values.astype("float32")),
    ]:
        with pytest.raises(ValueError):
            dataset.write_region(selection, replacement, expected_generation=pinned.generation)
    assert dataset.snapshot() == pinned


def test_competing_region_writes_publish_once(tmp_path, monkeypatch):
    dataset = GrowingZarr(tmp_path)
    values = np.arange(8, dtype="int64").reshape(4, 2)
    with dataset.sink(layout()).open_writer() as writer:
        writer.append(values, expected_position=0, key="base")
    base = dataset.snapshot()
    barrier = Barrier(2)
    journal_type = type(writer._journal)
    commit = journal_type.commit

    def wait_and_commit(self):
        barrier.wait(timeout=10)
        return commit(self)

    monkeypatch.setattr(journal_type, "commit", wait_and_commit)

    def correct(value):
        try:
            dataset.write_region({"time": slice(1, 2)}, np.full_like(values[:1], value), expected_generation=base.generation)
            return value
        except OSError as error:
            assert getattr(error, "kind", None) == "conflict"
            return None

    with ThreadPoolExecutor(2) as pool:
        winners = [v for v in pool.map(correct, [17, 42]) if v is not None]
    assert len(winners) == 1
    np.testing.assert_array_equal(base.open_group()["value"][:], values)
    values[1] = winners[0]
    np.testing.assert_array_equal(dataset.read_array("value").to_numpy(), values)


def test_zarr_layout_requires_exact_schema_policy(tmp_path):
    dataset = GrowingZarr(tmp_path)
    with pytest.raises(ValueError, match="exact schema policy"):
        dataset.sink(layout()).open_writer(options={"schema_policy": "projection"})
