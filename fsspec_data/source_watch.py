"""Resumable watches shared by registered data sources."""

from __future__ import annotations

import json
import math
from dataclasses import asdict, dataclass
from typing import Any

import pyarrow as pa

from .tables import WatchEnd


@dataclass(frozen=True)
class SourcePosition:
    source: str
    path: str
    generation: str
    cursor: Any

    def to_json(self):
        return json.dumps(asdict(self), allow_nan=False)

    @classmethod
    def from_json(cls, text):
        return cls(**json.loads(text))


@dataclass(frozen=True, init=False)
class WatchRequest:
    start: SourcePosition | None = None
    columns: list[str] | None = None
    batch_size: int = 1024
    max_batch_bytes: int = 64 * 1024 * 1024
    poll_interval_ms: int = 100
    idle_timeout_ms: int | None = None

    def __init__(
        self,
        start: SourcePosition | None = None,
        columns: list[str] | None = None,
        batch_size: int = 1024,
        max_batch_bytes: int = 64 * 1024 * 1024,
        poll_interval_ms: int | None = None,
        idle_timeout_ms: int | None = None,
        *,
        poll_interval: float | None = None,
        idle_timeout: float | None = None,
    ):
        """Set intervals in seconds. The serialized form uses whole milliseconds."""

        def milliseconds(name, seconds, legacy, default):
            if seconds is None:
                return default if legacy is None else legacy
            if legacy is not None:
                raise ValueError(f"cannot combine {name} and {name}_ms")
            if not math.isfinite(seconds) or seconds < 0 or (name == "poll_interval" and seconds == 0):
                raise ValueError(f"invalid {name}")
            return math.ceil(seconds * 1000)

        object.__setattr__(self, "start", start)
        object.__setattr__(self, "columns", columns)
        object.__setattr__(self, "batch_size", batch_size)
        object.__setattr__(self, "max_batch_bytes", max_batch_bytes)
        object.__setattr__(self, "poll_interval_ms", milliseconds("poll_interval", poll_interval, poll_interval_ms, 100))
        object.__setattr__(self, "idle_timeout_ms", milliseconds("idle_timeout", idle_timeout, idle_timeout_ms, None))

    def to_json(self):
        return json.dumps(asdict(self), allow_nan=False)

    @classmethod
    def from_json(cls, text):
        value = json.loads(text)
        if value.get("start") is not None:
            value["start"] = SourcePosition(**value["start"])
        return cls(**value)


@dataclass(frozen=True)
class SourceWatchBatch:
    batch: pa.RecordBatch
    position: SourcePosition


class SourceWatcher:
    def __init__(self, native):
        self._native = native
        self.schema = native.schema

    @property
    def position(self):
        return SourcePosition.from_json(self._native.position)

    @property
    def end_reason(self):
        value = self._native.end_reason
        return None if value is None else WatchEnd(value)

    def __iter__(self):
        return self

    def __next__(self):
        item = self._native.next_batch()
        if item is None:
            raise StopIteration
        batch, position = item
        return SourceWatchBatch(batch, SourcePosition.from_json(position))

    def cancel(self):
        self._native.cancel()

    def close(self):
        self._native.close()

    def __enter__(self):
        return self

    def __exit__(self, *args):
        self.close()
