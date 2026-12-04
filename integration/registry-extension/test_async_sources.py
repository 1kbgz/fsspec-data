"""Async scans across independently compiled registry providers."""

import asyncio
from uuid import uuid4

import pyarrow as pa
import pytest

from fsspec_data import DataSource, ScanRequest, open_source, register_source
from fsspec_data.interchange import _rust
from fsspec_data.registration import _NativeSource


def test_async_only_rust_provider(extension):
    async def run():
        source, path = open_source("async-fixture://rows")
        stream = await source.scan_async(path, request=ScanRequest(row_offset=1), batch_size=1)
        async with stream:
            assert [b.to_pydict() async for b in stream] == [{"value": [2]}, {"value": [3]}]
        assert await asyncio.to_thread(extension.fixture_scan_async, b"async-fixture://rows") == 3
        stream = await source.scan_async("error")
        with pytest.raises(OSError, match="fixture unavailable") as caught:
            await anext(stream)
        assert caught.value.kind == "unavailable"
        assert caught.value.retry_safe

    asyncio.run(run())


def test_python_provider_runs_on_own_loop_through_rust_and_c(extension):
    async def run():
        loop = asyncio.get_running_loop()
        closed = []

        class Stream:
            schema = pa.schema([("value", pa.int64())])

            def __init__(self):
                self.done = False

            def __aiter__(self):
                return self

            async def __anext__(self):
                assert asyncio.get_running_loop() is loop
                await asyncio.sleep(0)
                if self.done:
                    raise StopAsyncIteration
                self.done = True
                return pa.record_batch({"value": [4, 5]})

            async def aclose(self):
                assert asyncio.get_running_loop() is loop
                closed.append(True)

        class Source(DataSource):
            async def scan_async(self, path, **options):
                assert asyncio.get_running_loop() is loop
                assert options["request"].row_offset == 0
                return Stream()

        protocol = "async-python-" + uuid4().hex
        register_source(protocol, lambda url, options: (Source(), "rows"))
        assert await asyncio.to_thread(extension.fixture_scan_async, f"{protocol}://rows".encode()) == 2
        assert closed

    asyncio.run(run())


def test_legacy_provider_async_fallback(legacy_extension):
    async def run():
        source, path = open_source("legacy-rust-fixture://rows")
        stream = await source.scan_async(path)
        async with stream:
            assert sum([b.num_rows async for b in stream]) > 0

    asyncio.run(run())


def test_async_provider_cancel_deadline_and_backpressure(extension):
    async def run():
        loop = asyncio.get_running_loop()
        entered = asyncio.Event()
        closed = asyncio.Event()
        calls = []

        class Stream:
            schema = pa.schema([("value", pa.int64())])

            def __aiter__(self):
                return self

            async def __anext__(self):
                calls.append(True)
                entered.set()
                await asyncio.Event().wait()

            async def aclose(self):
                closed.set()

        class Source(DataSource):
            asyncio_loop = loop

            async def scan_async(self, path, **options):
                return Stream()

        source = _NativeSource(_rust.wrap_data_source(Source()))
        stream = await source.scan_async("rows")
        assert calls == []
        task = asyncio.create_task(anext(stream))
        await entered.wait()
        with pytest.raises(RuntimeError, match="pending"):
            await anext(stream)
        task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await task
        await stream.aclose()
        assert closed.is_set()
        assert len(calls) == 1
        closed.clear()
        stream = await source.scan_async("rows", deadline=loop.time() + 0.05)
        with pytest.raises(TimeoutError):
            await anext(stream)
        assert closed.is_set()

    asyncio.run(run())


