"""Immutable objects for S3-backed Zarr generations."""

import hashlib
import io
import json
import re
from bisect import bisect_left
from dataclasses import field
from functools import lru_cache, partial
from pathlib import PurePosixPath

from fsspec import AbstractFileSystem

from ._storage_options import Live, Options, options_model, require_type

_INDEX_LIMIT = 8 * 1024 * 1024
_PAGE_TARGET = 256 * 1024


@options_model
class PinnedZarrFilesOptions(Options):
    """Identify a published Zarr generation using an existing native handle."""

    native: Live[object] = field(repr=False)
    generation: int
    publication: str

    def __post_init__(self):
        require_type("generation", self.generation, int)
        require_type("publication", self.publication, str)


class PinnedZarrFiles(AbstractFileSystem):
    """Resolve logical Zarr keys against a single published index."""

    cachable = False
    storage_options_type = PinnedZarrFilesOptions

    def __init__(self, native, generation, publication):
        super().__init__()
        PinnedZarrFilesOptions(native=native, generation=generation, publication=publication)
        self.native = native
        owner = f"{generation:020}/{publication}"
        self.index_path = f"parts/{owner}/zarr/index"
        try:
            raw = native._read_zarr_object(f"{owner}/index", _INDEX_LIMIT)
        except FileNotFoundError:
            self.index_path = f"zarr/indexes/{publication}"
            try:
                raw = native._read_zarr_object(publication, _INDEX_LIMIT)
            except FileNotFoundError as exc:
                raise OSError("missing published Zarr index") from exc
        index = json.loads(raw)
        self._directory = []
        if isinstance(index, list):
            if self.index_path.startswith("zarr/indexes/"):
                raise OSError("invalid legacy Zarr index")
            try:
                checksum = native._read_zarr_object(f"{owner}/index.sha256", 32)
            except FileNotFoundError as exc:
                raise OSError("missing paged Zarr index checksum") from exc
            if hashlib.sha256(raw).digest() != checksum:
                raise OSError("Zarr index SHA-256 mismatch")
            if index and isinstance(index[0], list):
                previous = None
                for descriptor in index:
                    if not isinstance(descriptor, list) or len(descriptor) != 3 or not all(isinstance(s, str) for s in descriptor):
                        raise OSError("invalid Zarr index page range")
                    first, last, digest = descriptor
                    if not first or first > last or (previous is not None and previous >= first) or not re.fullmatch(r"[0-9a-f]{64}", digest):
                        raise OSError("invalid Zarr index page range")
                    previous = last
                self._directory = index
                self._last_keys = [last for _, last, _ in index]
                self._load = lru_cache(maxsize=4)(partial(_read_range_page, native, owner, generation, publication))
                index = None
            else:
                index = _read_pages(native, owner, index)
        self._flat = index
        if not self._directory:
            _validate_entries(index, generation, publication)
        if any(self._entry(key) is None for key in ("zarr.json", "value/zarr.json")):
            raise OSError("invalid Zarr index")

    def _entry(self, key):
        if self._flat is not None:
            return self._flat.get(key)
        i = bisect_left(self._last_keys, key)
        if i < len(self._directory):
            first, last, digest = self._directory[i]
            if first <= key:
                return self._load(first, last, digest).get(key)
        return None

    def _pages(self, prefix):
        if self._flat is not None:
            yield self._flat
            return
        for i in range(bisect_left(self._last_keys, prefix), len(self._directory)):
            first, last, digest = self._directory[i]
            if first > prefix and not first.startswith(prefix):
                break
            yield self._load(first, last, digest)

    def _items(self, prefix):
        for page in self._pages(prefix):
            for key, entry in page.items():
                if key.startswith(prefix):
                    yield key, entry

    @property
    def entries(self):
        """Materialize a private copy for writers that must republish all keys."""
        return self._flat.copy() if self._flat is not None else dict(self._items(""))

    def ls(self, path, detail=True, **kwargs):
        prefix = path.strip("/")
        entry = self._entry(prefix)
        if entry is not None:
            children = {prefix: entry[1]}
        else:
            prefix = prefix + "/" if prefix else ""
            children = {}
            for key, (_, size) in self._items(prefix):
                name, sep, _ = key[len(prefix) :].partition("/")
                children[prefix + name] = None if sep else size
            if not children:
                raise FileNotFoundError(path)
        if not detail:
            return sorted(children)
        return [{"name": key, "type": "directory" if size is None else "file", "size": size or 0} for key, size in sorted(children.items())]

    def info(self, path, **kwargs):
        key = path.strip("/")
        entry = self._entry(key)
        if entry is not None:
            return {"name": key, "size": entry[1], "type": "file"}
        if next(self._items(key + "/" if key else ""), None) is not None:
            return {"name": key, "size": 0, "type": "directory"}
        raise FileNotFoundError(path)

    def _open(self, path, mode="rb", block_size=None, autocommit=True, cache_options=None, **kwargs):
        if mode != "rb":
            raise PermissionError("published Zarr arrays are read-only")
        key = path.strip("/")
        entry = self._entry(key)
        if entry is None:
            raise FileNotFoundError(path)
        object_id, size = entry
        try:
            data = self.native._read_zarr_object(object_id, size)
        except FileNotFoundError as exc:
            raise OSError(f"missing published Zarr blob for {key}") from exc
        if len(data) != size or hashlib.sha256(data).hexdigest() != object_id.rsplit("/", 1)[-1]:
            raise OSError(f"invalid published Zarr blob for {key}")
        return io.BytesIO(data)


