"""Cleanup keeps saved snapshots readable and fences out failed publishers."""

import hashlib
import json
import os
import time
import uuid

import pyarrow as pa
import pytest

from fsspec_data import ManifestTable, RecoveryToken


@pytest.fixture(params=["local", "deployment"])
def table(request, tmp_path):
    if request.param == "local":
        return ManifestTable(tmp_path)
    root = os.environ.get("FSSPEC_TABLE_TEST_URL")
    if not root:
        pytest.skip("FSSPEC_TABLE_TEST_URL not set; deployment publication checks not run")
    return ManifestTable(
        root.rstrip("/") + "/cleanup-" + uuid.uuid4().hex,
        storage_options=json.loads(os.environ.get("FSSPEC_TABLE_TEST_OPTIONS", "{}")),
    )


def stage(table, value, mode="create"):
    data = pa.record_batch({"value": [value]})
    writer = table.open_writer(data.schema, mode=mode)
    writer.write_batch(data, expected_position=writer.position, key=str(value))
    writer.flush()
    return writer


def test_collect_preserves_old_snapshots_and_resolves_losing_writer(table):
    winner, loser = stage(table, 1), stage(table, 2)
    receipt = winner.commit()
    token = RecoveryToken.from_json(loser.recovery_token.to_json())
    with pytest.raises(OSError) as error:
        loser.commit()
    assert getattr(error.value, "kind", None) == "conflict"
    saved = table.snapshot(0)
    stage(table, 3, mode="replace").finish()
    collector = table.orphan_collector(retention_seconds=0.01)
    first = collector.collect(dry_run=False)
    assert first.generation == 1 and first.pending == 2
    assert first.eligible == first.deleted == []
    time.sleep(0.02)
    dry = collector.collect()
    assert len(dry.eligible) == 2 and not dry.deleted
    assert collector.collect(dry_run=False).deleted == dry.eligible
    for snapshot in (saved, table.snapshot(0)):
        assert [b.to_pydict() for b in snapshot.scan()] == [{"value": [1]}]
    assert [b.to_pydict() for b in table.snapshot().scan()] == [{"value": [3]}]
    assert table.recover(receipt.recovery) == receipt
    with pytest.raises(OSError) as error:
        table.recover(token, retry=True)
    assert getattr(error.value, "kind", None) == "conflict"
    assert collector.collect(dry_run=False).deleted == []


def test_collect_after_rewrite_retains_both_generations(table):
    writer = stage(table, 1)
    writer.write_batch(pa.record_batch({"value": [2]}), expected_position=1, key="2")
    writer.finish()
    saved = table.snapshot()
    assert len(saved.metadata["parts"]) == 2
    table.rewrite(expected_generation=saved.generation)
    collector = table.orphan_collector(retention_seconds=0.001)
    collector.collect()
    time.sleep(0.01)
    assert collector.collect(dry_run=False).deleted == []
    latest = table.snapshot()
    assert len(latest.metadata["parts"]) == 1
    for snapshot in (table.snapshot(saved.generation), latest):
        assert [value for batch in snapshot.scan() for value in batch.column("value").to_pylist()] == [1, 2]


def test_local_unchanged_files_future_attempts_and_symlinks(tmp_path):
    table = ManifestTable(tmp_path / "table")
    stage(table, 1).commit()
    future = stage(table, 2, mode="append")
    root = tmp_path / "table" / "parts" / "00000000000000000000"
    outside = tmp_path / "outside"
    outside.mkdir()
    (outside / "keep").write_bytes(b"external")
    try:
        (root / "linked").symlink_to(outside, target_is_directory=True)
    except OSError:
        pass  # Windows can prohibit symlink creation for this user.
    (root / "unexpected-file").write_bytes(b"keep")
    (root / "unknown.attempt").mkdir()
    (root / "unknown.attempt" / "keep").write_bytes(b"keep")
    collector = table.orphan_collector(retention_seconds=0.001)
    collector.collect()
    time.sleep(0.01)
    assert collector.collect(dry_run=False).deleted == []
    assert (outside / "keep").read_bytes() == b"external"
    assert (root / "unexpected-file").exists()
    assert (root / "unknown.attempt" / "keep").exists()
    future.commit()
    assert table.snapshot().num_rows == 2


@pytest.mark.parametrize("retention", [0, -1, float("inf"), float("nan")])
def test_invalid_retention(tmp_path, retention):
    with pytest.raises(ValueError):
        ManifestTable(tmp_path).orphan_collector(retention_seconds=retention)


