"""The description contract between a backend and the data views built on it.

A backend describes nodes in its own namespace. Each node offers some facets, and a
consumer reads a facet through the matching ``DataSource`` method. fsspec-data renders
facets as files; the backend never knows which forms are requested.
"""

from __future__ import annotations

from collections.abc import Iterable, Sequence
from dataclasses import dataclass, field
from datetime import datetime
from enum import Enum
from inspect import signature
from typing import Any, BinaryIO, ClassVar

import pyarrow as pa
from fsspec import AbstractFileSystem

from ._storage_options import Live, Options, options_model, require_type
from .async_scan import AsyncDecodedBatchStream, scan_parquet_async
from .interchange import DEFAULT_REGISTRY, DataFormat, DecodedBatchStream, _rust
from .scan import ScanRequest, _normalize_request
from .sink import DataSink, DataWriter


class Facet(str, Enum):
    """Something a node offers."""

    CHILDREN = "children"
    TABLE = "table"
    ARRAY = "array"
    WATCH = "watch"
    RAW = "raw"
    METADATA = "metadata"


class FacetNotSupportedError(NotImplementedError):
    def __init__(self, path: str, facet: Facet) -> None:
        super().__init__(f"{path} has no {facet.value} facet")
        self.path = path
        self.facet = facet


@dataclass(frozen=True)
class Node:
    """A node in a backend's namespace and the facets it offers. ``native_format`` is the
    encoding of the raw bytes when they hold the node's rows, such as a CSV object."""

    path: str
    facets: frozenset[Facet]
    native_format: DataFormat | None = None
    writable: frozenset[Facet] = frozenset()

    def __init__(
        self, path: str, facets: Iterable[Facet | str], native_format: DataFormat | str | None = None, *, writable: Iterable[Facet | str] = ()
    ) -> None:
        object.__setattr__(self, "path", path)
        object.__setattr__(self, "facets", frozenset(Facet(facet) for facet in facets))
        object.__setattr__(self, "native_format", DataFormat(native_format) if native_format is not None else None)
        object.__setattr__(self, "writable", frozenset(Facet(facet) for facet in writable))
        if not self.writable <= self.facets:
            raise ValueError("writable facets must also be offered by the node")

    def has(self, facet: Facet | str) -> bool:
        return Facet(facet) in self.facets


