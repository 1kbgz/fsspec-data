import json
from datetime import date

import pyarrow as pa
import pytest

from fsspec_data import DatePin, ManifestDataset, ScanRequest
from fsspec_data.tables import TableSnapshot
from fsspec_data.tests.test_partition_union import publish


def rows(stream):
    return [row for batch in stream for row in batch.to_pylist()]


def compare(column, comparison, value):
    return {"op": "compare", "column": column, "comparison": comparison, "value": value}


def test_discovery_and_pinned_range(tmp_path):
    first, second, third = (date(2026, 1, day) for day in (1, 2, 3))
    live, archive = tmp_path / "live", tmp_path / "archive"
    publish(live / str(first), [1])
    publish(archive / str(first), [2], complete=True)
    publish(live / str(second), [3])
    publish(archive / str(second), [4], complete=True)
    publish(live / str(third), [5])
    publish(live / "2026-01-04", [6]).delete(expected_generation=0)
    (live / "2026-01-05" / "parts").mkdir(parents=True)
    (live / "notes").mkdir()
    members = {"live": live, "archive": archive}
    dataset = ManifestDataset(members, stop=third, pins=[DatePin("live", second, third)])
    assert [node.path for node in dataset.children("")] == [str(first), str(second), "rows"]
    stream = dataset.scan("rows", batch_size=1)
    initial = next(stream).to_pylist()[0]
    publish(live / str(second), [30], mode="replace")
    assert initial == {"value": 2, "_partition": first, "_member": "archive", "_generation": 0}
    assert rows(stream) == [{"value": 3, "_partition": second, "_member": "live", "_generation": 0}]
    assert dataset.metadata(str(second))["reason"] == "date_pin"
    assert json.loads(stream.schema.metadata[b"fsspec_data.partition_resolutions"]) == dataset.metadata("rows")["partitions"]
    refreshed = ManifestDataset(members, pins=[DatePin("live", second, third)])
    assert [n.path for n in refreshed.children("")] == [str(first), str(second), str(third), "rows"]
    assert refreshed.metadata(str(second))["generation"] == 1
    assert rows(refreshed.scan(str(second))) == [{"value": 30}]


def test_partition_pruning_pushdown_and_global_limits(tmp_path, monkeypatch):
    days = [f"2026-05-0{i}" for i in range(1, 5)]
    for i, day in enumerate(days):
        publish(tmp_path / day, [i * 10, i * 10 + 1, i * 10 + 2])
    next((tmp_path / days[-1] / "manifests").rglob("manifest.json")).write_bytes(b"corrupt")
    ds = ManifestDataset({"live": tmp_path})
    calls = []
    scan = TableSnapshot.scan

    def record(self, *, request, **kwargs):
        calls.append((request.columns, request.filter))
        return scan(self, request=request, **kwargs)

    monkeypatch.setattr(TableSnapshot, "scan", record)
    date_range = {"op": "in", "column": "_partition", "values": [{"type": "date", "value": d} for d in days[1:3]]}
    physical = compare("value", "gt", 10)
    request = ScanRequest(columns=["_member", "value"], row_offset=1, filter={"op": "and", "filters": [date_range, physical]})
    stream = ds.scan("rows", request=request, row_limit=3, batch_size=1)
    assert rows(stream) == [{"_member": "live", "value": v} for v in (12, 20, 21)]
    assert calls == [(("value",), physical)] * 2
    assert len(json.loads(stream.schema.metadata[b"fsspec_data.partition_resolutions"])) == 2
    assert ds.scan("rows", request=request, row_limit=3, batch_size=1).identity == stream.identity
    with pytest.raises(OSError):
        ds.scan("rows")


