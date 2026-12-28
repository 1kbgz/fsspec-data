"""URL factories and lazy package entry points for data sources and sinks."""

from __future__ import annotations

import dataclasses
import importlib.metadata
import json
import re
import threading
from collections.abc import Callable, Mapping
from typing import Any, ClassVar

from fsspec import get_filesystem_class
from fsspec.core import url_to_fs

from .describe import DataSource, FileDataSource, Node
from .interchange import DecodedBatchStream, _rust
from .scan import _normalize_request

SOURCE_ENTRY_POINT_GROUP = "fsspec_data.sources"
SINK_ENTRY_POINT_GROUP = "fsspec_data.sinks"


def _protocol(name: str) -> str:
    if not isinstance(name, str) or not re.fullmatch(r"[a-z][a-z0-9+.-]*", name.strip().lower()):
        raise ValueError("invalid data protocol")
    return name.strip().lower()


def _url_protocol(url: str) -> str:
    if not isinstance(url, str):
        raise TypeError("data URL must be a string")
    if "::" in url:
        raise NotImplementedError("chained data URLs are not supported")
    return _protocol(url.split("://", 1)[0] if "://" in url else "file")


def _filesystem_source(url: str, options: Mapping[str, Any]) -> tuple[DataSource, str]:
    fs, path = url_to_fs(url, **options)
    return (fs if isinstance(fs, DataSource) else FileDataSource(fs)), path


class _FactoryRegistry:
    _kind: ClassVar[str]
    entry_point_group: ClassVar[str]

    def __init__(self, *, discover_entry_points: bool = True, _shared: bool = False):
        self.discover_entry_points = discover_entry_points
        self._shared = _shared
        self._factories: dict[str, Callable] = {}
        self._entry_points: dict[str, list] | None = None
        self._lock = threading.RLock()

    def register(self, protocol: str, factory: Callable, *, replace: bool = False) -> None:
        protocol = _protocol(protocol)
        if not callable(factory):
            raise TypeError("data factory must be callable")
        with self._lock:
            if protocol in self._factories and not replace:
                raise ValueError(f"data {self._kind} protocol {protocol!r} is already registered")
            if self._shared:
                _rust.register_data_factory(self._kind, protocol, factory, replace)
            else:
                self._factories[protocol] = factory

    def _load(self, protocol: str) -> Callable | None:
        with self._lock:
            if self._shared and protocol in _rust.data_protocols(self._kind):
                return _rust.python_data_factory(self._kind, protocol)
            if protocol in self._factories:
                return self._factories[protocol]
            if not self.discover_entry_points:
                return None
            if self._entry_points is None:
                entries: dict[str, list] = {}
                for entry in importlib.metadata.entry_points(group=self.entry_point_group):
                    entries.setdefault(_protocol(entry.name), []).append(entry)
                self._entry_points = entries
            candidates = self._entry_points.get(protocol, [])
            if len(candidates) > 1:
                raise ValueError(f"duplicate {self.entry_point_group} entry points for {protocol!r}")
            entry = candidates[0] if candidates else None
        if entry is None:
            return None
        # Imports and user factories must run without the registry lock.
        factory = entry.load()
        if not callable(factory):
            raise TypeError(f"entry point {protocol!r} must load a callable")
        with self._lock:
            if protocol not in self._factories:
                if self._shared:
                    # A concurrent explicit Rust registration takes precedence.
                    if protocol in _rust.data_protocols(self._kind):
                        return _rust.python_data_factory(self._kind, protocol)
                    try:
                        _rust.register_data_factory(self._kind, protocol, factory, False)
                    except ValueError:
                        if protocol in _rust.data_protocols(self._kind):
                            return _rust.python_data_factory(self._kind, protocol)
                        raise
                    return factory
                self._factories[protocol] = factory
            return self._factories[protocol]

    def protocols(self) -> list[str]:
        """List registered protocols; listing does not import entry points."""
        with self._lock:
            names = set(self._factories)
        if self._shared:
            names.update(_rust.data_protocols(self._kind))
        return sorted(names)

    def _options(self, options: Mapping[str, Any] | None) -> dict[str, Any]:
        if options is not None and not isinstance(options, Mapping):
            raise TypeError("options must be a mapping")
        return dict(options or {})

    def storage_options_type(self, protocol: str) -> type | None:
        """Discover the selected factory's Python option model without opening it."""
        protocol = _protocol(protocol)
        factory = self._load(protocol)
        if factory is not None:
            lookup = getattr(factory, "storage_options_type_for_protocol", None)
            if lookup is not None:
                return lookup(protocol)
            return getattr(factory, "storage_options_type", None)
        if self._shared and protocol in _rust.data_protocols(self._kind):
            return None
        return self._fallback_storage_options_type(protocol)

    def _fallback_storage_options_type(self, protocol: str) -> type | None:
        return None

    def storage_options_schema(self, protocol: str) -> dict | bool | None:
        """Discover a schema advertised by the shared native registry."""
        protocol = _protocol(protocol)
        if not self._shared:
            return None
        lookup = getattr(_rust, "data_storage_options_schema", None)
        schema = lookup(self._kind, protocol) if lookup is not None else None
        return json.loads(schema) if schema is not None else None


