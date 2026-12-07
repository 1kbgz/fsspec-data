"""Explicit bindings from logical table paths to configured sinks."""

from __future__ import annotations

from collections.abc import Iterable, Mapping, Sequence
from dataclasses import dataclass, replace
from types import MappingProxyType
from typing import Any, BinaryIO, Generic, Literal, TypeVar

import pyarrow as pa

from .async_scan import AsyncDecodedBatchStream
from .describe import DataSource, Facet, Node
from .interchange import DecodedBatchStream
from .scan import ScanRequest
from .sink import DataSink, DataWriter

_Options = TypeVar("_Options")
_Writer = TypeVar("_Writer", bound=DataWriter[Any, Any, Any])
WriteMode = Literal["create", "append", "replace"]


@dataclass(frozen=True, init=False)
class SinkBinding(Generic[_Options, _Writer]):
    """A configured sink with an explicit subset of its supported write modes.

    Modes describe the adapter contract, not permission or current table state.
    Options, writers, receipts, and recovery tokens retain their backend types.
    """

    sink: DataSink[_Options, _Writer]
    modes: frozenset[WriteMode]

    def __init__(self, sink: DataSink[_Options, _Writer], *, modes: Iterable[WriteMode]):
        modes = frozenset(modes)
        if not modes or not modes <= {"create", "append", "replace"}:
            raise ValueError("modes must be a nonempty subset of create, append, replace")
        object.__setattr__(self, "sink", sink)
        object.__setattr__(self, "modes", modes)

    def open_writer(self, schema: pa.Schema, *, mode: WriteMode = "create", options: _Options | None = None) -> _Writer:
        if mode not in self.modes:
            raise NotImplementedError(f"sink binding does not support {mode}")
        return self.sink.open_writer(schema, mode=mode, options=options)


class SinkDataSource(DataSource):
    """Delegate reads to a source and bind selected logical paths to table sinks.

    Existing destinations must offer a table facet. An exact binding for a missing
    path can open a create writer; it does not add an unpublished node to listings.
    """

    def __init__(self, source: DataSource, sinks: Mapping[str, SinkBinding[Any, Any]]):
        self.source = source
        self.sinks = MappingProxyType(dict(sinks))

    def _node(self, node: Node) -> Node:
        writable = node.writable - {Facet.TABLE}
        if node.has(Facet.TABLE) and node.path in self.sinks:
            writable = writable | {Facet.TABLE}
        return replace(node, writable=writable)

    async def watch_async(self, path, *, request=None, deadline=None):
        return await self.source.watch_async(path, request=request, deadline=deadline)

    def watch(self, path, *, request=None):
        return self.source.watch(path, request=request)

    def describe(self, path: str) -> Node:
        return self._node(self.source.describe(path))

    def children(self, path: str) -> list[Node]:
        return [self._node(node) for node in self.source.children(path)]

    def invalidate_cache(self, path: str | None = None) -> None:
        self.source.invalidate_cache(path)

    def sink(self, path: str) -> SinkBinding[Any, Any]:
        try:
            node = self.source.describe(path)
        except FileNotFoundError:
            target = path
        else:
            if not node.has(Facet.TABLE):
                raise NotImplementedError(f"{path}: destination has no table facet")
            target = node.path
        try:
            return self.sinks[target]
        except KeyError:
            raise NotImplementedError(f"{path}: no table sink is bound") from None

    def array_info(self, path):
        return self.source.array_info(path)

    async def read_array_async(self, path, selection=None, *, max_elements=16 * 1024 * 1024, max_bytes=64 * 1024 * 1024, deadline=None):
        return await self.source.read_array_async(path, selection, max_elements=max_elements, max_bytes=max_bytes, deadline=deadline)

    def read_array(self, path, selection=None, *, max_elements=16 * 1024 * 1024, max_bytes=64 * 1024 * 1024):
        return self.source.read_array(path, selection, max_elements=max_elements, max_bytes=max_bytes)

    def schema(self, path: str) -> pa.Schema:
        return self.source.schema(path)

    def scan(
        self, path: str, *, request: ScanRequest | None = None, batch_size: int = 1024, row_limit: int | None = None, byte_limit: int | None = None
    ) -> DecodedBatchStream:
        if request is not None:
            return self.source.scan(path, request=request, batch_size=batch_size, row_limit=row_limit, byte_limit=byte_limit)
        return self.source.scan(path, batch_size=batch_size, row_limit=row_limit, byte_limit=byte_limit)

    def scan_columns(
        self, path: str, columns: Sequence[str], *, batch_size: int = 1024, row_limit: int | None = None, byte_limit: int | None = None
    ) -> DecodedBatchStream:
        return self.source.scan_columns(path, columns, batch_size=batch_size, row_limit=row_limit, byte_limit=byte_limit)

    def scan_selected(
        self,
        path: str,
        *,
        columns: Sequence[str] | None = None,
        row_offset: int = 0,
        batch_size: int = 1024,
        row_limit: int | None = None,
        byte_limit: int | None = None,
    ) -> DecodedBatchStream:
        return self.source.scan_selected(
            path, columns=columns, row_offset=row_offset, batch_size=batch_size, row_limit=row_limit, byte_limit=byte_limit
        )

    def scan_request(self, path, request, *, batch_size=1024, row_limit=None, byte_limit=None):
        return self.source.scan_request(path, request, batch_size=batch_size, row_limit=row_limit, byte_limit=byte_limit)

    async def scan_async(
        self,
        path: str,
        *,
        columns: Sequence[str] | None = None,
        row_offset: int = 0,
        request: ScanRequest | None = None,
        batch_size: int = 1024,
        row_limit: int | None = None,
        byte_limit: int | None = None,
        max_range_bytes: int = 64 * 1024 * 1024,
        max_batch_bytes: int = 64 * 1024 * 1024,
        read_chunk_size: int = 1024 * 1024,
        deadline: float | None = None,
    ) -> AsyncDecodedBatchStream:
        return await self.source.scan_async(
            path,
            columns=columns,
            row_offset=row_offset,
            batch_size=batch_size,
            row_limit=row_limit,
            byte_limit=byte_limit,
            max_range_bytes=max_range_bytes,
            max_batch_bytes=max_batch_bytes,
            read_chunk_size=read_chunk_size,
            deadline=deadline,
            **({"request": request} if request is not None else {}),
        )

    def open_raw(self, path: str) -> BinaryIO:
        return self.source.open_raw(path)

    def metadata(self, path: str) -> dict[str, Any]:
        return self.source.metadata(path)