def test_missing_pins_failure_and_empty_window(tmp_path):
    primary, backup = tmp_path / "a", tmp_path / "b"
    day = "2026-01-01"
    publish(primary / day, [1], complete=True)
    publish(backup / day, [2], complete=True)
    next((primary / day / "parts").rglob("*.parquet")).unlink()
    dataset = ManifestDataset({"primary": primary, "backup": backup})
    with pytest.raises(OSError):
        rows(dataset.scan("rows"))
    pin = DatePin("primary", date(2026, 1, 2), date(2026, 1, 4))
    (backup / "2026-01-03" / "parts").mkdir(parents=True)
    publish(backup / "2026-01-02", [1])
    ds = ManifestDataset({"primary": primary, "backup": backup}, pins=[pin])
    with pytest.raises(FileNotFoundError, match="assigned to"):
        ds.scan("2026-01-02")
    with pytest.raises(FileNotFoundError, match="2026-01-03"):
        ds.describe("2026-01-03")
    empty = ManifestDataset({"primary": primary}, start=pin.start, schema=pa.schema([("value", pa.int64())]))
    result = empty.scan("rows", request=ScanRequest(columns=["value"]))
    assert result.schema.names == ["value"] and rows(result) == []


def test_mixed_predicates_empty_projection_and_limits(tmp_path):
    for day in (1, 2):
        publish(tmp_path / f"2026-01-0{day}", [1, 2])
    ds = ManifestDataset({"primary": tmp_path})
    mixed = {"op": "or", "filters": [compare("_partition", "eq", {"type": "date", "value": "2026-01-01"}), compare("value", "gt", 1)]}
    stream = ds.scan("rows", request=ScanRequest(filter=mixed, columns=[], row_offset=1))
    assert sum(batch.num_rows for batch in stream) == 2
    assert all(batch.schema.names == ["value", "value"] for batch in ds.scan_columns("rows", ["value", "value"]))
    limited = ds.scan("rows", byte_limit=1)
    with pytest.raises(ValueError, match="byte limit"):
        next(limited)
    stopped = ds.scan("rows", batch_size=1)
    next(stopped)
    stopped.cancel()
    with pytest.raises(RuntimeError, match="cancel"):
        next(stopped)


def test_dataset_schema_agrees_across_filters_and_rejects_reserved_fields(tmp_path):
    publish(tmp_path / "2026-05-01", [10])
    publish(tmp_path / "2026-05-02", ["text"])
    ds = ManifestDataset({"archive": tmp_path})
    assert ds.schema("rows").field("value").type == pa.int64()
    later = compare("_partition", "eq", {"type": "date", "value": "2026-05-02"})
    with pytest.raises(ValueError, match="incompatible.*2026-05-02"):
        ds.scan("rows", request=ScanRequest(filter=later))
    with pytest.raises(ValueError, match="reserved"):
        ManifestDataset({}, schema=pa.schema([("_member", pa.string())])).schema("rows")


def test_discovery_on_configured_storage():
    import os
    from uuid import uuid4

    from fsspec_data import ManifestTable

    prefix = os.environ.get("FSSPEC_TABLE_TEST_URL")
    if not prefix:
        pytest.skip("set FSSPEC_TABLE_TEST_URL to a disposable storage prefix")
    root = f"{prefix.rstrip('/')}/daily-{uuid4().hex}"
    options = json.loads(os.environ.get("FSSPEC_TABLE_TEST_OPTIONS", "{}"))
    members = {name: ManifestTable(f"{root}/{name}", storage_options=options) for name in ("live", "archive")}
    for name, value in (("live", 1), ("archive", 2)):
        batch = pa.record_batch({"value": [value]})
        table = ManifestTable(f"{root}/{name}/2026-01-10", storage_options=options)
        with table.open_writer(batch.schema) as writer:
            writer.write_batch(batch, expected_position=0, key="first")
            if name == "archive":
                writer.finish()
    dataset = ManifestDataset(members)
    assert rows(dataset.scan("rows")) == [{"value": 2, "_member": "archive", "_partition": date(2026, 1, 10), "_generation": 0}]
