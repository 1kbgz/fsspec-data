import os as _os
from pathlib import Path as _Path

# Load libfsspec first, including when an editable checkout lives outside site-packages.
import fsspec_rs as _fsspec_rs

_PREFIX = _Path(__file__).resolve().parent
if _os.name == "nt" and (_PREFIX / "lib").is_dir():
    _DLL_DIRECTORY = _os.add_dll_directory(str(_PREFIX / "lib"))

from .arrays import ArrayBlock, ArrayInfo, ZarrDataSource
from .async_scan import AsyncDecodedBatchStream, scan_parquet_async
from .async_watch import AsyncSourceWatcher
from .converters import (
    CONVERTER_ENTRY_POINT_GROUP,
    DEFAULT_CONVERTERS,
    Converter,
    ConverterRegistry,
    register_converter,
)
from .describe import DataSource, Facet, FacetNotSupportedError, FileDataSource, Node
from .growing_zarr import GrowingZarr
from .interchange import (
    DEFAULT_REGISTRY,
    Codec,
    CodecCapabilities,
    CodecRegistry,
    DataFormat,
    DecodedBatches,
    DecodedBatchStream,
    Encoding,
    FieldAddition,
    FieldMapping,
    InterchangePlan,
    InterchangeRequest,
    PlannedBatchStream,
    SchemaPolicy,
    plan_schema,
    register_codec,
)
from .json_schema import json_schema_to_arrow
from .manifest_dataset import ManifestDataset
from .partition_union import DatePin, PartitionResolution, PartitionUnion
from .registration import (
    DEFAULT_SINKS,
    DEFAULT_SOURCES,
    SINK_ENTRY_POINT_GROUP,
    SOURCE_ENTRY_POINT_GROUP,
    DataSinkRegistry,
    DataSourceRegistry,
    open_sink,
    open_source,
    register_sink,
    register_source,
)
from .renderers import DEFAULT_VIEW_RENDERERS, ViewRendererRegistry, register_view_renderer
from .s3 import S3ParquetSource
from .scan import FilterPlan, ScanRequest
from .scan_identity import ScanIdentity, SourceIdentity
from .schema import (
    DEFAULT_SCHEMA_RESOLVERS,
    SCHEMA_FORMAT_ENTRY_POINT_GROUP,
    SCHEMA_PROVIDER_ENTRY_POINT_GROUP,
    ResolvedSchema,
    SchemaDocument,
    SchemaFormat,
    SchemaProvenance,
    SchemaRef,
    SchemaResolverRegistry,
    register_schema_format,
    register_schema_provider,
    resolve_schema,
)
from .sink import DataSink, DataWriter
from .source_watch import SourcePosition, SourceWatchBatch, SourceWatcher, WatchRequest
from .tables import (
    AsyncTableWatcher,
    BatchReceipt,
    CleanupReport,
    ManifestTable,
    OrphanCollector,
    PublicationReceipt,
    RecoveryToken,
    SinkOptions,
    TableSnapshot,
    TableWatcher,
    TableWriter,
    WatchBatch,
    WatchEnd,
    WatchPosition,
)
from .view import DEFAULT_MAPPING, DataViewFileSystem, ViewEntry
from .writable import SinkBinding, SinkDataSource

__version__ = "0.15.0"

__all__ = [
    "CONVERTER_ENTRY_POINT_GROUP",
    "DEFAULT_CONVERTERS",
    "DEFAULT_MAPPING",
    "DEFAULT_REGISTRY",
    "DEFAULT_SCHEMA_RESOLVERS",
    "DEFAULT_SINKS",
    "DEFAULT_SOURCES",
    "DEFAULT_VIEW_RENDERERS",
    "SCHEMA_FORMAT_ENTRY_POINT_GROUP",
    "SCHEMA_PROVIDER_ENTRY_POINT_GROUP",
    "SINK_ENTRY_POINT_GROUP",
    "SOURCE_ENTRY_POINT_GROUP",
    "ArrayBlock",
    "ArrayInfo",
    "AsyncDecodedBatchStream",
    "AsyncSourceWatcher",
    "AsyncTableWatcher",
    "BatchReceipt",
    "CleanupReport",
    "Codec",
    "CodecCapabilities",
    "CodecRegistry",
    "Converter",
    "ConverterRegistry",
    "DataFormat",
    "DataSink",
    "DataSinkRegistry",
    "DataSource",
    "DataSourceRegistry",
    "DataViewFileSystem",
    "DataWriter",
    "DatePin",
    "DecodedBatchStream",
    "DecodedBatches",
    "Encoding",
    "Facet",
    "FacetNotSupportedError",
    "FieldAddition",
    "FieldMapping",
    "FileDataSource",
    "FilterPlan",
    "GrowingZarr",
    "InterchangePlan",
    "InterchangeRequest",
    "ManifestDataset",
    "ManifestTable",
    "Node",
    "OrphanCollector",
    "PartitionResolution",
    "PartitionUnion",
    "PlannedBatchStream",
    "PublicationReceipt",
    "RecoveryToken",
    "ResolvedSchema",
    "S3ParquetSource",
    "ScanIdentity",
    "ScanRequest",
    "SchemaDocument",
    "SchemaFormat",
    "SchemaPolicy",
    "SchemaProvenance",
    "SchemaRef",
    "SchemaResolverRegistry",
    "SinkBinding",
    "SinkDataSource",
    "SinkOptions",
    "SourceIdentity",
    "SourcePosition",
    "SourceWatchBatch",
    "SourceWatcher",
    "TableSnapshot",
    "TableWatcher",
    "TableWriter",
    "ViewEntry",
    "ViewRendererRegistry",
    "WatchBatch",
    "WatchEnd",
    "WatchPosition",
    "WatchRequest",
    "ZarrDataSource",
    "__version__",
    "get_include",
    "get_libraries",
    "get_library_dirs",
    "get_prefix",
    "json_schema_to_arrow",
    "open_sink",
    "open_source",
    "plan_schema",
    "register_codec",
    "register_converter",
    "register_schema_format",
    "register_schema_provider",
    "register_sink",
    "register_source",
    "register_view_renderer",
    "resolve_schema",
    "scan_parquet_async",
]


def get_prefix() -> str:
    """Installed package directory for native builds."""
    return str(_PREFIX)


def get_include() -> str:
    """Directory containing fsspec_data.h."""
    return str(_PREFIX / "include")


def get_library_dirs() -> list[str]:
    """Directories containing the bundled data library."""
    return [str(_PREFIX / "lib")]


def get_libraries() -> list[str]:
    """Link names for consumers of the shared registry."""
    return ["fsspec_data"]
