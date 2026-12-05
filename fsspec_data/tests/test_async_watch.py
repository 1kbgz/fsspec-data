import asyncio
import threading
from dataclasses import replace

import pyarrow as pa
import pytest

from fsspec_data import DataSource, ManifestTable, SinkDataSource, SourcePosition, SourceWatchBatch, WatchEnd, WatchRequest
from fsspec_data.interchange import _rust
from fsspec_data.registration import _NativeSource


def publish(table, values, mode="create", complete=False):
    batch = pa.record_batch({"value": values})
    writer = table.open_writer(batch.schema, mode=mode)
    writer.write_batch(batch, expected_position=writer.position, key=str(values))
    (writer.finish if complete else writer.commit)()


def test_manifest_async_resume_replacement_idle_and_limits(tmp_path):
    async def run():
        table = ManifestTable(tmp_path)
        publish(table, [1, 2])
        source = SinkDataSource(table.as_source("rows"), {})
        async with await source.watch_async("rows", request=WatchRequest(batch_size=1)) as watcher:
            first = await anext(watcher)
            assert first.batch.to_pydict() == {"value": [1]}
        publish(table, [3], mode="append", complete=True)
        async with await source.watch_async("rows", request=WatchRequest(start=first.position)) as watcher:
            assert [v async for item in watcher for v in item.batch.column(0).to_pylist()] == [2, 3]
            assert watcher.end_reason == WatchEnd.COMPLETE
        async with await source.watch_async("rows", request=WatchRequest(max_batch_bytes=1)) as watcher:
            initial = watcher.position
            with pytest.raises(ValueError):
                await anext(watcher)
            assert watcher.position == initial
        publish(table, [4], mode="replace")
        async with await source.watch_async("rows") as watcher:
            saved = (await anext(watcher)).position
            async with await source.watch_async("rows", request=WatchRequest(start=saved, idle_timeout_ms=0)) as idle:
                assert [item async for item in idle] == []
                assert idle.end_reason == WatchEnd.IDLE_TIMEOUT
            publish(table, [5], mode="replace")
            assert [item async for item in watcher] == []
            assert watcher.end_reason == WatchEnd.REPLACED
            assert watcher.position == saved
        with pytest.raises(ValueError):
            await source.watch_async("rows", request=WatchRequest(start=replace(saved, source="other")))

    asyncio.run(run())


class AsyncReader:
    schema = pa.schema([("value", pa.int64())])

    def __init__(self, loop, start=None):
        self.loop = loop
        self.position = start or SourcePosition("provider", "rows", "1", 0)
        self.end_reason = None
        self.entered = asyncio.Event()
        self.gate = asyncio.Event()
        self.gate.set()
        self.cleanup_started = asyncio.Event()
        self.cleanup_gate = asyncio.Event()
        self.cleanup_gate.set()
        self.calls = 0
        self.closed = 0
        self.invalid = False

    def __aiter__(self):
        return self

    async def __anext__(self):
        assert asyncio.get_running_loop() is self.loop
        self.calls += 1
        self.entered.set()
        try:
            await self.gate.wait()
        except asyncio.CancelledError:
            self.cleanup_started.set()
            await self.cleanup_gate.wait()
            raise
        if self.position.cursor == 2:
            self.end_reason = WatchEnd.COMPLETE
            raise StopAsyncIteration
        self.position = replace(self.position, cursor=self.position.cursor + 1)
        batch = pa.record_batch({"wrong" if self.invalid else "value": [self.position.cursor]})
        return SourceWatchBatch(batch, self.position)

    async def aclose(self):
        assert asyncio.get_running_loop() is self.loop
        self.closed += 1


class AsyncProvider(DataSource):
    def __init__(self, loop):
        self.asyncio_loop = loop
        self.readers = []

    async def watch_async(self, path, *, request, deadline):
        assert asyncio.get_running_loop() is self.asyncio_loop
        reader = AsyncReader(self.asyncio_loop, request.start)
        self.readers.append(reader)
        return reader


def test_python_async_provider_demand_resume_and_validation():
    async def run():
        provider = AsyncProvider(asyncio.get_running_loop())
        source = _NativeSource(_rust.wrap_data_source(provider))
        async with await source.watch_async("rows") as stream:
            reader = provider.readers[-1]
            assert reader.calls == 0
            first = await anext(stream)
            assert reader.calls == 1
            assert first.batch.to_pydict() == {"value": [1]}
        assert reader.closed == 1
        async with await source.watch_async("rows", request=WatchRequest(start=first.position)) as stream:
            assert [item.batch.to_pydict() async for item in stream] == [{"value": [2]}]
            assert stream.end_reason == WatchEnd.COMPLETE
        async with await source.watch_async("rows") as stream:
            saved = stream.position
            provider.readers[-1].invalid = True
            with pytest.raises(ValueError):
                await anext(stream)
            assert stream.position == saved

    asyncio.run(run())


