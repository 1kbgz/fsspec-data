import gc
import hashlib
import json
import os
import threading
from concurrent.futures import ThreadPoolExecutor
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import urlparse

import numpy as np
import pyarrow as pa
import pyarrow.parquet as pq
import pytest

from fsspec_data import ArrayInfo, GrowingZarr, ManifestTable, RecoveryToken, SinkOptions


def batch(start=0, count=5):
    return pa.record_batch({"a": range(start, start + count), "b": [str(i) for i in range(start, start + count)]})


def values(snapshot, **options):
    stream = snapshot.scan(**options)
    return pa.Table.from_batches(list(stream), schema=stream.schema).to_pydict()


def test_publication_append_finish_and_saved_generations(tmp_path):
    table = ManifestTable(tmp_path)
    writer = table.open_writer(batch().schema)
    token = RecoveryToken.from_json(writer.recovery_token.to_json())
    first = writer.write_batch(batch(), expected_position=0, key="first")
    assert first.start == 0 and first.end == 5 and writer.position == 5
    writer.flush()
    with pytest.raises(FileNotFoundError):
        table.snapshot()
    published = writer.commit()
    assert published.recovery == token and published.progress == published.num_rows == 5
    assert not published.complete and published.marker_error is None
    old = table.snapshot()
    assert old.generation == 0 and not old.complete
    assert writer.recovery_token.generation == 1
    writer.write_batch(batch(5), expected_position=5, key="second")
    final = writer.finish()
    assert final.complete and final.progress == 10
    assert writer.finish() == final
    assert table.snapshot().generation == 1
    assert values(old)["a"] == values(table.snapshot(0))["a"] == list(range(5))
    assert values(table.snapshot())["a"] == list(range(10))
    assert (tmp_path / "manifests/00000000000000000001/_SUCCESS").exists()
    with pytest.raises(OSError) as error:
        table.open_writer(batch().schema, mode="append")
    assert getattr(error.value, "kind", None) == "conflict"
    with pytest.raises(FileExistsError):
        table.open_writer(batch().schema)
    with table.open_writer(batch(100).schema, mode="replace") as replacement:
        replacement.write_batch(batch(100), expected_position=0, key="first")
    assert values(table.snapshot())["a"] == list(range(100, 105))
    assert values(old)["a"] == list(range(5))
    assert table.snapshot().metadata["table_id"] != old.metadata["table_id"]


def test_retry_keys_positions_and_reopen(tmp_path):
    table = ManifestTable(tmp_path)
    with table.open_writer(batch().schema) as writer:
        receipt = writer.write_batch(batch(), expected_position=0, key="first")
        assert writer.write_batch(batch(), expected_position=0, key="first") == receipt
        for position, key, data, kind in [(8, "gap", batch(), "gap"), (0, "different", batch(), "conflict"), (0, "first", batch(10), "conflict")]:
            with pytest.raises(OSError) as error:
                writer.write_batch(data, expected_position=position, key=key)
            assert getattr(error.value, "kind", None) == kind and getattr(error.value, "retry_safe", None) is False
        assert writer.position == 5
    with ManifestTable(tmp_path).open_writer(batch().schema, mode="append") as writer:
        assert writer.write_batch(batch(), expected_position=0, key="first") == receipt
        writer.write_batch(batch(5), expected_position=5, key="second")
    assert values(table.snapshot())["a"] == list(range(10))
    assert not table.snapshot().complete


@pytest.mark.parametrize("sorted_keys", [False, True])
def test_nested_manifest_round_trip_and_replay(tmp_path, sorted_keys):
    table = ManifestTable(tmp_path)
    samples = pa.large_list(pa.field("sample", pa.int64(), metadata={"unit": "ms"}))
    payload = pa.struct([("samples", samples), ("tags", pa.list_(pa.string()))])
    headers = pa.map_(pa.string(), pa.binary(), keys_sorted=sorted_keys)
    schema = pa.schema([("payload", payload), ("headers", headers)])
    rows: list[dict[str, object]] = [
        {"payload": None, "headers": []},
        {"payload": {"samples": [], "tags": None}, "headers": None},
        {"payload": {"samples": [1, None], "tags": ["ok"]}, "headers": [("x", b""), ("x", None)]},
    ]
    data = pa.RecordBatch.from_pylist(rows, schema=schema)
    with table.open_writer(schema) as writer:
        receipt = writer.write_batch(data, expected_position=0, key="events")

    with table.open_writer(schema, mode="append") as writer:
        sliced = pa.RecordBatch.from_pylist([rows[-1], *rows], schema=schema).slice(1)
        assert writer.write_batch(sliced, expected_position=0, key="events") == receipt
        for index, change in [
            (0, {"headers": None}),
            (2, {"headers": [("x", None), ("x", b"")]}),
            (2, {"payload": {"samples": [1, 2], "tags": ["ok"]}}),
        ]:
            changed = list(rows)
            changed[index] = {**rows[index], **change}
            with pytest.raises(OSError) as error:
                writer.write_batch(pa.RecordBatch.from_pylist(changed, schema=schema), expected_position=0, key="events")
            assert getattr(error.value, "kind", None) == "conflict"
        assert writer.position == len(rows)
        writer.finish()

    snapshot = table.snapshot()
    assert snapshot.schema.equals(schema, check_metadata=True)
    result = pa.Table.from_batches(list(snapshot.scan(batch_size=1)))
    assert result.equals(pa.Table.from_batches([data]), check_metadata=True)
    assert values(snapshot, columns=["headers"]) == {"headers": data.column(1).to_pylist()}


