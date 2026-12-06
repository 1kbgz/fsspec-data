use super::*;
use crate::registry_abi::{dispatch, scans};
use arrow::array::{Decimal128Array, Int64Array, StringArray};
use fsspec_rs::{FileSystem, MemoryFs};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Mutex,
};

type Calls = Arc<Mutex<Vec<Value>>>;
struct Source {
    inner: FileDataSource,
    calls: Calls,
    drops: Arc<AtomicUsize>,
    fail: bool,
}
struct Batches {
    stream: DecodedStream,
    drops: Arc<AtomicUsize>,
}
impl Iterator for Batches {
    type Item = Result<RecordBatch>;
    fn next(&mut self) -> Option<Self::Item> {
        self.stream.next()
    }
}
impl Drop for Batches {
    fn drop(&mut self) {
        self.drops.fetch_add(1, Ordering::SeqCst);
    }
}
impl DataSource for Source {
    fn describe(&self, path: &str) -> Result<Node> {
        self.inner.describe(path)
    }
    fn schema(&self, path: &str) -> Result<SchemaRef> {
        self.inner.schema(path)
    }
    fn scan_selected(
        &self,
        path: &str,
        selection: &ScanSelection,
        options: StreamOptions,
        cancel: CancellationToken,
    ) -> Result<DecodedStream> {
        self.calls.lock().unwrap().push(json!({"mode":"selected","columns":selection.columns,"offset":selection.row_offset,"row_limit":options.row_limit,"byte_limit":options.byte_limit}));
        self.inner.scan_selected(path, selection, options, cancel)
    }
    fn scan_request(
        &self,
        path: &str,
        request: &ScanRequest,
        options: StreamOptions,
        cancel: CancellationToken,
    ) -> Result<DecodedStream> {
        self.calls.lock().unwrap().push(json!({"mode":"request","request":request,"row_limit":options.row_limit,"byte_limit":options.byte_limit}));
        if self.fail {
            return Err(OperationError::Detailed {
                kind: ErrorKind::Unavailable,
                message: "provider failed".into(),
                retry_safe: true,
            }
            .into());
        }
        let stream = self
            .inner
            .scan_request(path, request, options, cancel.clone())?;
        DecodedStream::new(
            stream.schema.clone(),
            Box::new(Batches {
                stream,
                drops: self.drops.clone(),
            }),
            options,
            cancel,
        )
    }
}
fn source(capabilities: Value, fail: bool) -> (ForeignSource, Calls, Arc<AtomicUsize>) {
    let batch = RecordBatch::try_from_iter(vec![
        ("n", Arc::new(Int64Array::from(vec![0, 1, 2, 3, 4])) as _),
        (
            "d",
            Arc::new(
                Decimal128Array::from(vec![100, 100, 200, 300, 400])
                    .with_precision_and_scale(10, 2)
                    .unwrap(),
            ) as _,
        ),
        (
            "label",
            Arc::new(StringArray::from(vec!["a", "b", "c", "d", "e"])) as _,
        ),
    ])
    .unwrap();
    let mut bytes = Vec::new();
    let mut writer =
        parquet::arrow::ArrowWriter::try_new(&mut bytes, batch.schema(), None).unwrap();
    writer.write(&batch).unwrap();
    writer.close().unwrap();
    let fs = Arc::new(MemoryFs::new());
    fs.pipe_file("rows.parquet", &bytes).unwrap();
    let calls = Calls::default();
    let drops = Arc::new(AtomicUsize::new(0));
    let handle = dispatch::export(dispatch::Object::Source(Arc::new(Source {
        inner: FileDataSource::new(fs),
        calls: calls.clone(),
        drops: drops.clone(),
        fail,
    })));
    (
        ForeignSource {
            watching: false,
            async_watching: false,
            arrays: false,
            async_arrays: false,
            asynchronous: false,
            handle,
            capabilities: scans::Capabilities::parse(capabilities).unwrap(),
        },
        calls,
        drops,
    )
}
fn request(op: &str) -> ScanRequest {
    serde_json::from_value(json!({"columns":["label","label"],"row_offset":1,"filter":{"op":op,"filters":[
        {"op":"compare","column":"n","comparison":"ge","value":1},
        {"op":"compare","column":"d","comparison":"ge","value":{"type":"decimal","value":"2.00"}}
    ]}})).unwrap()
}
fn options() -> StreamOptions {
    StreamOptions {
        batch_size: 1,
        row_limit: Some(1),
        byte_limit: Some(1024),
    }
}

