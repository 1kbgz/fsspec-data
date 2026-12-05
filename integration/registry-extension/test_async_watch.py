import asyncio
import threading
from dataclasses import replace
from uuid import uuid4

import pyarrow as pa
import pytest

from fsspec_data import DataSource, SourcePosition, SourceWatchBatch, WatchEnd, WatchRequest, open_source, register_source


def test_independent_rust_async_watch_resume_and_bounds(extension):
    async def run():
        source, path = open_source("watch-fixture://rows")
        async with await source.watch_async(path, request=WatchRequest(batch_size=1)) as stream:
            first = await anext(stream)
            assert first.batch.to_pydict() == {"value": [1]}
        async with await source.watch_async(path, request=WatchRequest(start=first.position)) as stream:
            assert [v async for item in stream for v in item.batch.column(0).to_pylist()] == [2, 3]
            assert stream.end_reason == WatchEnd.COMPLETE
        async with await source.watch_async(path, request=WatchRequest(max_batch_bytes=1)) as stream:
            initial = stream.position
            with pytest.raises((ValueError, OSError)):
                await anext(stream)
            assert stream.position == initial
        assert await asyncio.to_thread(extension.fixture_watch_async, b"watch-fixture://rows") == 3

    asyncio.run(run())


def test_python_watch_on_separate_loop_consumed_through_rust_and_c(extension):
    loop = asyncio.new_event_loop()
    running = threading.Event()
    closed = threading.Event()

    def serve():
        asyncio.set_event_loop(loop)
        loop.call_soon(running.set)
        loop.run_forever()

    thread = threading.Thread(target=serve)
    thread.start()
    assert running.wait(5)

    class Reader:
        schema = pa.schema([("value", pa.int64())])
        position = SourcePosition("python", "rows", "1", 0)
        end_reason = None

        def __aiter__(self):
            return self

        async def __anext__(self):
            assert asyncio.get_running_loop() is loop
            if self.position.cursor == 2:
                self.end_reason = WatchEnd.COMPLETE
                raise StopAsyncIteration
            self.position = replace(self.position, cursor=self.position.cursor + 1)
            return SourceWatchBatch(pa.record_batch({"value": [self.position.cursor]}), self.position)

        async def aclose(self):
            assert asyncio.get_running_loop() is loop
            closed.set()

    class Provider(DataSource):
        asyncio_loop = loop

        async def watch_async(self, path, *, request, deadline):
            assert asyncio.get_running_loop() is loop
            return Reader()

    protocol = "async-watch-" + uuid4().hex
    try:
        register_source(protocol, lambda url, options: (Provider(), "rows"))
        assert extension.fixture_watch_async(f"{protocol}://rows".encode()) == 2
        assert closed.is_set()
    finally:
        loop.call_soon_threadsafe(loop.stop)
        thread.join(5)
        assert not thread.is_alive()
        loop.close()


def test_legacy_provider_rejects_watch_without_new_operations(legacy_extension):
    async def run():
        source, path = open_source("legacy-rust-fixture://rows")
        with pytest.raises((ValueError, NotImplementedError), match="watch facet"):
            await source.watch_async(path)

    asyncio.run(run())


def test_kafka_async_watch_through_independent_rust_consumer(extension):
    import inspect
    import os

    kafka = pytest.importorskip("fsspec_kafka")
    bootstrap = os.environ.get("KAFKA_TEST_BOOTSTRAP")
    if not bootstrap or "source_id" not in inspect.signature(kafka.KafkaFileSystem.__init__).parameters:
        pytest.skip("local broker and Kafka shared-watch adapter required")
    config = {"bootstrap.servers": bootstrap}
    topic = "async-watch-" + uuid4().hex
    fs = kafka.KafkaFileSystem(**config, source_id=topic, allow_admin=True, partitions=1, skip_instance_cache=True)
    fs.mkdir(topic)
    try:
        with kafka.TransactionalProducer(config, transactional_id=topic) as producer:
            producer.produce(topic, [kafka.ProducerMessage(b"one", partition=0), kafka.ProducerMessage(None, partition=0)])
        protocol = "async-watch-kafka-" + uuid4().hex
        register_source(protocol, lambda url, options: (fs, topic))
        assert extension.fixture_watch_async(f"{protocol}://{topic}".encode()) == 2
    finally:
        fs.rmdir(topic)