def test_nested_nulls_ignore_hidden_children(tmp_path):
    table = ManifestTable(tmp_path)
    field = pa.field("value", pa.int64())
    mask = pa.array([True, False])

    def hidden(value):
        child = pa.array([value, 7])
        struct = pa.StructArray.from_arrays([child], fields=[field], mask=mask)
        items = pa.ListArray.from_arrays([0, 1, 2], child, mask=mask)
        return pa.record_batch({"struct": struct, "items": items})

    with table.open_writer(hidden(1).schema) as writer:
        receipt = writer.write_batch(hidden(1), expected_position=0, key="key")
        assert writer.write_batch(hidden(2), expected_position=0, key="key") == receipt
    assert values(table.snapshot()) == {"struct": [None, {"value": 7}], "items": [None, [7]]}


@pytest.mark.parametrize("unsupported", [pa.list_(pa.dictionary(pa.int8(), pa.string())), pa.struct([])])
def test_unsupported_nested_schema_fails_before_publication(tmp_path, unsupported):
    with pytest.raises(NotImplementedError) as error:
        ManifestTable(tmp_path).open_writer(pa.schema([("unsupported", unsupported)]))
    assert getattr(error.value, "kind", None) == "not_supported"
    assert not list(tmp_path.iterdir())


def test_nested_schema_depth_preserves_readable_manifests(tmp_path):
    field_type = pa.int64()
    for _ in range(32):
        field_type = pa.struct([("child", field_type)])
    schema = pa.schema([("tree", field_type)])
    table = ManifestTable(tmp_path)
    with table.open_writer(schema):
        pass
    assert table.snapshot().schema == schema
    with pytest.raises(NotImplementedError, match="32 nesting levels"):
        table.open_writer(pa.schema([("tree", pa.list_(field_type))]), mode="replace")
    assert table.snapshot().generation == 0


def test_abort_close_drop_and_context_exception_preserve_prior_commits(tmp_path):
    table = ManifestTable(tmp_path)
    with pytest.raises(RuntimeError, match="stop"), table.open_writer(batch().schema) as writer:
        writer.write_batch(batch(), expected_position=0, key="first")
        writer.commit()
        writer.write_batch(batch(5), expected_position=5, key="discard")
        raise RuntimeError("stop")
    assert values(table.snapshot())["a"] == list(range(5))
    for method in ("abort", "close", "drop"):
        writer = table.open_writer(batch().schema, mode="append")
        writer.write_batch(batch(5), expected_position=5, key=method)
        writer.flush()
        if method != "drop":
            getattr(writer, method)()
        del writer
        gc.collect()
        assert table.snapshot().generation == 0
    assert not table.snapshot().complete
    empty = ManifestTable(tmp_path / "unpublished")
    with pytest.raises(RuntimeError), empty.open_writer(batch().schema) as writer:
        writer.write_batch(batch(), expected_position=0, key="x")
        raise RuntimeError()
    with pytest.raises(FileNotFoundError):
        empty.snapshot()


def test_concurrent_publishers_only_one_wins(tmp_path):
    table = ManifestTable(tmp_path)
    writers = [table.open_writer(batch().schema) for _ in range(2)]
    for i, writer in enumerate(writers):
        writer.write_batch(batch(i * 10), expected_position=0, key="first")
    barrier = threading.Barrier(2)

    def commit(writer):
        barrier.wait()
        try:
            return writer.commit()
        except OSError as error:
            return error

    with ThreadPoolExecutor(2) as pool:
        results = list(pool.map(commit, writers))
    errors = [result for result in results if isinstance(result, OSError)]
    assert len(errors) == 1 and errors[0].kind == "conflict"
    assert values(table.snapshot())["a"] in [list(range(5)), list(range(10, 15))]
    assert table.snapshot().generation == 0
    for writer in writers:
        writer.close()


def test_snapshot_scan_across_parts_and_limits(tmp_path):
    table = ManifestTable(tmp_path)
    with table.open_writer(batch().schema, options=SinkOptions(partition_values={"day": "2026-11-22"})) as writer:
        for i in range(3):
            writer.write_batch(batch(i * 5), expected_position=i * 5, key=str(i))
            writer.flush()
    snapshot = table.snapshot()
    assert len(snapshot.metadata["parts"]) == 3
    assert snapshot.schema == batch().schema
    assert snapshot.metadata["partition_values"] == {"day": "2026-11-22"}
    data = snapshot.scan(columns=["b", "a", "b"], row_offset=3, row_limit=8, batch_size=2).collect()
    assert data.schema.names == ["b", "a", "b"]
    assert [v for b in data.batches for v in b.column(1).to_pylist()] == list(range(3, 11))
    assert all(b.num_rows <= 2 for b in data.batches)
    assert list(snapshot.scan(row_limit=0)) == []
    assert list(snapshot.scan(row_offset=100)) == []
    assert sum(b.num_rows for b in snapshot.scan(columns=[])) == 15
    with pytest.raises(ValueError):
        list(snapshot.scan(byte_limit=1))
    with pytest.raises(ValueError):
        snapshot.scan(batch_size=0)
    with pytest.raises(ValueError):
        snapshot.scan(columns=["missing"])
    stream = snapshot.scan()
    stream.cancel()
    with pytest.raises(RuntimeError, match="cancelled"):
        next(stream)
    altered = snapshot.metadata
    altered["parts"].clear()
    assert len(snapshot.metadata["parts"]) == 3


