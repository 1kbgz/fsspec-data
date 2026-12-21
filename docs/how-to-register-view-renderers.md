# How to register view renderers

Register a metadata renderer to expose `N.metadata.txt` in a data view:

```python
from fsspec_data import DataViewFileSystem, register_view_renderer


def metadata_text(metadata):
    return "\n".join(f"{key}: {value}" for key, value in metadata.items()).encode()


register_view_renderer("metadata", "txt", metadata_text)
view = DataViewFileSystem(
    "file:///data",
    mapping={"table": ["parquet"], "metadata": ["json", "txt"]},
)
print(view.cat_file("orders.metadata.txt").decode())
```

To keep a registration local to a view, create a `ViewRendererRegistry`, call its
`register` method, and pass it as `renderers=registry` to `DataViewFileSystem`.

To make a package discoverable, publish its callback as an entry point. Use
`facet.format` as the name:

```toml
[project.entry-points."fsspec_data.view_renderers"]
"metadata.txt" = "my_package.renderers:metadata_text"
```

The callback is loaded on the first lookup for that facet and format. For YAML output,
register a callback that returns `yaml.safe_dump(value).encode()` and declare
PyYAML as a dependency of your package.

In Rust, register an implementation of `ViewRenderer` or a closure:

```rust
use fsspec_data::register_view_renderer;
use serde_json::Value;

register_view_renderer("metadata", "txt", |value: &Value| {
    Ok(format!("size={}\n", value["size"]).into_bytes())
}, false).expect("register metadata renderer");
```

Select the format with `ViewOptions.mapping`. For a local registry, set
`ViewOptions.renderers` to an `Arc<ViewRendererRegistry>`. Native extensions that
install the data registry capsule can use Python renderers in native views,
including views mounted through FUSE. The registry host must support the renderer
operations in the [C ABI](data-registry-c-abi.md).

When replacing a renderer, pass `replace=True` (Rust: `true`). Invalidate existing
Python view caches after replacement if sizes were already calculated.

See the [renderer reference](view-renderers.md) for payloads and precedence.
