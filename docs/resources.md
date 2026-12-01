# Schema and converter reference

All names below are exported from `fsspec_data`.

## Schema values

| Type               | Fields                                                                     |
| ------------------ | -------------------------------------------------------------------------- |
| `SchemaRef`        | `url`, optional `format`, `storage_options` (default empty mapping).       |
| `SchemaProvenance` | `source`, `format`, `provider`, optional `identifier`, optional `version`. |
| `ResolvedSchema`   | `schema: pyarrow.Schema`, `provenance: SchemaProvenance`.                  |
| `SchemaDocument`   | `data: bytes`, `format: SchemaFormat`, `provenance: SchemaProvenance`.     |

`SchemaRef` copies storage options and omits them from its representation.
Built-in `SchemaFormat` values are `arrow-json`, `arrow-ipc-schema`, `json-schema`, and
`avro-schema`. `.arrow`, `.ipc`, and `.arrowschema` infer `arrow-ipc-schema`, and `.avsc`
infers `avro-schema`; other suffixes require an explicit format. Additional names
are accepted and normalized to lowercase; decoding requires a registered decoder.

`arrow-json` is an object with a `fields` list. Each field has `name`, `type`, and
optional `nullable` (default true). Types accept PyArrow aliases.
`arrow-ipc-schema` accepts a serialized Arrow schema or Arrow IPC stream.
`avro-schema` accepts Avro schema JSON and resolves to the Arrow schema its values decode
to.

### `resolve_schema(value, registry=None)`

Accepts a PyArrow schema, `SchemaRef`, or `None`. Returns `ResolvedSchema` or
`None`. Inline Arrow schemas have `source="inline"`, `format="arrow"`, and
`provider="inline"`. References use `registry` or `DEFAULT_SCHEMA_RESOLVERS`.
The public function expects an already constructed reference; `DataViewFileSystem`
also accepts URL strings and reference mappings and normalizes them first.

### `SchemaResolverRegistry`

`register(format, decoder, replace=False)` installs a `bytes -> pyarrow.Schema` decoder.
`register_provider(protocol, provider, replace=False)` installs a `SchemaRef -> SchemaDocument`
provider. `resolve(reference)` invokes the provider and decoder and returns
`ResolvedSchema`. Unregistered protocols use fsspec document loading. A reference
format that disagrees with the provider's document format raises `ValueError`.
Duplicate explicit names require `replace=True`. `decoder(format)` and
`provider(protocol)` return selected callables that survive replacement.
`formats()` and `providers()` list installed names without importing entry points.
A new `SchemaResolverRegistry()` starts empty; `discover_entry_points=False`
disables package discovery.

`register_schema_format`, `register_schema_provider`, and `register_converter`
register on the process defaults. The default registries share native registrations
through the data registry C interface. Explicit registrations precede lazy entry
points, which precede built-ins. Entry-point groups are `fsspec_data.schema_formats`
and `fsspec_data.schema_providers`; names are the format or protocol, respectively.
Entries load a decoder or provider callable. Only the requested name is imported;
duplicate names and recursive lookup fail explicitly.

### `json_schema_to_arrow(document)`

Translates a structural JSON Schema rooted at an object. Objects, homogeneous
arrays, strings, booleans, integers, numbers, and nulls are supported. Unions may
contain null and one other type. Required properties control field nullability;
optional properties and explicit null unions are nullable.

References, composition keywords, multiple non-null union members, schema-valued
`additionalProperties`, tuple arrays, and `format` annotations raise `ValueError`
with the unsupported field path. Validation-only constraints such as numeric
bounds and string lengths are not represented or enforced.

### Confluent provider

`confluent://SUBJECT/versions/VERSION` accepts `latest`, `-1`, or a positive 32-bit
integer. Its storage options are required `registry_url`, optional Basic auth
`username` and `password`, optional string-valued `headers`, and optional numeric
`timeout` in seconds. JSON Schema and Avro subjects without external references are
supported; Protobuf and referenced documents raise `ValueError`.

`fsspec_data.confluent.fetch_confluent_versions(url, storage_options)` returns a document
for every registered version of the subject in `url`, oldest first, ignoring the version in
the URL. Readers of Confluent-framed data use it to find the writer schema for each schema
ID.

## Resource converters

### `Converter(source_type, target_type, handler)`

Frozen route descriptor. Route names are stripped and lowercased. Empty or
non-string names raise `ValueError`; a non-callable handler raises `TypeError`.