def test_parts_checked_on_demand_and_orphans_ignored(tmp_path):
    table = ManifestTable(tmp_path)
    with table.open_writer(batch().schema) as writer:
        writer.write_batch(batch(), expected_position=0, key="first")
        writer.flush()
        writer.write_batch(batch(5), expected_position=5, key="second")
    snapshot = table.snapshot()
    (tmp_path / "unlisted.parquet").write_bytes(b"not data")
    second = tmp_path / snapshot.metadata["parts"][1]["key"]
    second.write_bytes(b"broken")
    assert values(snapshot, row_limit=5)["a"] == list(range(5))
    with pytest.raises(OSError) as error:
        values(snapshot)
    assert getattr(error.value, "kind", None) == "corrupt"
    with pytest.raises(ValueError) as error:
        values(ManifestTable(tmp_path, max_part_bytes=1).snapshot())
    assert getattr(error.value, "kind", None) == "invalid"


def test_parquet_schema_checked_against_manifest(tmp_path):
    table = ManifestTable(tmp_path)
    with table.open_writer(batch().schema) as writer:
        writer.write_batch(batch(), expected_position=0, key="first")
    manifest_path = tmp_path / "manifests/00000000000000000000/manifest.json"
    manifest = json.loads(manifest_path.read_text())
    part = manifest["parts"][0]
    path = tmp_path / part["key"]
    pq.write_table(pa.table({"different": range(5)}), path)
    encoded = path.read_bytes()
    part.update(size=len(encoded), sha256=hashlib.sha256(encoded).hexdigest())
    manifest_path.write_text(json.dumps(manifest))
    with pytest.raises(OSError) as error:
        values(table.snapshot())
    assert getattr(error.value, "kind", None) == "corrupt"


def test_recovery_and_empty_table(tmp_path):
    table = ManifestTable(tmp_path)
    writer = table.open_writer(batch().schema)
    token = RecoveryToken.from_json(writer.recovery_token.to_json())
    receipt = writer.finish()
    assert table.recover(token) == table.recover(token, retry=True) == receipt
    assert ManifestTable(tmp_path).recover(token) == receipt
    assert values(table.snapshot()) == {"a": [], "b": []}
    assert table.snapshot().schema == batch().schema
    with pytest.raises(ValueError):
        ManifestTable(tmp_path / "other").recover(token)
    with pytest.raises(FileNotFoundError):
        table.snapshot(100)
    with pytest.raises((OverflowError, ValueError)):
        table.snapshot(-1)


@pytest.mark.parametrize("options", [SinkOptions(target_part_bytes=0), SinkOptions(memory_limit=1), SinkOptions(max_history_reads=0)])
def test_invalid_writer_limits(tmp_path, options):
    with pytest.raises(ValueError):
        ManifestTable(tmp_path).open_writer(batch().schema, options=options)
    assert not list(tmp_path.iterdir())


@pytest.fixture
def s3_store():
    objects = {}
    state = {"hide_manifest": False, "lose_ack": False, "deny_marker": False, "defer_manifest": False, "part_gets": 0}
    lock = threading.Lock()

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, format, *args):
            pass

        def do_PUT(self):
            key = urlparse(self.path).path
            body = self.rfile.read(int(self.headers["Content-Length"]))
            assert self.headers.get("If-None-Match") == "*"
            with lock:
                if "/zarr/" in key and not key.endswith("/index"):
                    state.setdefault("blob_puts", []).append(key.rsplit("/", 1)[1])
                if key.endswith("/manifest.json") and state["defer_manifest"]:
                    status = 503
                elif key.endswith("/_SUCCESS") and state["deny_marker"]:
                    status = 403
                elif key in objects:
                    status = 412
                else:
                    objects[key] = body
                    status = 200
                if key.endswith("/manifest.json") and state["lose_ack"]:
                    state["hide_manifest"] = True
                    status = 503
            self.send_response(status)
            self.send_header("Content-Length", "0")
            self.end_headers()

        def do_GET(self):
            key = urlparse(self.path).path
            assert not urlparse(self.path).query, "table access must not list directories"
            with lock:
                body = objects.get(key)
                if self.command == "GET" and key.endswith(".parquet"):
                    state["part_gets"] += 1
                hidden = key.endswith("/manifest.json") and state["hide_manifest"]
            status = 403 if hidden else 404 if body is None else 200
            start, end = 0, len(body or b"")
            bounds = self.headers.get("Range")
            if status == 200 and bounds:
                a, b = bounds.removeprefix("bytes=").split("-")
                start, end = int(a), min(int(b) + 1, end) if b else end
                status = 206
            if "requests" in state:
                with lock:
                    state["requests"].append((self.command, key, end - start if self.command == "GET" and status in (200, 206) else 0))
            self.send_response(status)
            self.send_header("Content-Length", str(end - start if status in (200, 206) else 0))
            self.send_header("ETag", '"' + hashlib.sha256(body or b"").hexdigest() + '"')
            self.send_header("Last-Modified", "Sun, 22 Nov 2026 12:00:00 GMT")
            if status == 206:
                assert body is not None
                self.send_header("Content-Range", f"bytes {start}-{end - 1}/{len(body)}")
            self.end_headers()
            if self.command == "GET" and status in (200, 206):
                assert body is not None
                self.wfile.write(body[start:end])

        do_HEAD = do_GET

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    options = {"anon": True, "endpoint_url": f"http://127.0.0.1:{server.server_port}", "region": "us-east-1"}
    try:
        yield ManifestTable("s3://test/table", storage_options=options), state, options
    finally:
        server.shutdown()
        server.server_close()
        thread.join()


