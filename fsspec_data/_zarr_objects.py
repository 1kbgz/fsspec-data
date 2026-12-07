"""Immutable objects for S3-backed Zarr generations."""

import hashlib
import io
import json
from pathlib import PurePosixPath

from fsspec import AbstractFileSystem

_INDEX_LIMIT = 8 * 1024 * 1024


class PinnedZarrFiles(AbstractFileSystem):
    """Resolve logical Zarr keys against a single published index."""

    cachable = False

    def __init__(self, native, publication):
        super().__init__()
        self.native = native
        try:
            raw = native._read_zarr_object(publication, _INDEX_LIMIT)
        except FileNotFoundError as exc:
            raise OSError("missing published Zarr index") from exc
        self.entries = json.loads(raw)
        if not isinstance(self.entries, dict) or not {"value/zarr.json", "zarr.json"} <= self.entries.keys():
            raise OSError("invalid Zarr index")
        for key, entry in self.entries.items():
            if not key or PurePosixPath(key).is_absolute() or any(p in ("", ".", "..") for p in key.split("/")):
                raise OSError("invalid Zarr key in index")
            if not isinstance(entry, list) or len(entry) != 2:
                raise OSError("invalid Zarr blob reference")
            digest, size = entry
            if (
                not isinstance(digest, str)
                or len(digest) != 64
                or any(c not in "0123456789abcdef" for c in digest)
                or type(size) is not int
                or size < 0
            ):
                raise OSError("invalid Zarr blob reference")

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
        digest, size = self.entries[key]
        try:
            data = self.native._read_zarr_object(digest, size)
        except FileNotFoundError as exc:
            raise OSError(f"missing published Zarr blob for {key}") from exc
        if len(data) != size or hashlib.sha256(data).hexdigest() != digest:
            raise OSError(f"invalid published Zarr blob for {key}")
        return io.BytesIO(data)


def upload_stage(native, root, entries, publication=None):
    known = {digest for digest, _ in entries.values()}
    for path in root.rglob("*"):
        if path.is_file():
            key = path.relative_to(root).as_posix()
            data = path.read_bytes()
            digest = hashlib.sha256(data).hexdigest()
            if digest not in known:
                native._put_zarr_object(digest, data)
                known.add(digest)
            entries[key] = [digest, len(data)]
    if publication is not None:
        index = json.dumps(entries, sort_keys=True, separators=(",", ":")).encode()
        if len(index) > _INDEX_LIMIT:
            raise ValueError("Zarr index exceeds 8 MiB")
        native._put_zarr_object(publication, index)
