"""Resolve each table partition to a frozen snapshot from one member catalog."""

from __future__ import annotations

import json
from collections.abc import Callable, Mapping, Sequence
from dataclasses import asdict, dataclass
from datetime import date
from itertools import pairwise
from threading import Lock
from typing import Protocol

import pyarrow as pa

from .describe import DataSource, Facet, Node
from .interchange import DecodedBatchStream
from .scan import ScanRequest, _normalize_request
from .scan_identity import ScanIdentity, SourceIdentity

_RESOLUTION = b"fsspec_data.partition_resolution"


class _Unpublished(FileNotFoundError):
    """No member has published this partition."""


class _Snapshot(Protocol):
    @property
    def complete(self) -> bool: ...
    @property
    def generation(self) -> int | str: ...
    @property
    def schema(self) -> pa.Schema: ...
    def scan(self, *, request: ScanRequest, batch_size: int, row_limit: int | None, byte_limit: int | None) -> DecodedBatchStream: ...


@dataclass(frozen=True)
class DatePin:
    """Assign ISO date partitions in [start, stop) to a named member."""

    member: str
    start: date
    stop: date

    def __post_init__(self):
        if type(self.start) is not date or type(self.stop) is not date or self.start >= self.stop:
            raise ValueError("a date pin requires dates with start < stop")


@dataclass(frozen=True)
class PartitionResolution:
    partition: str
    member: str
    generation: int | str
    complete: bool
    reason: str


class _ResolvedStream(DecodedBatchStream):
    def __init__(self, stream, resolution, identity):
        self.resolution = resolution
        schema = _annotate(stream.schema, resolution)
        super().__init__(schema, stream, identity=identity)

    def __next__(self):
        return super().__next__().replace_schema_metadata(self.schema.metadata)


def _annotate(schema, resolution):
    metadata = dict(schema.metadata or {})
    if _RESOLUTION in metadata:
        raise ValueError("member schema already uses the reserved partition resolution key")
    metadata[_RESOLUTION] = json.dumps(asdict(resolution), allow_nan=False).encode()
    return schema.with_metadata(metadata)


class PartitionUnion(DataSource):
    """Read flat table partitions from ordered catalogs of snapshot openers.

    Construction copies catalog membership. The first successful resolution of each
    partition pins its snapshot for this instance. Construct a new union to refresh.
    ManifestTable.snapshot implements the opener contract.
    """

    def __init__(self, members: Mapping[str, Mapping[str, Callable[[], _Snapshot]]], *, pins: Sequence[DatePin] = ()):
        pins = sorted(pins, key=lambda pin: pin.start)
        if any(pin.member not in members for pin in pins):
            raise ValueError("date pin refers to an unknown member")
        if any(left.stop > right.start for left, right in pairwise(pins)):
            raise ValueError("date pin ranges overlap")
        self._partitions: dict[str, dict[str, Callable[[], _Snapshot]]] = {}
        for member, partitions in members.items():
            if not isinstance(member, str) or not member:
                raise ValueError("members require nonempty names")
            for path, opener in partitions.items():
                if not isinstance(path, str) or not path or path in (".", "..") or "/" in path or "\\" in path:
                    raise ValueError("partition names must be single path components")
                if not callable(opener):
                    raise TypeError("each partition needs a snapshot opener")
                self._partitions.setdefault(path, {})[member] = opener
        self._pins = {}
        if pins:
            for path in self._partitions:
                try:
                    day = date.fromisoformat(path)
                except ValueError:
                    raise ValueError(f"date pins require YYYY-MM-DD partition names: {path!r}") from None
                if day.isoformat() != path:
                    raise ValueError(f"date pins require YYYY-MM-DD partition names: {path!r}")
                for pin in pins:
                    if pin.start <= day < pin.stop:
                        self._pins[path] = pin.member
                        break
        self._locks = {path: Lock() for path in self._partitions}
        self._resolved: dict[str, tuple[PartitionResolution, _Snapshot]] = {}
        self._identity = SourceIdentity()

    def _candidates(self, path, pinned):
        candidates = self._partitions[path]
        if pinned is not None and pinned not in candidates:
            raise FileNotFoundError(f"{path} is assigned to {pinned!r}, which does not list it")
        for member in (pinned,) if pinned is not None else candidates:
            yield member, candidates[member]()

    def _choose(self, path):
        pinned = self._pins.get(path)
        first = None
        for member, snapshot in self._candidates(path, pinned):
            complete, generation = snapshot.complete, snapshot.generation
            if type(complete) is not bool:
                raise ValueError(f"{member!r} must report boolean completeness for {path!r}")
            if not ((type(generation) is int and generation >= 0) or (isinstance(generation, str) and generation)):
                raise ValueError(f"{member!r} must report a generation for {path!r}")
            reason = "date_pin" if pinned is not None else ("complete" if complete else "incomplete")
            result = PartitionResolution(path, member, generation, complete, reason), snapshot
            if pinned is not None or complete:
                return result
            if first is None:
                first = result
        if first is None:
            raise _Unpublished(path)
        return first

    def _get(self, path):
        path = path.lstrip("/")
        if path not in self._locks:
            raise FileNotFoundError(path)
        with self._locks[path]:
            if path not in self._resolved:
                self._resolved[path] = self._choose(path)
            return self._resolved[path]

    def resolve(self, path: str) -> PartitionResolution:
        return self._get(path)[0]

    def describe(self, path):
        path = path.lstrip("/")
        if not path:
            return Node("", [Facet.CHILDREN])
        if path not in self._partitions:
            raise FileNotFoundError(path)
        return Node(path, [Facet.TABLE, Facet.METADATA])

    def children(self, path):
        if path not in ("", "/"):
            self.describe(path)
            return super().children(path)
        return [self.describe(key) for key in sorted(self._partitions)]

    def metadata(self, path):
        return asdict(self.resolve(path))

    def schema(self, path):
        resolution, snapshot = self._get(path)
        return _annotate(snapshot.schema, resolution)

    def scan(self, path, *, request=None, batch_size=1024, row_limit=None, byte_limit=None):
        return self.scan_request(path, _normalize_request(request), batch_size=batch_size, row_limit=row_limit, byte_limit=byte_limit)

    def scan_columns(self, path, columns, **limits):
        return self.scan_selected(path, columns=columns, **limits)

    def scan_selected(self, path, *, columns=None, row_offset=0, **limits):
        return self.scan_request(path, ScanRequest(columns=columns, row_offset=row_offset), **limits)

    def scan_request(self, path, request, *, batch_size=1024, row_limit=None, byte_limit=None):
        resolution, snapshot = self._get(path)
        identity = ScanIdentity(
            self._identity,
            resolution.partition,
            snapshot=asdict(resolution),
            columns=request.columns,
            filter=request.filter,
            row_offset=request.row_offset,
            batch_size=batch_size,
            row_limit=row_limit,
            byte_limit=byte_limit,
        )
        stream = snapshot.scan(request=request, batch_size=batch_size, row_limit=row_limit, byte_limit=byte_limit)
        try:
            return _ResolvedStream(stream, resolution, identity)
        except Exception:
            stream.cancel()
            raise