#[test]
fn full_and_partial_forwarding_apply_offset_and_limits_once() {
    for literal_types in [vec!["decimal"], vec![]] {
        let (source, calls, drops) =
            source(json!({"version":1,"literal_types":literal_types}), false);
        let stream = source
            .scan_request(
                "rows.parquet",
                &request("and"),
                options(),
                CancellationToken::new(),
            )
            .unwrap();
        let output = stream.collect_batches().unwrap();
        assert_eq!(output.len(), 1);
        assert_eq!(output[0].num_columns(), 2);
        for column in output[0].columns() {
            assert_eq!(
                column
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .unwrap()
                    .value(0),
                "d"
            );
        }
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["mode"], "request");
        if literal_types.is_empty() {
            assert_eq!(calls[0]["request"]["columns"], json!(["label", "d"]));
            assert_eq!(calls[0]["request"]["row_offset"], 0);
            assert_eq!(calls[0]["request"]["filter"]["column"], "n");
            assert!(calls[0]["row_limit"].is_null());
            assert!(calls[0]["byte_limit"].is_null());
        } else {
            assert_eq!(
                calls[0]["request"],
                serde_json::to_value(request("and")).unwrap()
            );
            assert_eq!(calls[0]["row_limit"], 1);
            assert_eq!(calls[0]["byte_limit"], 1024);
        }
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }
}

#[test]
fn legacy_unknown_versions_and_unsupported_disjunctions_filter_locally() {
    for (capabilities, op, expected) in [
        (Value::Null, "and", "d"),
        (
            json!({"version":2,"literal_types":"future format"}),
            "and",
            "d",
        ),
        (json!({"version":1}), "or", "c"),
    ] {
        let (source, calls, _) = source(capabilities, false);
        let output = source
            .scan_request(
                "rows.parquet",
                &request(op),
                options(),
                CancellationToken::new(),
            )
            .unwrap()
            .collect_batches()
            .unwrap();
        assert_eq!(
            output[0]
                .column(0)
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap()
                .value(0),
            expected
        );
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["mode"], "selected");
        assert_eq!(calls[0]["offset"], 0);
        assert!(calls[0]["row_limit"].is_null());
        assert!(calls[0]["byte_limit"].is_null());
    }
    for bad in [
        json!({}),
        json!({"version":"1"}),
        json!({"version":1,"literal_types":false}),
    ] {
        assert!(scans::Capabilities::parse(bad).is_err());
    }
}

#[test]
fn forwarding_preserves_errors_cancellation_and_empty_projections() {
    let caps = json!({"version":1,"literal_types":["decimal"]});
    let (failing, calls, _) = source(caps.clone(), true);
    let result = failing.scan_request(
        "rows.parquet",
        &request("and"),
        options(),
        CancellationToken::new(),
    );
    match result {
        Err(InterchangeError::Operation(error)) => {
            assert_eq!(error.kind(), ErrorKind::Unavailable);
            assert!(error.retry_safe());
        }
        _ => panic!("expected provider error"),
    }
    assert_eq!(calls.lock().unwrap().len(), 1);
    let (source, calls, drops) = source(caps, false);
    let cancel = CancellationToken::new();
    cancel.cancel();
    assert!(matches!(
        source.scan_request("rows.parquet", &request("and"), options(), cancel),
        Err(InterchangeError::StreamCancelled)
    ));
    assert!(calls.lock().unwrap().is_empty());
    let cancel = CancellationToken::new();
    let mut req = request("and");
    req.columns = Some(vec![]);
    let mut stream = source
        .scan_request(
            "rows.parquet",
            &req,
            StreamOptions {
                row_limit: None,
                ..options()
            },
            cancel.clone(),
        )
        .unwrap();
    let batch = stream.next().unwrap().unwrap();
    assert_eq!((batch.num_rows(), batch.num_columns()), (1, 0));
    cancel.cancel();
    assert!(matches!(
        stream.next(),
        Some(Err(InterchangeError::StreamCancelled))
    ));
    drop(stream);
    assert_eq!(drops.load(Ordering::SeqCst), 1);
    let mut req = request("and");
    req.filter = Some(serde_json::from_value(json!({"op":"is_null","column":"missing"})).unwrap());
    assert!(source
        .scan_request(
            "rows.parquet",
            &req,
            StreamOptions {
                row_limit: Some(0),
                ..options()
            },
            CancellationToken::new()
        )
        .is_err());
    assert_eq!(calls.lock().unwrap().len(), 1);
}

