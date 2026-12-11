"""Date-partitioned manifest tables on local or S3 storage."""

from __future__ import annotations

import json
from collections.abc import Mapping, Sequence
from dataclasses import asdict
from datetime import date
from functools import cache, cached_property, partial
from os import PathLike

import pyarrow as pa

from .describe import Facet, Node
from .interchange import DecodedBatchStream, _rust
from .partition_union import DatePin, PartitionUnion, _Unpublished
from .scan import FilterPlan, ScanRequest
from .scan_identity import ScanIdentity
from .tables import ManifestTable, TableSnapshot

_ORIGIN = pa.schema([("_partition", pa.date32()), ("_member", pa.string()), ("_generation", pa.uint64())])


def _catalog(root, start, stop):
    table = root if isinstance(root, ManifestTable) else ManifestTable(root)

    @cache
    def published(day):
        snapshot = table._native._published_child(day)
        return None if snapshot is None else TableSnapshot(snapshot)

    catalog = {}
    for name in table._native._directories():
        try:
            day = date.fromisoformat(name)
        except ValueError:
            continue
        if name == day.isoformat() and (start is None or start <= day) and (stop is None or day < stop):
            catalog[name] = partial(published, name)
    return catalog


def _filter_columns(expr):
    return set(ScanRequest(columns=[], filter=expr)._read_columns() or ())


def _matches(batch, request):
    if request is None:
        return True
    _, matches = _rust.filter_batches(batch.schema, iter([batch]), request._json, 1, None, None)
    return next(matches, None) is not None


class ManifestDataset(PartitionUnion):
    """Discover YYYY-MM-DD tables below each root. The rows table spans [start, stop).

    Pass a configured ManifestTable as a root to use that member's storage options.
    Resolved days stay pinned for the lifetime of the dataset. Supply a schema when
    an empty window should expose the same data columns as a populated one.
    """

    def __init__(
        self,
        members: Mapping[str, str | PathLike[str] | ManifestTable],
        *,
        start: date | None = None,
        stop: date | None = None,
        pins: Sequence[DatePin] = (),
        schema: pa.Schema | None = None,
    ):
        if any(type(bound) is not date for bound in (start, stop) if bound is not None) or (start and stop and start >= stop):
            raise ValueError("expected date bounds with start < stop")
        self._declared = schema
        super().__init__({member: _catalog(root, start, stop) for member, root in members.items()}, pins=pins)

    def _candidates(self, path, pinned):
        candidates = self._partitions[path]
        for member, opener in candidates.items():
            if pinned is None or member == pinned:
                snapshot = opener()
                if snapshot is not None:
                    yield member, snapshot
        if pinned is not None and any(opener() is not None for member, opener in candidates.items() if member != pinned):
            raise FileNotFoundError(f"{path} is assigned to {pinned!r}, which does not list it")

    def _days(self, date_filter=None):
        for path in sorted(self._partitions):
            if date_filter is not None:
                day = pa.record_batch([[date.fromisoformat(path)]], schema=pa.schema([_ORIGIN.field("_partition")]))
                if not _matches(day, date_filter):
                    continue
            try:
                yield self._get(path)
            except _Unpublished:
                continue

    def describe(self, path):
        path = path.lstrip("/")
        if path == "rows":
            return Node(path, [Facet.TABLE, Facet.METADATA])
        if path:
            self._get(path)
        return super().describe(path)

    def children(self, path):
        if path.strip("/"):
            return super().children(path)
        return [Node(day.partition, [Facet.TABLE, Facet.METADATA]) for day, _ in self._days()] + [self.describe("rows")]

    def metadata(self, path):
        if path.lstrip("/") == "rows":
            return {"partitions": [asdict(day) for day, _ in self._days()]}
        return super().metadata(path)

    @cached_property
    def _data_schema(self):
        if self._declared is not None:
            return self._declared
        first = next(self._days(), None)
        return first[1].schema if first is not None else pa.schema([])

    def schema(self, path):
        if path.lstrip("/") != "rows":
            return super().schema(path)
        data_schema = self._data_schema
        if set(data_schema.names).intersection(_ORIGIN.names):
            raise ValueError(f"manifest columns collide with reserved dataset fields {_ORIGIN.names}")
        return pa.schema([*data_schema, *_ORIGIN], metadata=data_schema.metadata)

    def scan_request(self, path, request, *, batch_size=1024, row_limit=None, byte_limit=None):
        if path.lstrip("/") != "rows":
            return super().scan_request(path, request, batch_size=batch_size, row_limit=row_limit, byte_limit=byte_limit)

        origin_names = set(_ORIGIN.names)
        dates = FilterPlan(request.filter, lambda expr: _filter_columns(expr) == {"_partition"})
        days = list(self._days(ScanRequest(filter=dates.accepted) if dates.accepted else None))
        schema = self.schema("rows")
        _rust.validate_scan_schema(schema, request._json)
        origins = FilterPlan(dates.residual, lambda expr: _filter_columns(expr) <= origin_names)
        physical = FilterPlan(origins.residual, lambda expr: _filter_columns(expr).isdisjoint(origin_names))
        output = ScanRequest(columns=request.columns, row_offset=request.row_offset, filter=physical.residual)
        needed = output._read_columns()
        names = list(dict.fromkeys(needed if needed is not None else schema.names))
        fields = [name for name in names if name not in origin_names]
        inner = ScanRequest(columns=fields, filter=physical.accepted)
        origin_filter = ScanRequest(filter=origins.accepted) if origins.accepted else None
        data_schema = self._data_schema
        selected = []
        for day, snapshot in days:
            origin = pa.record_batch([[date.fromisoformat(day.partition)], [day.member], [day.generation]], schema=_ORIGIN)
            if _matches(origin, origin_filter):
                if not data_schema.equals(snapshot.schema, check_metadata=True):
                    raise ValueError(f"incompatible manifest schema in {day.partition!r} on {day.member!r}")
                selected.append((day, snapshot, origin))

        resolutions = [asdict(day) for day, _, _ in selected]
        metadata = dict(schema.metadata or {})
        key = b"fsspec_data.partition_resolutions"
        if key in metadata:
            raise ValueError("manifest schema already uses the reserved partition resolutions key")
        metadata[key] = json.dumps(resolutions).encode()

        def batches():
            for _, snapshot, origin in selected:
                stream = snapshot.scan(request=inner, batch_size=batch_size, row_limit=None, byte_limit=None)
                try:
                    for batch in stream:
                        for name in names:
                            if name in origin_names:
                                batch = batch.append_column(name, pa.repeat(origin.column(name)[0], batch.num_rows))
                        yield batch.select(names).replace_schema_metadata(metadata)
                finally:
                    stream.cancel()

        intermediate = pa.schema([schema.field(name) for name in names], metadata=metadata)
        identity = ScanIdentity(
            self._identity,
            "rows",
            snapshot=resolutions,
            columns=request.columns,
            filter=request.filter,
            row_offset=request.row_offset,
            batch_size=batch_size,
            row_limit=row_limit,
            byte_limit=byte_limit,
        )
        schema, native = _rust.filter_batches(intermediate, batches(), output._json, batch_size, row_limit, byte_limit)
        return DecodedBatchStream(schema, native, identity=identity)
