import asyncio
import json
from concurrent.futures import ThreadPoolExecutor
from datetime import date
from threading import Event

import pyarrow as pa
import pytest

from fsspec_data import DatePin, Facet, ManifestTable, PartitionUnion, ScanRequest


def publish(root, values, *, complete=False, mode="create", metadata=None):
    table = ManifestTable(root)
    batch = pa.record_batch({"value": values}).replace_schema_metadata(metadata)
    with table.open_writer(batch.schema, mode=mode) as writer:
        writer.write_batch(batch, expected_position=writer.position, key=f"batch-{writer.position}")
        if complete:
            writer.finish()
    return table


def test_combined_inventory_ties_and_read_provenance(tmp_path):
    a = publish(tmp_path / "a", [1, 2], metadata={b"units": b"USD"})
    b = publish(tmp_path / "b", [4, 5], complete=True, metadata={b"units": b"EUR"})
    members = {"a": {"alpha": a.snapshot, "shared": a.snapshot}, "b": {"shared": b.snapshot, "beta": b.snapshot}}
    union = PartitionUnion(members)
    members["b"].clear()
    assert union.describe("/").has(Facet.CHILDREN)
    assert [node.path for node in union.children("")] == ["alpha", "beta", "shared"]
    assert union.resolve("alpha").reason == "incomplete"
    stream = union.scan("/shared")
    assert stream.resolution.member == "b" and stream.resolution.reason == "complete"
    batch = next(stream)
    assert batch.to_pydict() == {"value": [4, 5]}
    assert stream.schema.equals(batch.schema, check_metadata=True)
    assert union.schema("shared").metadata[b"units"] == b"EUR"
    assert json.loads(batch.schema.metadata[b"fsspec_data.partition_resolution"]) == union.metadata("shared")
    # A new publication can change the winner only in a newly opened union.
    publish(tmp_path / "a", [3], complete=True, mode="append", metadata={b"units": b"USD"})
    assert union.scan("alpha").collect().batches[0].column(0).to_pylist() == [1, 2]
    assert union.resolve("shared").member == "b"
    other = PartitionUnion({"a": {"shared": a.snapshot}, "b": {"shared": b.snapshot}})
    assert other.resolve("shared").member == "a"
    assert other.resolve("shared").generation == 1


def test_ties_among_incomplete_sources_keep_first(tmp_path):
    a = publish(tmp_path / "a", [1])
    b = publish(tmp_path / "b", [2])
    union = PartitionUnion({"a": {"one": a.snapshot}, "b": {"one": b.snapshot}})
    assert union.resolve("one").member == "a"
    assert not union.resolve("one").complete


def test_date_pins_precede_completeness_and_never_substitute(tmp_path):
    a = publish(tmp_path / "a", [1])
    b = publish(tmp_path / "b", [2], complete=True)
    start, boundary, end = (date(2026, 1, d) for d in [1, 3, 4])
    days = ["2026-01-01", "2026-01-02", "2026-01-03", "2026-01-04"]
    union = PartitionUnion(
        {"a": {days[0]: a.snapshot}, "b": dict.fromkeys(days, b.snapshot)}, pins=[DatePin("b", boundary, end), DatePin("a", start, boundary)]
    )
    assert union.resolve(days[0]).reason == "date_pin" and not union.resolve(days[0]).complete
    with pytest.raises(FileNotFoundError, match="assigned to 'a'"):
        union.scan(days[1])
    assert union.resolve(days[2]).member == "b" and union.resolve(days[2]).reason == "date_pin"
    assert union.resolve(days[3]).reason == "complete"


def test_member_failure_is_scoped_to_partition_and_payload_never_falls_back(tmp_path):
    table = publish(tmp_path / "good", [1], complete=True)
    broken = publish(tmp_path / "broken", [2], complete=True)
    calls = []

    def unavailable():
        raise PermissionError("inventory entry is inaccessible")

    def backup():
        calls.append(True)
        return table.snapshot()

    union = PartitionUnion(
        {"primary": {"denied": unavailable, "lost": broken.snapshot}, "backup": {"denied": backup, "lost": backup, "other": table.snapshot}}
    )
    assert len(union.children("/")) == 3
    with pytest.raises(PermissionError):
        union.schema("denied")
    assert union.resolve("lost").member == "primary"
    next((tmp_path / "broken" / "parts").rglob("*.parquet")).unlink()
    with pytest.raises(OSError):
        union.scan("lost").collect()
    assert calls == []
    assert union.scan("other").collect().batches[0].to_pydict() == {"value": [1]}


def test_selection_identity_empty_projection_and_async_scan(tmp_path):
    table = publish(tmp_path / "source", [1, 4, 8, 9])
    union = PartitionUnion({"member": {"day": table.snapshot, "alias": table.snapshot}})
    request = ScanRequest(columns=["value"], filter={"op": "compare", "column": "value", "comparison": "gt", "value": 2}, row_offset=1)
    stream = union.scan_request("day", request, row_limit=1)
    assert next(stream).to_pydict() == {"value": [8]}
    assert stream.identity == union.scan_request("day", request, row_limit=1).identity
    assert stream.identity != union.scan_request("alias", request, row_limit=1).identity
    assert stream.identity != union.scan_request("day", request).identity
    assert stream.identity != PartitionUnion({"member": {"day": table.snapshot}}).scan_request("day", request, row_limit=1).identity
    empty = next(union.scan_selected("day", columns=[], row_offset=1, row_limit=2))
    assert (empty.num_rows, empty.num_columns) == (2, 0)
    assert union.scan_columns("day", ["value"], row_limit=0).schema.metadata == stream.schema.metadata

    async def read():
        async with await union.scan_async("day", request=request) as batches:
            return [batch async for batch in batches]

    [batch] = asyncio.run(read())
    assert batch.to_pydict() == {"value": [8, 9]}
    assert batch.schema.metadata == stream.schema.metadata