`convert(source, target=None, *, source_options=None, target_options=None, conversion_options=None)` calls the handler with independent copied option
mappings. Invalid option mappings raise `TypeError`. Return values are handler-defined.

### `ConverterRegistry(*, entry_point_group="fsspec_data.converters", discover_entry_points=True)`

| Method                                                              | Behavior                                                                                                                                    |
| ------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------- |
| `register(converter, replace=False)`                                | Registers a `Converter`; duplicate routes raise `ValueError` unless replacement is requested.                                               |
| `load_entry_points()`                                               | Discovers descriptors once, unless discovery is disabled. Non-converter descriptors raise `TypeError`; duplicate routes raise `ValueError`. |
| `get(source_type, target_type)`                                     | Checks explicit registrations, then loads entry points and returns a route; missing routes raise `ValueError`.                              |
| `convert(source_type, target_type, source, target=None, **options)` | Invokes the selected converter with the three option mappings.                                                                              |

`routes()` lists installed routes without importing entry points. Selected converters
retain their implementation after replacement. Explicit routes take precedence over
entry-point routes and built-ins. Converter entry-point names remain arbitrary;
discovery imports their descriptors to learn routes when no explicit route matches.

`CONVERTER_ENTRY_POINT_GROUP` is `fsspec_data.converters`.
`DEFAULT_CONVERTERS` includes `zarr -> xarray` and `xarray -> zarr`; dependencies
are installed with the `xarray` extra.

`zarr -> xarray` returns `xarray.open_zarr(source, **conversion_options)` and
accepts source storage options. It rejects a target and target options.
`xarray -> zarr` requires a Dataset or DataArray, calls `to_zarr`, and accepts
target storage options. It rejects source options. Storage options supplied both
through their dedicated mapping and `conversion_options` raise `ValueError`.

## Rust

The Rust crate mirrors the Python schema and converter types.

| Type                     | Purpose                                                                  |
| ------------------------ | ------------------------------------------------------------------------ |
| `SchemaReference`        | `url`, optional `format`, optional `filesystem`, and provider `options`. |
| `SchemaFormat`           | `ArrowIpc`, `ArrowJson`, `JsonSchema`, `Avro`, and `Named(String)`.      |
| `SchemaResolverRegistry` | Decoders by format, providers by protocol, and filesystems by protocol.  |
| `SchemaProvider`         | Fetches a `SchemaDocument` for a reference. Closures implement it.       |
| `ConversionEndpoint`     | `url`, optional `filesystem`, and options for one side of a conversion.  |
| `Converter`              | `source_type`, `target_type`, and `convert(source, target, options)`.    |
| `ConverterRegistry`      | `register(converter, replace)`, `get`, `routes`, and `convert`.          |

`SchemaResolverRegistry::default()` and `DEFAULT_SCHEMA_RESOLVERS` decode built-in schema formats,
read `file://` and bare paths with `fsspec_rs::LocalFs`, and, with the `confluent` feature,
resolve `confluent://` references. `SchemaResolverRegistry::empty()` has none of these.
`resolve` uses the provider for the reference's protocol if there is one; otherwise it reads
the URL through the reference's filesystem or the registered one. `SchemaReference` and
`ConversionEndpoint` omit their options from `Debug` output.

`schema_from_fields` takes a `serde_json::Value`, and `json_schema_to_arrow` takes the JSON
Schema document as text so fields keep the order of `properties`. Both follow the
`arrow-json` and JSON Schema rules above. Confluent options are `registry_url`, `username`
and `password` together, and `timeout` in seconds; custom headers are Python-only.

Rust default registrations use `register_schema_format`, `register_schema_provider`,
and `register_converter`. Schema registries expose `register_format` and
`register_provider_shared` with explicit replacement flags; legacy mutable
`register_decoder` and `register_provider` retain their replacement behavior.
`ConverterRegistry::try_routes()` queries a shared registry; `routes()` lists local
entries. Callbacks and entry-point imports run outside Rust registry locks.

Native converters consume `ConversionEndpoint` URLs and string-valued option maps
and return `()`. Python converters invoked in Python retain arbitrary object inputs
and return values. Native calls to Python converters pass URL strings and discard
the Python return value. Schema providers and converters crossing the C interface
accept URLs and string-valued storage options; explicit Rust filesystem instances
are rejected with `NotSupported`, never silently discarded. Direct Rust calls keep
support for explicit filesystem instances.
