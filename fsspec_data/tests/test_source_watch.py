import threading
from dataclasses import replace

import pyarrow as pa
import pytest

from fsspec_data import Facet, ManifestTable, SourcePosition, WatchEnd, WatchRequest
from fsspec_data.interchange import _rust
from fsspec_data.registration import _NativeSource


def publish(table, values, mode="create", complete=False):
    batch = pa.record_batch({"value": values})
    writer = table.open_writer(batch.schema, mode=mode)
    writer.write_batch(batch, expected_position=writer.position, key=str(values))
    (writer.finish if complete else writer.commit)()


def test_manifest_source_resume_projection_and_completion(tmp_path):
    table = ManifestTable(tmp_path)
    publish(table, [1, 2])
    source = table.as_source("rows")
    assert source.describe("rows").has(Facet.WATCH)
    with source.watch("rows", request=WatchRequest(batch_size=1, columns=["value", "value"])) as watcher:
        first = next(watcher)
        assert first.batch.num_columns == 2
        saved = SourcePosition.from_json(first.position.to_json())
    publish(table, [3], mode="append", complete=True)
    with table.as_source("rows").watch("rows", request=WatchRequest(start=saved)) as watcher:
        assert [v for item in watcher for v in item.batch.column(0).to_pylist()] == [2, 3]
        assert watcher.end_reason == WatchEnd.COMPLETE
        assert watcher.position.cursor["progress"] == 3
    for bad in [replace(saved, path="other"), replace(saved, source="other"), replace(saved, generation="99")]:
        with pytest.raises(ValueError):
            source.watch("rows", request=WatchRequest(start=bad))


def test_manifest_replacement_idle_and_limits(tmp_path):
    table = ManifestTable(tmp_path)
    publish(table, [1])
    source = table.as_source()
    watcher = source.watch("")
    saved = next(watcher).position
    idle = source.watch("", request=WatchRequest(start=saved, idle_timeout_ms=0))
    assert list(idle) == [] and idle.end_reason == WatchEnd.IDLE_TIMEOUT
    publish(table, [2], mode="replace")
    assert list(watcher) == [] and watcher.end_reason == WatchEnd.REPLACED
    assert watcher.position == saved
    watcher = source.watch("", request=WatchRequest(max_batch_bytes=1))
    saved = watcher.position
    with pytest.raises(ValueError):
        next(watcher)
    assert watcher.position == saved


def test_python_provider_relay_cancels_blocked_native_consumer(tmp_path):
    table = ManifestTable(tmp_path)
    publish(table, [1])
    source = _NativeSource(_rust.wrap_data_source(table.as_source()))
    watcher = source.watch("")
    saved = next(watcher).position
    results = []
    started = threading.Event()

    def consume():
        started.set()
        results.append(list(watcher))

    thread = threading.Thread(target=consume)
    thread.start()
    started.wait(2)
    watcher.cancel()
    thread.join(5)
    assert not thread.is_alive()
    assert results == [[]]
    assert watcher.end_reason == WatchEnd.CANCELLED
    assert watcher.position == saved
    watcher.close()


def test_invalid_python_watch_metadata_closes_provider():
    from fsspec_data import DataSource

    class Reader:
        closed = 0
        schema = None

        def close(self):
            self.closed += 1

    class Provider(DataSource):
        def watch(self, path, *, request=None):
            return reader

    reader = Reader()
    source = _NativeSource(_rust.wrap_data_source(Provider()))
    with pytest.raises((TypeError, ValueError, OSError)):
        source.watch("rows")
    assert reader.closed == 1


def test_seconds_and_legacy_watch_requests_share_wire_format():
    seconds = WatchRequest(poll_interval=0.015, idle_timeout=0)
    legacy = WatchRequest(poll_interval_ms=15, idle_timeout_ms=0)
    assert seconds == WatchRequest.from_json(legacy.to_json())
    assert seconds.to_json() == legacy.to_json()
    assert replace(seconds, batch_size=1).poll_interval_ms == 15
    assert WatchRequest(poll_interval=0.0001).poll_interval_ms == 1


@pytest.mark.parametrize(
    "options", [{"idle_timeout": -1}, {"poll_interval": 0}, {"poll_interval": float("nan")}, {"idle_timeout_ms": 0, "idle_timeout": 0}]
)
def test_invalid_watch_intervals(options):
    with pytest.raises(ValueError):
        WatchRequest(**options)
