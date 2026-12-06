//! Explicit, typed sink bindings for selected logical tables.
use crate::{
    sink::{DataSink, WriteMode},
    CancellationToken, CodecReader, DataSource, DecodedStream, Facet, InterchangeError, Metadata,
    Node, Result, ScanSelection, StreamOptions,
};
use arrow::datatypes::SchemaRef;
use fsspec_rs::{ErrorKind, FsError, OperationError};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

/// A configured sink and an explicit subset of its supported modes.
pub struct SinkBinding<S> {
    sink: S,
    modes: BTreeSet<WriteMode>,
}
impl<S: DataSink> SinkBinding<S> {
    pub fn new(
        sink: S,
        modes: impl IntoIterator<Item = WriteMode>,
    ) -> std::result::Result<Self, OperationError> {
        let modes: BTreeSet<_> = modes.into_iter().collect();
        if modes.is_empty() {
            return Err(OperationError::Detailed {
                kind: ErrorKind::Invalid,
                message: "a sink binding needs at least one write mode".into(),
                retry_safe: false,
            });
        }
        Ok(Self { sink, modes })
    }
    pub fn modes(&self) -> &BTreeSet<WriteMode> {
        &self.modes
    }
    pub fn inner(&self) -> &S {
        &self.sink
    }
}
impl<S: DataSink> DataSink for SinkBinding<S> {
    type Options = S::Options;
    type Writer = S::Writer;
    fn open_writer(
        &self,
        schema: SchemaRef,
        mode: WriteMode,
        options: Self::Options,
    ) -> std::result::Result<Self::Writer, OperationError> {
        if !self.modes.contains(&mode) {
            return Err(OperationError::Detailed {
                kind: ErrorKind::NotSupported,
                message: format!("sink binding does not support {mode:?}"),
                retry_safe: false,
            });
        }
        self.sink.open_writer(schema, mode, options)
    }
}

/// Optional write access without erasing backend option, writer, or receipt types.
pub trait WritableDataSource: DataSource {
    type Sink: DataSink;
    /// Resolve an owned sink for this path. Providers may construct it for a new
    /// table on demand without retaining it in a map.
    fn sink(&self, path: &str) -> Result<Arc<Self::Sink>>;
}