def test_c_consumer_uses_owned_operations_and_arrow_batches(extension):
    import ctypes as c
    import json

    class Handle(c.Structure):
        _fields_ = [
            ("version", c.c_uint32),
            ("size", c.c_size_t),
            ("data", c.c_void_p),
            ("invoke", c.c_void_p),
            ("retain", c.c_void_p),
            ("release", c.c_void_p),
        ]

    class Buffer(c.Structure):
        _fields_ = [("data", c.c_void_p), ("size", c.c_size_t), ("private", c.c_void_p), ("release", c.c_void_p)]

    class Schema(c.Structure):
        _fields_ = [
            ("format", c.c_void_p),
            ("name", c.c_void_p),
            ("metadata", c.c_void_p),
            ("flags", c.c_int64),
            ("children_count", c.c_int64),
            ("children", c.c_void_p),
            ("dictionary", c.c_void_p),
            ("release", c.c_void_p),
            ("private", c.c_void_p),
        ]

    class Stream(c.Structure):
        _fields_ = [("schema", c.c_void_p), ("next", c.c_void_p), ("error", c.c_void_p), ("release", c.c_void_p), ("private", c.c_void_p)]

    class Response(c.Structure):
        _fields_ = [("error", c.c_int32), ("retry_safe", c.c_uint8), ("payload", Buffer), ("handle", Handle), ("schema", Schema), ("stream", Stream)]

    invoke = c.CFUNCTYPE(None, c.c_void_p, c.c_uint32, c.c_void_p, c.c_size_t, c.c_void_p, c.c_void_p, c.c_void_p, c.POINTER(Response))
    release = c.CFUNCTYPE(None, c.c_void_p)
    get_pointer = c.pythonapi.PyCapsule_GetPointer
    get_pointer.argtypes = [c.py_object, c.c_char_p]
    get_pointer.restype = c.c_void_p
    registry = c.cast(get_pointer(_rust._registry_v1, b"fsspec_data.registry.v1"), c.POINTER(Handle)).contents
    responses = []

    def call(handle, op, args=None):
        args = json.dumps(args).encode()
        response = Response()
        invoke(handle.invoke)(handle.data, op, args, len(args), None, None, None, c.byref(response))
        responses.append(response)
        payload = c.string_at(response.payload.data, response.payload.size)
        assert response.error == 0, payload
        return response, json.loads(payload) if payload else None

    async def take(operation):
        async with asyncio.timeout(5):
            while call(operation, 103)[1]["state"] == 0:
                await asyncio.sleep(0.001)
        return call(operation, 104)

    async def run():
        source, metadata = call(registry, 3, {"url": "async-fixture://rows", "options": {}})
        assert metadata["async_scan"] == 1
        opening, _ = call(
            source.handle,
            100,
            {"path": "rows", "request": {}, "batch_size": 2, "row_limit": None, "byte_limit": None, "max_batch_bytes": 1024, "timeout_ms": None},
        )
        scan, _ = await take(opening.handle)
        values = []
        while True:
            operation, _ = call(scan.handle, 101)
            result, metadata = await take(operation.handle)
            if metadata["end"]:
                break
            reader = pa.RecordBatchReader._import_from_c(c.addressof(result.stream))
            values.extend(reader.read_all()["value"].to_pylist())
            reader.close()
        assert values == [1, 2, 3]
        close, _ = call(scan.handle, 102)
        await take(close.handle)

    try:
        asyncio.run(run())
    finally:
        for response in reversed(responses):
            if response.payload.release:
                release(response.payload.release)(response.payload.private)
            if response.handle.release and response.handle.data:
                release(response.handle.release)(response.handle.data)
            if response.schema.release:
                release(response.schema.release)(c.byref(response.schema))
            if response.stream.release:
                release(response.stream.release)(c.byref(response.stream))


def test_python_provider_can_supply_a_separate_event_loop(extension):
    import threading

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

    class Stream:
        schema = pa.schema([("value", pa.int64())])

        def __init__(self):
            self.done = False

        def __aiter__(self):
            return self

        async def __anext__(self):
            assert asyncio.get_running_loop() is loop
            if self.done:
                raise StopAsyncIteration
            self.done = True
            return pa.record_batch({"value": [42]})

        async def aclose(self):
            assert asyncio.get_running_loop() is loop
            closed.set()

    class Source(DataSource):
        asyncio_loop = loop

        async def scan_async(self, path, **options):
            assert asyncio.get_running_loop() is loop
            return Stream()

    protocol = "separate-loop-" + uuid4().hex
    try:
        register_source(protocol, lambda url, options: (Source(), "rows"))
        assert extension.fixture_scan_async(f"{protocol}://rows".encode()) == 1
        assert closed.is_set()
    finally:
        loop.call_soon_threadsafe(loop.stop)
        thread.join(5)
        assert not thread.is_alive()
        loop.close()
