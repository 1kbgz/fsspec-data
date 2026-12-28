"""Append along the leading dimension of a versioned Zarr v3 array."""

from __future__ import annotations

import hashlib
import json
import math
import os
import shutil
import tempfile
import threading
from bisect import bisect_left
from collections.abc import Mapping
from dataclasses import dataclass, field, replace
from functools import wraps
from pathlib import Path
from sys import maxsize
from urllib.parse import urlsplit
from urllib.request import url2pathname

import pyarrow as pa
from fsspec.implementations.local import LocalFileSystem

from ._storage_options import Options, optional_type, options_model, require_type, validate_native_options
from ._zarr_objects import PinnedZarrFiles, upload_stage
from .arrays import ArrayBlock, ArrayInfo, ZarrDataSource
from .describe import DataSource, Facet, FileDataSource, Node
from .source_watch import SourceWatchBatch, WatchRequest
from .tables import ManifestTable, SinkOptions

_LAYOUT = b"fsspec_data.growing_zarr.v1"
_DIGEST_BYTES = hashlib.sha256().digest_size
_OFFSET_BYTES = 4  # Arrow binary offsets are int32.


@options_model
class GrowingZarrOptions(Options):
    """Select a local directory or an S3 URL with its native storage options."""

    root: str | os.PathLike[str]
    storage_options: Mapping[str, str | bool | int | float] | None = field(default=None, repr=False)

    def __post_init__(self):
        require_type("root", self.root, (str, os.PathLike))
        validate_native_options(self.storage_options)
        if not os.fspath(self.root).startswith("s3://") and self.storage_options:
            raise ValueError("local growing Zarr takes no storage options")


@options_model
class LocalGrowingZarrSourceOptions(Options):
    """The local source takes its directory from the URL."""


@options_model
class S3GrowingZarrSourceOptions(Options):
    """Native S3 connection fields. The URL supplies the bucket and prefix."""

    key: str | None = field(default=None, repr=False, metadata={"json_schema_extra": {"writeOnly": True}})
    secret: str | None = field(default=None, repr=False, metadata={"json_schema_extra": {"writeOnly": True}})
    token: str | None = field(default=None, repr=False, metadata={"json_schema_extra": {"writeOnly": True}})
    profile: str | None = None
    endpoint_url: str | None = None
    region: str | None = None
    anon: bool = False
    virtual_hosted_style_request: bool = False
    connect_timeout: float | None = None
    request_timeout: float | None = None
    max_retries: int | None = None
    conditional_multipart: bool | None = None

    def __post_init__(self):
        for name in ("key", "secret", "token", "profile", "endpoint_url", "region"):
            optional_type(name, getattr(self, name), str)
        require_type("anon", self.anon, bool)
        require_type("virtual_hosted_style_request", self.virtual_hosted_style_request, bool)
        optional_type("conditional_multipart", self.conditional_multipart, bool)
        optional_type("max_retries", self.max_retries, int)
        if self.max_retries is not None and not 0 <= self.max_retries <= 2 * maxsize + 1:
            raise ValueError("max_retries must fit in usize")
        for name in ("connect_timeout", "request_timeout"):
            value = getattr(self, name)
            if value is not None and (isinstance(value, bool) or not isinstance(value, (float, int)) or not 0.5e-9 <= value < 2**64):
                raise ValueError(f"{name} must be representable as a positive duration")
        credentials = any(value is not None for value in (self.key, self.secret, self.token))
        if self.profile is not None and (not self.profile.strip() or self.anon or credentials):
            raise ValueError("profile must be nonempty and cannot be combined with anonymous or static credentials")
        if not self.anon and credentials and (self.key is None or self.secret is None):
            raise ValueError("S3 credentials require both key and secret")


@options_model
class LocalGrowingZarrSinkOptions(Options):
    """Use an explicit array layout or infer it from an existing publication."""

    layout: Mapping[str, object] | str | None = None

    def __post_init__(self):
        optional_type("layout", self.layout, (Mapping, str))


