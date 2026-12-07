"""Structured scan requests shared by native and Python data sources."""

from __future__ import annotations

import json
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass, field
from typing import Any, ClassVar

from .interchange import _rust


@dataclass(frozen=True, init=False)
class ScanRequest:
    """Filter rows, skip matching rows, then project and apply output limits.

    ``filter`` is a JSON-compatible expression; its field types are checked against
    the source schema when opening the scan. Inputs are copied at construction.
    """

    literal_types: ClassVar[frozenset[str]] = frozenset({"date", "timestamp", "decimal"})

    _json: str = field(repr=False)

    def __init__(self, *, columns: Sequence[str] | None = None, row_offset: int = 0, filter: Mapping[str, Any] | None = None):
        if isinstance(columns, (str, bytes)) or (columns is not None and any(not isinstance(c, str) for c in columns)):
            raise TypeError("columns must be a sequence of names")
        if isinstance(row_offset, bool) or not isinstance(row_offset, int) or row_offset < 0:
            raise ValueError("row_offset must be a nonnegative integer")
        if filter is not None and not isinstance(filter, Mapping):
            raise TypeError("filter must be a mapping")
        request = {
            "columns": list(columns) if columns is not None else None,
            "row_offset": row_offset,
            "filter": dict(filter) if filter is not None else None,
        }
        object.__setattr__(self, "_json", _rust.validate_scan_request(json.dumps(request, allow_nan=False)))

    @property
    def columns(self) -> tuple[str, ...] | None:
        columns = json.loads(self._json)["columns"]
        return tuple(columns) if columns is not None else None

    @property
    def row_offset(self) -> int:
        return json.loads(self._json)["row_offset"]

    @property
    def filter(self) -> dict[str, Any] | None:
        return json.loads(self._json)["filter"]

    def _read_columns(self) -> list[str] | None:
        if self.columns is None:
            return None
        columns = list(dict.fromkeys(self.columns))

        def visit(expression):
            if expression is None:
                return
            if expression["op"] in {"and", "or"}:
                for child in expression["filters"]:
                    visit(child)
            elif expression["column"] not in columns:
                columns.append(expression["column"])

        visit(self.filter)
        return columns


@dataclass(frozen=True, init=False)
class FilterPlan:
    """Partition a filter into exact backend work and a local residual.

    ``accepts`` returns true only if the backend implements the entire expression
    exactly. AND terms may be split; OR expressions are indivisible. Statistics
    pruning is not exact acceptance. Apply residual filtering before output limits.
    """

    _json: str = field(repr=False)

    def __init__(self, filter: Mapping[str, Any] | None, accepts: Callable[[dict[str, Any]], bool]):
        request = ScanRequest(filter=filter)
        object.__setattr__(self, "_json", _rust.plan_scan_filter(request._json, lambda value: accepts(json.loads(value))))

    @property
    def accepted(self) -> dict[str, Any] | None:
        return json.loads(self._json)["accepted"]

    @property
    def residual(self) -> dict[str, Any] | None:
        return json.loads(self._json)["residual"]


def _normalize_request(request: ScanRequest | None, columns: Sequence[str] | None = None, row_offset: int = 0) -> ScanRequest:
    if request is None:
        return ScanRequest(columns=columns, row_offset=row_offset)
    if not isinstance(request, ScanRequest):
        raise TypeError("request must be a ScanRequest")
    if columns is not None or row_offset != 0:
        raise ValueError("request cannot be combined with columns or row_offset")
    return request
