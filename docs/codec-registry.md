# Codec registry

`DEFAULT_REGISTRY` contains the built-in Arrow IPC, Parquet, CSV, JSONL and Avro
codecs. `register_codec` registers codecs in that process default. The C registry handle
shares registrations across native extensions. Rust implementations do not require
Python, but Python callbacks require their interpreter to remain available.

## Names and descriptors

Names normalize to lowercase after trimming whitespace and use the same ASCII
name syntax as data protocols. The five built-in `DataFormat` constants remain
available. Rust also supports `DataFormat::new(name)` and a `Named` variant,
so `DataFormat` is no longer `Copy`. Python `DataFormat(name)` accepts additional
names. Constructing a name does not register a codec.

Each descriptor contains `name`, `suffixes`, `media_type` and `capabilities`.
Suffixes omit the leading dot and may be compound, such as `csv.gz`. When several
suffixes match, the longest one is used. Explicit registrations override built-in
suffixes, but two explicit codecs cannot claim the same suffix. Replacement removes the previous
registration's suffixes. A compound suffix selects a codec implementation but
does not add compression automatically.

Capabilities are `encode`, `decode`, `streaming`, `needs_schema`, `infers_schema`,
`column_selection` and `row_selection`. The last four default to false. Sources
infer a schema only when decoding requires one. Views accept encoders for table
renderings and decoders for table writes. A format with no decoder does not give
a file a table facet. Native built-in codecs keep their selection optimizations,
while foreign and Python bridges may apply projection and row skipping after decoding.

`get(name)` returns an implementation handle. Existing handles and staged table
writers keep that implementation after the codec is replaced, while new lookups use
the new registration. Descriptors can be listed without importing entry points.

## Registration and discovery

Python registration accepts a name, an implementation, suffixes, capabilities,
an optional media type and `replace=False`. Rust registration accepts a `Codec`
implementation and a replace flag, and the trait supplies the descriptor. Built-ins
use the same registration validation as external implementations.

Explicit registrations take precedence over package entry points, which take
precedence over built-ins.
Duplicate explicit names require `replace=True`. Entry points use the group
`fsspec_data.codecs`, with the format name as the entry-point name. An entry point
exports a codec object with `suffixes`, `media_type` and `capabilities` attributes.
Named lookup imports only the matching entry point. Suffix lookup imports the
codec entry points to read their suffix metadata, and discovery errors propagate.
Duplicate entry-point names fail lookup. Imports and callbacks run outside Rust
registry locks. Entry-point discovery is cached per Python registry.

Python `CodecRegistry()` is independent and includes built-ins. Setting
`discover_entry_points=False` disables its discovery. Rust `CodecRegistry::new()`
is empty, and `with_builtins()` includes built-ins. When a shared C handle is
installed, the default Rust registry uses it. Independent registries do not forward to it.

## Python callback contract

- `iter_batches(data, *, schema, batch_size, row_limit, byte_limit)` returns an
  iterator with a PyArrow `schema` attribute and `RecordBatch` values. `data` is
  a binary, seekable input. The bridge enforces output batch and row limits,
  but those limits do not cover allocations inside a codec.
- `encode_batches_to(batches, output, *, schema)` writes encoded bytes to a binary
  output. An incremental native writer stages incoming batches as Arrow IPC in a
  temporary file, then invokes this callback at finish. A borrowed native output
  may also require a temporary encoded file. Staging avoids holding all batches
  in memory, but it does not impose a disk quota or limit the callback's allocations.
  Retained output objects reject writes after the callback returns.
- `infer_schema(sample, *, max_records, truncated)` returns a PyArrow schema when
  `infers_schema` is declared. A truncated sample may end inside a record.

Schema metadata, empty-column row counts and ownership cross extension boundaries
through Arrow C data/stream interfaces. Cancellation is checked between synchronous
batch callbacks, so it cannot interrupt a callback in progress. Encoders and decoders
must validate their own file syntax. Built-in table writes keep their strict
checks, and output from custom decoders is validated against the exact destination schema.

## Encoding options

`Encoding(format, options)` identifies a codec and its JSON-serializable options.
Python copies the options, and the `options` property returns a fresh copy.
`registry.get(Encoding("csv", {"delimiter": "\t"}))` and
`registry.get("csv", options={"delimiter": "\t"})` select independent configured
handles. Rust exposes `Encoding`, `CodecOptions`, and `get_with_options`.
`Codec.encoding` (Rust: `Codec::encoding()`) reports the underlying codec and options.

CSV supports `delimiter` (one ASCII byte excluding quote, newline, carriage return,
and NUL) and `compression` (`"none"` or `"gzip"`). Unknown options and unsupported
compression values fail before I/O. Other built-ins reject nonempty options.
Schema inference may reject an incomplete gzip-compressed sample. In that case,
pass an explicit schema or a larger sample. Compression does not limit codec
allocations or the size of decompressed input.

The built-in names `tsv`, `csv.gz`, and `tsv.gz` select CSV with corresponding
options. `register_encoding(name, encoding, suffixes=..., replace=False)` registers
a configured snapshot under another name. Names and suffixes follow normal codec
registration rules. Replacing the source codec does not change an existing named
encoding, but replacing the named encoding affects new lookups. `split_path(path)` returns
the filename stem and registered name, removing the entire matched suffix.

A Python implementation can define `configure(options)` returning a new codec
object with the same callback contract. Rust implements `Codec::configure` and
reports its configuration through `Codec::options`. Unsupported options must fail,
and configuration must not mutate the registered implementation. Configured handles
keep their options when passed across the C interface. Encoded table retries include
the configuration in their identity, while unconfigured encodings produce the same keys as before.
