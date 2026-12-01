"""Bounded encoded-file staging for positioned table sinks."""

from __future__ import annotations

import csv
import gzip
import hashlib
import io
import json
import tempfile
import uuid
from collections.abc import Callable
from contextlib import suppress
from types import TracebackType
from typing import Any, BinaryIO, Self, cast

import pyarrow as pa

from .interchange import DEFAULT_REGISTRY, DecodedBatchStream, SchemaPolicy, _rust, plan_schema
from .sink import DataSink, DataWriter


class EncodedTableFile:
    """One complete encoded file, published once on close or clean context exit.

    Exceptional context exit and garbage collection discard unpublished input. A failed
    publication retains the original writer for resolve(); it never replays input itself.
    """

    def __init__(
        self,
        sink: DataSink[Any, DataWriter[Any, Any, Any]],
        schema: pa.Schema,
        format: str,
        mode: str,
        *,
        invalidate: Callable[[], None],
        spool_max_size: int,
        batch_size: int,
        max_input_bytes: int = 64 * 1024 * 1024,
        max_batch_bytes: int = 8 * 1024 * 1024,
        expected_position: int | None = None,
        key: str | None = None,
        sink_options: Any = None,
    ) -> None:
        try:
            self._codec = DEFAULT_REGISTRY.get(format)
        except NotImplementedError as error:
            raise NotImplementedError("encoded table writes require a supported table codec") from error
        if not self._codec.capabilities.decode:
            raise NotImplementedError("encoded table writes require a supported table codec")
        for name, value in (
            ("spool_max_size", spool_max_size),
            ("batch_size", batch_size),
            ("max_input_bytes", max_input_bytes),
            ("max_batch_bytes", max_batch_bytes),
        ):
            if isinstance(value, bool) or not isinstance(value, int) or value <= 0:
                raise ValueError(f"{name} must be a positive integer")
        if (key is None) != (expected_position is None):
            raise ValueError("retry key and expected_position must be supplied together")
        if key is not None and (not isinstance(key, str) or not key):
            raise ValueError("key must be a nonempty string")
        if expected_position is not None and (isinstance(expected_position, bool) or not isinstance(expected_position, int) or expected_position < 0):
            raise ValueError("expected_position must be a nonnegative integer")
        if mode == "wb" and key is not None:
            raise NotImplementedError("replace recovery uses the original writer/token; reopening with retry keys is only supported for append")
        self.mode = mode
        self._format = format
        self._schema = schema
        self._invalidate = invalidate
        self._spool_max_size = spool_max_size
        self._batch_size = batch_size
        self._max_input_bytes = max_input_bytes
        self._max_batch_bytes = max_batch_bytes
        self.key = key if key is not None else uuid.uuid4().hex
        self.receipt: Any = None
        self._state = "aborted"
        self.writer = sink.open_writer(schema, mode="replace" if mode == "wb" else "append", options=sink_options)
        try:
            if self.writer.progress_unit != "rows":
                raise NotImplementedError("encoded table writes require row-based progress")
            self.expected_position = self.writer.position if expected_position is None else expected_position
            self._buffer = tempfile.SpooledTemporaryFile(max_size=spool_max_size, mode="w+b")  # noqa: SIM115
        except BaseException:
            self.writer.abort()
            raise
        self._size = 0
        self._digest = hashlib.sha256()
        self._state = "buffering"

    @property
    def closed(self) -> bool:
        return self._state != "buffering"

    @property
    def recovery_token(self) -> Any:
        return self.writer.recovery_token

    def writable(self) -> bool:
        return not self.closed

    def readable(self) -> bool:
        return False

    def seekable(self) -> bool:
        return False

    def seek(self, *args: Any) -> int:
        raise io.UnsupportedOperation("encoded table writes are sequential")

    def tell(self) -> int:
        return self._size

    def write(self, data: Any) -> int:
        if self.closed:
            raise ValueError("write to closed table file")
        try:
            data = memoryview(data).cast("B")
            if self._size + len(data) > self._max_input_bytes:
                raise ValueError("encoded input exceeds max_input_bytes")
            # Roll over before the write so a large caller chunk is not copied into RAM.
            if self._size + len(data) > self._spool_max_size:
                self._buffer.rollover()
            written = self._buffer.write(data)
            self._digest.update(data[:written])
            self._size += written
            return written
        except BaseException as error:
            self._abort_after(error)
            raise

    def flush(self) -> None:
        """Flush staged bytes without decoding or publishing an incomplete file."""
        if self._state == "buffering":
            self._buffer.flush()

    def _decode(self) -> None:
        self._buffer.seek(0)
        encoding = self._codec.encoding
        if encoding is not None and encoding.format == "csv" and self._codec.builtin:
            reader = gzip.GzipFile(fileobj=self._buffer, mode="rb") if encoding.options.get("compression") == "gzip" else self._buffer
            text = io.TextIOWrapper(reader, encoding="utf-8", newline="")
            try:
                header = next(csv.reader(text, delimiter=encoding.options.get("delimiter", ",")), None)
                if header != self._schema.names:
                    raise ValueError("CSV header must match destination field names and order")
            finally:
                text.detach()
                if reader is not self._buffer:
                    reader.close()
            self._buffer.seek(0)
        if encoding is not None and encoding.format == "avro" and self._codec.builtin:
            _rust.validate_avro_write(self._buffer)
        if encoding is not None and encoding.format == "jsonl" and self._codec.builtin:
            schema, native = _rust.decode_jsonl_write(self._buffer, self._schema, self._batch_size)
            stream = DecodedBatchStream(schema, native)
        else:
            stream = self._codec.iter_batches(cast(BinaryIO, self._buffer), schema=self._schema, batch_size=self._batch_size)
        try:
            plan = plan_schema(stream.schema, self._schema, SchemaPolicy.EXACT)
            # Bind all batch keys to this entire input and segmentation. Changed retries
            # conflict at their original position instead of extending an earlier upload.
            configuration = ""
            if encoding is not None and (encoding.options or encoding.format != self._format):
                configuration = "\0" + json.dumps(
                    {"format": encoding.format.value, "options": encoding.options}, sort_keys=True, separators=(",", ":")
                )
            identity = hashlib.sha256(
                f"{self.key}\0{self._format}\0{self._batch_size}{configuration}\0{self._digest.hexdigest()}".encode()
            ).hexdigest()
            position = self.expected_position
            for index, batch in enumerate(stream):
                if batch.get_total_buffer_size() > self._max_batch_bytes:
                    raise ValueError("decoded batch exceeds max_batch_bytes")
                batch = plan.apply_batch(batch)
                self.writer.write_batch(batch, expected_position=position, key=f"view:{identity}:{index}")
                position += batch.num_rows
            if encoding is not None and encoding.format == "arrow" and self._codec.builtin and self._buffer.tell() != self._size:
                raise ValueError("trailing bytes after the Arrow IPC stream")
            if position == self.expected_position and position != self.writer.position:
                raise ValueError("empty input expected_position does not match the writer position")
        finally:
            stream.cancel()

    def commit(self) -> Any:
        """Decode and publish once. Repeated successful calls return the same receipt."""
        if self._state == "published":
            return self.receipt
        if self._state == "uncertain":
            raise ValueError("publication failed; use resolve() on this handle before retrying")
        if self.closed:
            raise ValueError("table file is closed")
        try:
            self._decode()
        except BaseException as error:
            self._abort_after(error)
            raise
        self._state = "uncertain"
        self._buffer.close()
        try:
            receipt = self.writer.commit()
        except BaseException as error:
            error.__dict__["write_handle"] = self
            error.__dict__["recovery_token"] = self.recovery_token
            try:
                self._invalidate()
            except Exception as cache_error:  # noqa: BLE001 - retain the publication error
                error.add_note(f"Cache refresh failed: {cache_error}")
            raise
        return self._published(receipt)

    def _published(self, receipt: Any) -> Any:
        self.receipt = receipt
        self._state = "published"
        try:
            try:
                self.writer.close()
            finally:
                self._invalidate()
        except BaseException as error:
            error.__dict__["write_handle"] = self
            error.__dict__["publication_receipt"] = receipt
            raise
        return receipt

    def resolve(self, *, retry: bool = False) -> Any:
        """Resolve the original publication without decoding or resending batches."""
        if self._state != "uncertain":
            raise ValueError("no unresolved publication")
        return self._published(self.writer.resolve(retry=retry))

    def close(self) -> None:
        if self._state == "buffering":
            self.commit()

    def discard(self) -> None:
        """Abort pending input; unresolved publications require resolve() instead."""
        if self._state == "uncertain":
            raise ValueError("cannot discard an unresolved publication")
        if self._state == "buffering":
            self._state = "aborted"
            try:
                self.writer.abort()
            finally:
                self._buffer.close()

    def _abort_after(self, error: BaseException) -> None:
        try:
            self.discard()
        except Exception as cleanup_error:  # noqa: BLE001 - retain the original failure
            error.add_note(f"Writer abort failed: {cleanup_error}")

    def __enter__(self) -> Self:
        if self.closed:
            raise ValueError("table file is closed")
        return self

    def __exit__(self, exc_type: type[BaseException] | None, exc: BaseException | None, traceback: TracebackType | None) -> None:
        if exc is None:
            self.close()
        else:
            self._abort_after(exc)

    def __del__(self) -> None:
        if getattr(self, "_state", None) == "buffering":
            with suppress(Exception):
                self.discard()
