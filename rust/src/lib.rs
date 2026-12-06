mod array_table;
pub mod zarr;
pub use zarr::ZarrDataSource;
pub mod arrays;
pub use arrays::{
    ArrayBlock, ArrayDType, ArrayInfo, ArrayReadOptions, ArraySelection, AxisSelection,
};
pub mod async_source;
pub use async_source::{AsyncBatchReader, AsyncSourceStream, SourceScanOptions};
mod async_parquet;
pub mod async_tables;
mod avro;
mod avro_container;
pub mod cleanup;
mod codec;
mod codec_registry;
mod encoding;
pub use codec_registry::{register_codec, CodecDescriptor, CodecRegistry, DEFAULT_REGISTRY};
pub use encoding::Encoding;
#[cfg(feature = "confluent")]
mod confluent;
mod converter;
mod describe;
mod error;
mod fingerprint;
mod json_schema;
pub mod manifest;
mod parquet_filter;
#[cfg(test)]
mod parquet_range_tests;
mod parquet_ranges;
pub mod parts;
mod plan;
pub mod registry_abi;
mod scan_identity;
mod schema;
pub mod sink_registry;
pub mod source_registry;
pub use sink_registry::{
    open_sink, register_sink, DataSinkFactory, DataSinkRegistry, RegisteredSink, RegisteredWriter,
    DEFAULT_SINKS,
};
pub use source_registry::{
    open_source, register_source, DataSourceFactory, DataSourceRegistry, OpenedSource,
    DEFAULT_SOURCES,
};
pub mod sink;
mod writable;
pub use writable::{SinkBinding, SinkDataSource, WritableDataSource};
mod part_cache;
mod stream;
mod table_scan;
pub mod watch;

pub use async_parquet::{AsyncDecodedStream, AsyncScanOptions};
pub use avro::{avro_arrow_schema, AvroCodec, AvroFraming, AvroValueDecoder, AvroValueEncoder};
pub use codec::{
    ArrowIpcCodec, Codec, CodecCapabilities, CodecOptions, CodecReader, CodecWriter, CsvCodec,
    DecodedBatches, JsonLinesCodec, ParquetCodec,
};
#[cfg(feature = "confluent")]
pub use confluent::{
    fetch_confluent_schema, fetch_confluent_versions, ConfluentProvider, ConfluentSchemaDocument,
};
pub use converter::{
    register_converter, ConversionEndpoint, Converter, ConverterDiscovery, ConverterRegistry,
    DEFAULT_CONVERTERS,
};
pub use describe::{DataSource, Facet, FileDataSource, Metadata, Node};
pub use error::{InterchangeError, Result};
pub use json_schema::json_schema_to_arrow;
pub use plan::{
    plan, plan_field_descriptors, plan_schema, plan_schema_with, schema_ref, CastKind,
    CastRegistry, DataFormat, FieldAddition, FieldDescriptor, FieldMapping, InterchangePlan,
    InterchangeRequest, PlannedStream, ProjectionOptions, SchemaPolicy, DEFAULT_CAST_REGISTRY,
};
pub use scan_identity::{ScanIdentity, SourceIdentity};
pub use schema::{
    register_schema_format, register_schema_provider, schema_from_fields, ResolvedSchema,
    SchemaDecoder, SchemaDiscovery, SchemaDocument, SchemaFormat, SchemaProvenance, SchemaProvider,
    SchemaReference, SchemaResolverRegistry, SharedFileSystem, DEFAULT_SCHEMA_RESOLVERS,
};
pub use sink::{DataSink, DataWriter, ManifestTableSink};
pub use stream::{CancellationToken, DecodedStream, ScanSelection, StreamOptions};

pub mod view_write;

pub mod view;
pub use view::{DataViewFileSystem, ViewEntry, ViewMapping, ViewOptions};
pub use view_write::{EncodedTableFile, TableWriteOptions};

#[cfg(test)]
mod view_tests;

mod view_renderer;
pub use view_renderer::{
    register_view_renderer, ViewRenderer, ViewRendererDiscovery, ViewRendererRegistry,
    DEFAULT_VIEW_RENDERERS,
};

mod filter;
mod filter_literal;
mod filter_statistics;
pub use filter::{Comparison, FilterExpr, FilterPlan, ScanRequest};

#[cfg(test)]
mod filter_tests;

pub mod source_watch;
pub use source_watch::{
    SourcePosition, SourceWatchBatch, WatchEvent, WatchReader, WatchRequest, WatchStream,
};

mod manifest_source;
pub use manifest_source::ManifestDataSource;

#[cfg(test)]
mod source_watch_tests;

pub mod async_arrays;
pub use async_arrays::ArrayReadControl;
pub mod async_watch;
pub use async_watch::{AsyncWatchReader, AsyncWatchStream};

#[cfg(test)]
mod async_watch_tests;