def test_s3_delete_recovers_after_lost_ack_without_reading_parts(s3_store):
    table, state, _ = s3_store
    with table.open_writer(batch().schema) as writer:
        writer.write_batch(batch(), expected_position=0, key="first")
    part_gets = state["part_gets"]
    state["lose_ack"] = True
    with pytest.raises(OSError) as failure:
        table.delete(expected_generation=0)
    assert getattr(failure.value, "kind", None) == "unknown_outcome"
    state.update(lose_ack=False, hide_manifest=False)
    receipt = table.recover(vars(failure.value)["recovery_token"])
    assert receipt.recovery.generation == 1
    assert state["part_gets"] == part_gets
    with pytest.raises(FileNotFoundError):
        table.snapshot()


def test_delete_ends_watch_and_hides_registered_source(tmp_path):
    table = ManifestTable(tmp_path)
    source = table.as_source("orders")
    with table.open_writer(batch().schema) as writer:
        writer.write_batch(batch(), expected_position=0, key="first")
    with table.watch() as watch:
        position = next(watch).position
    for invalid in (True, -1, None):
        with pytest.raises(ValueError):
            table.delete(expected_generation=invalid)
    table.delete(expected_generation=0)
    for read in (source.describe, source.metadata, source.schema, source.scan):
        with pytest.raises(FileNotFoundError):
            read("orders")
    with table.watch(start=position) as watch:
        assert list(watch) == []
        assert watch.end_reason == "replaced"
    with pytest.raises(OSError) as stale:
        table.delete(expected_generation=0)
    assert getattr(stale.value, "kind", None) == "conflict"


def test_s3_zarr_reuses_chunks_and_recovers_after_lost_ack(s3_store):
    _, state, options = s3_store
    dataset = GrowingZarr("s3://test/arrays", storage_options=options)
    sink = dataset.sink(ArrayInfo(["time", "asset"], [0, 2], "int64", {"asset": [10, 20]}, [2, 2]))
    values = np.arange(12, dtype="int64").reshape(6, 2)
    with sink.open_writer() as writer:
        first = writer.append(values[:3], expected_position=0, key="first")
    pinned = dataset.snapshot()
    digest = hashlib.sha256(values[:2].astype("<i8").tobytes()).hexdigest()
    assert state["blob_puts"].count(digest) == 1

    writer = sink.open_writer(mode="append")
    assert writer.append(values[:3], expected_position=0, key="first") == first
    writer.append(values[3:], expected_position=3, key="rest")
    writer.flush()
    np.testing.assert_array_equal(dataset.snapshot().open_group()["value"][:], values[:3])
    state["lose_ack"] = True
    with pytest.raises(OSError) as error:
        writer.finish()
    assert getattr(error.value, "kind", None) == "unknown_outcome"
    state.update(lose_ack=False, hide_manifest=False)
    assert dataset.recover(writer.recovery_token).complete
    assert writer.resolve().complete
    assert state["blob_puts"].count(digest) == 1
    np.testing.assert_array_equal(pinned.as_source().read_array("value").to_numpy(), values[:3])
    latest = dataset.snapshot()
    np.testing.assert_array_equal(latest.open_group()["asset"][:], [10, 20])
    np.testing.assert_array_equal(latest.as_source().read_array("value").to_numpy(), values)
    with dataset.watch() as watcher:
        np.testing.assert_array_equal(np.concatenate([item.batch.column(0).to_numpy_ndarray() for item in watcher]), values)


def test_s3_zarr_racing_writers(s3_store):
    _, _, options = s3_store
    dataset = GrowingZarr("s3://test/race", storage_options=options)
    sink = dataset.sink(ArrayInfo(["time"], [0], "int64", chunk_shape=[2]))
    with sink.open_writer() as writer:
        writer.append(np.array([0], dtype="int64"), expected_position=0, key="initial")
    with sink.open_writer(mode="append") as writer:
        writer.append(np.array([1], dtype="int64"), expected_position=1, key="second")
    barrier = threading.Barrier(2)

    def publish(n):
        writer = sink.open_writer(mode="append")
        writer.append(np.array([n], dtype="int64"), expected_position=2, key=str(n))
        barrier.wait(timeout=10)
        try:
            writer.finish()
            return n
        except OSError as error:
            assert getattr(error, "kind", None) == "conflict"
            return None

    with ThreadPoolExecutor(2) as pool:
        [winner] = [n for n in pool.map(publish, [2, 3]) if n is not None]
    assert dataset.snapshot(0).open_group()["value"][:].tolist() == [0]
    assert dataset.snapshot(1).open_group()["value"][:].tolist() == [0, 1]
    assert dataset.snapshot().open_group()["value"][:].tolist() == [0, 1, winner]


def test_uncertain_publication_can_be_resolved_without_duplicate_rows(s3_store):
    table, state, options = s3_store
    writer = table.open_writer(batch().schema)
    writer.write_batch(batch(), expected_position=0, key="first")
    token = writer.recovery_token
    state["lose_ack"] = True
    with pytest.raises(OSError) as error:
        writer.commit()
    assert getattr(error.value, "kind", None) == "unknown_outcome" and not getattr(error.value, "retry_safe", None)
    assert getattr(error.value, "recovery_token", None) == token
    with pytest.raises(OSError) as error:
        writer.abort()
    assert getattr(error.value, "kind", None) == "unknown_outcome"
    state.update(lose_ack=False, hide_manifest=False)
    receipt = writer.resolve()
    assert receipt.progress == 5
    assert ManifestTable("s3://test/table", storage_options=options).recover(token) == receipt
    writer.close()
    assert values(table.snapshot())["a"] == list(range(5))


def test_marker_failure_does_not_undo_complete_publication(s3_store):
    table, state, _ = s3_store
    writer = table.open_writer(batch().schema)
    writer.write_batch(batch(), expected_position=0, key="first")
    token = writer.recovery_token
    state["deny_marker"] = True
    receipt = writer.finish()
    assert receipt.complete and receipt.marker_error["kind"] == "permission_denied"
    assert table.snapshot().complete
    state["deny_marker"] = False
    assert table.recover(token).marker_error is None


