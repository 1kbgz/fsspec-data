import pyarrow as pa

from fsspec_data import DEFAULT_CONVERTERS, DEFAULT_SCHEMA_RESOLVERS, Converter, SchemaDocument, SchemaProvenance, SchemaRef


def test_native_schema_provider_and_decoder_are_visible_to_python(extension):
    resolved = DEFAULT_SCHEMA_RESOLVERS.resolve(SchemaRef("rust-catalog://table", storage_options={"scope": "schema-reader"}))
    assert resolved.schema.names == ["native"]
    assert resolved.provenance.identifier == "123"
    assert resolved.provenance.version == "7"
    assert "rust-schema" in DEFAULT_SCHEMA_RESOLVERS.formats()


def test_python_schema_provider_and_decoder_are_visible_to_native(extension):
    DEFAULT_SCHEMA_RESOLVERS.register("python-schema", lambda data: pa.schema([(data.decode(), pa.string())]))

    def provider(reference):
        assert reference.storage_options == {"scope": "schema-reader"}
        return SchemaDocument(b"python", "python-schema", SchemaProvenance(reference.url, "python-schema", "python-catalog"))

    DEFAULT_SCHEMA_RESOLVERS.register_provider("python-catalog", provider)
    assert extension.fixture_schema(b"python-catalog://table") == 1


def test_native_converter_preserves_scoped_options(extension, tmp_path):
    output = tmp_path / "out.txt"
    DEFAULT_CONVERTERS.convert(
        "rust-resource",
        "text",
        "input",
        str(output),
        source_options={"scope": "reader"},
        target_options={"scope": "writer"},
        conversion_options={"mode": "safe"},
    )
    assert output.read_text() == "reader:writer:safe"


def test_python_converter_is_visible_to_native(extension):
    received = []
    DEFAULT_CONVERTERS.register(
        Converter("python-resource", "python-target", lambda source, target, **options: received.append((source, target, options)))
    )
    assert extension.fixture_convert(b"python-resource", b"python-target") == 0
    assert received == [
        ("input", "output", {"source_options": {"scope": "reader"}, "target_options": {"scope": "writer"}, "conversion_options": {"mode": "safe"}})
    ]


def test_configured_codec_crosses_c_interface(extension):
    assert extension.fixture_configured_csv() == 0
