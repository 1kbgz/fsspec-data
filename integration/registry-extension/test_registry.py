"""Exercise a separately linked Rust crate against the installed Python registry."""

import ctypes
import json
from uuid import uuid4

import pyarrow as pa

from fsspec_data import DataSource, Facet, Node, ScanRequest, open_source, register_source


def test_rust_only_provider_visible_to_python(extension):
    source, path = open_source("rust-fixture://rows")
    assert source.scan(path).collect().batches[0].to_pydict() == {"value": [1, 2]}
    assert extension.fixture_scan(b"rust-fixture://rows", b"{}") == 2


def test_python_only_provider_visible_to_native_view(extension):
    class Rows(DataSource):
        def describe(self, path):
            return Node(path, [Facet.TABLE])

        def schema(self, path):
            return pa.schema([("value", pa.int64())])

        def scan(self, path, **kwargs):
            return pa.RecordBatchReader.from_batches(self.schema(path), [pa.record_batch({"value": [3, 4, 5]})])

    protocol = "python-" + uuid4().hex
    register_source(protocol, lambda url, options: (Rows(), "/rows"))
    url = f"{protocol}://rows".encode()
    assert extension.fixture_scan(url, b"{}") == 3
    output = ctypes.create_string_buffer(1024)
    length = extension.fixture_render_csv(url, b"{}", output, len(output))
    assert length > 0
    assert output.raw[:length] == b"value\n3\n4\n5\n"


def test_rust_replacement_is_visible_to_python(extension):
    protocol = "replace-" + uuid4().hex

    class Empty(DataSource):
        def describe(self, path):
            return Node(path, [Facet.CHILDREN])

    register_source(protocol, lambda url, options: (Empty(), "original"))
    assert open_source(f"{protocol}://")[1] == "original"
    assert extension.fixture_replace(protocol.encode()) == 0
    source, path = open_source(f"{protocol}://")
    assert path == "/rows.csv"
    assert source.scan(path).collect().batches[0].to_pydict() == {"value": [99]}


def test_structured_scans_across_existing_registry_abi(extension):
    source, path = open_source("rust-fixture://rows")
    request = ScanRequest(filter={"op": "compare", "column": "value", "comparison": "gt", "value": 1})
    assert source.scan_request(path, request, row_limit=1).collect().batches[0].to_pydict() == {"value": [2]}

    class Rows(DataSource):
        def schema(self, path):
            return pa.schema([("value", pa.int64())])

        def scan(self, path, **options):
            return pa.RecordBatchReader.from_batches(self.schema(path), [pa.record_batch({"value": [1, 2, 8, 9]})])

    protocol = "filtered-" + uuid4().hex
    register_source(protocol, lambda url, options: (Rows(), "rows"))
    request = {"columns": ["value"], "row_offset": 1, "filter": {"op": "compare", "column": "value", "comparison": "gt", "value": 5}}
    assert extension.fixture_scan_request(f"{protocol}://rows".encode(), json.dumps(request).encode()) == 9


def test_structured_requests_reach_python_provider_overrides(extension):
    calls = []

    class Rows(DataSource):
        def schema(self, path):
            return pa.schema([("value", pa.int64())])

        def scan(self, path, **options):
            assert options["row_limit"] is None
            return pa.RecordBatchReader.from_batches(self.schema(path), [pa.record_batch({"value": [1, 2, 8, 9]})])

        def scan_request(self, path, request, **options):
            calls.append((path, request, options))
            return super().scan_request(path, request, **options)

    protocol = "forwarded-" + uuid4().hex
    register_source(protocol, lambda url, options: (Rows(), "rows"))
    request = {"columns": ["value"], "row_offset": 1, "filter": {"op": "compare", "column": "value", "comparison": "gt", "value": 5}}
    assert extension.fixture_scan_request(f"{protocol}://rows".encode(), json.dumps(request).encode()) == 9
    assert len(calls) == 1
    assert calls[0][0] == "rows"
    assert calls[0][1].filter == request["filter"]
    assert calls[0][1].row_offset == 1
    assert calls[0][2]["row_limit"] == 1