def test_new_collector_resets_retention_and_empty_namespace_is_untouched(tmp_path):
    table = ManifestTable(tmp_path)
    abandoned = stage(table, 1)
    collector = table.orphan_collector(retention_seconds=0.001)
    assert collector.collect(dry_run=False).generation is None
    stage(table, 2).commit()
    assert collector.collect().pending == 1
    time.sleep(0.01)
    restarted = table.orphan_collector(retention_seconds=0.001)
    assert restarted.collect(dry_run=False).pending == 1
    assert collector.collect(dry_run=False).deleted
    with pytest.raises(OSError) as error:
        abandoned.commit()
    assert getattr(error.value, "kind", None) == "conflict"


@pytest.fixture
def s3_zarr_dataset():
    from fsspec_data import GrowingZarr

    root = os.environ.get("FSSPEC_TABLE_TEST_URL", "")
    if not root.startswith("s3://"):
        pytest.skip("set FSSPEC_TABLE_TEST_URL to a disposable S3 prefix")
    return GrowingZarr(root.rstrip("/") + "/zarr-" + uuid.uuid4().hex, storage_options=json.loads(os.environ.get("FSSPEC_TABLE_TEST_OPTIONS", "{}")))


def test_s3_growing_zarr_collects_only_losing_attempts(s3_zarr_dataset):
    import numpy as np

    from fsspec_data import ArrayInfo

    dataset = s3_zarr_dataset
    sink = dataset.sink(ArrayInfo(["time"], [0], "int64", chunk_shape=[2]))
    collector = dataset.orphan_collector(retention_seconds=0.01)

    def staged(value, mode):
        writer = sink.open_writer(mode=mode)
        writer.append(np.array([value], dtype="int64"), expected_position=writer.position, key=str(value))
        writer.flush()
        return writer

    winner = staged(1, "create")
    loser = staged(1, "create")
    assert collector.collect(dry_run=False).generation is None
    winner.commit()
    saved = dataset.snapshot()
    lost = loser.recovery_token.publication_id
    with pytest.raises(OSError) as exc:
        loser.commit()
    assert getattr(exc.value, "kind", None) == "conflict"
    active = staged(2, "append")
    assert collector.collect(dry_run=False).deleted == []
    time.sleep(0.02)
    eligible = collector.collect().eligible
    assert any(key.endswith("/zarr/index") for key in eligible)
    assert any("/zarr/" in key and len(key.rsplit("/", 1)[1]) == 64 for key in eligible)
    assert all(f"/{lost}/" in key for key in eligible)
    assert collector.collect(dry_run=False).deleted == eligible
    active.finish()
    assert saved.open_group()["value"][:].tolist() == [1]
    assert dataset.snapshot(0).open_group()["value"][:].tolist() == [1]
    assert dataset.snapshot().open_group()["value"][:].tolist() == [1, 2]


def test_s3_strided_correction_shares_unselected_chunks(s3_zarr_dataset):
    import numpy as np

    from fsspec_data import ArrayInfo

    dataset = s3_zarr_dataset
    values = np.arange(44, dtype="int64").reshape(11, 4)
    with dataset.sink(ArrayInfo(["time", "asset"], [0, 4], "int64", chunk_shape=[2, 4])).open_writer() as writer:
        writer.append(values, expected_position=0, key="base")
    before = dataset.snapshot()
    patch = -values[1::4, ::2]
    dataset.write_region({"time": slice(1, None, 4), "asset": slice(None, None, 2)}, patch, expected_generation=before.generation)
    after = dataset.snapshot()
    expected = values.copy()
    expected[1::4, ::2] = patch
    np.testing.assert_array_equal(after.open_group()["value"][:], expected)
    np.testing.assert_array_equal(before.open_group()["value"][:], values)
    for i in range(6):
        key = f"value/c/{i}/0"
        assert (before._files.entries[key] == after._files.entries[key]) == (i % 2 == 1)


def test_s3_indexed_write_preserves_unselected_chunks(s3_zarr_dataset):
    import numpy as np

    from fsspec_data import ArrayInfo

    dataset = s3_zarr_dataset
    values = np.arange(44, dtype="int64").reshape(11, 4)
    with dataset.sink(ArrayInfo(["time", "asset"], [0, 4], "int64", chunk_shape=[2, 4])).open_writer() as writer:
        writer.append(values, expected_position=0, key="base")
    before = dataset.snapshot()
    indices = [9, 2, 3]
    patch = -1 - np.arange(6, dtype="int64").reshape(3, 2)
    dataset.write_region({"time": indices, "asset": [3, 0]}, patch, expected_generation=before.generation)
    after = dataset.snapshot()
    expected = values.copy()
    expected[np.ix_(indices, [3, 0])] = patch
    np.testing.assert_array_equal(after.open_group()["value"][:], expected)
    np.testing.assert_array_equal(before.open_group()["value"][:], values)
    for i in range(6):
        key = f"value/c/{i}/0"
        assert (before._files.entries[key] == after._files.entries[key]) == (i not in (1, 4))


