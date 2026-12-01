# View renderer registry

`ViewRendererRegistry` maps `(facet, format)` to a renderer. The process default is
`DEFAULT_VIEW_RENDERERS`. `register_view_renderer(facet, format, callback, replace=False)` registers in that default. Rust provides the same names and a
`ViewRenderer` trait; closures implement the trait automatically.

A Python renderer accepts one JSON-compatible value and returns `bytes`. Rust's
`render(&self, value: &serde_json::Value)` returns `Result<Vec<u8>>`. Python metadata
values outside the JSON types, such as datetimes, become strings before the callback.
Output is fully materialized before being written to the view's spool. The spool
limit does not bound renderer allocations.

| Facet      | Input                                                       | Filename            |
| ---------- | ----------------------------------------------------------- | ------------------- |
| `metadata` | Metadata object                                             | `N.metadata.FORMAT` |
| `schema`   | `{"fields": [{"name": ..., "type": ..., "nullable": ...}]}` | `N.schema.FORMAT`   |
| `index`    | Array of child metadata objects, each with `name`           | `N.FORMAT`          |

Schema payloads describe the converted schema when view schema options are set.
Type strings follow the source language's existing view representation. The payload
is a description, not an Arrow schema object or a schema-format decoder input.

`json` is built in for all three facets. For an index, a registered document renderer
wins over a table codec with the same name; otherwise encodable codecs remain
available. Table formats use the codec registry. Raw file operations are unchanged.
Metadata, schema, and index renderings are read-only.

Names are normalized to lowercase. Format names follow codec-name validation and
may contain dots. Registrations are scoped to their facet. Explicit registrations
precede matching entry points, then built-in JSON. Duplicate explicit registrations
require `replace=True`; duplicate matching entry points and recursive loading raise
errors. Discovery and rendering errors propagate without trying another renderer.

`get(facet, format)` returns a retained callable, or `None` if no renderer matches
(Rust: `Result<Option<Arc<dyn ViewRenderer>>>`). A selected renderer remains valid
after replacement. Calls are made outside registry locks; callbacks must support
concurrent use. `names()` lists installed `(facet, format)` pairs without loading
entry points. It does not list undiscovered entry points.

Entry-point group: `fsspec_data.view_renderers`. Entry names have the form
`facet.format`, for example `metadata.txt` or `schema.pretty.json`; the target is a
callable. Local registries discover entry points unless constructed with
`discover_entry_points=False` in Python. Rust registries accept an optional discovery
callback through `set_discovery`.
