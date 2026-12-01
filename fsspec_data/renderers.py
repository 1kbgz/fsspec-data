"""Registration for metadata, schema, and index file renderers."""

from __future__ import annotations

import importlib.metadata
import threading
from collections.abc import Callable
from typing import Any

from .interchange import DataFormat, _rust

VIEW_RENDERER_ENTRY_POINT_GROUP = "fsspec_data.view_renderers"
ViewRenderer = Callable[[Any], bytes]


def _key(facet: str, name: str) -> tuple[str, str]:
    facet = facet.strip().lower()
    if facet not in {"metadata", "schema", "index"}:
        raise ValueError("renderer facet must be metadata, schema, or index")
    return facet, DataFormat(name).value


class ViewRendererRegistry:
    """Named document renderers. Callbacks receive JSON-compatible data and return bytes."""

    def __init__(self, *, discover_entry_points: bool = True, _shared: bool = False):
        self._native = _rust.NativeViewRendererRegistry(_shared)
        self._discover_entry_points = discover_entry_points
        self._entries = None
        self._lock = threading.RLock()
        self._loading = threading.local()

    def register(self, facet: str, name: str, renderer: ViewRenderer, *, replace: bool = False) -> None:
        facet, name = _key(facet, name)
        if not callable(renderer):
            raise TypeError("view renderer must be callable")
        self._native.register(facet, name, renderer, replace)

    def _discover(self, facet: str, name: str) -> None:
        if not self._discover_entry_points or self._native.registered(facet, name):
            return
        with self._lock:
            if self._entries is None:
                entries = {}
                for entry in importlib.metadata.entry_points(group=VIEW_RENDERER_ENTRY_POINT_GROUP):
                    parts = entry.name.split(".", 1)
                    if len(parts) != 2:
                        raise ValueError("view renderer entry point names must be facet.format")
                    entries.setdefault(_key(*parts), []).append(entry)
                self._entries = entries
            entries = self._entries.get((facet, name), [])
            if len(entries) > 1:
                raise ValueError(f"duplicate view renderer entry points for {facet}.{name}")
            if not entries:
                return
        key = (facet, name)
        loading = getattr(self._loading, "names", set())
        if key in loading:
            raise RuntimeError(f"recursive view renderer lookup for {facet}.{name}")
        self._loading.names = loading | {key}
        try:
            renderer = entries[0].load()
        finally:
            self._loading.names = loading
        with self._lock:
            if not self._native.registered(facet, name):
                try:
                    self.register(facet, name, renderer)
                except ValueError:
                    if not self._native.registered(facet, name):
                        raise

    def get(self, facet: str, name: str) -> ViewRenderer | None:
        """Return a retained renderer, or None if no renderer matches."""
        facet, name = _key(facet, name)
        self._discover(facet, name)
        return self._native.get(facet, name)

    def names(self) -> tuple[tuple[str, str], ...]:
        """Installed (facet, format) pairs, without importing entry points."""
        return tuple(self._native.names())


DEFAULT_VIEW_RENDERERS = ViewRendererRegistry(_shared=True)


def register_view_renderer(facet: str, name: str, renderer: ViewRenderer, *, replace: bool = False) -> None:
    """Register a renderer in the process-wide Rust/Python registry."""
    DEFAULT_VIEW_RENDERERS.register(facet, name, renderer, replace=replace)
