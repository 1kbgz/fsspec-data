# How to resolve schemas from files and registries

Use separate schema references when data, source schema, and requested schema live
in different locations. Pass references to `DataViewFileSystem` through
`provided_schema` or `requested_schema`.

## Read a schema file

Construct a reference with its own backend options:

```python
from fsspec_data import SchemaRef, resolve_schema

reference = SchemaRef(
    "s3://input-schemas/orders.json",
    format="arrow-json",
    storage_options={"profile": "schema-reader"},
)
resolved = resolve_schema(reference)
print(resolved.schema)
```

Install the required backend, such as `s3fs`, first. Use `format="json-schema"` for
a supported structural JSON Schema, or `arrow-ipc-schema` for serialized Arrow
schema bytes or an Arrow IPC stream.

## Pass independent references through a chain

Use mappings when the options must cross the Rust/Python bridge:

```python
import fsspec

import fsspec_data

provided_schema = {
    "url": "s3://input-schemas/orders.json",
    "format": "arrow-json",
    "storage_options": {"profile": "input-schema-reader"},
}
requested_schema = {
    "url": "s3://output-schemas/orders.arrow",
    "storage_options": {"profile": "output-schema-reader"},
}
with fsspec.open(
    "dataview://orders.parquet::s3://input-data/orders.csv",
    "rb",
    provided_schema=provided_schema,
    requested_schema=requested_schema,
    schema_policy="projection",
    s3={"profile": "data-reader"},
) as file:
    converted = file.read()
```

Choose a policy that accepts the actual schema mapping. The `.arrow` reference
suffix selects `arrow-ipc-schema` without an explicit `format`.

## Read Confluent JSON Schema

Use a subject/version URL and scope registry options to that reference:

```python
from fsspec_data import SchemaRef, resolve_schema

resolved = resolve_schema(SchemaRef(
    "confluent://orders-value/versions/latest",
    format="json-schema",
    storage_options={
        "registry_url": "https://schema-registry.example.com",
        "username": "schema-api-key",
        "password": "schema-api-secret",
        "timeout": 10,
    },
))
```

Supply actual registry credentials through your application's configuration.
Consult [Schema reference](resources.md) for supported versions, formats,
JSON Schema limits, and provenance fields.

## Register a schema format and provider

Register a decoder for a custom schema document and a provider for its URL protocol:

```python
import pyarrow as pa
from fsspec_data import (
    SchemaDocument, SchemaProvenance, SchemaRef,
    register_schema_format, register_schema_provider, resolve_schema,
)


def decode_fields(data):
    return pa.schema([(name, pa.string()) for name in data.decode().splitlines()])


def fetch_catalog(reference):
    # Fetch the document using reference.storage_options in a real provider.
    return SchemaDocument(
        b"id\nname", "field-list",
        SchemaProvenance(reference.url, "field-list", "catalog", version="1"),
    )


register_schema_format("field-list", decode_fields)
register_schema_provider("catalog", fetch_catalog)
resolved = resolve_schema(SchemaRef("catalog://orders", format="field-list"))
```

To distribute these registrations, export the functions and declare entry points:

```toml
[project.entry-points."fsspec_data.schema_formats"]
field-list = "my_package.schemas:decode_fields"

[project.entry-points."fsspec_data.schema_providers"]
catalog = "my_package.schemas:fetch_catalog"
```

Pass `replace=True` when replacing an explicit registration. Use
`SchemaResolverRegistry(discover_entry_points=False)` to keep registrations local
and disable discovery. See the [schema reference](resources.md) for bridge limits.
