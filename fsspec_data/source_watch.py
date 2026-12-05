"""Resumable watches shared by registered data sources."""

from __future__ import annotations

import json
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


@dataclass(frozen=True)
class WatchRequest:
    start: SourcePosition | None = None
    columns: list[str] | None = None
    batch_size: int = 1024
    max_batch_bytes: int = 64 * 1024 * 1024
    poll_interval_ms: int = 100
    idle_timeout_ms: int | None = None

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