class DataSource:
    """A backend that describes its nodes. Methods for facets a backend never offers keep
    their defaults, which raise ``FacetNotSupportedError``."""

    storage_options_type: ClassVar[type | None] = None

    def __init_subclass__(cls, **kwargs):
        super().__init_subclass__(**kwargs)
        # Preserve third-party providers that override the original plain scan hook.
        legacy = cls.scan
        try:
            accepts_request = "request" in signature(legacy).parameters
        except (TypeError, ValueError):
            # Extension methods may have no inspectable Python signature.
            accepts_request = False
        if accepts_request:
            return

        def scan(self: DataSource, *args: Any, request: ScanRequest | None = None, **options: Any) -> DecodedBatchStream:
            if request is None:
                return legacy(self, *args, **options)
            return DataSource.scan(self, *args, request=request, **options)

        scan.__doc__ = legacy.__doc__
        setattr(cls, scan.__name__, scan)

    async def watch_async(self, path: str, *, request=None, deadline=None):
        """Watch on managed workers unless a provider implements async callbacks."""
        from .registration import _NativeSource

        return await _NativeSource(_rust.wrap_data_source(self)).watch_async(path, request=request, deadline=deadline)

    def watch(self, path: str, *, request=None):
        raise FacetNotSupportedError(path, Facet.WATCH)

    def array_info(self, path: str):
        raise FacetNotSupportedError(path, Facet.ARRAY)

    async def read_array_async(self, path, selection=None, *, max_elements=16 * 1024 * 1024, max_bytes=64 * 1024 * 1024, deadline=None):
        from .registration import _NativeSource

        return await _NativeSource(_rust.wrap_data_source(self)).read_array_async(
            path, selection, max_elements=max_elements, max_bytes=max_bytes, deadline=deadline
        )

    def read_array(self, path: str, selection=None, *, max_elements=16 * 1024 * 1024, max_bytes=64 * 1024 * 1024):
        raise FacetNotSupportedError(path, Facet.ARRAY)

    def describe(self, path: str) -> Node:
        """Describes the node at ``path``, including paths that no listing returns."""
        raise NotImplementedError

    def children(self, path: str) -> list[Node]:
        """The children of a container. Encoded aliases of other nodes are left out, so a
        view does not show the same rows twice."""
        raise FacetNotSupportedError(path, Facet.CHILDREN)

    def schema(self, path: str) -> pa.Schema:
        raise FacetNotSupportedError(path, Facet.TABLE)

    def scan(
        self,
        path: str,
        *,
        request: ScanRequest | None = None,
        batch_size: int = 1024,
        row_limit: int | None = None,
        byte_limit: int | None = None,
    ) -> DecodedBatchStream:
        if request is not None:
            return self.scan_request(path, _normalize_request(request), batch_size=batch_size, row_limit=row_limit, byte_limit=byte_limit)
        raise FacetNotSupportedError(path, Facet.TABLE)

    def scan_columns(
        self,
        path: str,
        columns: Sequence[str],
        *,
        batch_size: int = 1024,
        row_limit: int | None = None,
        byte_limit: int | None = None,
    ) -> DecodedBatchStream:
        """Scan top-level columns in requested order, preserving duplicates and row counts.

        Existing backends use batch projection. Output limits apply after projection.
        """
        source = self.scan(path, batch_size=batch_size, row_limit=row_limit, byte_limit=None)
        schema = getattr(source, "schema", None)
        if schema is None:
            schema = self.schema(path)
        schema, native = _rust.project_batches(schema, iter(source), columns, batch_size, row_limit, byte_limit)
        return DecodedBatchStream(schema, native, on_cancel=getattr(source, "cancel", None))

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
        """Select columns and skip source rows before enforcing output limits."""
        if row_offset < 0:
            raise ValueError("row_offset must be nonnegative")
        source_limit = row_limit if row_offset == 0 else None
        if columns is None:
            source = self.scan(path, batch_size=batch_size, row_limit=source_limit, byte_limit=None)
        else:
            source = self.scan_columns(path, columns, batch_size=batch_size, row_limit=source_limit, byte_limit=None)
        schema = getattr(source, "schema", None)
        if schema is None:
            schema = self.schema(path)
        schema, native = _rust.project_batches(schema, iter(source), None, batch_size, row_limit, byte_limit, row_offset)
        return DecodedBatchStream(schema, native, on_cancel=getattr(source, "cancel", None))

    def scan_request(
        self,
        path: str,
        request: ScanRequest,
        *,
        batch_size: int = 1024,
        row_limit: int | None = None,
        byte_limit: int | None = None,
    ) -> DecodedBatchStream:
        """Execute the full request, using local filtering for existing backends."""
        _rust.validate_scan_schema(self.schema(path), request._json)
        source = self.scan_selected(path, columns=request._read_columns(), batch_size=batch_size)
        schema = getattr(source, "schema", None)
        if schema is None:
            schema = self.schema(path)
        schema, native = _rust.filter_batches(schema, iter(source), request._json, batch_size, row_limit, byte_limit)
        return DecodedBatchStream(schema, native, on_cancel=getattr(source, "cancel", None))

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
        """Scan without blocking the caller; synchronous providers use worker threads."""
        from .registration import _NativeSource

        return await _NativeSource(_rust.wrap_data_source(self)).scan_async(
            path,
            columns=columns,
            row_offset=row_offset,
            request=request,
            batch_size=batch_size,
            row_limit=row_limit,
            byte_limit=byte_limit,
            max_range_bytes=max_range_bytes,
            max_batch_bytes=max_batch_bytes,
            read_chunk_size=read_chunk_size,
            deadline=deadline,
        )

    def invalidate_cache(self, path: str | None = None) -> None:
        """Refresh cached descriptions or reads after publication, if this source caches."""

    def sink(self, path: str) -> DataSink[Any, DataWriter[Any, Any, Any]]:
        """Return an explicitly configured table sink; sources are read-only by default."""
        raise NotImplementedError(f"{path}: this source has no table sink")

    def open_raw(self, path: str) -> BinaryIO:
        raise FacetNotSupportedError(path, Facet.RAW)

    def metadata(self, path: str) -> dict[str, Any]:
        raise FacetNotSupportedError(path, Facet.METADATA)


