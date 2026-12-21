# fsspec-data

Convert tabular formats and reconcile Arrow schemas over fsspec.

[![Build Status](https://github.com/1kbgz/fsspec-data/actions/workflows/build.yaml/badge.svg?branch=main&event=push)](https://github.com/1kbgz/fsspec-data/actions/workflows/build.yaml)
[![codecov](https://codecov.io/gh/1kbgz/fsspec-data/branch/main/graph/badge.svg)](https://codecov.io/gh/1kbgz/fsspec-data)
[![License](https://img.shields.io/github/license/1kbgz/fsspec-data)](https://github.com/1kbgz/fsspec-data)
[![PyPI](https://img.shields.io/pypi/v/fsspec-data.svg)](https://pypi.python.org/pypi/fsspec-data)

## Start here

Open a source by URL and scan its Arrow record batches. A `ScanRequest` selects columns, filters rows, and can skip a number of the rows that match the filter.

```python
from fsspec_data import ScanRequest, open_source

source, path = open_source("file:///data/orders.parquet")
for batch in source.scan(path, request=ScanRequest(columns=["order_id"]), row_limit=100):
    print(batch.column(0))
```

For positioned table writes to a configured destination, use `open_sink(url).open_writer(schema)`.
On a source with the watch facet, `source.watch(path)` reads new batches and saves a position from which to resume.
Publication and recovery are covered in the [table writer guide](docs/how-to-write-tables.md) and the [watch reference](docs/source-watches.md).

[Convert CSV identifiers to Parquet](docs/tutorial.md) walks through schema mapping and encoded output.

## How-to guides

- [Connect a batch producer or consumer](docs/how-to-integrate.md)
- [Convert a file through an fsspec chain](docs/how-to-chain-filesystems.md)
- [Resolve schemas from files and registries](docs/how-to-resolve-schemas.md)
- [Write and read saved table versions](docs/how-to-write-tables.md): manifest-published Parquet tables, positioned writes, and recovery
- [Read partitions from live and archived tables](docs/how-to-read-partition-unions.md): member selection and pinned reads
- [Use a sink through a data view](docs/how-to-bind-sinks.md): connect configured table writers to logical source paths, keeping their backend options and receipts
- [Use data views from Rust](docs/how-to-use-native-views.md): native rendering, registration, and sink writes
- [Write table files through a data view](docs/how-to-write-view-files.md): file handles, append retries, and publication recovery
- [Convert Xarray and Zarr resources](docs/how-to-convert-resources.md): native resource routes and converter registration

## Reference and explanation

- [Array reference](docs/arrays.md): native Zarr sources, dimension selection, and conversion to Arrow tensors and NumPy
- [Interchange API reference](docs/api.md): codecs, policies, limits, and planning
- [Schema and converter reference](docs/resources.md): schema resolution and resource routes
- [Interchange design](docs/explanation.md): the boundaries between schemas, data, and consumers
- [Extension reference](docs/extensions.md): registries, package entry points, and provider hooks for backend and plugin authors
- [Data registry C ABI](docs/data-registry-c-abi.md): handle ownership and Arrow interchange
