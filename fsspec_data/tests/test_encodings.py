import gzip
from uuid import uuid4

import pyarrow as pa
import pytest
from fsspec.implementations.memory import MemoryFileSystem

from fsspec_data import DEFAULT_REGISTRY, CodecRegistry, DataViewFileSystem, Encoding, FileDataSource
from fsspec_data.tests.test_view_write import make_view, rows, view  # noqa: F401


@pytest.mark.parametrize("name", ["tsv", "csv.gz", "tsv.gz"])
def test_named_encodings_read_write_and_views(name):
    batch = pa.record_batch({"id": [1, 2], "name": ["a,b", "c\td"]})
    codec = DEFAULT_REGISTRY.get(name)
    assert codec.encoding is not None
    assert codec.encoding.format == "csv"
    encoded = codec.encode_batches([batch])
    assert codec.decode_batches(encoded, schema=batch.schema).batches[0] == batch
    plain = gzip.decompress(encoded) if name.endswith("gz") else encoded
    assert plain.startswith(b"id\tname" if name.startswith("tsv") else b"id,name")
    assert codec.infer_schema(encoded).names == batch.schema.names
    fs = MemoryFileSystem()
    root = f"/encodings/{uuid4().hex}"
    fs.pipe_file(f"{root}/rows.{name}", encoded)
    assert FileDataSource(fs).scan(f"{root}/rows.{name}").collect().batches[0] == batch
    rendered = DataViewFileSystem(fs=fs, fo=root, mapping={"table": ["parquet", name]})
    assert set(rendered.ls("", detail=False)) == {"rows.parquet", f"rows.{name}"}
    assert DEFAULT_REGISTRY.get("parquet").decode_batches(rendered.cat("rows.parquet")).batches[0] == batch


def test_options_are_copied_and_invalid_options_rejected():
    options = {"delimiter": "|"}
    encoding = Encoding("csv", options)
    options["delimiter"] = ";"
    encoding.options["delimiter"] = ","
    codec = DEFAULT_REGISTRY.get(encoding)
    assert codec.encoding is not None
    assert codec.encoding.options == {"delimiter": "|"}
    assert codec.encode_batches([pa.record_batch({"a": [1], "b": [2]})]) == b"a|b\n1|2\n"
    for options in ({"unknown": True}, {"delimiter": "ab"}, {"delimiter": "\n"}, {"compression": "snappy"}):
        with pytest.raises(ValueError):
            DEFAULT_REGISTRY.get("csv", options=options)
    with pytest.raises(ValueError, match="does not support options"):
        DEFAULT_REGISTRY.get("arrow", options={"compression": "gzip"})


def test_registered_encoding_retains_configuration_after_replacement():
    registry = CodecRegistry(discover_entry_points=False)
    registry.register_encoding("export", Encoding("csv", {"delimiter": "|"}), suffixes=["export.csv"])
    selected = registry.get("export")
    registry.register_encoding("export", Encoding("csv", {"delimiter": ";"}), suffixes=["export.csv"], replace=True)
    batch = pa.record_batch({"a": [1], "b": [2]})
    assert selected.encode_batches([batch]) == b"a|b\n1|2\n"
    assert registry.get("export").encode_batches([batch]) == b"a;b\n1;2\n"
    assert registry.split_path("rows.export.csv") == ("rows", "export")


@pytest.mark.parametrize("name", ["tsv", "csv.gz", "tsv.gz"])
def test_encoded_uploads_validate_headers_and_publish(view, name):  # noqa: F811
    table = view.source.source.table
    rendered = make_view(table)
    rendered.mapping["table"].append(name)
    batch = pa.record_batch({"id": [3, 4]})
    with rendered.open(f"orders.{name}", "wb") as writer:
        writer.write(DEFAULT_REGISTRY.get(name).encode_batches([batch]))
    assert rows(rendered) == [3, 4]
    with pytest.raises(ValueError, match="CSV header"), rendered.open(f"orders.{name}", "wb") as writer:
        writer.write(DEFAULT_REGISTRY.get(name).encode_batches([pa.record_batch({"wrong": [5]})]))
    assert rows(rendered) == [3, 4]


def test_python_codec_configuration_is_an_independent_handle():
    class ConfigurableCsv:
        def __init__(self, options=None):
            self.codec = DEFAULT_REGISTRY.get("csv", options=options)

        def configure(self, options):
            return ConfigurableCsv(options)

        def iter_batches(self, reader, **kwargs):
            return self.codec.iter_batches(reader, **kwargs)

        def infer_schema(self, sample, **kwargs):
            return self.codec.infer_schema(sample, **kwargs)

        def encode_batches_to(self, batches, output, **kwargs):
            self.codec.encode_batches_to(batches, output, **kwargs)

    registry = CodecRegistry(discover_entry_points=False)
    registry.register("configurable", ConfigurableCsv(), suffixes=["configurable"], capabilities=DEFAULT_REGISTRY.get("csv").capabilities)
    original = registry.get("configurable")
    configured = registry.get("configurable", options={"delimiter": "|"})
    batch = pa.record_batch({"a": [1], "b": [2]})
    assert original.encode_batches([batch]) == b"a,b\n1,2\n"
    assert configured.encode_batches([batch]) == b"a|b\n1|2\n"
    assert configured.encoding is not None
    assert configured.encoding.options == {"delimiter": "|"}
    with pytest.raises(ValueError, match="unknown CSV option"):
        registry.get("configurable", options={"unsupported": True})


@pytest.mark.parametrize("timezone", ["UTC", "America/New_York"])
@pytest.mark.parametrize("encoding", ["csv", "tsv", "csv.gz"])
def test_named_timezones_roundtrip(timezone, encoding):
    batch = pa.record_batch({"timestamp": pa.array([0, 1710054000000, None], type=pa.timestamp("ms", timezone))})
    codec = DEFAULT_REGISTRY.get(encoding)
    encoded = codec.encode_batches([batch])
    assert codec.decode_batches(encoded, schema=batch.schema).batches[0] == batch