def test_s3_collects_superseded_chunks_after_a_successful_write(s3_zarr_dataset):
    import numpy as np

    from fsspec_data import ArrayInfo

    dataset = s3_zarr_dataset
    sink = dataset.sink(ArrayInfo(["time"], [0], "int64", chunk_shape=[2]))
    with sink.open_writer() as writer:
        writer.append(np.array([1], dtype="int64"), expected_position=0, key="first")
        writer.flush()
        owner = writer.recovery_token.publication_id
        writer.append(np.array([2], dtype="int64"), expected_position=1, key="second")
    first = dataset.snapshot()
    dataset.write_region({"time": slice(0, 1)}, np.array([9], dtype="int64"), expected_generation=first.generation)
    corrected = dataset.snapshot()
    with sink.open_writer(mode="append") as active:
        active.append(np.array([3], dtype="int64"), expected_position=2, key="third")
        active.flush()
        collector = dataset.orphan_collector(retention_seconds=0.01)
        assert collector.collect(dry_run=False).deleted == []
        time.sleep(0.02)
        partial = hashlib.sha256(np.array([1, 0], dtype="<i8").tobytes()).hexdigest()
        eligible = collector.collect().eligible
        assert f"parts/{first.generation:020}/{owner}/zarr/{partial}" in eligible
        assert all(f"/{owner}/zarr/" in key for key in eligible)
        assert collector.collect(dry_run=False).deleted == eligible
        assert collector.collect().eligible == []
        active.finish()
    assert first.open_group()["value"][:].tolist() == [1, 2]
    assert corrected.open_group()["value"][:].tolist() == [9, 2]
    assert dataset.snapshot().open_group()["value"][:].tolist() == [9, 2, 3]


def test_s3_growing_zarr_publishes_multipart_chunk(s3_zarr_dataset):
    import numpy as np

    from fsspec_data import ArrayInfo

    width = 5 * 1024 * 1024 + 1
    values = np.arange(width, dtype="uint8").reshape(1, width)
    sink = s3_zarr_dataset.sink(ArrayInfo(["time", "byte"], [0, width], "uint8", chunk_shape=[1, width]))
    options = json.loads(os.environ.get("FSSPEC_TABLE_TEST_OPTIONS", "{}"))
    enabled = options.get("conditional_multipart", not options.get("endpoint_url"))
    if str(enabled).lower() == "false":
        with pytest.raises(NotImplementedError, match="conditional multipart"), sink.open_writer() as writer:
            writer.append(values, expected_position=0, key="first")
        with pytest.raises(FileNotFoundError):
            s3_zarr_dataset.snapshot()
        return
    with sink.open_writer() as writer:
        writer.append(values, expected_position=0, key="first")
    with sink.open_writer(mode="append") as writer:
        writer.append(values, expected_position=1, key="second")
        writer.finish()
    np.testing.assert_array_equal(s3_zarr_dataset.snapshot(0).open_group()["value"][:], values)
    np.testing.assert_array_equal(s3_zarr_dataset.snapshot().open_group()["value"][1], values[0])


def test_delete_retains_pinned_parts_through_cleanup_and_recreation(table):
    writer = stage(table, 7)
    saved = writer.finish()
    pinned = table.snapshot()
    deletion = table.delete(expected_generation=pinned.generation)
    assert deletion.recovery.generation == pinned.generation + 1
    assert deletion.num_rows == deletion.progress == 0
    assert not deletion.complete
    with pytest.raises(FileNotFoundError):
        table.snapshot()
    with pytest.raises(FileNotFoundError):
        table.snapshot(deletion.recovery.generation)
    collector = table.orphan_collector(retention_seconds=0.001)
    collector.collect()
    time.sleep(0.01)
    assert collector.collect(dry_run=False).deleted == []
    recreated = stage(table, 8).commit()
    assert recreated.recovery.generation == deletion.recovery.generation + 1
    assert recreated.recovery.namespace_id == saved.recovery.namespace_id
    assert recreated.recovery.table_id != saved.recovery.table_id
    assert table.recover(deletion.recovery, retry=True) == deletion
    assert next(table.snapshot(pinned.generation).scan()).to_pydict() == {"value": [7]}
    assert next(table.snapshot().scan()).to_pydict() == {"value": [8]}