def _validate_entries(entries, generation, publication):
    if not isinstance(entries, dict):
        raise OSError("invalid Zarr index")
    for key, entry in entries.items():
        if not key or PurePosixPath(key).is_absolute() or any(p in ("", ".", "..") for p in key.split("/")):
            raise OSError("invalid Zarr key in index")
        if not isinstance(entry, list) or len(entry) != 2:
            raise OSError("invalid Zarr blob reference")
        object_id, size = entry
        if not isinstance(object_id, str) or type(size) is not int or size < 0:
            raise OSError("invalid Zarr blob reference")
        match = re.fullmatch(r"(?:(\d{20})/([0-9a-f]{32})/)?[0-9a-f]{64}", object_id, flags=re.ASCII)
        if not match:
            raise OSError("invalid Zarr blob reference")
        number, attempt = match.groups()
        if number and (int(number) > generation or (int(number) == generation and attempt != publication)):
            raise OSError("invalid Zarr blob owner")


def _read_page(native, owner, digest):
    try:
        page = native._read_zarr_object(f"{owner}/{digest}", _INDEX_LIMIT)
    except FileNotFoundError as exc:
        raise OSError("missing published Zarr index page") from exc
    if hashlib.sha256(page).hexdigest() != digest:
        raise OSError("Zarr index page SHA-256 mismatch")
    entries = json.loads(page)
    if not isinstance(entries, dict) or not entries:
        raise OSError("invalid Zarr index page")
    return entries


def _read_range_page(native, owner, generation, publication, first, last, digest):
    entries = _read_page(native, owner, digest)
    if min(entries) != first or max(entries) != last:
        raise OSError("Zarr index page disagrees with its published key range")
    _validate_entries(entries, generation, publication)
    return entries


def _read_pages(native, owner, digests):
    entries = {}
    previous = None
    for digest in digests:
        if not isinstance(digest, str) or not re.fullmatch(r"[0-9a-f]{64}", digest):
            raise OSError("invalid Zarr index page reference")
        page_entries = _read_page(native, owner, digest)
        if previous is not None and min(page_entries) <= previous:
            raise OSError("invalid or overlapping Zarr index page")
        entries.update(page_entries)
        previous = max(page_entries)
    return entries


def upload_stage(native, root, entries, token, *, publish=False):
    owner = f"{token.generation:020}/{token.publication_id}"
    known = {entry[0].rsplit("/", 1)[-1]: entry for entry in entries.values()}
    for path in root.rglob("*"):
        if path.is_file():
            key = path.relative_to(root).as_posix()
            with path.open("rb") as staged:
                digest = hashlib.file_digest(staged, "sha256").hexdigest()
            if digest not in known:
                size = path.stat().st_size
                object_id = f"{owner}/{digest}"
                native._put_zarr_file(object_id, path, size)
                known[digest] = [object_id, size]
            entries[key] = known[digest]
    if publish:
        _publish_index(native, owner, entries)


def _index_pages(entries, keys, target):
    page = bytearray(b"{")
    first = last = None
    for key in keys:
        item = json.dumps({key: entries[key]}, separators=(",", ":")).encode()[1:-1]
        if len(item) + 2 > _INDEX_LIMIT:
            raise ValueError("Zarr index entry exceeds page limit")
        if len(page) > 1 and len(page) + len(item) + 2 > target:
            yield first, last, bytes(page) + b"}"
            page = bytearray(b"{")
        if len(page) > 1:
            page.extend(b",")
        else:
            first = key
        last = key
        page.extend(item)
    yield first, last, bytes(page) + b"}"


def _publish_index(native, owner, entries):
    keys = sorted(entries)
    _, last, index = next(_index_pages(entries, keys, _INDEX_LIMIT))
    if keys and last != keys[-1]:
        directory = []
        for first, last, page in _index_pages(entries, keys, min(_INDEX_LIMIT, _PAGE_TARGET)):
            digest = hashlib.sha256(page).hexdigest()
            native._put_zarr_object(f"{owner}/{digest}", page)
            directory.append((first, last, digest))
        index = json.dumps(directory, separators=(",", ":")).encode()
        if len(index) > _INDEX_LIMIT:
            raise ValueError("Zarr index page directory exceeds byte limit")
    native._put_zarr_object(f"{owner}/index", index)
    native._put_zarr_object(f"{owner}/index.sha256", hashlib.sha256(index).digest())
