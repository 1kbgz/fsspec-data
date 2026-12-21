# How to register a codec

Implement a codec object and register it to read or render another file format.
The example below adds ORC using PyArrow. It collects batches before encoding,
so it declares `streaming=False`.

```python
import pyarrow as pa
from pyarrow import orc
from fsspec_data import CodecCapabilities, register_codec


class OrcCodec:
    suffixes = ("orc",)
    media_type = "application/vnd.apache.orc"
    capabilities = CodecCapabilities(encode=True, decode=True, streaming=False)

    def iter_batches(self, data, *, schema=None, batch_size=1024,
                     row_limit=None, byte_limit=None):
        table = orc.ORCFile(data).read()
        return pa.RecordBatchReader.from_batches(
            table.schema, table.to_batches(max_chunksize=batch_size)
        )

    def encode_batches_to(self, batches, output, *, schema):
        encoded = pa.BufferOutputStream()
        orc.write_table(pa.Table.from_batches(list(batches), schema=schema), encoded)
        output.write(encoded.getvalue().to_pybytes())


codec = OrcCodec()
register_codec("orc", codec, suffixes=codec.suffixes,
               capabilities=codec.capabilities, media_type=codec.media_type)
```

Read a file through `FileDataSource`, or request ORC in a view mapping:

```python
from fsspec.implementations.local import LocalFileSystem
from fsspec_data import DataViewFileSystem, FileDataSource

source = FileDataSource(LocalFileSystem())
rows = source.scan("orders.orc").collect()
view = DataViewFileSystem(source=source, fo="/data",
                          mapping={"table": ["orc", "parquet"]})
```

For automatic discovery, export the codec object from your package and add this
entry point to its `pyproject.toml`:

```toml
[project.entry-points."fsspec_data.codecs"]
orc = "my_package.codecs:codec"
```

Use `CodecRegistry()` for isolated Python registrations. In Rust, implement
`Codec`, return `DataFormat::new("orc")?` from the appropriate constructor, and
register the implementation with `register_codec(codec, false)`. A local
`CodecRegistry::with_builtins()` provides an independent registry with built-ins,
while `CodecRegistry::new()` starts empty.

For a native extension with its own linked copy of fsspec-data, install the host's
shared registry before registering the codec, as described in
[How to register data backends](how-to-register-data-backends.md).

See the [codec registry reference](codec-registry.md) for callback contracts,
replacement behavior and memory limits.

## Configure CSV encodings

Select options directly for an operation:

```python
from fsspec_data import DEFAULT_REGISTRY, Encoding

codec = DEFAULT_REGISTRY.get(Encoding("csv", {"delimiter": "|", "compression": "gzip"}))
payload = codec.encode_batches(batches, schema=schema)
```

For file discovery and view mappings, register the configuration under a name:

```python
DEFAULT_REGISTRY.register_encoding(
    "pipe-gzip",
    Encoding("csv", {"delimiter": "|", "compression": "gzip"}),
    suffixes=["pipe.gz"],
)
view = DataViewFileSystem(source=source, fo="/data", mapping={"table": ["pipe-gzip"]})
```

Use built-in `tsv`, `csv.gz`, or `tsv.gz` names when those configurations suffice.