#[test]
fn unfiltered_requests_and_output_budgets_cross_the_bridge() {
    let (source, _, _) = source(json!({"version":1,"literal_types":["decimal"]}), false);
    let req = ScanRequest {
        filter: None,
        ..request("and")
    };
    let output = source
        .scan_request("rows.parquet", &req, options(), CancellationToken::new())
        .unwrap()
        .collect_batches()
        .unwrap();
    assert_eq!(
        output[0]
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap()
            .value(0),
        "b"
    );
    assert!(source
        .scan_request(
            "rows.parquet",
            &request("and"),
            StreamOptions {
                byte_limit: Some(1),
                ..options()
            },
            CancellationToken::new()
        )
        .unwrap()
        .collect_batches()
        .is_err());
    let source = Arc::new(source) as Arc<dyn DataSource>;
    let factory = dispatch::export(dispatch::Object::SourceFactory(Arc::new(
        move |_: &str, _: &FsOptions| Ok((source.clone(), "rows.parquet".into())),
    )));
    let (source, path) = open_source(&factory, CREATE, "fixture://", &FsOptions::new()).unwrap();
    assert_eq!(
        source
            .scan_request(&path, &request("and"), options(), CancellationToken::new())
            .unwrap()
            .collect_batches()
            .unwrap()[0]
            .num_rows(),
        1
    );
}

#[test]
fn cancelling_before_import_releases_the_foreign_stream() {
    let (source, _, drops) = source(json!({"version":1,"literal_types":["decimal"]}), false);
    let response = source
        .handle
        .call(
            SCAN_REQUEST,
            json!({
                "path":"rows.parquet", "request":request("and"), "batch_size":1,
                "row_limit":null, "byte_limit":null
            }),
            None,
            None,
            None,
        )
        .unwrap();
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    assert!(matches!(
        scans::stream(response, options(), cancellation),
        Err(InterchangeError::StreamCancelled)
    ));
    assert_eq!(drops.load(Ordering::SeqCst), 1);
}

#[test]
fn async_imported_sources_preserve_requests_and_legacy_fallback() {
    futures::executor::block_on(async {
        for asynchronous in [false, true] {
            let (mut source, _, drops) =
                source(json!({"version":1,"literal_types":["decimal"]}), false);
            source.asynchronous = asynchronous;
            let mut stream = Arc::new(source)
                .scan_async(
                    "rows.parquet".into(),
                    request("and"),
                    SourceScanOptions {
                        stream: options(),
                        ..Default::default()
                    },
                    CancellationToken::new(),
                )
                .await
                .unwrap();
            let batch = stream.next().await.unwrap().unwrap();
            assert_eq!(batch.num_rows(), 1);
            assert_eq!(batch.num_columns(), 2);
            assert_eq!(
                batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .unwrap()
                    .value(0),
                "d"
            );
            assert!(stream.next().await.unwrap().is_none());
            stream.close().await.unwrap();
            stream.close().await.unwrap();
            assert!(drops.load(Ordering::SeqCst) > 0);
        }
        let (mut source, _, _) = source(json!({"version":1,"literal_types":["decimal"]}), true);
        source.asynchronous = true;
        let error = Arc::new(source)
            .scan_async(
                "rows.parquet".into(),
                request("and"),
                Default::default(),
                CancellationToken::new(),
            )
            .await
            .err()
            .unwrap();
        assert!(
            matches!(error, InterchangeError::Operation(ref error) if error.kind() == ErrorKind::Unavailable && error.retry_safe())
        );
    });
}

