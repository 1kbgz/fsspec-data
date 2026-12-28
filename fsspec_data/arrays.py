"""Dense row-major arrays and Zarr data sources."""

from __future__ import annotations

import asyncio
import json
from dataclasses import dataclass, field
from typing import Any

import pyarrow as pa

from ._storage_options import Live, Options, options_model, require_type
from .describe import DataSource
from .interchange import _rust
from .registration import _NativeSource


def _json(value):
    return json.dumps(value, allow_nan=False)


@dataclass(frozen=True)
class ArrayInfo:
    dimensions: tuple[str, ...]
    shape: tuple[int, ...]
    dtype: str
    coordinates: dict[str, tuple[Any, ...]]
    chunk_shape: tuple[int, ...] | None

    def __init__(self, dimensions, shape, dtype, coordinates=None, chunk_shape=None):
        object.__setattr__(self, "dimensions", tuple(dimensions))
        object.__setattr__(self, "shape", tuple(shape))
        object.__setattr__(self, "dtype", str(dtype))
        object.__setattr__(self, "coordinates", {name: tuple(values) for name, values in (coordinates or {}).items()})
        object.__setattr__(self, "chunk_shape", None if chunk_shape is None else tuple(chunk_shape))
        _rust.array_info_validate(_json(self.to_dict()))

    def to_dict(self):
        return {
            "dimensions": self.dimensions,
            "shape": self.shape,
            "dtype": self.dtype,
            "coordinates": self.coordinates,
            "chunk_shape": self.chunk_shape,
        }


def _selection(selection, info):
    result = {}
    for dim, value in (selection or {}).items():
        if isinstance(value, slice):
            if info is not None and dim not in info.dimensions:
                raise ValueError(f"unknown array dimension: {dim}")
            stop = info.shape[info.dimensions.index(dim)] if value.stop is None else value.stop
            result[dim] = {
                "kind": "range",
                "start": 0 if value.start is None else value.start,
                "stop": stop,
                "step": 1 if value.step is None else value.step,
            }
        elif isinstance(value, int):
            result[dim] = {"kind": "indices", "indices": [value]}
        elif isinstance(value, (list, tuple)):
            result[dim] = {"kind": "indices", "indices": value}
        else:
            result[dim] = value
    return result


def _batch(table):
    if isinstance(table, pa.RecordBatch):
        return table
    if not isinstance(table, pa.Table):
        raise TypeError("expected a PyArrow table or record batch")
    return pa.RecordBatch.from_arrays([column.combine_chunks() for column in table.columns], schema=table.schema)


class ArrayBlock:
    """One dense array; values are a flat Arrow array in row-major order."""

    def __init__(self, info: ArrayInfo, values):
        if isinstance(values, pa.ChunkedArray):
            values = values.combine_chunks()
        self._native = _rust.array_block(_json(info.to_dict()), pa.array(values, type=pa.type_for_alias(info.dtype)))

    @classmethod
    def _from_native(cls, native):
        block = cls.__new__(cls)
        block._native = native
        return block

    @property
    def info(self):
        return ArrayInfo(**json.loads(self._native.info))

    @property
    def values(self):
        return self._native.values

    @property
    def shape(self):
        return self.info.shape

    @classmethod
    def from_numpy(cls, array, *, dimensions=None, coordinates=None, chunk_shape=None):
        import numpy as np

        array = np.ascontiguousarray(array) if np.ndim(array) else np.asarray(array)
        info = ArrayInfo(
            dimensions if dimensions is not None else [f"dim_{i}" for i in range(array.ndim)], array.shape, str(array.dtype), coordinates, chunk_shape
        )
        return cls(info, pa.array(array.reshape(-1)))

    def to_numpy(self):
        return self.values.to_numpy(zero_copy_only=False).reshape(self.shape)

    def select(self, selection=None, *, max_elements=16 * 1024 * 1024, max_bytes=64 * 1024 * 1024):
        return self._from_native(self._native.select(_json(_selection(selection, self.info)), max_elements, max_bytes))

    def to_tensor(self):
        """Return a single-row Arrow batch containing one fixed-shape tensor."""
        return self._native.to_tensor()

    @classmethod
    def from_tensor(cls, tensor):
        return cls._from_native(_rust.array_from_tensor(tensor))

    def to_table(self):
        """Return a versioned wide table, suitable for Parquet or IPC storage."""
        return pa.Table.from_batches([self._native.to_table()])

    @classmethod
    def from_table(cls, table, *, dimensions=None, value="value"):
        """Read an array table, or pivot coordinate columns when dimensions are supplied."""
        return cls._from_native(_rust.array_from_table(_batch(table), None if dimensions is None else list(dimensions), value))


@options_model
class ZarrDataSourceOptions(Options):
    """Wrap an existing source and an optional root within it."""

    source: Live[DataSource] = field(repr=False)
    root: str = ""

    def __post_init__(self):
        require_type("source", self.source, DataSource)
        require_type("root", self.root, str)


class ZarrDataSource(_NativeSource):
    """Read Zarr v2/v3 arrays through an existing raw-file data source."""

    storage_options_type = ZarrDataSourceOptions

    def __init__(self, source, root=""):
        native = source._source if isinstance(source, _NativeSource) else _rust.wrap_data_source(source)
        super().__init__(_rust.zarr_source(native, root))


class _ArrayRead:
    def __init__(self, source, path, selection, max_elements, max_bytes, timeout):
        self.source = source
        self.path = path
        self.selection = selection
        self.options = {"max_elements": max_elements, "max_bytes": max_bytes}
        self.timeout = timeout
        self.task = None
        self.closed = False

    async def _read(self):
        if self.closed:
            raise asyncio.CancelledError
        self.task = asyncio.current_task()
        try:
            deadline = None if self.timeout is None else asyncio.get_running_loop().time() + self.timeout
            block = await self.source.read_array_async(self.path, self.selection, deadline=deadline, **self.options)
            return block.to_tensor()
        finally:
            self.task = None

    async def _close(self):
        task = self.task
        if task is not None and not self.closed:
            task.cancel()
        self.closed = True
        if task is not None:
            await asyncio.shield(asyncio.gather(task, return_exceptions=True))
