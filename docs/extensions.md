# Extension reference

Python packages can register providers at runtime or declare them in package metadata. A URL factory for a source returns `(source, path)`. A sink factory returns a destination with `open_writer(schema)`.

| Extension          | Shared registry            | Entry-point group              | Group constant                                          |
| ------------------ | -------------------------- | ------------------------------ | ------------------------------------------------------- |
| Data source        | `DEFAULT_SOURCES`          | `fsspec_data.sources`          | `SOURCE_ENTRY_POINT_GROUP`                              |
| Data sink          | `DEFAULT_SINKS`            | `fsspec_data.sinks`            | `SINK_ENTRY_POINT_GROUP`                                |
| Codec              | `DEFAULT_REGISTRY`         | `fsspec_data.codecs`           |                                                         |
| Schema format      | `DEFAULT_SCHEMA_RESOLVERS` | `fsspec_data.schema_formats`   | `SCHEMA_FORMAT_ENTRY_POINT_GROUP`                       |
| Schema provider    | `DEFAULT_SCHEMA_RESOLVERS` | `fsspec_data.schema_providers` | `SCHEMA_PROVIDER_ENTRY_POINT_GROUP`                     |
| Resource converter | `DEFAULT_CONVERTERS`       | `fsspec_data.converters`       | `CONVERTER_ENTRY_POINT_GROUP`                           |
| View renderer      | `DEFAULT_VIEW_RENDERERS`   | `fsspec_data.view_renderers`   | `fsspec_data.renderers.VIEW_RENDERER_ENTRY_POINT_GROUP` |

See [backend registration](how-to-register-data-backends.md), [codec registration](how-to-register-codecs.md), the [codec registry](codec-registry.md), [schema and converter reference](resources.md), [renderer registration](how-to-register-view-renderers.md) and the [renderer reference](view-renderers.md) for factory signatures and discovery rules.

## Table scan hooks

Applications call `source.scan(path, request=...)` or `await source.scan_async(path, request=...)`.
A Python provider that implements plain `scan(path, *, batch_size, row_limit, byte_limit)` can use the default local projection and filtering. Existing providers can override these operations to push work into storage:

| Provider hook                                      | Contract                                                                                                   |
| -------------------------------------------------- | ---------------------------------------------------------------------------------------------------------- |
| `scan_columns(path, columns, ...)`                 | Project columns in order, including duplicates. An empty projection retains the row count.                 |
| `scan_selected(path, *, columns, row_offset, ...)` | Skip source rows and project columns before enforcing output limits.                                       |
| `scan_request(path, request, ...)`                 | Filter, skip matching rows, project, then enforce limits. Use this hook for structured predicate pushdown. |

Rust exposes the corresponding `DataSource` trait methods. The registry negotiates structured scan support with independently built providers. See the [scan contract](api.md#structured-scan-requests) and the [C ABI](data-registry-c-abi.md).
