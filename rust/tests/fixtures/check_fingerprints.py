"""Independent Python reference for the documented batch fingerprint protocols.

Run without arguments to verify fixtures; --write updates expected digests.
No Python binding or Arrow dependency is needed for these fixtures.
"""

import hashlib
import json
import sys
from pathlib import Path


def fingerprint(case):
    version = case.get("version", 1)
    h = hashlib.sha256(f"fsspec-data/batch/{version}\0".encode())

    def integer(value, size=8, signed=False):
        h.update(value.to_bytes(size, "little", signed=signed))

    def blob(value):
        integer(len(value))
        h.update(value)

    def metadata(values):
        integer(len(values))
        for key, value in sorted(values.items()):
            blob(key.encode())
            blob(value.encode())

    integer(case["position"])
    blob(b"rows")
    integer(len(case["columns"][0]["values"]))
    integer(len(case["columns"]))
    metadata(case["metadata"])
    def field(column):
        blob(column["name"].encode())
        dtype = column["data_type"]
        if isinstance(dtype, dict) and "List" in dtype:
            blob(b"List")
            field(dtype["List"])
        else:
            blob(json.dumps(dtype, ensure_ascii=False, separators=(",", ":")).encode())
        integer(int(column["nullable"]), 1)
        metadata(column["metadata"])

    def item(dtype, value):
        integer(int(value is not None), 1)
        if value is None:
            return
        if dtype == "Int64":
            integer(value, signed=True)
        elif dtype == "Utf8":
            blob(value.encode())
        elif dtype == "Boolean":
            integer(int(value), 1)
        elif dtype == "Float64":
            integer(int(value, 16))
        elif dtype == "Binary":
            blob(bytes.fromhex(value))
        elif isinstance(dtype, dict) and "Timestamp" in dtype:
            integer(value, signed=True)
        elif isinstance(dtype, dict) and "Decimal128" in dtype:
            integer(value, 16, signed=True)
        elif isinstance(dtype, dict) and "List" in dtype:
            integer(len(value))
            for child in value:
                item(dtype["List"]["data_type"], child)
        else:
            raise ValueError(dtype)

    for column in case["columns"]:
        field(column)
    for column in case["columns"]:
        for value in column["values"]:
            item(column["data_type"], value)
    return h.hexdigest()


path = Path(__file__).with_name("batch_fingerprints.json")
cases = json.loads(path.read_text(encoding="utf-8"))
if sys.argv[1:] == ["--write"]:
    for case in cases:
        case["sha256"] = fingerprint(case)
    path.write_text(json.dumps(cases, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
else:
    for case in cases:
        assert fingerprint(case) == case["sha256"], case["name"]
    print(f"{len(cases)} fingerprint fixtures verified")