@options_model
class FileDataSourceOptions(Options):
    """Wrap an existing filesystem. Sample size limits schema inference."""

    fs: Live[AbstractFileSystem] = field(repr=False)
    sample_size: int = 1024 * 1024

    def __post_init__(self):
        require_type("fs", self.fs, AbstractFileSystem)
        require_type("sample_size", self.sample_size, int)


class FileDataSource(DataSource):
    """Describes any fsspec filesystem: directories are containers, and files with a
    recognized data suffix (``.csv``, ``.parquet``, ...) are tables whose raw bytes are their
    native encoding. Every node has metadata from its file information. CSV and JSONL
    schemas are inferred from the first ``sample_size`` bytes."""

    storage_options_type = FileDataSourceOptions

    def __init__(self, fs: AbstractFileSystem, sample_size: int = 1024 * 1024) -> None:
        self.fs = fs
        self.sample_size = sample_size

    def invalidate_cache(self, path: str | None = None) -> None:
        self.fs.invalidate_cache(path)

    def _node(self, info: dict[str, Any]) -> Node:
        path = self.fs._strip_protocol(info["name"])
        if info["type"] == "directory":
            return Node(path, [Facet.CHILDREN, Facet.METADATA])
        format = DataFormat.from_path(path)
        if format is None or not DEFAULT_REGISTRY.get(format).capabilities.decode:
            return Node(path, [Facet.RAW, Facet.METADATA])
        return Node(path, [Facet.TABLE, Facet.RAW, Facet.METADATA], format)

    def _table_format(self, path: str) -> DataFormat:
        format = self.describe(path).native_format
        if format is None:
            raise FacetNotSupportedError(path, Facet.TABLE)
        return format

    def _decode_schema(self, path: str, format: DataFormat) -> pa.Schema | None:
        if not DEFAULT_REGISTRY.get(format).capabilities.needs_schema:
            return None
        with self.fs.open(path, "rb") as file:
            sample = file.read(self.sample_size + 1)
        truncated = len(sample) > self.sample_size
        return DEFAULT_REGISTRY.get(format).infer_schema(sample[: self.sample_size], truncated=truncated)

    def describe(self, path: str) -> Node:
        return self._node(self.fs.info(path))

    def children(self, path: str) -> list[Node]:
        return sorted((self._node(info) for info in self.fs.ls(path, detail=True)), key=lambda node: node.path)

    def schema(self, path: str) -> pa.Schema:
        format = self._table_format(path)
        schema = self._decode_schema(path, format)
        return schema if schema is not None else self.scan(path).schema

    def scan(
        self,
        path: str,
        *,
        request: ScanRequest | None = None,
        batch_size: int = 1024,
        row_limit: int | None = None,
        byte_limit: int | None = None,
    ) -> DecodedBatchStream:
        if request is not None:
            return self.scan_request(path, _normalize_request(request), batch_size=batch_size, row_limit=row_limit, byte_limit=byte_limit)
        return self.scan_selected(path, batch_size=batch_size, row_limit=row_limit, byte_limit=byte_limit)

    def scan_columns(
        self,
        path: str,
        columns: Sequence[str],
        *,
        batch_size: int = 1024,
        row_limit: int | None = None,
        byte_limit: int | None = None,
    ) -> DecodedBatchStream:
        return self.scan_selected(path, columns=columns, batch_size=batch_size, row_limit=row_limit, byte_limit=byte_limit)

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
        format = self._table_format(path)
        if format == DataFormat.PARQUET and DEFAULT_REGISTRY.get(format).builtin:
            schema, native = _rust.decode_parquet_ranges(self._parquet_fetch(path), batch_size, row_limit, byte_limit, columns, row_offset)
            return DecodedBatchStream(schema, native)

        schema = self._decode_schema(path, format)
        return DEFAULT_REGISTRY.get(format).iter_batches(
            self.open_raw(path),
            schema=schema,
            columns=columns,
            row_offset=row_offset,
            batch_size=batch_size,
            row_limit=row_limit,
            byte_limit=byte_limit,
        )

    def _parquet_fetch(self, path):
        condition = None
        first_read = True

        def fetch(ranges):
            nonlocal condition, first_read
            read_ranges = getattr(self.fs, "read_ranges", None)
            if callable(read_ranges):
                result = read_ranges(path, ranges, condition=condition)
                if first_read:
                    if result.validator is not None:
                        from fsspec_rs import Match

                        condition = Match(result.validator)
                    first_read = False
                return result.data
            starts, ends = zip(*ranges) if ranges else ([], [])
            return self.fs.cat_ranges([path] * len(ranges), list(starts), list(ends), on_error="raise")

        return fetch

    def scan_request(
        self,
        path: str,
        request: ScanRequest,
        *,
        batch_size: int = 1024,
        row_limit: int | None = None,
        byte_limit: int | None = None,
    ) -> DecodedBatchStream:
        format = self._table_format(path)
        if format == DataFormat.PARQUET and DEFAULT_REGISTRY.get(format).builtin:
            schema, native = _rust.scan_parquet_ranges(self._parquet_fetch(path), request._json, batch_size, row_limit, byte_limit)
            return DecodedBatchStream(schema, native)
        return super().scan_request(path, request, batch_size=batch_size, row_limit=row_limit, byte_limit=byte_limit)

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
        """Read Parquet through this filesystem's async opener without sync metadata I/O."""
        if DataFormat.from_path(path) != DataFormat.PARQUET:
            raise NotImplementedError("asynchronous file scans currently require Parquet")
        return await scan_parquet_async(
            path,
            fs=self.fs,
            columns=columns,
            row_offset=row_offset,
            request=request,
            batch_size=batch_size,
            row_limit=row_limit,
            byte_limit=byte_limit,
            max_range_bytes=max_range_bytes,
            max_batch_bytes=max_batch_bytes,
            read_chunk_size=read_chunk_size,
            deadline=deadline,
        )

    def open_raw(self, path: str) -> BinaryIO:
        return self.fs.open(path, "rb")

    def metadata(self, path: str) -> dict[str, Any]:
        info = self.fs.info(path)
        metadata = {}
        for key, value in info.items():
            if key in ("name", "type") or (key == "size" and info["type"] == "directory"):
                continue
            metadata[key] = value if isinstance(value, (str, int, float, bool, type(None))) else str(value)
        native_format = self._node(info).native_format
        if native_format is not None:
            if native_format == DataFormat.PARQUET and DEFAULT_REGISTRY.get(native_format).builtin:
                metadata.update(num_rows=_rust.parquet_num_rows(self._parquet_fetch(path)), num_rows_exact=True)
            complete = info.get("complete")
            metadata["complete"] = complete is True or (isinstance(complete, str) and complete == "true")
            modified = info.get("modified", info.get("mtime", info.get("LastModified")))
            if isinstance(modified, datetime) and modified.tzinfo is not None:
                modified = modified.timestamp()
            if isinstance(modified, (float, int)):
                metadata["modified"] = modified
        return metadata