def test_recovery_after_restart_can_resubmit_exact_candidate(s3_store):
    table, state, options = s3_store
    writer = table.open_writer(batch().schema)
    writer.write_batch(batch(), expected_position=0, key="first")
    token = writer.recovery_token
    state["defer_manifest"] = True
    with pytest.raises(OSError):
        writer.commit()
    del writer
    gc.collect()
    with pytest.raises(OSError) as error:
        table.recover(token)
    assert getattr(error.value, "kind", None) == "unknown_outcome"
    state["defer_manifest"] = False
    restarted = ManifestTable("s3://test/table", storage_options=options)
    receipt = restarted.recover(token, retry=True)
    assert receipt.progress == 5
    assert restarted.recover(token, retry=True) == receipt
    assert values(restarted.snapshot())["a"] == list(range(5))


def test_relative_local_path_remains_bound_after_chdir(tmp_path, monkeypatch):
    monkeypatch.chdir(tmp_path)
    table = ManifestTable("table")
    with table.open_writer(batch().schema) as writer:
        writer.write_batch(batch(), expected_position=0, key="first")
    other = tmp_path / "other"
    other.mkdir()
    monkeypatch.chdir(other)
    assert values(table.snapshot())["a"] == list(range(5))


def test_writer_schema_and_memory_validation_leaves_no_publication(tmp_path):
    table = ManifestTable(tmp_path)
    writer = table.open_writer(batch().schema, options=SinkOptions(target_part_bytes=128, memory_limit=1024))
    with pytest.raises(ValueError):
        writer.write_batch(pa.record_batch({"wrong": [1]}), expected_position=0, key="wrong")
    with pytest.raises(ValueError):
        writer.write_batch(batch(0, 10000), expected_position=0, key="large")
    writer.close()
    with pytest.raises(FileNotFoundError):
        table.snapshot()


def test_context_exit_preserves_exception_if_publication_cannot_be_aborted(s3_store):
    table, state, _ = s3_store
    state["defer_manifest"] = True
    with pytest.raises(OSError) as error, table.open_writer(batch().schema) as writer:
        writer.write_batch(batch(), expected_position=0, key="first")
        writer.commit()
    assert getattr(error.value, "kind", None) == "unknown_outcome"
    assert any("Writer abort failed" in note for note in error.value.__notes__)
    state["defer_manifest"] = False
    assert writer.resolve(retry=True).progress == 5
    writer.close()


def test_schema_metadata_round_trip(tmp_path):
    records = batch().replace_schema_metadata({b"source": b"example"})
    table = ManifestTable(tmp_path)
    with table.open_writer(records.schema) as writer:
        writer.write_batch(records, expected_position=0, key="first")
    snapshot = table.snapshot()
    assert snapshot.schema.equals(records.schema, check_metadata=True)
    decoded = next(snapshot.scan())
    assert decoded.equals(records, check_metadata=True)


@pytest.mark.parametrize("changes", [{"encoding": "arrow"}, {"options": {"unsupported": True}}])
def test_scan_rejects_unsupported_encoding_options(tmp_path, changes):
    table = ManifestTable(tmp_path)
    with table.open_writer(batch().schema) as writer:
        writer.write_batch(batch(), expected_position=0, key="first")
    path = tmp_path / "manifests/00000000000000000000/manifest.json"
    manifest = json.loads(path.read_text())
    manifest["parts"][0].update(changes)
    path.write_text(json.dumps(manifest))
    with pytest.raises(NotImplementedError):
        values(table.snapshot())


def test_watch_positions_include_s3_bucket_endpoint_and_exclude_credentials(s3_store):
    table, _, options = s3_store
    with table.open_writer(batch().schema) as writer:
        writer.write_batch(batch(), expected_position=0, key="first")
    saved = next(table.watch()).position
    for root, changed_options in [
        ("s3://different/table", options),
        ("s3://test/other", options),
        ("s3://test/table", {**options, "endpoint_url": "http://127.0.0.1:1"}),
    ]:
        with pytest.raises(ValueError, match="different source"):
            ManifestTable(root, storage_options=changed_options).watch(start=saved)
    credentialed = {**options, "anon": False, "key": "test-access-key", "secret": "test-secret-key"}
    resumed = ManifestTable("s3://test/table", storage_options=credentialed).watch(start=saved, idle_timeout=0)
    assert resumed.position == saved
    assert "test-access-key" not in saved.to_json() and "test-secret-key" not in saved.to_json()
    assert list(resumed) == []


def test_snapshot_cache_is_opt_in_and_retains_verified_bytes(tmp_path):
    table = ManifestTable(tmp_path)
    with table.open_writer(batch().schema) as writer:
        writer.write_batch(batch(), expected_position=0, key="first")
    cached = table.snapshot(cache_bytes=1024 * 1024)
    fresh = table.snapshot(cache_bytes=1024 * 1024)
    assert values(cached)["a"] == list(range(5))
    part = tmp_path / cached.metadata["parts"][0]["key"]
    part.write_bytes(b"bad")
    assert values(cached)["a"] == list(range(5))
    for snapshot in [fresh, table.snapshot()]:
        with pytest.raises(OSError, match="mismatch"):
            values(snapshot)
    with pytest.raises((ValueError, OverflowError)):
        table.snapshot(cache_bytes=-1)


