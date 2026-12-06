from uuid import uuid4

import pyarrow as pa

from fsspec_data import ManifestTable, SourcePosition, WatchEnd, WatchRequest, open_source, register_source


def test_rust_watch_provider_consumed_by_python_and_c(extension):
    source, path = open_source("watch-fixture://rows")
    watcher = source.watch(path, request=WatchRequest(batch_size=1))
    first = next(watcher)
    assert first.batch.to_pydict() == {"value": [1]}
    start = SourcePosition.from_json(first.position.to_json())
    watcher.close()
    with source.watch(path, request=WatchRequest(start=start)) as watcher:
        assert [v for item in watcher for v in item.batch.column(0).to_pylist()] == [2, 3]
        assert watcher.end_reason == WatchEnd.COMPLETE
    assert extension.fixture_watch(b"watch-fixture://rows") == 3


def test_python_registered_manifest_source_consumed_by_rust(extension, tmp_path):
    table = ManifestTable(tmp_path)
    batch = pa.record_batch({"value": [4, 5]})
    writer = table.open_writer(batch.schema)
    writer.write_batch(batch, expected_position=0, key="rows")
    writer.finish()
    protocol = "watch-" + uuid4().hex
    register_source(protocol, lambda url, options: (table.as_source("rows"), "rows"))
    assert extension.fixture_watch(f"{protocol}://rows".encode()) == 2


def test_kafka_watch_consumed_through_rust_registry(extension):
    import inspect
    import os

    import pytest

    kafka = pytest.importorskip("fsspec_kafka")
    bootstrap = os.environ.get("KAFKA_TEST_BOOTSTRAP")
    if not bootstrap or "source_id" not in inspect.signature(kafka.KafkaFileSystem.__init__).parameters:
        pytest.skip("local broker and Kafka shared-watch adapter required")
    config = {"bootstrap.servers": bootstrap}
    topic = "shared-watch-" + uuid4().hex
    fs = kafka.KafkaFileSystem(**config, source_id=topic, allow_admin=True, partitions=1, skip_instance_cache=True)
    fs.mkdir(topic)
    try:
        with kafka.TransactionalProducer(config, transactional_id=topic) as producer:
            producer.produce(topic, [kafka.ProducerMessage(b"one", partition=0), kafka.ProducerMessage(None, partition=0)])
        protocol = "watch-kafka-" + uuid4().hex
        register_source(protocol, lambda url, options: (fs, topic))
        assert extension.fixture_watch(f"{protocol}://{topic}".encode()) == 2
    finally:
        fs.rmdir(topic)


def test_old_provider_does_not_receive_watch_operations(legacy_extension):
    import pytest

    source, path = open_source("legacy-rust-fixture://rows")
    with pytest.raises(ValueError, match="no watch facet"):
        source.watch(path)


def test_python_watch_callback_can_reenter_through_detached_foreign_module(extension, tmp_path):
    from fsspec_data import DataSource

    table = ManifestTable(tmp_path)
    batch = pa.record_batch({"value": [1]})
    writer = table.open_writer(batch.schema)
    writer.write_batch(batch, expected_position=0, key="one")
    writer.finish()

    class Reentrant(DataSource):
        def watch(self, path, *, request=None):
            # CDLL releases the GIL while an outer fsspec-data callback is active.
            # The foreign scan re-enters Python codec discovery in that module.
            assert extension.fixture_scan(b"rust-fixture://rows", b"{}") == 2
            return table.as_source("rows").watch(path, request=request)

    protocol = "watch-reentrant-" + uuid4().hex
    register_source(protocol, lambda url, options: (Reentrant(), "rows"))
    assert extension.fixture_watch(f"{protocol}://rows".encode()) == 1


def test_installed_growing_zarr_writer_and_watch_in_rust(extension, tmp_path):
    import json

    import numpy as np

    from fsspec_data import ArrayInfo, open_sink

    url = (tmp_path / "sensor").as_uri().replace("file:", "growing-zarr:", 1)
    layout = ArrayInfo(["time"], [0], "int64", chunk_shape=[3])
    options = {"layout": json.dumps(layout.to_dict())}
    open_sink(url, options=options)
    source, path = open_source(url)
    assert extension.fixture_write(url.encode(), json.dumps(options).encode()) == 2
    # The Rust writer committed and left the dataset open. Complete it from Python.
    with open_sink(url).open_writer(mode="append") as writer:
        writer.finish()
    assert extension.fixture_watch(url.encode()) == 2
    np.testing.assert_array_equal(source.read_array(path).to_numpy(), [11, 22])

    url = (tmp_path / "matrix").as_uri().replace("file:", "growing-zarr:", 1)
    layout = ArrayInfo(["x", "y"], [0, 2], "int64", chunk_shape=[2, 2])
    with open_sink(url, options={"layout": layout.to_dict()}).open_writer() as writer:
        writer.append(np.array([[1, 2], [3, 4]], dtype="int64"), expected_position=0, key="matrix")
        writer.finish()
    open_source(url)
    assert extension.fixture_array(url.encode()) == 7
    assert extension.fixture_watch(url.encode()) == 2

    copied_url = (tmp_path / "copied").as_uri().replace("file:", "growing-zarr:", 1)
    with open_sink(copied_url, options={"layout": layout.to_dict()}).open_writer():
        pass
    assert extension.fixture_copy_watch(url.encode(), copied_url.encode()) == 2
    copied, path = open_source(copied_url)
    np.testing.assert_array_equal(copied.read_array(path).to_numpy(), [[1, 2], [3, 4]])
