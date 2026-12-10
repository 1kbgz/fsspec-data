"""Immutable objects for S3-backed Zarr generations."""

import hashlib
import io
import json
import re
from pathlib import PurePosixPath

from fsspec import AbstractFileSystem

_INDEX_LIMIT = 8 * 1024 * 1024


class PinnedZarrFiles(AbstractFileSystem):
    """Resolve logical Zarr keys against a single published index."""

    cachable = False

    def __init__(self, native, generation, publication):
        super().__init__()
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
        if isinstance(index, list):
            if self.index_path.startswith("zarr/indexes/"):
                raise OSError("invalid legacy Zarr index")
            try:
                checksum = native._read_zarr_object(f"{owner}/index.sha256", 32)
            except FileNotFoundError as exc:
                raise OSError("missing paged Zarr index checksum") from exc
            if hashlib.sha256(raw).digest() != checksum:
                raise OSError("Zarr index SHA-256 mismatch")
            try:
                index = _read_pages(native, owner, index)
            except FileNotFoundError as exc:
                raise OSError("missing published Zarr index page") from exc
        self.entries = index
        if not isinstance(self.entries, dict) or not {"value/zarr.json", "zarr.json"} <= self.entries.keys():
            raise OSError("invalid Zarr index")
        for key, entry in self.entries.items():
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

    def ls(self, path, detail=True, **kwargs):
        prefix = path.strip("/")
        if prefix in self.entries:
            children = {prefix: self.entries[prefix][1]}
        else:
            prefix = prefix + "/" if prefix else ""
            children = {}
            for key, (_, size) in self.entries.items():
                if key.startswith(prefix):
                    name, sep, _ = key[len(prefix) :].partition("/")
                    children[prefix + name] = None if sep else size
            if not children:
                raise FileNotFoundError(path)
        if not detail:
            return sorted(children)
        return [{"name": key, "type": "directory" if size is None else "file", "size": size or 0} for key, size in sorted(children.items())]

    def _open(self, path, mode="rb", block_size=None, autocommit=True, cache_options=None, **kwargs):
        if mode != "rb":
            raise PermissionError("published Zarr arrays are read-only")
        key = path.strip("/")
        if key not in self.entries:
            raise FileNotFoundError(path)
        object_id, size = self.entries[key]
        try:
            data = self.native._read_zarr_object(object_id, size)
        except FileNotFoundError as exc:
            raise OSError(f"missing published Zarr blob for {key}") from exc
        if len(data) != size or hashlib.sha256(data).hexdigest() != object_id.rsplit("/", 1)[-1]:
            raise OSError(f"invalid published Zarr blob for {key}")
        return io.BytesIO(data)


def _read_pages(native, owner, digests):
    entries = {}
    previous = None
    for digest in digests:
        if not isinstance(digest, str) or not re.fullmatch(r"[0-9a-f]{64}", digest):
            raise OSError("invalid Zarr index page reference")
        page = native._read_zarr_object(f"{owner}/{digest}", _INDEX_LIMIT)
        if hashlib.sha256(page).hexdigest() != digest:
            raise OSError("Zarr index page SHA-256 mismatch")
        page_entries = json.loads(page)
        if not isinstance(page_entries, dict) or not page_entries or (previous is not None and min(page_entries) <= previous):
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


def _publish_index(native, owner, entries):
    digests = []

    def put_page(page):
        digest = hashlib.sha256(page).hexdigest()
        native._put_zarr_object(f"{owner}/{digest}", page)
        digests.append(digest)

    page = bytearray(b"{")
    for key in sorted(entries):
        item = json.dumps({key: entries[key]}, separators=(",", ":")).encode()[1:-1]
        if len(item) + 2 > _INDEX_LIMIT:
            raise ValueError("Zarr index entry exceeds page limit")
        if len(page) + len(item) + 2 > _INDEX_LIMIT and len(page) > 1:
            put_page(bytes(page) + b"}")
            page = bytearray(b"{")
        if len(page) > 1:
            page.extend(b",")
        page.extend(item)
    index = bytes(page) + b"}"
    if digests:
        put_page(index)
        index = json.dumps(digests, separators=(",", ":")).encode()
        if len(index) > _INDEX_LIMIT:
            raise ValueError("Zarr index page directory exceeds byte limit")
    native._put_zarr_object(f"{owner}/index", index)
    native._put_zarr_object(f"{owner}/index.sha256", hashlib.sha256(index).digest())