def test_zarr_blob_retry_checks_bytes(s3_store, tmp_path):
    table, _, _ = s3_store
    native = table._native
    path = tmp_path / "staged"
    path.write_bytes(b"original")
    digest = hashlib.sha256(b"original").hexdigest()
    owner = f"{0:020}/{'a' * 32}"
    key = f"{owner}/{digest}"
    native._put_zarr_file(key, path, 8)
    native._put_zarr_file(key, path, 8)
    assert native._read_zarr_object(key, 8) == b"original"
    bad = f"{1:020}/{'b' * 32}/{digest}"
    native._put_zarr_object(bad, b"changed!")
    with pytest.raises(OSError) as exc:
        native._put_zarr_file(bad, path, 8)
    assert getattr(exc.value, "kind", None) == "conflict"
    path.write_bytes(b"changed!")
    with pytest.raises(OSError, match="staged Zarr file changed"):
        native._put_zarr_file(key, path, 8)
    assert native._read_zarr_object(key, 8) == b"original"


def test_zarr_legacy_index_and_blob(s3_store):
    from fsspec_data._zarr_objects import PinnedZarrFiles

    table, _, _ = s3_store
    native = table._native
    data = b"{}"
    digest = hashlib.sha256(data).hexdigest()
    publication = "a" * 32
    native._put_zarr_object(digest, data)
    native._put_zarr_object(publication, json.dumps({k: [digest, 2] for k in ("zarr.json", "value/zarr.json")}).encode())
    files = PinnedZarrFiles(native, 0, publication)
    assert files.index_path == f"zarr/indexes/{publication}"
    assert files.cat_file("value/zarr.json") == data


def test_large_zarr_index_round_trip(s3_store):
    from fsspec_data._zarr_objects import _INDEX_LIMIT, PinnedZarrFiles, _publish_index

    table, _, _ = s3_store
    native = table._native
    publication = "a" * 32
    owner = f"{0:020}/{publication}"
    payload = b"chunk"
    reference = [f"{owner}/{hashlib.sha256(payload).hexdigest()}", len(payload)]
    native._put_zarr_object(reference[0], payload)
    entries = {f"value/c/{i}": reference for i in range(66_000)}
    entries.update({"value/zarr.json": reference, "zarr.json": reference})
    assert len(json.dumps(entries, separators=(",", ":"))) > _INDEX_LIMIT
    _publish_index(native, owner, entries)
    pages = json.loads(native._read_zarr_object(f"{owner}/index", _INDEX_LIMIT))
    assert len(pages) > 8
    _, state, _ = s3_store
    state["requests"] = []
    files = PinnedZarrFiles(native, 0, publication)
    page_ids = {digest for _, _, digest in pages}

    def page_gets():
        return [key.rsplit("/", 1)[-1] for method, key, _ in state["requests"] if method == "GET" and key.rsplit("/", 1)[-1] in page_ids]

    assert set(page_gets()) == {digest for first, last, digest in pages if any(first <= k <= last for k in ("value/zarr.json", "zarr.json"))}
    state["requests"].clear()
    key = pages[0][0]
    assert files.cat_file(key) == payload
    assert files.info(key)["size"] == len(payload)
    assert files.ls(key, detail=False) == [key]
    assert page_gets() == [pages[0][2]]
    assert files.info("value/c")["type"] == "directory"
    assert files.entries == entries
    assert set(page_gets()) == page_ids
    state["requests"].clear()
    assert files.cat_file(key) == payload
    assert page_gets() == [pages[0][2]]


@pytest.mark.parametrize("fault", ["missing", "damaged", "overlap", "unsealed"])
def test_paged_zarr_reader_rejects_incomplete_index(s3_store, fault):
    from fsspec_data._zarr_objects import PinnedZarrFiles

    table, _, _ = s3_store
    native = table._native
    publication = "b" * 32
    owner = f"{0:020}/{publication}"
    page = json.dumps({k: ["a" * 64, 2] for k in ("zarr.json", "value/zarr.json")}).encode()
    digest = hashlib.sha256(page).hexdigest()
    directory = json.dumps([digest, digest] if fault == "overlap" else [digest]).encode()
    native._put_zarr_object(f"{owner}/index", directory)
    if fault != "unsealed":
        native._put_zarr_object(f"{owner}/index.sha256", hashlib.sha256(directory).digest())
    if fault != "missing":
        native._put_zarr_object(f"{owner}/{digest}", b"{}" if fault == "damaged" else page)
    with pytest.raises(
        OSError, match={"missing": "missing published", "damaged": "SHA-256", "overlap": "overlapping", "unsealed": "missing paged"}[fault]
    ):
        PinnedZarrFiles(native, 0, publication)


@pytest.mark.parametrize("fault", ["legacy", "wrong-range", "overlap", "missing", "damaged", "mixed"])
def test_zarr_page_directory_and_deferred_errors(s3_store, fault):
    from fsspec_data._zarr_objects import PinnedZarrFiles

    table, _, _ = s3_store
    native = table._native
    publication = "b" * 32
    owner = f"{0:020}/{publication}"
    directory = []
    for keys in [["asset/c/0"], ["value/zarr.json", "zarr.json"]]:
        raw = json.dumps({k: ["c" * 64, 4] for k in keys}).encode()
        digest = hashlib.sha256(raw).hexdigest()
        directory.append([keys[0], keys[-1], digest])
        if len(keys) == 2 or fault != "missing":
            native._put_zarr_object(f"{owner}/{digest}", b"bad" if fault == "damaged" and len(keys) == 1 else raw)
    if fault == "wrong-range":
        directory[0][1] = "asset/c/1"
    elif fault == "overlap":
        directory[0][1] = directory[1][0]
    elif fault == "legacy":
        directory = [digest for _, _, digest in directory]
    elif fault == "mixed":
        directory[1] = directory[1][2]
    encoded = json.dumps(directory).encode()
    native._put_zarr_object(f"{owner}/index", encoded)
    native._put_zarr_object(f"{owner}/index.sha256", hashlib.sha256(encoded).digest())
    if fault in ("overlap", "mixed"):
        with pytest.raises(OSError, match="page range"):
            PinnedZarrFiles(native, 0, publication)
    else:
        files = PinnedZarrFiles(native, 0, publication)
        assert files.info("zarr.json")["size"] == 4
        if fault == "legacy":
            assert files.info("asset/c/0")["size"] == 4
        else:
            with pytest.raises(OSError, match={"wrong-range": "key range", "missing": "missing published", "damaged": "SHA-256"}[fault]):
                files.ls("asset/c")


