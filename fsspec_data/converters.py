from __future__ import annotations

import importlib.metadata
import threading
from collections.abc import Callable, Mapping
from dataclasses import dataclass, field
from importlib import import_module
from typing import Any, TypeAlias

from .xarray_zarr import xarray_to_zarr, zarr_to_xarray

CONVERTER_ENTRY_POINT_GROUP = "fsspec_data.converters"
_rust = import_module(".fsspec_data", __package__)
ConverterHandler: TypeAlias = Callable[..., Any]


@dataclass(frozen=True)
class Converter:
    source_type: str
    target_type: str
    handler: ConverterHandler = field(repr=False)

    def __post_init__(self) -> None:
        object.__setattr__(self, "source_type", _normalize_type(self.source_type))
        object.__setattr__(self, "target_type", _normalize_type(self.target_type))
        if not callable(self.handler):
            raise TypeError("converter handler must be callable")

    def convert(
        self,
        source: Any,
        target: Any | None = None,
        *,
        source_options: Mapping[str, Any] | None = None,
        target_options: Mapping[str, Any] | None = None,
        conversion_options: Mapping[str, Any] | None = None,
    ) -> Any:
        return self.handler(
            source,
            target,
            source_options=_copy_options(source_options, "source_options"),
            target_options=_copy_options(target_options, "target_options"),
            conversion_options=_copy_options(conversion_options, "conversion_options"),
        )


class ConverterRegistry:
    def __init__(
        self,
        *,
        entry_point_group: str = CONVERTER_ENTRY_POINT_GROUP,
        discover_entry_points: bool = True,
        _shared: bool = False,
    ) -> None:
        self.entry_point_group = entry_point_group
        self.discover_entry_points = discover_entry_points
        self._native = _rust.NativeConverterRegistry(_shared)
        self._lock = threading.RLock()
        self._loading = threading.local()
        self._entry_points_loaded = False

    def register(self, converter: Converter, *, replace: bool = False) -> None:
        if not isinstance(converter, Converter):
            raise TypeError("converter must be a Converter")
        self._native.register(converter, replace, False)

    def load_entry_points(self) -> None:
        if self._entry_points_loaded or not self.discover_entry_points:
            return
        if getattr(self._loading, "active", False):
            raise RuntimeError("recursive converter entry point lookup")
        self._loading.active = True
        try:
            discovered = {}
            for entry_point in sorted(importlib.metadata.entry_points(group=self.entry_point_group), key=lambda item: (item.name, item.value)):
                converter = entry_point.load()
                if not isinstance(converter, Converter):
                    raise TypeError(f"converter entry point {entry_point.name!r} must load a Converter")
                key = (converter.source_type, converter.target_type)
                if self._native.registered(*key):
                    continue
                if key in discovered:
                    raise ValueError(f"converter entry point {entry_point.name!r} duplicates the route from {key[0]!r} to {key[1]!r}")
                discovered[key] = converter
            with self._lock:
                for key, converter in discovered.items():
                    if not self._native.registered(*key):
                        try:
                            self.register(converter)
                        except ValueError:
                            if not self._native.registered(*key):
                                raise
                self._entry_points_loaded = True
        finally:
            self._loading.active = False

    def get(self, source_type: str, target_type: str) -> Converter:
        key = (_normalize_type(source_type), _normalize_type(target_type))
        if not self._native.registered(*key):
            self.load_entry_points()
        native = self._native.get(*key)
        return Converter(*key, native.convert)

    def routes(self) -> tuple[tuple[str, str], ...]:
        """Installed routes, without importing entry points."""
        return tuple(self._native.routes())

    def convert(
        self,
        source_type: str,
        target_type: str,
        source: Any,
        target: Any | None = None,
        *,
        source_options: Mapping[str, Any] | None = None,
        target_options: Mapping[str, Any] | None = None,
        conversion_options: Mapping[str, Any] | None = None,
    ) -> Any:
        return self.get(source_type, target_type).convert(
            source,
            target,
            source_options=source_options,
            target_options=target_options,
            conversion_options=conversion_options,
        )


def _normalize_type(value: str) -> str:
    if not isinstance(value, str) or not value.strip():
        raise ValueError("converter types must be non-empty strings")
    return value.strip().lower()


def _copy_options(value: Mapping[str, Any] | None, name: str) -> dict[str, Any]:
    if value is None:
        return {}
    if not isinstance(value, Mapping):
        raise TypeError(f"{name} must be a mapping")
    return dict(value)


XARRAY_TO_ZARR = Converter("xarray", "zarr", xarray_to_zarr)
ZARR_TO_XARRAY = Converter("zarr", "xarray", zarr_to_xarray)

DEFAULT_CONVERTERS = ConverterRegistry(_shared=True)
DEFAULT_CONVERTERS._native.register(XARRAY_TO_ZARR, False, True)
DEFAULT_CONVERTERS._native.register(ZARR_TO_XARRAY, False, True)

register_converter = DEFAULT_CONVERTERS.register
