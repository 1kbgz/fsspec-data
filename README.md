# fsspec-data

Convert tabular formats and reconcile Arrow schemas over fsspec.

[![Build Status](https://github.com/1kbgz/fsspec-data/actions/workflows/build.yaml/badge.svg?branch=main&event=push)](https://github.com/1kbgz/fsspec-data/actions/workflows/build.yaml)
[![codecov](https://codecov.io/gh/1kbgz/fsspec-data/branch/main/graph/badge.svg)](https://codecov.io/gh/1kbgz/fsspec-data)
[![License](https://img.shields.io/github/license/1kbgz/fsspec-data)](https://github.com/1kbgz/fsspec-data)
[![PyPI](https://img.shields.io/pypi/v/fsspec-data.svg)](https://pypi.python.org/pypi/fsspec-data)

## Start here

Open a source by URL and scan its Arrow record batches. A `ScanRequest` selects columns, filters rows and skips matching rows.

```python
from fsspec_data import ScanRequest, open_source

source, path = open_source("file:///data/orders.parquet")
for batch in source.scan(path, request=ScanRequest(columns=["order_id"]), row_limit=100):
    print(batch.column(0))
```

Use `open_sink(url).open_writer(schema)` for positioned writes to a configured destination.
Use `source.watch(path)` on a source with the watch facet to read new batches and save a resume position.
The [table writer guide](docs/how-to-write-tables.md) and [watch reference](docs/source-watches.md) cover publication and recovery.

[Convert CSV identifiers to Parquet](docs/tutorial.md) walks through schema mapping and encoded output.

## How-to guides

For application work, [connect a batch producer or consumer](docs/how-to-integrate.md),
[convert a file through an fsspec chain](docs/how-to-chain-filesystems.md), or
[resolve schemas from files and registries](docs/how-to-resolve-schemas.md).
[Write and read saved table versions](docs/how-to-write-tables.md) covers manifest-published
Parquet tables, positioned writes, and recovery.
[Read partitions from live and archived tables](docs/how-to-read-partition-unions.md) covers member selection and pinned reads.
[Use a sink through a data view](docs/how-to-bind-sinks.md) connects configured table writers
to logical source paths while preserving their backend options and receipts.
[Use data views from Rust](docs/how-to-use-native-views.md) covers native rendering, registration, and sink writes.
[Write table files through a data view](docs/how-to-write-view-files.md) covers file handles,
append retries, and publication recovery.
[Convert Xarray and Zarr resources](docs/how-to-convert-resources.md) covers native
resource routes and converter registration.

## Reference and explanation

[Array reference](docs/arrays.md) describes native Zarr sources, dimension selection,
and Arrow tensor and NumPy conversion.

The [interchange API reference](docs/api.md) covers codecs, policies, limits, and
planning. [Schema and converter reference](docs/resources.md) describes resolution
and resource routes. Read [Interchange design](docs/explanation.md) for the
boundaries between schemas, data, and consumers.
For backend and plugin authors, the [extension reference](docs/extensions.md) lists
registries, package entry points and provider hooks. The [data registry C ABI](docs/data-registry-c-abi.md)
specifies handle ownership and Arrow interchange.