@pytest.mark.parametrize("limit", [8 * 1024 * 1024, 400], ids=["flat", "paged"])
def test_s3_zarr_region_shares_untouched_blobs(s3_store, monkeypatch, limit):
    monkeypatch.setattr("fsspec_data._zarr_objects._INDEX_LIMIT", limit)
    _, state, options = s3_store
    dataset = GrowingZarr("s3://test/correction", storage_options=options)
    sink = dataset.sink(ArrayInfo(["time"], [0], "int64", chunk_shape=[2]))
    values = np.arange(7, dtype="int64")
    with sink.open_writer() as writer:
        writer.append(values, expected_position=0, key="base")
    original = dataset.snapshot()
    state["lose_ack"] = True
    with pytest.raises(OSError) as error:
        dataset.write_region({"time": slice(3, 5)}, np.array([-1, -2], dtype="int64"), expected_generation=original.generation)
    assert getattr(error.value, "kind", None) == "unknown_outcome"
    state.update(lose_ack=False, hide_manifest=False)
    receipt = dataset.recover(vars(error.value)["recovery_token"])
    assert receipt.progress == len(values)
    latest = dataset.snapshot()
    np.testing.assert_array_equal(original.open_group()["value"][:], values)
    np.testing.assert_array_equal(latest.open_group()["value"][:], [0, 1, 2, -1, -2, 5, 6])
    for i in range(4):
        key = f"value/c/{i}"
        assert (original._files.entries[key] == latest._files.entries[key]) == (i in (0, 3))


@pytest.mark.parametrize("storage", ["local", "s3"])
def test_tiled_zarr_append_and_correction(tmp_path, s3_store, storage):
    _, _, options = s3_store
    dataset = GrowingZarr(tmp_path) if storage == "local" else GrowingZarr("s3://test/tiles", storage_options=options)
    layout = ArrayInfo(["time", "asset", "field"], [0, 5, 3], "int64", chunk_shape=[3, 2, 2])
    sink = dataset.sink(layout)
    values = np.arange(105, dtype="int64").reshape(7, 5, 3)
    with sink.open_writer() as writer:
        writer.append(values[:4], expected_position=0, key="opening")
    opening = dataset.snapshot()
    with sink.open_writer(mode="append") as writer:
        writer.append(values[4:], expected_position=4, key="rest")
        writer.finish()
    before = dataset.snapshot()
    patch = -1 - np.arange(4, dtype="int64").reshape(2, 2, 1)
    dataset.write_region({"time": [6, 1], "asset": [4, 0], "field": [2]}, patch, expected_generation=before.generation)
    after = dataset.snapshot()
    expected = values.copy()
    expected[np.ix_([6, 1], [4, 0], [2])] = patch
    np.testing.assert_array_equal(opening.open_group()["value"][:], values[:4])
    np.testing.assert_array_equal(before.open_group()["value"][:], values)
    np.testing.assert_array_equal(after.open_group()["value"][:], expected)
    assert after.complete and after.open_group()["value"].chunks == (3, 2, 2)
    result = after.as_source().read_array("value", {"time": [6, 1], "asset": [4, 0], "field": [2]})
    np.testing.assert_array_equal(result.to_numpy(), patch)
    with dataset.watch() as watcher:
        np.testing.assert_array_equal(np.concatenate([item.batch.column(0).to_numpy_ndarray() for item in watcher]), expected)
    for i, j, k in np.ndindex(3, 3, 2):
        key = f"value/c/{i}/{j}/{k}"
        if storage == "s3":
            shared = before._files.entries[key] == after._files.entries[key]
        else:
            shared = os.path.samefile(before.path / key, after.path / key)
        assert shared == (i == 1 or j == 1 or k == 0)


def test_manifest_projection_replays_published_rows_with_target_schema(tmp_path):
    table = ManifestTable(tmp_path)
    target = batch().schema.with_metadata({"table": "orders"})
    with table.open_writer(target):
        pass
    original = table.snapshot()
    projected = pa.record_batch({"b": ["two"], "unused": [False], "a": [2]})
    with pytest.raises(ValueError) as incompatible:
        table.open_writer(projected.schema, mode="append", options=SinkOptions(schema_policy="compatible"))
    assert getattr(incompatible.value, "kind", None) == "invalid"
    with table.open_writer(projected.schema, mode="append", options=SinkOptions(schema_policy="projection")) as writer:
        assert writer.schema.equals(target, check_metadata=True)
        saved = writer.write_batch(projected, expected_position=0, key="second")
    normalized = pa.record_batch([[2], ["two"]], schema=target)
    with table.open_writer(target, mode="append") as writer:
        assert writer.write_batch(normalized, expected_position=0, key="second") == saved
        with pytest.raises(ValueError) as mismatch:
            writer.write_batch(projected, expected_position=1, key="different")
        assert getattr(mismatch.value, "kind", None) == "invalid"
        assert writer.position == 1
    latest = table.snapshot()
    assert latest.schema.equals(target, check_metadata=True)
    assert latest.metadata["table_id"] == original.metadata["table_id"]
    assert original.progress == 0 and values(latest) == {"a": [2], "b": ["two"]}