class DataSourceRegistry(_FactoryRegistry):
    entry_point_group = SOURCE_ENTRY_POINT_GROUP
    _kind = "source"

    def _fallback_storage_options_type(self, protocol: str) -> type | None:
        try:
            filesystem = get_filesystem_class(protocol)
        except ValueError as exc:
            if str(exc) != f"Protocol not known: {protocol}":
                raise
            return None
        return getattr(filesystem, "storage_options_type", None)

    def open(self, url: str, *, options: Mapping[str, Any] | None = None) -> tuple[DataSource, str]:
        protocol = _url_protocol(url)
        options = self._options(options)
        factory = self._load(protocol)
        if factory is not None:
            source, path = factory(url, options)
            if not isinstance(source, DataSource) or not isinstance(path, str):
                raise TypeError("source factory must return (DataSource, path)")
            return source, path
        if self._shared and protocol in _rust.data_protocols(self._kind):
            source, path = _rust.open_registered_source(url, _native_options(options))
            return _NativeSource(source), path
        return _filesystem_source(url, options)


class DataSinkRegistry(_FactoryRegistry):
    entry_point_group = SINK_ENTRY_POINT_GROUP
    _kind = "sink"

    def open(self, url: str, *, options: Mapping[str, Any] | None = None):
        protocol = _url_protocol(url)
        options = self._options(options)
        factory = self._load(protocol)
        if factory is not None:
            sink = factory(url, options)
            if not callable(getattr(sink, "open_writer", None)):
                raise TypeError("sink factory must return a DataSink")
            return sink
        if self._shared and protocol in _rust.data_protocols(self._kind):
            return _NativeSink(_rust.open_registered_sink(url, _native_options(options)))
        raise NotImplementedError(f"no data sink registered for {protocol!r}")


def _native_options(options):
    # Match fsspec-rs FsOptions. Python factories receive the original values.
    if any(not isinstance(k, str) or not isinstance(v, (str, bool, int, float)) for k, v in options.items()):
        raise TypeError("native connection options require string keys and scalar values")
    return {k: v if isinstance(v, str) else json.dumps(v, allow_nan=False) for k, v in options.items()}


def _document(value):
    return json.dumps(dataclasses.asdict(value) if dataclasses.is_dataclass(value) else value, allow_nan=False)


