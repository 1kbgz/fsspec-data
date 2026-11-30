import ctypes

import pyarrow as pa

from fsspec_data import DEFAULT_REGISTRY
from fsspec_data.tests.test_codec_registry import OrcCodec, install


def test_rust_codec_shared_with_python(extension):
    codec = DEFAULT_REGISTRY.get("rust-arrow")
    batch = pa.record_batch({"value": [4, 8]})
    encoded = codec.encode_batches([batch])
    assert codec.decode_batches(encoded).batches[0] == batch
    assert DEFAULT_REGISTRY.from_path("rows.rust-arrow") == "rust-arrow"


def test_python_codec_decodes_and_encodes_in_native_view(extension):
    install(DEFAULT_REGISTRY, "native-orc", suffixes=("native-orc",))
    codec = DEFAULT_REGISTRY.get("native-orc")
    batch = pa.record_batch({"value": [3, 6]})
    encoded = codec.encode_batches([batch])
    output = ctypes.create_string_buffer(65536)
    size = extension.fixture_codec_view(b"native-orc", encoded, len(encoded), output, len(output))
    assert size > 0
    assert codec.decode_batches(output.raw[:size]).batches[0] == batch
    assert codec.capabilities == OrcCodec.capabilities


def test_schema_inference_crosses_registry_boundary(extension):
    from fsspec_data import CodecCapabilities, CodecRegistry

    builtin = CodecRegistry(discover_entry_points=False).get("csv")

    class SampledCsv:
        def iter_batches(self, data, **kwargs):
            return builtin.iter_batches(data, **kwargs)

        def infer_schema(self, sample, **kwargs):
            return builtin.infer_schema(sample, **kwargs)

        def encode_batches_to(self, batches, output, **kwargs):
            builtin.encode_batches_to(batches, output, **kwargs)

    DEFAULT_REGISTRY.register(
        "sampled-csv",
        SampledCsv(),
        suffixes=("sampled-csv",),
        capabilities=CodecCapabilities(True, True, True, needs_schema=True, infers_schema=True),
    )
    encoded = b"value\n3\n6\n"
    output = ctypes.create_string_buffer(65536)
    size = extension.fixture_codec_view(b"sampled-csv", encoded, len(encoded), output, len(output))
    assert size > 0
    assert output.raw[:size] == encoded