@options_model
class S3GrowingZarrSinkOptions(S3GrowingZarrSourceOptions):
    """S3 connection fields and an optional layout for a growing Zarr sink."""

    layout: Mapping[str, object] | str | None = None

    def __post_init__(self):
        super().__post_init__()
        optional_type("layout", self.layout, (Mapping, str))


def _schema(info):
    dtype = pa.type_for_alias(info.dtype)
    if len(info.shape) > 1:
        dtype = pa.fixed_shape_tensor(dtype, info.shape[1:], dim_names=info.dimensions[1:])
    return pa.schema([("value", dtype)])


def _batch(values, schema):
    dtype = schema.field(0).type
    if isinstance(dtype, pa.FixedShapeTensorType):
        flat = pa.array(values.reshape(-1), type=dtype.value_type)
        storage = pa.FixedSizeListArray.from_arrays(flat, dtype.storage_type.list_size)
        column = pa.ExtensionArray.from_storage(dtype, storage)
    else:
        column = pa.array(values, type=dtype)
    return pa.record_batch([column], schema=schema)


def _digests(values):
    # Hash the bytes of each complete time step, including NaN payloads and signed zero.
    import numpy as np

    data = bytearray(len(values) * _DIGEST_BYTES)
    for i in range(len(values)):
        row = np.ascontiguousarray(values[i : i + 1], dtype=values.dtype.newbyteorder("<"))
        data[i * _DIGEST_BYTES : (i + 1) * _DIGEST_BYTES] = hashlib.sha256(row).digest()
    offsets = np.arange(len(values) + 1, dtype=np.int32) * _DIGEST_BYTES
    return pa.Array.from_buffers(pa.binary(), len(values), [None, pa.py_buffer(offsets), pa.py_buffer(data)])


@dataclass(frozen=True)
class ZarrSnapshot:
    path: Path | str
    generation: int
    progress: int
    complete: bool
    layout: ArrayInfo
    _files: PinnedZarrFiles | None = field(default=None, repr=False, compare=False)

    def as_source(self):
        """Read this generation through the native Rust Zarr reader."""
        if self._files is not None:
            return ZarrDataSource(FileDataSource(self._files))
        return ZarrDataSource(FileDataSource(LocalFileSystem()), str(self.path))

    def open_group(self):
        """Open the pinned generation read-only with zarr-python."""
        import zarr

        if self._files is None:
            return zarr.open_group(self.path, mode="r")
        from zarr.storage import FsspecStore

        store = FsspecStore.from_mapper(self._files.get_mapper(""), read_only=True)
        return zarr.open_group(store=store, mode="r", zarr_format=3)


