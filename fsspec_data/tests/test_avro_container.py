"""Run malformed Avro reads outside pytest so a decoder regression cannot hang CI."""

import base64
import subprocess
import sys

import pyarrow as pa
import pytest

from fsspec_data import DEFAULT_REGISTRY


@pytest.mark.parametrize("count", [0, 1, 3])
@pytest.mark.parametrize("batch_size", [1, 1024])
def test_avro_record_count_mismatch_returns_error(count, batch_size):
    codec = DEFAULT_REGISTRY.get("avro")
    payload = bytearray(codec.encode_batches([pa.record_batch({"id": [1, 2]})]))
    block_start = payload.index(payload[-16:]) + 16
    assert payload[block_start] == 4
    payload[block_start] = count * 2
    script = """
import base64
import sys
from fsspec_data import DEFAULT_REGISTRY
try:
    DEFAULT_REGISTRY.get("avro").decode_batches(base64.b64decode(sys.argv[1]), batch_size=int(sys.argv[2]))
except (ValueError, OSError):
    pass
else:
    raise AssertionError("invalid Avro block was accepted")
"""
    result = subprocess.run(
        [sys.executable, "-c", script, base64.b64encode(payload).decode(), str(batch_size)],
        check=False,
        capture_output=True,
        text=True,
        timeout=15,
    )
    assert result.returncode == 0, result.stderr