/// Reads retain the original source implementation, including selection pushdown.
/// Bindings use canonical node paths. Missing paths use an exact binding for creation.
pub struct SinkDataSource<S> {
    source: Arc<dyn DataSource>,
    sinks: BTreeMap<String, Arc<SinkBinding<S>>>,
}
impl<S: DataSink> SinkDataSource<S> {
    pub fn new(source: Arc<dyn DataSource>, sinks: BTreeMap<String, SinkBinding<S>>) -> Self {
        Self {
            source,
            sinks: sinks
                .into_iter()
                .map(|(path, sink)| (path, Arc::new(sink)))
                .collect(),
        }
    }
    fn node(&self, mut node: Node) -> Node {
        node.writable.remove(&Facet::Table);
        if node.has(Facet::Table) && self.sinks.contains_key(&node.path) {
            node.writable.insert(Facet::Table);
        }
        node
    }
}
impl<S: DataSink> WritableDataSource for SinkDataSource<S> {
    type Sink = SinkBinding<S>;
    fn sink(&self, path: &str) -> Result<Arc<Self::Sink>> {
        let target = match self.source.describe(path) {
            Ok(node) if node.has(Facet::Table) => node.path,
            Ok(_) => {
                return Err(InterchangeError::FacetNotSupported {
                    path: path.into(),
                    facet: "table",
                })
            }
            Err(InterchangeError::FileSystem(FsError::NotFound(_))) => path.into(),
            Err(InterchangeError::Operation(error)) if error.kind() == ErrorKind::NotFound => {
                path.into()
            }
            Err(e) => return Err(e),
        };
        self.sinks.get(&target).cloned().ok_or_else(|| {
            InterchangeError::Operation(OperationError::Detailed {
                kind: ErrorKind::NotSupported,
                message: format!("{path}: no table sink is bound"),
                retry_safe: false,
            })
        })
    }
}
impl<S: DataSink> DataSource for SinkDataSource<S> {
    fn read_array_async(
        self: std::sync::Arc<Self>,
        path: String,
        selection: crate::ArraySelection,
        options: crate::ArrayReadOptions,
        control: crate::ArrayReadControl,
    ) -> futures::future::BoxFuture<'static, Result<crate::ArrayBlock>> {
        self.source
            .clone()
            .read_array_async(path, selection, options, control)
    }

    fn array_info(&self, path: &str) -> Result<crate::ArrayInfo> {
        self.source.array_info(path)
    }
    fn read_array(
        &self,
        path: &str,
        selection: &crate::ArraySelection,
        options: crate::ArrayReadOptions,
    ) -> Result<crate::ArrayBlock> {
        self.source.read_array(path, selection, options)
    }

    fn watch_async(
        self: Arc<Self>,
        path: String,
        request: crate::WatchRequest,
        deadline: Option<std::time::Instant>,
        cancellation: CancellationToken,
    ) -> futures::future::BoxFuture<'static, Result<crate::AsyncWatchStream>> {
        self.source
            .clone()
            .watch_async(path, request, deadline, cancellation)
    }

    fn watch(
        &self,
        path: &str,
        request: crate::WatchRequest,
        cancellation: CancellationToken,
    ) -> Result<crate::WatchStream> {
        self.source.watch(path, request, cancellation)
    }
    fn describe(&self, path: &str) -> Result<Node> {
        Ok(self.node(self.source.describe(path)?))
    }
    fn children(&self, path: &str) -> Result<Vec<Node>> {
        Ok(self
            .source
            .children(path)?
            .into_iter()
            .map(|node| self.node(node))
            .collect())
    }
    fn schema(&self, path: &str) -> Result<SchemaRef> {
        self.source.schema(path)
    }
    fn scan(
        &self,
        path: &str,
        options: StreamOptions,
        cancellation: CancellationToken,
    ) -> Result<DecodedStream> {
        self.source.scan(path, options, cancellation)
    }
    fn scan_columns(
        &self,
        path: &str,
        columns: &[String],
        options: StreamOptions,
        cancellation: CancellationToken,
    ) -> Result<DecodedStream> {
        self.source
            .scan_columns(path, columns, options, cancellation)
    }
    fn scan_request(
        &self,
        path: &str,
        request: &crate::ScanRequest,
        options: StreamOptions,
        cancellation: CancellationToken,
    ) -> Result<DecodedStream> {
        self.source
            .scan_request(path, request, options, cancellation)
    }

    fn scan_selected(
        &self,
        path: &str,
        selection: &ScanSelection,
        options: StreamOptions,
        cancellation: CancellationToken,
    ) -> Result<DecodedStream> {
        self.source
            .scan_selected(path, selection, options, cancellation)
    }
    fn open_raw(&self, path: &str) -> Result<Box<dyn CodecReader>> {
        self.source.open_raw(path)
    }
    fn metadata(&self, path: &str) -> Result<Metadata> {
        self.source.metadata(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        manifest::{ManifestReader, ReadLimits, Selection},
        sink::{ManifestTableSink, SinkOptions},
    };
    use arrow::array::{ArrayRef, Int64Array, RecordBatch};
    use fsspec_rs::{FileSystem, MemoryFs};

    struct Catalog;
    impl DataSource for Catalog {
        fn describe(&self, path: &str) -> Result<Node> {
            match path {
                "" => Ok(Node::new("", [Facet::Children])),
                "orders" | "alias" => Ok(Node::new("orders", [Facet::Table])),
                "notes" => Ok(Node::new("notes", [Facet::Raw])),
                "denied" => Err(FsError::PermissionDenied(path.into()).into()),
                "typed-missing" => Err(OperationError::Detailed {
                    kind: ErrorKind::NotFound,
                    message: path.into(),
                    retry_safe: false,
                }
                .into()),
                _ => Err(FsError::NotFound(path.into()).into()),
            }
        }
        fn children(&self, _: &str) -> Result<Vec<Node>> {
            Ok(vec![self.describe("orders")?, self.describe("notes")?])
        }
        fn metadata(&self, _: &str) -> Result<Metadata> {
            Ok(Metadata::from_iter([("owner".into(), "test".into())]))
        }
        fn scan_selected(
            &self,
            path: &str,
            selection: &ScanSelection,
            options: StreamOptions,
            cancellation: CancellationToken,
        ) -> Result<DecodedStream> {
            assert_eq!(path, "orders");
            assert_eq!(selection.row_offset, 2);
            assert_eq!(options.row_limit, Some(1));
            assert!(cancellation.is_cancelled());
            Err(FsError::PermissionDenied("selection reached backend".into()).into())
        }
    }
    fn schema() -> SchemaRef {
        RecordBatch::try_from_iter([("id", Arc::new(Int64Array::from(vec![1, 2])) as ArrayRef)])
            .unwrap()
            .schema()
    }
    #[test]
    fn explicit_bindings_advertise_table_writes_and_preserve_read_errors() {
        let fs = Arc::new(MemoryFs::new());
        let binding = SinkBinding::new(
            ManifestTableSink::new(fs, "orders"),
            [WriteMode::Create, WriteMode::Append],
        )
        .unwrap();
        assert!(binding.modes().contains(&WriteMode::Append));
        let source = SinkDataSource::new(
            Arc::new(Catalog),
            BTreeMap::from([("orders".into(), binding)]),
        );
        assert_eq!(
            source.describe("alias").unwrap().writable,
            BTreeSet::from([Facet::Table])
        );
        assert!(source.children("").unwrap()[1].writable.is_empty());
        assert_eq!(
            source.sink("alias").unwrap().modes(),
            source.sink("orders").unwrap().modes()
        );
        assert!(source.sink("notes").is_err());
        assert!(source.sink("unknown").is_err());
        assert!(matches!(
            source.sink("denied"),
            Err(InterchangeError::FileSystem(FsError::PermissionDenied(_)))
        ));
        assert_eq!(source.metadata("").unwrap()["owner"], "test");
        let cancellation = CancellationToken::new();
        cancellation.cancel();
        assert!(source
            .scan_selected(
                "orders",
                &ScanSelection {
                    columns: None,
                    row_offset: 2
                },
                StreamOptions {
                    row_limit: Some(1),
                    ..Default::default()
                },
                cancellation
            )
            .is_err());
    }
    #[test]
    fn typed_sink_writes_and_recovers_receipts_without_erasure() {
        let fs = Arc::new(MemoryFs::new());
        let bindings = ["orders", "typed-missing"]
            .into_iter()
            .map(|path| {
                (
                    path.into(),
                    SinkBinding::new(
                        ManifestTableSink::new(fs.clone(), path),
                        [WriteMode::Create, WriteMode::Append],
                    )
                    .unwrap(),
                )
            })
            .collect();
        let source = SinkDataSource::new(Arc::new(Catalog), bindings);
        assert!(source.sink("typed-missing").is_ok());
        let sink = source.sink("orders").unwrap();
        assert_eq!(
            sink.open_writer(schema(), WriteMode::Replace, SinkOptions::default())
                .err()
                .unwrap()
                .kind(),
            ErrorKind::NotSupported
        );
        assert!(!fs.exists("orders").unwrap());
        let batch = RecordBatch::try_from_iter([(
            "id",
            Arc::new(Int64Array::from(vec![1, 2])) as ArrayRef,
        )])
        .unwrap();
        let mut writer = sink
            .open_writer(schema(), WriteMode::Create, SinkOptions::default())
            .unwrap();
        let token = writer.recovery_token();
        let first = writer.write_batch(0, "first", &batch).unwrap();
        let published = writer.commit().unwrap();
        assert_eq!(published.recovery, token);
        writer.close().unwrap();
        let mut writer = sink
            .open_writer(schema(), WriteMode::Append, SinkOptions::default())
            .unwrap();
        assert_eq!(writer.write_batch(0, "first", &batch).unwrap(), first);
        assert_eq!(writer.position(), 2);
        writer.write_batch(2, "second", &batch).unwrap();
        assert!(writer.finish().unwrap().complete);
        let snapshot = ManifestReader::new(fs, "orders", ReadLimits::default())
            .unwrap()
            .read(Selection::Latest)
            .unwrap();
        assert_eq!(snapshot.manifest().num_rows, 4);
    }
    #[test]
    fn empty_bindings_are_rejected_and_existing_modes_stay_typed() {
        let sink = ManifestTableSink::new(Arc::new(MemoryFs::new()), "orders");
        assert!(SinkBinding::new(sink, []).is_err());
        let sink = ManifestTableSink::new(Arc::new(MemoryFs::new()), "orders");
        let binding = SinkBinding::new(sink, [WriteMode::Create]).unwrap();
        let _: &ManifestTableSink = binding.inner();
    }
}
