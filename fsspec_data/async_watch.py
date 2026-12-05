"""Asynchronous watches for registered sources."""

from __future__ import annotations

import asyncio

from .async_scan import _AsyncSourceProvider
from .source_watch import SourcePosition, SourceWatchBatch, WatchRequest
from .tables import WatchEnd


class AsyncSourceWatcher:
    def __init__(self, schema, position, native):
        self.schema = schema
        self._position = position
        self._native = native
        self._end_reason = None
        self._closed = False
        self._pending = False

    @property
    def position(self):
        return SourcePosition.from_json(self._position)

    @property
    def end_reason(self):
        return self._end_reason

    def __aiter__(self):
        return self

    async def __anext__(self):
        if self._closed:
            raise StopAsyncIteration
        if self._pending:
            raise RuntimeError("async watch already has an outstanding operation")
        self._pending = True
        try:
            item, end = await self._native.next()
            if self._closed or self._end_reason == WatchEnd.CANCELLED:
                self._closed = True
                raise StopAsyncIteration
            if item is None:
                self._end_reason = WatchEnd(end)
                self._closed = True
                raise StopAsyncIteration
            batch, position = item
            self._position = position
            return SourceWatchBatch(batch, self.position)
        except StopAsyncIteration:
            raise
        except BaseException:
            self.cancel()
            self._closed = True
            raise
        finally:
            self._pending = False

    def cancel(self):
        self._native.cancel()
        if self._end_reason is None:
            self._end_reason = WatchEnd.CANCELLED

    async def aclose(self):
        self.cancel()
        self._closed = True
        await self._native.close()

    async def __aenter__(self):
        return self

    async def __aexit__(self, *args):
        await self.aclose()


class _AsyncWatchProvider(_AsyncSourceProvider):
    """Run watch callbacks and drain cleanup on the provider's asyncio loop."""

    def __init__(self, source, path, request, timeout):
        self.source = source
        self.path = path
        self.request = WatchRequest.from_json(request)
        self.timeout = timeout
        self.stream = None
        self.pending = set()
        self.closed = False
        self.close_task = None

    async def _open(self):
        task = asyncio.current_task()
        self.pending.add(task)
        try:
            if self.closed:
                raise asyncio.CancelledError
            deadline = None if self.timeout is None else asyncio.get_running_loop().time() + self.timeout
            async with asyncio.timeout_at(deadline):
                self.stream = await self.source.watch_async(self.path, request=self.request, deadline=deadline)
            return self.stream.schema, self.stream.position.to_json()
        finally:
            self.pending.discard(task)

    async def _next(self):
        item = await super()._next()
        return item, None if item is not None else self.stream.end_reason.value