#[test]
fn array_facets_cross_the_registry_without_changing_legacy_sources() {
    struct Arrays;
    impl DataSource for Arrays {
        fn describe(&self, path: &str) -> Result<Node> {
            Ok(Node::new(path, [Facet::Array]))
        }
        fn array_info(&self, _: &str) -> Result<crate::ArrayInfo> {
            Ok(crate::ArrayInfo {
                dimensions: vec!["x".into()],
                shape: vec![3],
                dtype: crate::ArrayDType::Int64,
                coordinates: Default::default(),
                chunk_shape: Some(vec![2]),
            })
        }
        fn read_array(
            &self,
            path: &str,
            selection: &crate::ArraySelection,
            options: crate::ArrayReadOptions,
        ) -> Result<crate::ArrayBlock> {
            crate::ArrayBlock::new(
                self.array_info(path)?,
                Arc::new(Int64Array::from(vec![4, 5, 6])),
            )?
            .select(selection, options)
        }
    }
    let handle = dispatch::export(dispatch::Object::Source(Arc::new(Arrays)));
    let source = ForeignSource {
        watching: false,
        async_watching: false,
        handle,
        capabilities: None,
        asynchronous: false,
        arrays: true,
        async_arrays: false,
    };
    assert!(source.describe("a").unwrap().has(Facet::Array));
    assert_eq!(source.array_info("a").unwrap().shape, vec![3]);
    let selection = [(
        "x".into(),
        crate::AxisSelection::Indices {
            indices: vec![2, 0],
        },
    )]
    .into();
    let block = source
        .read_array("a", &selection, Default::default())
        .unwrap();
    assert_eq!(
        block
            .values()
            .as_any()
            .downcast_ref::<Int64Array>()
            .unwrap()
            .values()
            .as_ref(),
        &[6, 4]
    );
    assert!(source
        .read_array(
            "a",
            &selection,
            crate::ArrayReadOptions {
                max_elements: 1,
                ..Default::default()
            }
        )
        .is_err());
    let source = Arc::new(source);
    let adapted = futures::executor::block_on(source.clone().read_array_async(
        "a".into(),
        selection.clone(),
        Default::default(),
        Default::default(),
    ))
    .unwrap();
    assert_eq!(adapted.values(), block.values());
    let legacy = ForeignSource {
        watching: false,
        async_watching: false,
        arrays: false,
        async_arrays: false,
        ..Arc::try_unwrap(source).ok().unwrap()
    };
    assert!(matches!(
        legacy.array_info("a"),
        Err(InterchangeError::FacetNotSupported { .. })
    ));
    assert!(matches!(
        legacy.read_array("a", &selection, Default::default()),
        Err(InterchangeError::FacetNotSupported { .. })
    ));
}

#[test]
fn synchronous_watch_capability_uses_managed_async_fallback() {
    futures::executor::block_on(async {
        let (_, source, mut writer) = crate::source_watch_tests::table();
        writer.finish().unwrap();
        let source = Arc::new(ForeignSource {
            handle: dispatch::export(dispatch::Object::Source(Arc::new(source))),
            watching: true,
            async_watching: false,
            arrays: false,
            async_arrays: false,
            asynchronous: false,
            capabilities: None,
        });
        let mut stream = source
            .watch_async(
                "table".into(),
                WatchRequest::default(),
                None,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(stream.next().await.unwrap().unwrap().batch.num_rows(), 2);
        assert!(stream.next().await.unwrap().is_none());
        assert_eq!(stream.end_reason(), Some(crate::watch::WatchEnd::Complete));
        stream.close().await.unwrap();
    });
}
