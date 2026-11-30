import ctypes
import importlib.metadata
import json
import os
import time
from uuid import uuid4

import pytest

from fsspec_data import DEFAULT_SINKS, DEFAULT_SOURCES, open_source


def entries(monkeypatch, protocol, package, source, sink):
    original = importlib.metadata.entry_points

    def discover(*, group):
        if group not in {"fsspec_data.sources", "fsspec_data.sinks"}:
            return original(group=group)
        function = source if group == "fsspec_data.sources" else sink
        return [importlib.metadata.EntryPoint(name=protocol, value=f"{package}.data_registry:{function}", group=group)]

    monkeypatch.setattr(importlib.metadata, "entry_points", discover)
    monkeypatch.setattr(DEFAULT_SOURCES, "_entry_points", None)
    monkeypatch.setattr(DEFAULT_SINKS, "_entry_points", None)


def test_sqlite_native_url_sink_and_rendered_view(extension, tmp_path, monkeypatch):
    pytest.importorskip("fsspec_db.data_registry")
    entries(monkeypatch, "db+sqlite", "fsspec_db", "open_sqlite_source", "open_sqlite_sink")
    url = f"db+sqlite://{tmp_path}/app.db/main/orders"
    assert extension.fixture_write(url.encode(), b"{}") == 2
    assert extension.fixture_scan(url.encode(), b"{}") == 2
    output = ctypes.create_string_buffer(1024)
    length = extension.fixture_render_csv(url.encode(), b"{}", output, len(output))
    assert output.raw[:length] == b"value\n11\n22\n"
    source, path = open_source(url)
    assert source.scan(path).read_all().to_pydict() == {"value": [11, 22]}


def test_kafka_native_url_sink_and_source(extension, monkeypatch):
    pytest.importorskip("fsspec_kafka.data_registry")
    bootstrap = os.environ.get("KAFKA_TEST_BOOTSTRAP")
    if not bootstrap:
        pytest.skip("KAFKA_TEST_BOOTSTRAP is not set")
    from fsspec_kafka import KafkaFileSystem

    entries(monkeypatch, "kafka", "fsspec_kafka", "open_kafka_source", "open_kafka_sink")
    config = {"bootstrap.servers": bootstrap}
    data, metadata = [f"registry-{uuid4().hex}" for _ in range(2)]
    admin = KafkaFileSystem(**config, allow_admin=True, skip_instance_cache=True)
    created = []
    try:
        for topic, policy in [(data, "delete"), (metadata, "compact")]:
            creator = KafkaFileSystem(
                **config,
                allow_admin=True,
                partitions=1,
                topic_config={"cleanup.policy": policy, "retention.ms": "-1", "retention.bytes": "-1"},
                skip_instance_cache=True,
            )
            creator.mkdir(topic)
            created.append(topic)
        deadline = time.monotonic() + 15
        for topic in created:
            while True:
                try:
                    admin.info(f"{topic}/0")
                    break
                except OSError:
                    if time.monotonic() > deadline:
                        raise
                    time.sleep(0.05)
        url = f"kafka://{data}".encode()
        assert extension.fixture_write(url, json.dumps({**config, "metadata_topic": metadata}).encode()) == 2
        assert extension.fixture_scan(url, json.dumps(config).encode()) == 2
    finally:
        for topic in created:
            admin.rmdir(topic)