def _chunk_indices(rows, chunk):
    """Yield distinct chunks touched by increasing row positions."""
    if rows:
        if isinstance(rows, range) and rows.step <= chunk:
            yield from range(rows[0] // chunk, rows[-1] // chunk + 1)
        else:
            previous = None
            for row in rows:
                index = row // chunk
                if index != previous:
                    yield index
                    previous = index


class GrowingZarr(DataSource):
    """Local or S3 Zarr generations published by a create-if-absent manifest."""

    storage_options_type = GrowingZarrOptions

    def __init__(self, root, *, storage_options=None):
        root = os.fspath(root)
        self._s3 = root.startswith("s3://")
        if self._s3:
            parts = urlsplit(root)
            if not parts.netloc or parts.query or parts.fragment:
                raise ValueError("expected an S3 bucket and optional prefix")
            self.root = root.rstrip("/")
            journal = self.root + "/journal"
        else:
            if "://" in root or storage_options:
                raise ValueError("expected a local path or s3:// URL")
            self.root = Path(root).resolve()
            journal = self.root / "journal"
        self._journal = ManifestTable(journal, storage_options=storage_options)

    def snapshot(self, generation=None):
        return self._snapshot(self._journal.snapshot(generation))

    def _snapshot(self, snap):
        layout = ArrayInfo(**json.loads(snap.schema.metadata[_LAYOUT]))
        publication = snap.metadata["publication_id"]
        if self._s3:
            files = PinnedZarrFiles(self._journal._native, snap.generation, publication)
            path = f"{self.root}/journal/{files.index_path}"
            return ZarrSnapshot(path, snap.generation, snap.progress, snap.complete, layout, files)
        path = self.root / "versions" / publication
        return ZarrSnapshot(path, snap.generation, snap.progress, snap.complete, layout)

    def write_region(self, selection, values, *, expected_generation, options=None):
        """Publish a correction selected by slices or lists of positions on named dimensions."""
        import numpy as np

        if type(expected_generation) is not int or expected_generation < 0:
            raise ValueError("expected_generation must be a nonnegative integer")
        journal = self._journal.snapshot(expected_generation)
        base = self._snapshot(journal)
        layout = base.layout
        shape = (base.progress, *layout.shape[1:])
        if not isinstance(selection, dict) or selection.keys() - set(layout.dimensions):
            raise ValueError("select positions by dimension name")
        region = []
        for name, size in zip(layout.dimensions, shape):
            bounds = selection.get(name, slice(None))
            if isinstance(bounds, (list, tuple)):
                if not bounds or any(isinstance(v, bool) or not isinstance(v, (int, np.integer)) or not 0 <= v < size for v in bounds):
                    raise ValueError(f"invalid positions for dimension {name}")
                if len(set(bounds)) != len(bounds):
                    raise ValueError(f"duplicate positions for dimension {name}")
                region.append(tuple(map(int, bounds)))
                continue
            if not isinstance(bounds, slice) or (bounds.step is not None and (not isinstance(bounds.step, (int, np.integer)) or bounds.step <= 0)):
                raise ValueError("a region requires slices with positive integer strides")
            step = 1 if bounds.step is None else int(bounds.step)
            start = 0 if bounds.start is None else bounds.start
            stop = size if bounds.stop is None else bounds.stop
            if not isinstance(start, int) or not isinstance(stop, int) or not 0 <= start < stop <= size:
                raise ValueError(f"region outside dimension {name}")
            region.append(range(start, stop, step))
        if not isinstance(values, np.ndarray) or values.dtype != np.dtype(layout.dtype) or values.shape != tuple(len(axis) for axis in region):
            raise ValueError("values must match the region shape and dtype")
        if options is None:
            options = SinkOptions(partition_values=journal.metadata["partition_values"])
        writer = self.sink(layout).open_writer(mode="replace", options=options)
        try:
            if writer.recovery_token.generation != expected_generation + 1:
                error = OSError("array generation changed before correction")
                vars(error).update(kind="conflict", retry_safe=False)
                raise error
            writer._write_region(base, journal, region, values)
        except BaseException:
            writer.abort()
            raise
        return writer.finish() if base.complete else writer.commit()

    def orphan_collector(self, *, retention_seconds, max_generations=256, max_entries=100_000):
        """Track abandoned journal parts and S3 Zarr objects in closed generations."""
        return self._journal.orphan_collector(retention_seconds=retention_seconds, max_generations=max_generations, max_entries=max_entries)

    def sink(self, layout):
        """Configure a sink with an empty append dimension and fixed trailing axes."""
        return ZarrSink(self, layout)

    def recover(self, token, *, retry=False, options=None):
        return self._journal.recover(token, retry=retry, options=options)

    def describe(self, path):
        if path != "value":
            raise FileNotFoundError(path)
        self.snapshot()
        return Node(path, [Facet.ARRAY, Facet.WATCH])

    def array_info(self, path):
        if path != "value":
            raise FileNotFoundError(path)
        return self.snapshot().as_source().array_info(path)

    def read_array(self, path, selection=None, **limits):
        if path != "value":
            raise FileNotFoundError(path)
        return self.snapshot().as_source().read_array(path, selection, **limits)

    def watch(self, path="value", *, request=None):
        if path != "value":
            raise FileNotFoundError(path)
        import numpy as np

        request = request or WatchRequest()
        # Open the journal watch first so its initial generation also determines the schema.
        journal = self._journal.as_source(path)
        watch = journal.watch(path, request=replace(request, columns=["sha256"], batch_size=1))
        try:
            snapshot = self.snapshot(int(watch.position.generation))
            schema = _schema(snapshot.layout)
            if request.columns not in (None, [], ["value"]):
                raise ValueError("watch columns must select value or be empty")
            step_bytes = math.prod(snapshot.layout.shape[1:]) * np.dtype(snapshot.layout.dtype).itemsize
            if step_bytes > request.max_batch_bytes:
                raise ValueError("one array step exceeds max_batch_bytes")
            rows = min(request.batch_size, request.max_batch_bytes // step_bytes)
            # Resume the exact initial position even if a producer raced initialization.
            position = watch.position
        finally:
            watch.close()
        watch = journal.watch(
            path,
            request=replace(
                request,
                start=position,
                columns=["sha256"],
                batch_size=rows,
                max_batch_bytes=max(request.max_batch_bytes, 4096 + rows * (_DIGEST_BYTES + _OFFSET_BYTES)),
            ),
        )
        return _ZarrWatch(self, watch, schema, request.columns)


class _ZarrWatch:
    def __init__(self, dataset, watch, schema, columns):
        self.dataset = dataset
        self.watch = watch
        self.columns = columns
        self._schema = schema
        self.schema = pa.schema([]) if columns == [] else schema
        self.position = watch.position
        self._snapshot = None

    @property
    def end_reason(self):
        return self.watch.end_reason

    def __iter__(self):
        return self

    def __next__(self):

        item = next(self.watch)
        try:
            generation = int(item.position.generation)
            if self._snapshot is None or self._snapshot.generation != generation:
                self._snapshot = self.dataset.snapshot(generation)
                self._array = self._snapshot.open_group()["value"]
            end = item.position.cursor["progress"]
            values = self._array[end - item.batch.num_rows : end]
            if len(values) != item.batch.num_rows or not _digests(values).equals(item.batch.column(0)):
                raise OSError("Zarr values differ from their published checksums")
            batch = _batch(values, self._schema)
            if self.columns == []:
                batch = batch.select([])
        except BaseException:
            self.close()
            raise
        self.position = item.position
        return SourceWatchBatch(batch, self.position)

    def cancel(self):
        self.watch.cancel()

    def close(self):
        self.watch.close()

    def __enter__(self):
        return self

    def __exit__(self, *args):
        self.close()


def _dataset_from_url(url, storage_options=None):
    parts = urlsplit(url)
    if parts.scheme == "growing-zarr+s3":
        return GrowingZarr("s3://" + url.split("://", 1)[1], storage_options=storage_options)
    if parts.netloc or parts.query or parts.fragment or not parts.path.startswith("/"):
        raise ValueError("expected a local growing-zarr:///absolute/path URL")
    return GrowingZarr(url2pathname(parts.path))


def source_from_url(url, options):
    if url.startswith("growing-zarr+s3://"):
        return _dataset_from_url(url, options), "value"
    if options:
        raise ValueError("growing-zarr sources take no connection options")
    return _dataset_from_url(url), "value"


def _source_options_type(protocol):
    return {"growing-zarr": LocalGrowingZarrSourceOptions, "growing-zarr+s3": S3GrowingZarrSourceOptions}.get(protocol)


source_from_url.storage_options_type_for_protocol = _source_options_type


def sink_from_url(url, options):
    remote = url.startswith("growing-zarr+s3://")
    if not remote and options.keys() - {"layout"}:
        raise ValueError("growing-zarr sinks accept only the layout option")
    dataset = _dataset_from_url(url, {k: v for k, v in options.items() if k != "layout"})
    if "layout" not in options:
        return dataset.sink(dataset.snapshot().layout)
    layout = options["layout"]
    return dataset.sink(ArrayInfo(**(json.loads(layout) if isinstance(layout, str) else layout)))


def _sink_options_type(protocol):
    return {"growing-zarr": LocalGrowingZarrSinkOptions, "growing-zarr+s3": S3GrowingZarrSinkOptions}.get(protocol)


sink_from_url.storage_options_type_for_protocol = _sink_options_type


def _coordinate_bytes(values):
    import numpy as np

    if isinstance(values[0], str):
        return 4 + sum(4 + len(v.encode("utf-8")) for v in values)
    return np.asarray(values).nbytes


class ZarrSink:
    def __init__(self, dataset, layout):
        import numpy as np

        if not layout.shape or layout.shape[0] != 0 or not all(layout.shape[1:]):
            raise ValueError("layout needs an empty leading dimension and positive trailing dimensions")
        if layout.chunk_shape is None:
            raise ValueError("a growing Zarr layout requires a chunk shape")
        if layout.dimensions[0] in layout.coordinates:
            raise ValueError("the append dimension uses positional coordinates")
        names = {name.casefold() for name in layout.dimensions}
        if "value" in names or len(names) != len(layout.dimensions) or not all(name.isidentifier() for name in names):
            raise ValueError("dimension names must be distinct identifiers and cannot use the array name 'value'")
        for values in layout.coordinates.values():
            if any(isinstance(v, str) for v in values):
                if not all(isinstance(v, str) for v in values):
                    raise ValueError("string coordinates cannot share an axis with numeric or boolean coordinates")
            elif np.asarray(values).dtype.kind not in "biuf":
                raise ValueError("fixed coordinates require numeric, boolean, or string values")
        self.dataset = dataset
        self.layout = layout
        self.schema = _schema(layout)
        self._chunk_bytes = math.prod(layout.chunk_shape) * np.dtype(layout.dtype).itemsize

    def open_writer(self, schema=None, *, mode="create", options=None):
        import numpy as np

        options = options if isinstance(options, SinkOptions) else SinkOptions(**(options or {}))
        if options.schema_policy != "exact":
            raise ValueError("Zarr writers require the exact schema policy")
        schema = self.schema if schema is None else schema
        if schema.names != ["value"] or schema.field(0).type != self.schema.field(0).type:
            raise ValueError("writer schema must contain one value per append step with the configured dtype and shape")

        step_bytes = math.prod(self.layout.shape[1:]) * np.dtype(self.layout.dtype).itemsize
        coord_bytes = sum(_coordinate_bytes(values) for values in self.layout.coordinates.values())
        if max(self._chunk_bytes, coord_bytes) > options.memory_limit:
            raise ValueError("Zarr chunk or coordinates exceed the writer memory limit")
        encoded = json.dumps(self.layout.to_dict(), sort_keys=True, allow_nan=False).encode()
        journal_schema = pa.schema([("sha256", pa.binary())], metadata={_LAYOUT: encoded})
        writer = self.dataset._journal.open_writer(journal_schema, mode=mode, options=options)
        return ZarrWriter(self, writer, schema, options.memory_limit, mode, step_bytes)


def _serialized(method):
    @wraps(method)
    def call(self, *args, **kwargs):
        with self._lock:
            return method(self, *args, **kwargs)

    return call


class ZarrWriter:
    def __init__(self, sink, journal, schema, limit, mode, step_bytes):
        self._lock = threading.RLock()
        self.sink = sink
        self.schema = schema
        self.progress_unit = sink.layout.dimensions[0]
        self._journal = journal
        self._step_bytes = step_bytes
        self._limit = limit
        self._inherit = mode == "append"
        self._temporary = None
        self._entries = {}
        self._array = None
        self._closed = False

    @property
    def position(self):
        return self._journal.position

    @property
    def recovery_token(self):
        return self._journal.recovery_token

    def _stage(self, base=None, changed_rows=range(0), changed_axes=()):
        import numpy as np
        import zarr

        if self._closed:
            raise ValueError("writer is closed")
        if self._array is not None:
            return self._array
        token = self.recovery_token
        layout = self.sink.layout
        dataset = self.sink.dataset
        if dataset._s3:
            self._temporary = tempfile.TemporaryDirectory()
            root = Path(self._temporary.name)
        else:
            root = dataset.root / "versions" / token.publication_id
            root.mkdir(parents=True)
        if self._inherit:
            base = dataset.snapshot(token.generation - 1)
            partial = base.progress % layout.chunk_shape[0]
            changed_rows = range(base.progress - partial, base.progress)
        length = base.progress if base else 0
        group = zarr.open_group(root, mode="w", zarr_format=3)
        self._array = group.create_array(
            "value",
            shape=(length, *layout.shape[1:]),
            chunks=layout.chunk_shape,
            dtype=layout.dtype,
            dimension_names=layout.dimensions,
            fill_value=0,
            filters=(),
            compressors=None,
            serializer=zarr.codecs.BytesCodec(endian="little"),
            config={"write_empty_chunks": True, "order": "C"},
            chunk_key_encoding={"name": "default", "separator": "/"},
        )
        if base and base._files is not None:
            self._entries = base._files.entries
            # Corrections verify complete row checksums, including untouched trailing tiles.
            grid = tuple((size + chunk - 1) // chunk for size, chunk in zip(layout.shape[1:], layout.chunk_shape[1:]))
            for index in _chunk_indices(changed_rows, layout.chunk_shape[0]):
                for suffix in np.ndindex(grid):
                    key = "/".join(["value", "c", str(index), *map(str, suffix)])
                    boundary = root / key
                    boundary.parent.mkdir(parents=True, exist_ok=True)
                    boundary.write_bytes(base._files.cat_file(key))
        elif base:
            for name in layout.coordinates:
                shutil.copytree(base.path / name, root / name, copy_function=os.link)
            chunks = base.path / "value/c"
            if chunks.exists():

                def copy_chunk(src, dst):
                    indices = Path(src).relative_to(chunks).parts
                    for axis, index, width in zip((changed_rows, *changed_axes), indices, layout.chunk_shape):
                        start = int(index) * width
                        pos = bisect_left(axis, start)
                        if pos == len(axis) or axis[pos] >= start + width:
                            os.link(src, dst)
                            return
                    shutil.copyfile(src, dst)

                shutil.copytree(chunks, root / "value/c", copy_function=copy_chunk)
        else:
            for name, values in layout.coordinates.items():
                options = {"dimension_names": [name], "compressors": None, "config": {"write_empty_chunks": True}}
                if isinstance(values[0], str):
                    group.create_array(name, shape=(len(values),), chunks=(len(values),), dtype="string", **options)[:] = np.asarray(
                        values, dtype=object
                    )
                else:
                    group.create_array(name, data=np.asarray(values), **options)
        return self._array

    def _write_region(self, base, journal, region, values):
        first = region[0]
        chunk = base.layout.chunk_shape[0]
        rows = self._max_batch_rows()
        if rows < 1:
            raise ValueError("one corrected step exceeds the writer memory limit")
        indexed_rows = None if isinstance(first, range) else {row: i for i, row in enumerate(first)}
        selected = first if indexed_rows is None else sorted(indexed_rows)
        trailing = tuple(slice(axis.start, axis.stop, axis.step) if isinstance(axis, range) else list(axis) for axis in region[1:])
        changed_axes = tuple(axis if isinstance(axis, range) else sorted(axis) for axis in region[1:])
        array = self._stage(base, selected, changed_axes)
        publication = self.recovery_token.publication_id
        for batch in journal.scan(batch_size=min(1024, rows)):
            offset = self.position
            end = offset + batch.num_rows
            within = selected[bisect_left(selected, offset) : bisect_left(selected, end)]
            if within:
                hashes = batch.column(0)
                parts = []
                cursor = offset
                for i in _chunk_indices(within, chunk):
                    left = bisect_left(within, i * chunk)
                    right = bisect_left(within, (i + 1) * chunk)
                    lo, hi = within[left], within[right - 1] + 1
                    if not _digests(array[lo:hi]).equals(hashes.slice(lo - offset, hi - lo)):
                        raise OSError("Zarr values differ from their published checksums")
                    if indexed_rows is None:
                        src = selected.index(lo)
                        array.oindex[(slice(lo, hi, first.step), *trailing)] = values[src : src + right - left]
                    else:
                        positions = within[left:right]
                        array.oindex[(positions, *trailing)] = values[[indexed_rows[row] for row in positions]]
                    parts.extend((hashes.slice(cursor - offset, lo - cursor), _digests(array[lo:hi])))
                    cursor = hi
                parts.append(hashes.slice(cursor - offset))
                batch = pa.record_batch([pa.concat_arrays(parts)], schema=self._journal.schema)
            self._journal.write_batch(batch, expected_position=offset, key=f"{publication}-{offset}")
        if self.position != base.progress:
            raise OSError("Zarr journal length disagrees with published progress")

    def _max_batch_rows(self):
        return (self._limit - self.sink._chunk_bytes - _OFFSET_BYTES) // (self._step_bytes + _DIGEST_BYTES + _OFFSET_BYTES)

    def _check_size(self, rows):
        if not rows or rows > self._max_batch_rows():
            raise ValueError("empty append or writer memory limit exceeded")

    @_serialized
    def append(self, values, *, expected_position, key):
        import numpy as np

        if self._closed:
            raise ValueError("writer is closed")
        layout = self.sink.layout
        if isinstance(values, ArrayBlock):
            info = values.info
            if info.dimensions != layout.dimensions or info.shape[1:] != layout.shape[1:] or info.dtype != layout.dtype:
                raise ValueError("array block dimensions, dtype and trailing shape must match the layout")
            if any(layout.coordinates.get(name) != labels for name, labels in info.coordinates.items()):
                raise ValueError("array block coordinates disagree with the layout")
            self._check_size(info.shape[0])
            values = values.to_numpy()
        if (
            not isinstance(values, np.ndarray)
            or values.ndim != len(layout.shape)
            or values.shape[1:] != layout.shape[1:]
            or values.dtype != np.dtype(layout.dtype)
        ):
            raise ValueError("append requires an array matching the configured dtype and trailing shape")
        self._check_size(len(values))
        journal_batch = pa.record_batch([_digests(values)], schema=self._journal.schema)
        before = self.position
        receipt = self._journal.write_batch(journal_batch, expected_position=expected_position, key=key)
        if self.position != before:
            try:
                array = self._stage()
                if array.shape[0] != before:
                    raise OSError("staged Zarr shape disagrees with journal progress")
                chunk = layout.chunk_shape[0]
                start = 0
                while start < len(values):
                    stop = start + chunk - ((before + start) % chunk)
                    array.append(values[start:stop], axis=0)
                    start = stop
            except BaseException:
                self.abort()
                raise
        return receipt

    @_serialized
    def write_batch(self, batch, *, expected_position, key):
        if not batch.schema.equals(self.schema) or batch.column(0).null_count:
            raise ValueError("write_batch requires the configured schema and non-null values")
        self._check_size(batch.num_rows)
        col = batch.column(0)
        if isinstance(col, pa.FixedShapeTensorArray):
            flat = col.storage.flatten()
            if flat.null_count:
                raise ValueError("array values cannot contain nulls")
            values = flat.to_numpy(zero_copy_only=False).reshape((len(col), *self.sink.layout.shape[1:]))
        else:
            values = col.to_numpy(zero_copy_only=False)
        return self.append(values, expected_position=expected_position, key=key)

    @_serialized
    def flush(self):
        self._journal.flush()
        if self._temporary is not None:
            upload_stage(self.sink.dataset._journal._native, Path(self._temporary.name), self._entries, self.recovery_token)

    def _clear_stage(self):
        self._array = None
        if self._temporary is not None:
            self._temporary.cleanup()
            self._temporary = None
        self._entries = {}

    def _accept(self, receipt):
        self._clear_stage()
        self._inherit = True
        self._closed = receipt.complete
        return receipt

    @_serialized
    def _publish(self, complete):
        if not self._closed and self._array is None and (complete or not self._inherit):
            try:
                self._stage()
            except BaseException:
                self.abort()
                raise
        if self._temporary is not None:
            try:
                upload_stage(self.sink.dataset._journal._native, Path(self._temporary.name), self._entries, self.recovery_token, publish=True)
            except BaseException:
                self.abort()
                raise
        return self._accept(self._journal.finish() if complete else self._journal.commit())

    def commit(self):
        return self._publish(False)

    def finish(self):
        return self._publish(True)

    @_serialized
    def resolve(self, *, retry=False):
        return self._accept(self._journal.resolve(retry=retry))

    @_serialized
    def abort(self):
        self._journal.abort()
        self._closed = True
        self._clear_stage()

    close = abort

    def __enter__(self):
        if self._closed:
            raise ValueError("writer is closed")
        return self

    def __exit__(self, exc_type, exc, traceback):
        if not self._closed:
            if exc is None:
                self.commit()
            self.close()
