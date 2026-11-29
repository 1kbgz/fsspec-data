"""Optional live tests: KAFKA_TEST_BOOTSTRAP must name a disposable broker."""

import json
import os
import time
import uuid

import pyarrow as pa
import pytest

from fsspec_data import DEFAULT_REGISTRY, DataSource, DataViewFileSystem, Facet, Node, SinkBinding, SinkDataSource

BOOTSTRAP = os.environ.get("KAFKA_TEST_BOOTSTRAP", "")
pytestmark = pytest.mark.skipif(not BOOTSTRAP, reason="KAFKA_TEST_BOOTSTRAP not set")
FORMATS = ["parquet", "csv", "arrow", "jsonl", "avro"]
SCHEMA = pa.schema([("id", pa.int64())])


@pytest.fixture
def destination():
    kafka = pytest.importorskip("fsspec_kafka")
    config = {"bootstrap.servers": BOOTSTRAP}
    topics = [f"fsspec-data-write-{uuid.uuid4().hex}" for _ in range(2)]
    fs = kafka.KafkaFileSystem(**config, allow_admin=True, skip_instance_cache=True)
    created = []
    try:
        for topic, policy in zip(topics, ["delete", "compact"], strict=True):
            admin = kafka.KafkaFileSystem(
                **config,
                allow_admin=True,
                partitions=1,
                topic_config={"cleanup.policy": policy, "retention.ms": "-1", "retention.bytes": "-1"},
                skip_instance_cache=True,
            )
            admin.mkdir(topic)
            created.append(topic)
        for topic in topics:
            deadline = time.monotonic() + 15
            while True:
                try:
                    fs.info(f"{topic}/0")
                    break
                except OSError:
                    assert time.monotonic() < deadline
                    time.sleep(0.05)
        sink = kafka.KafkaTableSink(config, *topics)
        with sink.open_writer(SCHEMA) as writer:
            writer.write_batch(pa.record_batch({"id": [1, 2]}, schema=SCHEMA), expected_position=0, key="initial")
        yield sink, fs, topics[0]
    finally:
        for topic in created:
            fs.rmdir(topic)


@pytest.mark.parametrize("format", FORMATS)
def test_kafka_encoded_append_retry_and_rejection(destination, format):
    sink, fs, topic = destination

    class ValueTable(DataSource):
        # The sink schema describes message values, excluding Kafka envelope columns.
        def describe(self, path):
            return Node(topic, [Facet.TABLE])

        def schema(self, path):
            return SCHEMA

    source = SinkDataSource(ValueTable(), {topic: SinkBinding(sink, modes={"append"})})
    view = DataViewFileSystem(topic, source=source, mapping={"table": FORMATS}, batch_size=1)
    path = f"{topic}.{format}"
    payload = DEFAULT_REGISTRY.get(format).encode_batches([pa.record_batch({"id": [3, 4]}, schema=SCHEMA)])
    for _ in range(2):
        with view.open(path, "ab", key="upload", expected_position=2) as file:
            file.write(payload)
        assert file.receipt.progress == 4
    with pytest.raises(NotImplementedError, match="replace"):
        view.open(path, "wb")
    with pytest.raises(ValueError), view.open(f"{topic}.jsonl", "ab") as file:
        file.write(b'{"id":5}\n{"id":6,"unexpected":7}\n')
    deadline = time.monotonic() + 15
    while True:
        table = pa.ipc.open_stream(fs.cat_file(f"{topic}/0.arrow?start=0&limit=1000")).read_all()
        values = [json.loads(value) for value in table.column("value").to_pylist()]
        if len(values) >= 4:
            break
        assert time.monotonic() < deadline
        time.sleep(0.05)
    assert values == [{"id": 1}, {"id": 2}, {"id": 3}, {"id": 4}]