class _NativeSource(DataSource):
    async def watch_async(self, path, *, request=None, deadline=None):
        import asyncio
        import math

        from .async_watch import AsyncSourceWatcher
        from .source_watch import WatchRequest

        if deadline is not None and not math.isfinite(deadline):
            raise ValueError("deadline must be finite")
        timeout = None if deadline is None else max(0.0, deadline - asyncio.get_running_loop().time())
        schema, position, native = await self._source.watch_async(path, (request or WatchRequest()).to_json(), timeout)
        return AsyncSourceWatcher(schema, position, native)

    def watch(self, path, *, request=None):
        from .source_watch import SourceWatcher, WatchRequest

        return SourceWatcher(self._source.watch(path, (request or WatchRequest()).to_json()))

    def array_info(self, path):
        from .arrays import ArrayInfo

        return ArrayInfo(**json.loads(self._source.array_info(path)))

    async def read_array_async(self, path, selection=None, *, max_elements=16 * 1024 * 1024, max_bytes=64 * 1024 * 1024, deadline=None):
        import asyncio
        import math

        from .arrays import ArrayBlock, _selection

        if deadline is not None and not math.isfinite(deadline):
            raise ValueError("deadline must be finite")
        async with asyncio.timeout_at(deadline):
            info = None
            if any(isinstance(v, slice) and v.stop is None for v in (selection or {}).values()):
                info = await asyncio.to_thread(self.array_info, path)
            selection = _selection(selection, info)
            timeout = None if deadline is None else max(0.0, deadline - asyncio.get_running_loop().time())
            native = await self._source.read_array_async(path, json.dumps(selection, allow_nan=False), max_elements, max_bytes, timeout)
            return ArrayBlock._from_native(native)

    def read_array(self, path, selection=None, *, max_elements=16 * 1024 * 1024, max_bytes=64 * 1024 * 1024):
        from .arrays import ArrayBlock, _selection

        info = self.array_info(path) if any(isinstance(v, slice) and v.stop is None for v in (selection or {}).values()) else None
        selection = _selection(selection, info)
        return ArrayBlock._from_native(self._source.read_array(path, json.dumps(selection, allow_nan=False), max_elements, max_bytes))

    def __init__(self, source):
        self._source = source

    def describe(self, path):
        return Node(**json.loads(self._source.describe(path)))

    def children(self, path):
        return [Node(**node) for node in json.loads(self._source.children(path))]

    def metadata(self, path):
        return json.loads(self._source.metadata(path))

    def schema(self, path):
        return self._source.schema(path)

    def scan(self, path, *, request=None, batch_size=1024, row_limit=None, byte_limit=None):
        if request is not None:
            return self.scan_request(path, _normalize_request(request), batch_size=batch_size, row_limit=row_limit, byte_limit=byte_limit)
        return self.scan_selected(path, batch_size=batch_size, row_limit=row_limit, byte_limit=byte_limit)

    def scan_columns(self, path, columns, *, batch_size=1024, row_limit=None, byte_limit=None):
        return self.scan_selected(path, columns=columns, batch_size=batch_size, row_limit=row_limit, byte_limit=byte_limit)

    def scan_selected(self, path, *, columns=None, row_offset=0, batch_size=1024, row_limit=None, byte_limit=None):
        schema, stream = self._source.scan(path, columns, row_offset, batch_size, row_limit, byte_limit)
        return DecodedBatchStream(schema, stream)

    def scan_request(self, path, request, *, batch_size=1024, row_limit=None, byte_limit=None):
        schema, stream = self._source.scan_request(path, request._json, batch_size, row_limit, byte_limit)
        return DecodedBatchStream(schema, stream)

    async def scan_async(
        self,
        path,
        *,
        columns=None,
        row_offset=0,
        request=None,
        batch_size=1024,
        row_limit=None,
        byte_limit=None,
        max_range_bytes=64 * 1024 * 1024,
        max_batch_bytes=64 * 1024 * 1024,
        read_chunk_size=1024 * 1024,
        deadline=None,
    ):
        import asyncio
        import math

        from .async_scan import AsyncDecodedBatchStream

        if max_range_bytes != 64 * 1024 * 1024 or read_chunk_size != 1024 * 1024:
            raise NotImplementedError("registered source scans cannot set max_range_bytes or read_chunk_size")
        if deadline is not None and not math.isfinite(deadline):
            raise ValueError("deadline must be finite")
        timeout = None if deadline is None else max(0.0, deadline - asyncio.get_running_loop().time())
        schema, native = await self._source.scan_async(
            path, _normalize_request(request, columns, row_offset)._json, batch_size, row_limit, byte_limit, max_batch_bytes, timeout
        )
        return AsyncDecodedBatchStream(schema, native)

    def open_raw(self, path):
        return self._source.open_raw(path)


class _NativeSink:
    def __init__(self, sink):
        self._sink = sink

    def open_writer(self, schema, *, mode="create", options=None):
        return _NativeWriter(self._sink.open_writer(schema, mode, _document({} if options is None else options)))


class _NativeWriter:
    def __init__(self, writer):
        self._writer = writer

    @property
    def schema(self):
        return self._writer.schema

    @property
    def position(self):
        return self._writer.position

    @property
    def progress_unit(self):
        return self._writer.progress_unit

    @property
    def recovery_token(self):
        return json.loads(self._writer.recovery_token())

    def write_batch(self, batch, *, expected_position, key):
        return json.loads(self._writer.write_batch(batch, expected_position, key))

    def flush(self):
        self._writer.command("flush")

    def commit(self):
        return json.loads(self._writer.command("commit"))

    def finish(self):
        return json.loads(self._writer.command("finish"))

    def abort(self):
        self._writer.command("abort")

    def close(self):
        self._writer.command("close")

    def resolve(self, *, retry=False):
        return json.loads(self._writer.command("retry" if retry else "resolve"))

    def __enter__(self):
        return self

    def __exit__(self, exc_type, exc, traceback):
        if exc_type is not None:
            self.abort()
        else:
            self.commit()
            self.close()


DEFAULT_SOURCES = DataSourceRegistry(_shared=True)
DEFAULT_SINKS = DataSinkRegistry(_shared=True)
register_source = DEFAULT_SOURCES.register
register_sink = DEFAULT_SINKS.register
open_source = DEFAULT_SOURCES.open
open_sink = DEFAULT_SINKS.open


def _discover(kind, protocol):
    registry = DEFAULT_SOURCES if kind == "source" else DEFAULT_SINKS
    registry._load(protocol)