def test_manifest_coercion_rejects_invalid_rows_before_accepting_key(tmp_path):
    table = ManifestTable(tmp_path)
    schema = pa.schema([pa.field("order", pa.int64(), nullable=False)])
    with table.open_writer(schema, options=SinkOptions(schema_policy="coerce")) as writer:
        for value in (None, "invalid"):
            with pytest.raises(ValueError) as bad:
                writer.write_batch(pa.record_batch({"order": pa.array([value], type=pa.string())}), expected_position=0, key="first")
            assert getattr(bad.value, "kind", None) == "invalid" and writer.position == 0
        writer.write_batch(pa.record_batch({"order": ["42"]}), expected_position=0, key="first")
        with pytest.raises(OSError) as conflict:
            writer.write_batch(pa.record_batch({"order": ["41"]}), expected_position=0, key="first")
        assert getattr(conflict.value, "kind", None) == "conflict"
        late_error = pa.record_batch({"order": ["3"] * 1024 + ["invalid"]})
        with pytest.raises(ValueError):
            writer.write_batch(late_error, expected_position=1, key="second")
        assert writer.position == 1
        writer.write_batch(pa.record_batch({"order": ["7"]}), expected_position=1, key="second")
    assert values(table.snapshot()) == {"order": [42, 7]}


@pytest.mark.parametrize("complete", [False, True])
def test_rewrite_compacts_parts_and_preserves_pinned_table(tmp_path, complete):
    table = ManifestTable(tmp_path)
    options = SinkOptions(partition_values={"day": "2026-12-08"})
    schema = batch().schema.with_metadata({"dataset": "sales"})
    with table.open_writer(schema, options=options) as writer:
        for i in range(4):
            writer.write_batch(batch(i, 1).replace_schema_metadata(schema.metadata), expected_position=i, key=str(i))
            writer.flush()
        if complete:
            writer.finish()
    before = table.snapshot()
    assert len(before.metadata["parts"]) == 4
    with table.watch() as watch:
        saved = next(watch).position
    receipt = table.rewrite(expected_generation=before.generation, options=SinkOptions(target_part_bytes=1024 * 1024))
    after = table.snapshot()
    assert len(after.metadata["parts"]) == 1
    assert receipt.progress == receipt.num_rows == 4 and receipt.complete == complete
    assert after.generation == before.generation + 1 and after.metadata["table_id"] != before.metadata["table_id"]
    assert after.schema.equals(schema, check_metadata=True)
    assert after.metadata["partition_values"] == before.metadata["partition_values"]
    assert values(before) == values(after) == batch(0, 4).to_pydict()
    if not complete:
        with table.watch(start=saved) as resumed:
            list(resumed)
            assert resumed.end_reason == "replaced"
    with pytest.raises(OSError) as conflict:
        table.rewrite(expected_generation=before.generation)
    assert getattr(conflict.value, "kind", None) == "conflict"


def test_rewrite_migrates_schema_and_aborts_after_late_conversion_error(tmp_path):
    table = ManifestTable(tmp_path)
    schema = pa.schema([("id", pa.string()), ("value", pa.int32())])
    with table.open_writer(schema) as writer:
        for i, key in enumerate(["1", "bad"]):
            writer.write_batch(pa.record_batch([[key], [10]], schema=schema), expected_position=i, key=key)
            writer.flush()
    pinned = table.snapshot()
    with pytest.raises(ValueError):
        table.rewrite(
            expected_generation=pinned.generation, schema=pa.schema([("id", pa.int64()), ("value", pa.int32())]), options={"schema_policy": "coerce"}
        )
    assert table.snapshot().generation == pinned.generation
    with pytest.raises(ValueError):
        table.rewrite(expected_generation=pinned.generation, schema=pa.schema([("id", pa.string())]))
    table.rewrite(expected_generation=pinned.generation, schema=pa.schema([("id", pa.string())]), options={"schema_policy": "projection"})
    assert values(table.snapshot()) == {"id": ["1", "bad"]}
    assert values(pinned) == {"id": ["1", "bad"], "value": [10, 10]}


def test_empty_rewrite_validates_schema_and_preserves_completion(tmp_path):
    table = ManifestTable(tmp_path)
    with table.open_writer(batch().schema) as writer:
        writer.finish()
    invalid = pa.schema([("missing", pa.string())])
    with pytest.raises(ValueError):
        table.rewrite(expected_generation=0, schema=invalid, options={"schema_policy": "projection"})
    receipt = table.rewrite(expected_generation=0)
    assert receipt.complete and receipt.progress == 0
    assert table.snapshot().metadata["parts"] == []


def test_s3_rewrite_recovers_after_lost_ack(s3_store):
    table, state, _ = s3_store
    with table.open_writer(batch().schema) as writer:
        writer.write_batch(batch(), expected_position=0, key="original")
    pinned = table.snapshot()
    state["lose_ack"] = True
    with pytest.raises(OSError) as failure:
        table.rewrite(expected_generation=pinned.generation)
    assert getattr(failure.value, "kind", None) == "unknown_outcome"
    state.update(lose_ack=False, hide_manifest=False)
    receipt = table.recover(vars(failure.value)["recovery_token"])
    assert receipt.recovery.generation == pinned.generation + 1
    assert values(pinned) == values(table.snapshot()) == batch().to_pydict()