@pytest.mark.parametrize("stop", ["cancel", "deadline", "close"])
def test_async_cancellation_preserves_position_and_drains_provider(stop):
    async def run():
        provider = AsyncProvider(asyncio.get_running_loop())
        source = _NativeSource(_rust.wrap_data_source(provider))
        stream = await source.watch_async("rows", deadline=asyncio.get_running_loop().time() + 0.1 if stop == "deadline" else None)
        reader = provider.readers[-1]
        reader.gate.clear()
        reader.cleanup_gate.clear()
        initial = stream.position
        reading = asyncio.create_task(anext(stream))
        await reader.entered.wait()
        with pytest.raises(RuntimeError, match="outstanding"):
            await anext(stream)
        if stop == "cancel":
            reading.cancel()
            with pytest.raises(asyncio.CancelledError):
                await reading
        elif stop == "deadline":
            with pytest.raises(TimeoutError):
                await reading
        closing = asyncio.create_task(stream.aclose())
        await reader.cleanup_started.wait()
        assert not closing.done() and reader.closed == 0
        closing.cancel()
        with pytest.raises(asyncio.CancelledError):
            await closing
        reader.cleanup_gate.set()
        await stream.aclose()
        if stop == "close":
            with pytest.raises(StopAsyncIteration):
                await reading
        assert reader.closed == 1
        assert stream.position == initial
        assert reader.calls == 1

    asyncio.run(run())


def test_sync_provider_runs_off_loop_and_cancel_releases_pending_read():
    async def run():
        event = threading.Event()
        entered = threading.Event()
        caller = threading.get_ident()

        class Reader:
            schema = pa.schema([("value", pa.int64())])
            position = SourcePosition("sync", "rows", "1", 0)
            end_reason = WatchEnd.CANCELLED
            closed = 0

            def __next__(self):
                assert threading.get_ident() != caller
                entered.set()
                assert event.wait(5)
                raise StopIteration

            def cancel(self):
                event.set()

            def close(self):
                self.closed += 1

        reader = Reader()

        class Provider(DataSource):
            def watch(self, path, *, request):
                assert threading.get_ident() != caller
                return reader

        async with await Provider().watch_async("rows") as stream:
            reading = asyncio.create_task(anext(stream))
            assert await asyncio.to_thread(entered.wait, 5)
            stream.cancel()
            with pytest.raises(StopAsyncIteration):
                await reading
        assert reader.closed == 1 and stream.position == reader.position

    asyncio.run(run())


@pytest.mark.parametrize("stop", ["cancel", "deadline", "invalid"])
def test_open_cancellation_deadline_and_invalid_metadata_cleanup(stop):
    async def run():
        entered = asyncio.Event()
        stopped = asyncio.Event()
        loop = asyncio.get_running_loop()
        reader = AsyncReader(loop)

        class Provider(DataSource):
            async def watch_async(self, path, *, request, deadline):
                entered.set()
                if stop == "invalid":
                    reader.schema = None
                    return reader
                try:
                    await asyncio.Event().wait()
                finally:
                    stopped.set()

        source = _NativeSource(_rust.wrap_data_source(Provider()))
        opening = asyncio.create_task(source.watch_async("rows", deadline=loop.time() + 0.02 if stop == "deadline" else None))
        await entered.wait()
        if stop == "cancel":
            opening.cancel()
        error = asyncio.CancelledError if stop == "cancel" else TimeoutError if stop == "deadline" else (TypeError, ValueError, OSError)
        with pytest.raises(error):
            await opening
        async with asyncio.timeout(5):
            while not (reader.closed if stop == "invalid" else stopped.is_set()):
                await asyncio.sleep(0.001)
        if stop == "invalid":
            assert reader.closed == 1

    asyncio.run(run())


@pytest.mark.parametrize("close", [False, True])
def test_cancellation_after_native_completion_does_not_deliver_or_advance(close):
    from fsspec_data import AsyncSourceWatcher

    async def run():
        loop = asyncio.get_running_loop()
        ready = loop.create_future()
        started = asyncio.Event()
        initial = SourcePosition("race", "rows", "1", 0)

        class Native:
            async def next(self):
                started.set()
                return await ready

            def cancel(self):
                pass

            async def close(self):
                pass

        stream = AsyncSourceWatcher(pa.schema([("value", pa.int64())]), initial.to_json(), Native())
        reading = asyncio.create_task(anext(stream))
        await started.wait()
        ready.set_result(((pa.record_batch({"value": [1]}), replace(initial, cursor=1).to_json()), None))
        if close:
            await stream.aclose()
        else:
            stream.cancel()
        with pytest.raises(StopAsyncIteration):
            await reading
        assert stream.position == initial
        assert stream.end_reason == WatchEnd.CANCELLED

    asyncio.run(run())