def test_published_provider_falls_back_locally_and_old_client_reads_new_sources(legacy_extension):
    source, path = open_source("legacy-rust-fixture://rows")
    request = ScanRequest(
        columns=["value", "value"],
        row_offset=1,
        filter={"op": "compare", "column": "amount", "comparison": "gt", "value": {"type": "decimal", "value": "5.00"}},
    )
    batches = source.scan_request(path, request, row_limit=1).collect().batches
    assert batches[0].num_columns == 2
    assert batches[0].column(0).to_pylist() == [9]
    assert batches[0].column(1).to_pylist() == [9]
    assert legacy_extension.legacy_scan(b"rust-fixture://rows") == 2


def test_provider_scan_errors_are_not_retried(extension):
    import pytest

    from fsspec_data.interchange import _rust
    from fsspec_data.registration import _NativeSource

    calls = []

    class Unavailable(Exception):
        kind = "unavailable"
        retry_safe = True

    class Rows(DataSource):
        def schema(self, path):
            return pa.schema([("value", pa.int64())])

        def scan_request(self, path, request, **options):
            calls.append(request)
            raise Unavailable("backend unavailable")

        def scan(self, path, **options):
            pytest.fail("failed forwarded scans must not fall back")

    protocol = "failing-scan-" + uuid4().hex
    register_source(protocol, lambda url, options: (Rows(), "rows"))
    native, path = _rust.open_registered_source(f"{protocol}://rows", {})
    source = _NativeSource(native)
    with pytest.raises(Exception, match="backend unavailable") as error:
        source.scan_request(path, ScanRequest(filter={"op": "is_not_null", "column": "value"}))
    assert getattr(error.value, "kind", None) == "unavailable"
    assert getattr(error.value, "retry_safe", False)
    assert len(calls) == 1


def test_arrays_cross_independent_rust_python_and_c_boundaries(extension, legacy_extension):
    import numpy as np

    from fsspec_data import ArrayBlock, ArrayInfo

    source, path = open_source("zarr-fixture://")
    assert source.describe(path).has(Facet.ARRAY)
    assert source.array_info(path).chunk_shape == (2, 3)
    np.testing.assert_array_equal(source.read_array(path, {"x": [1], "y": [2, 0]}).to_numpy(), [[6, 4]])
    assert extension.fixture_array(b"zarr-fixture://") == 15

    class Arrays(DataSource):
        def describe(self, path):
            return Node(path, [Facet.ARRAY])

        def array_info(self, path):
            return ArrayInfo(["x", "y"], [2, 3], "int64")

        def read_array(self, path, selection=None, **options):
            return ArrayBlock(self.array_info(path), [1, 2, 3, 4, 5, 6]).select(selection, **options)

    protocol = "arrays-python-" + uuid4().hex
    register_source(protocol, lambda url, options: (Arrays(), "rows"))
    assert extension.fixture_array(f"{protocol}://rows".encode()) == 15
    legacy, path = open_source("legacy-rust-fixture://rows")
    import pytest

    with pytest.raises(ValueError, match="no array facet"):
        legacy.array_info(path)


def test_partition_union_provenance_reaches_rust_batches(extension, tmp_path):
    from fsspec_data import ManifestTable, PartitionUnion

    members = {}
    for name, values in [("live", [1]), ("archive", [3, 4])]:
        table = ManifestTable(tmp_path / name)
        batch = pa.record_batch({"value": values})
        with table.open_writer(batch.schema) as writer:
            writer.write_batch(batch, expected_position=0, key="rows")
            if name == "archive":
                writer.finish()
        members[name] = {"day": table.snapshot}
    union = PartitionUnion(members)
    protocol = "partitions-" + uuid4().hex
    register_source(protocol, lambda url, options: (union, "day"))
    url = f"{protocol}://day".encode()
    expected = {"partition": "day", "member": "archive", "generation": 0, "complete": True, "reason": "complete"}
    assert extension.fixture_scan_metadata(url, b"fsspec_data.partition_resolution", json.dumps(expected).encode()) == 2
    assert extension.fixture_scan_request(url, b'{"columns":["value"],"row_offset":1}') == 4