def test_concurrent_operations_pin_one_snapshot(tmp_path):
    table = publish(tmp_path / "table", [1])
    entered, release = Event(), Event()
    calls = []

    def open_snapshot():
        calls.append(True)
        entered.set()
        assert release.wait(5)
        return table.snapshot()

    union = PartitionUnion({"one": {"slow": open_snapshot, "fast": table.snapshot}})
    with ThreadPoolExecutor(max_workers=2) as pool:
        first = pool.submit(union.resolve, "slow")
        assert entered.wait(5)
        second = pool.submit(union.resolve, "slow")
        try:
            assert union.resolve("fast").member == "one"
        finally:
            release.set()
        assert first.result() is second.result()
    assert calls == [True]


def test_rejects_invalid_catalogs_and_pins(tmp_path):
    opener = ManifestTable(tmp_path).snapshot
    pin = DatePin("one", date(2026, 2, 1), date(2026, 2, 3))
    with pytest.raises(ValueError, match="overlap"):
        PartitionUnion({"one": {}}, pins=[pin, pin])
    with pytest.raises(ValueError, match="unknown member"):
        PartitionUnion({"two": {}}, pins=[pin])
    with pytest.raises(ValueError, match="start < stop"):
        DatePin("one", pin.stop, pin.start)
    for path in ("20260201", "unpartitioned"):
        with pytest.raises(ValueError, match="YYYY-MM-DD"):
            PartitionUnion({"one": {path: opener}}, pins=[pin])
    with pytest.raises(TypeError, match="opener"):
        PartitionUnion({"one": {"a": None}})  # ty: ignore[invalid-argument-type]
    with pytest.raises(ValueError, match="nonempty"):
        PartitionUnion({"": {}})
    with pytest.raises(ValueError, match="components"):
        PartitionUnion({"one": {"../escape": opener}})
    union = PartitionUnion({})
    for lookup in (union.resolve, union.describe, union.children):
        with pytest.raises(FileNotFoundError):
            lookup("missing")


def test_reserved_schema_metadata_fails_without_overwriting(tmp_path):
    table = publish(tmp_path / "table", [1], metadata={b"fsspec_data.partition_resolution": b"existing"})
    union = PartitionUnion({"m": {"p": table.snapshot}})
    with pytest.raises(ValueError, match="reserved"):
        union.scan("p")


@pytest.mark.parametrize(("complete", "generation"), [("false", 0), (True, None), (False, -1), (False, "")])
def test_invalid_member_state_fails_partition(complete, generation):
    from unittest.mock import Mock

    opener = Mock(return_value=Mock(complete=complete, generation=generation))
    union = PartitionUnion({"member": {"partition": opener}})
    with pytest.raises(ValueError, match="member"):
        union.resolve("partition")


def test_data_view_parquet_retains_resolution(tmp_path):
    import pyarrow.parquet as pq

    from fsspec_data import DataViewFileSystem

    table = publish(tmp_path / "archive", [7, 9], complete=True)
    source = PartitionUnion({"archive": {"daily": table.snapshot}})
    view = DataViewFileSystem(source=source)
    with view.open("daily.parquet", "rb") as file:
        rendered = pq.read_table(file)
    assert rendered.to_pydict() == {"value": [7, 9]}
    assert json.loads(rendered.schema.metadata[b"fsspec_data.partition_resolution"]) == source.metadata("daily")


@pytest.mark.parametrize("registered", [True, False])
def test_scan_selection_matches_across_sync_and_async_sources(tmp_path, registered):
    batch = pa.record_batch({"a": [1, 2, 3], "b": [4, 5, 6]})
    table = ManifestTable(tmp_path)
    with table.open_writer(batch.schema) as writer:
        writer.write_batch(batch, expected_position=0, key="first")
    source = table.as_source("rows") if registered else PartitionUnion({"archive": {"rows": table.snapshot}})
    request = ScanRequest(columns=["b"], row_offset=1)
    expected = [{"b": [5, 6]}]
    assert [b.to_pydict() for b in table.snapshot().scan(request=request)] == expected
    assert [b.to_pydict() for b in source.scan("rows", request=request)] == expected

    async def run():
        async with await source.scan_async("rows", columns=["b"], row_offset=1) as stream:
            assert [b.to_pydict() async for b in stream] == expected
        async with await source.scan_async("rows", request=request) as stream:
            assert [b.to_pydict() async for b in stream] == expected
        with pytest.raises(ValueError, match="cannot be combined"):
            await source.scan_async("rows", request=request, columns=["a"])
        with pytest.raises(NotImplementedError, match="registered source"):
            await source.scan_async("rows", read_chunk_size=1)
        with pytest.raises(NotImplementedError, match="registered source"):
            await source.scan_async("rows", max_range_bytes=1)

    asyncio.run(run())
