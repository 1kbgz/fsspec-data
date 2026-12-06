# fsspec-data

Convert tabular formats and reconcile Arrow schemas over fsspec.

[![Build Status](https://github.com/1kbgz/fsspec-data/actions/workflows/build.yaml/badge.svg?branch=main&event=push)](https://github.com/1kbgz/fsspec-data/actions/workflows/build.yaml)
[![codecov](https://codecov.io/gh/1kbgz/fsspec-data/branch/main/graph/badge.svg)](https://codecov.io/gh/1kbgz/fsspec-data)
[![License](https://img.shields.io/github/license/1kbgz/fsspec-data)](https://github.com/1kbgz/fsspec-data)
[![PyPI](https://img.shields.io/pypi/v/fsspec-data.svg)](https://pypi.python.org/pypi/fsspec-data)

`fsspec-data` plans schema mappings and executes them over Arrow record batches.
Codecs handle Arrow IPC, Parquet, CSV, and JSONL. The `dataview` filesystem
exposes converted files, schemas, and metadata of any source and passes writes to raw files
through to it. Bound table sinks accept Arrow IPC, Parquet, CSV, JSONL, and Avro file writes. A separate converter
registry handles resources such as Xarray datasets and Zarr stores.

## Start here

[Convert CSV identifiers to Parquet](docs/tutorial.md) walks through planning,
batch iteration, and encoded output.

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

[Register data backends](docs/how-to-register-data-backends.md) covers URL factories,
package entry points, and registrations shared with Rust extensions.

## Reference and explanation

[Array reference](docs/arrays.md) describes native Zarr sources, dimension selection,
and Arrow tensor and NumPy conversion.

The [interchange API reference](docs/api.md) covers codecs, policies, limits, and
planning. [Schema and converter reference](docs/resources.md) describes resolution
and resource routes. Read [Interchange design](docs/explanation.md) for the
boundaries between schemas, data, and consumers.
[Data registry C ABI](docs/data-registry-c-abi.md) specifies handle ownership and Arrow interchange.

- [How to register a codec](docs/how-to-register-codecs.md)
- [Codec registry reference](docs/codec-registry.md)
- [How to register view renderers](docs/how-to-register-view-renderers.md)
- [View renderer reference](docs/view-renderers.md)

Registered sources can expose resumable table watches through Rust, Python and C. See the [source watch reference](docs/source-watches.md).
