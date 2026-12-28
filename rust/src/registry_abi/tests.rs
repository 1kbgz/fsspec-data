use super::*;
#[test]
fn incompatible_handle_is_rejected() {
    let handle = Handle::default();
    assert!(unsafe { handle.retain_foreign() }.is_err());
}

use crate::{
    sink::{DataSink, DataWriter, SinkOptions, WriteMode},
    *,
};
use arrow::{
    array::{Int64Array, RecordBatch},
    datatypes::Schema,
};
use fsspec_rs::{FileSystem, MemoryFs};
use std::{
    io::{Read, Seek, SeekFrom},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

#[test]
fn source_factory_stream_and_raw_file_cross_the_c_interface() -> Result<()> {
    let fs = Arc::new(MemoryFs::new());
    fs.pipe_file("/rows.csv", b"value\n1\n2\n3\n")?;
    let drops = Arc::new(AtomicUsize::new(0));
    struct Owned {
        fs: Arc<MemoryFs>,
        drops: Arc<AtomicUsize>,
    }
    impl Drop for Owned {
        fn drop(&mut self) {
            self.drops.fetch_add(1, Ordering::SeqCst);
        }
    }
    let owned = Owned {
        fs,
        drops: drops.clone(),
    };
    let factory = dispatch::export(dispatch::Object::SourceFactory(Arc::new(
        move |_: &str, options: &FsOptions| {
            assert_eq!(options["scope"], "caller");
            let _ = &owned;
            Ok((
                Arc::new(FileDataSource::new(owned.fs.clone())) as Arc<dyn DataSource>,
                "/rows.csv".into(),
            ))
        },
    )));
    let registry = export_registry();
    let protocol = format!("fixture-{}", uuid::Uuid::new_v4());
    registry.call(
        operation::REGISTER_SOURCE,
        json!({"protocol":protocol,"replace":false}),
        Some(&factory),
        None,
        None,
    )?;
    drop(factory);
    assert_eq!(drops.load(Ordering::SeqCst), 0);
    let (source, path) = adapters::open_source(
        &registry,
        operation::OPEN_SOURCE,
        &format!("{protocol}://"),
        &[("scope".into(), "caller".into())].into(),
    )?;
    assert!(source.describe(&path)?.has(Facet::Table));
    let schema = source.schema(&path)?;
    let batches = source
        .scan_selected(
            &path,
            &ScanSelection {
                columns: Some(vec!["value".into()]),
                row_offset: 1,
            },
            StreamOptions {
                batch_size: 1,
                row_limit: Some(1),
                byte_limit: None,
            },
            CancellationToken::new(),
        )?
        .collect_batches()?;
    assert_eq!(batches.len(), 1);
    assert_eq!(batches[0].num_rows(), 1);
    assert_eq!(batches[0].schema(), schema);
    let mut raw = source.open_raw(&path)?;
    raw.seek(SeekFrom::Start(6))?;
    let mut bytes = String::new();
    raw.read_to_string(&mut bytes)?;
    assert_eq!(bytes, "1\n2\n3\n");
    // Replacing the factory drops its captures once, outside the owner lock.
    DEFAULT_SOURCES.register(
        &protocol,
        |_: &str, _: &FsOptions| Err(fsspec_rs::FsError::PermissionDenied("denied".into()).into()),
        true,
    )?;
    assert_eq!(drops.load(Ordering::SeqCst), 1);
    let error = adapters::open_source(
        &registry,
        operation::OPEN_SOURCE,
        &format!("{protocol}://"),
        &FsOptions::new(),
    )
    .err()
    .unwrap();
    assert!(
        matches!(error,InterchangeError::Operation(e) if e.kind()==ErrorKind::PermissionDenied && !e.retry_safe())
    );
    Ok(())
}

#[test]
fn sink_commit_retry_and_drop_preserve_publication() -> Result<()> {
    let fs = Arc::new(MemoryFs::new());
    let sink = RegisteredSink::new(ManifestTableSink::new(fs.clone(), "/table"), |value| {
        if value != json!({}) {
            return Err(OperationError::Detailed {
                kind: ErrorKind::Invalid,
                message: "unexpected options".into(),
                retry_safe: false,
            });
        }
        Ok(SinkOptions::default())
    });
    let handle = dispatch::export(dispatch::Object::SinkFactory(Arc::new(
        move |_: &str, _: &FsOptions| Ok(sink.clone()),
    )));
    let sink = adapters::open_sink(&handle, operation::CREATE, "fixture://", &FsOptions::new())?;
    let batch =
        RecordBatch::try_from_iter([("value", Arc::new(Int64Array::from(vec![1, 2])) as _)])?;
    let schema = Arc::new(Schema::new_with_metadata(
        batch.schema().fields().clone(),
        std::collections::HashMap::<String, String>::from([("custom".into(), "metadata".into())]),
    ));
    let batch = RecordBatch::try_new(schema.clone(), batch.columns().to_vec())?;
    let mut writer = sink.open_writer(schema.clone(), WriteMode::Create, json!({}))?;
    assert_eq!(writer.schema(), schema);
    let token = writer.recovery_token()?;
    writer.write_batch(0, "first", &batch)?;
    writer.write_batch(0, "first", &batch)?;
    assert_eq!(writer.position(), 2);
    let gap = writer.write_batch(3, "gap", &batch).unwrap_err();
    assert_eq!(gap.kind(), ErrorKind::Gap);
    let receipt = writer.commit()?;
    assert_eq!(receipt["progress"], 2);
    assert_eq!(receipt["complete"], false);
    assert_eq!(receipt["recovery"], token);
    writer.write_batch(2, "unpublished", &batch)?;
    drop(writer);
    let snapshot = manifest::ManifestReader::new(fs, "/table", manifest::ReadLimits::default())?
        .read(manifest::Selection::Latest)?;
    assert_eq!(snapshot.manifest().num_rows, 2);
    assert!(!snapshot.manifest().complete);
    Ok(())
}

#[test]
fn invalid_operation_consumes_transferred_arrow_schema() {
    let handle = export_registry();
    let mut schema = FFI_ArrowSchema::try_from(&Schema::empty()).unwrap();
    let args = b"{}";
    let mut response = Response::default();
    unsafe {
        handle.invoke.unwrap()(
            handle.data,
            999,
            args.as_ptr(),
            args.len(),
            std::ptr::null(),
            &mut schema,
            std::ptr::null_mut(),
            &mut response,
        );
    }
    assert_eq!(response.error_kind, ErrorKind::Invalid as i32);
    // from_raw replaces transferred input with an empty/released schema.
    assert!(schema.release().is_none());
}

#[test]
fn empty_column_scan_retains_rows_and_cancellation() -> Result<()> {
    struct EmptyColumns;
    impl DataSource for EmptyColumns {
        fn describe(&self, path: &str) -> Result<Node> {
            Ok(Node::new(path, [Facet::Table]))
        }
        fn scan(
            &self,
            _: &str,
            options: StreamOptions,
            cancellation: CancellationToken,
        ) -> Result<DecodedStream> {
            let schema = Arc::new(Schema::empty());
            let batch = RecordBatch::try_new_with_options(
                schema.clone(),
                vec![],
                &arrow::array::RecordBatchOptions::new().with_row_count(Some(3)),
            )?;
            DecodedStream::new(
                schema,
                Box::new(std::iter::once(Ok(batch))),
                options,
                cancellation,
            )
        }
    }
    let handle = dispatch::export(dispatch::Object::SourceFactory(Arc::new(
        |_: &str, _: &FsOptions| Ok((Arc::new(EmptyColumns) as Arc<dyn DataSource>, "rows".into())),
    )));
    let (source, path) =
        adapters::open_source(&handle, operation::CREATE, "fixture://", &FsOptions::new())?;
    let cancel = CancellationToken::new();
    let mut stream = source.scan(
        &path,
        StreamOptions {
            batch_size: 1,
            ..Default::default()
        },
        cancel.clone(),
    )?;
    let batch = stream.next().unwrap()?;
    assert_eq!(batch.num_rows(), 1);
    assert_eq!(batch.num_columns(), 0);
    cancel.cancel();
    assert!(matches!(
        stream.next(),
        Some(Err(InterchangeError::StreamCancelled))
    ));
    assert!(stream.next().is_none());
    Ok(())
}

#[test]
fn view_renderers_cross_the_c_interface_and_retain_selected_handles() -> Result<()> {
    let name = format!("text-{}", uuid::Uuid::new_v4());
    let registry = export_registry();
    let renderer = dispatch::export(dispatch::Object::ViewRenderer(Arc::new(|value: &Value| {
        Ok(value["value"].as_str().unwrap().as_bytes().to_vec())
    })));
    let args = json!({"facet":"metadata", "name":name, "replace":false});
    registry.call(
        operation::REGISTER_VIEW_RENDERER,
        args.clone(),
        Some(&renderer),
        None,
        None,
    )?;
    assert!(registry
        .call(
            operation::REGISTER_VIEW_RENDERER,
            args,
            Some(&renderer),
            None,
            None
        )
        .is_err());
    drop(renderer);
    let selected = registry.call(
        operation::GET_VIEW_RENDERER,
        json!({"facet":"metadata","name":name}),
        None,
        None,
        None,
    )?;
    let foreign = renderers::ForeignRenderer(selected.handle);
    assert_eq!(foreign.render(&json!({"value":"hello"}))?, b"hello");
    DEFAULT_VIEW_RENDERERS.register(
        "metadata",
        &name,
        |_: &Value| Ok(b"replacement".to_vec()),
        true,
    )?;
    assert_eq!(foreign.render(&json!({"value":"retained"}))?, b"retained");
    assert_eq!(
        DEFAULT_VIEW_RENDERERS
            .get("metadata", &name)?
            .unwrap()
            .render(&Value::Null)?,
        b"replacement"
    );
    let names = registry.json(operation::VIEW_RENDERERS, json!({}))?;
    assert!(names
        .as_array()
        .unwrap()
        .contains(&json!(["metadata", name])));
    assert_eq!(
        registry.json(
            operation::GET_VIEW_RENDERER,
            json!({"facet":"schema","name":name})
        )?,
        json!(false)
    );
    assert!(registry
        .json(
            operation::GET_VIEW_RENDERER,
            json!({"facet":"raw","name":name})
        )
        .is_err());
    assert!(foreign.0.json(999, json!({})).is_err());
    Ok(())
}

#[test]
fn watch_crosses_c_boundary_and_cancellation_wakes_blocked_next() -> Result<()> {
    let (_, source, _) = crate::source_watch_tests::table();
    let source: Arc<dyn DataSource> = Arc::new(source);
    let factory = dispatch::export(dispatch::Object::SourceFactory(Arc::new(
        move |_: &str, _: &FsOptions| Ok((source.clone(), "table".into())),
    )));
    let (source, path) =
        adapters::open_source(&factory, operation::CREATE, "fixture://", &FsOptions::new())?;
    assert!(source.describe(&path)?.has(Facet::Watch));
    let cancellation = CancellationToken::new();
    let mut stream = source.watch(&path, WatchRequest::default(), cancellation.clone())?;
    let first = stream.next().unwrap()?;
    assert_eq!(first.batch.num_rows(), 2);
    let before = first.position;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        assert!(stream.next().is_none());
        tx.send((stream.end_reason(), stream.position().clone()))
            .unwrap();
    });
    cancellation.cancel();
    let (reason, position) = rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
    assert_eq!(reason, Some(crate::watch::WatchEnd::Cancelled));
    assert_eq!(position, before);
    Ok(())
}

#[test]
fn foreign_watch_cancel_reaches_a_provider_already_inside_next() -> Result<()> {
    struct Waiting(std::sync::mpsc::Sender<()>, CancellationToken);
    impl WatchReader for Waiting {
        fn next(&mut self) -> Result<WatchEvent> {
            self.0.send(()).unwrap();
            futures::executor::block_on(self.1.cancelled());
            Ok(WatchEvent::End(crate::watch::WatchEnd::Cancelled))
        }
        fn close(&mut self) -> Result<()> {
            self.1.cancel();
            Ok(())
        }
    }
    struct Source(std::sync::mpsc::Sender<()>);
    impl DataSource for Source {
        fn describe(&self, path: &str) -> Result<Node> {
            Ok(Node::new(path, [Facet::Watch]))
        }
        fn watch(
            &self,
            path: &str,
            request: WatchRequest,
            cancellation: CancellationToken,
        ) -> Result<WatchStream> {
            WatchStream::new(
                Arc::new(Schema::empty()),
                Box::new(Waiting(self.0.clone(), cancellation.clone())),
                SourcePosition {
                    source: "waiting".into(),
                    path: path.into(),
                    generation: "1".into(),
                    cursor: json!(0),
                },
                request,
                cancellation,
            )
        }
    }
    let (entered, entry) = std::sync::mpsc::channel();
    let factory = dispatch::export(dispatch::Object::SourceFactory(Arc::new(
        move |_: &str, _: &FsOptions| {
            Ok((
                Arc::new(Source(entered.clone())) as Arc<dyn DataSource>,
                "rows".into(),
            ))
        },
    )));
    let (source, path) =
        adapters::open_source(&factory, operation::CREATE, "waiting://", &FsOptions::new())?;
    let cancel = CancellationToken::new();
    let mut stream = source.watch(&path, WatchRequest::default(), cancel.clone())?;
    let (finished, done) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        assert!(stream.next().is_none());
        finished.send(stream.end_reason()).unwrap();
    });
    entry
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    cancel.cancel();
    assert_eq!(
        done.recv_timeout(std::time::Duration::from_secs(5))
            .unwrap(),
        Some(crate::watch::WatchEnd::Cancelled)
    );
    Ok(())
}

#[test]
fn async_array_drain_waits_for_blocking_provider() -> Result<()> {
    use operation::*;
    use std::{
        sync::{mpsc, Mutex},
        time::Duration,
    };
    struct Blocking {
        started: mpsc::Sender<()>,
        release: Mutex<mpsc::Receiver<()>>,
    }
    impl DataSource for Blocking {
        fn describe(&self, path: &str) -> Result<Node> {
            Ok(Node::new(path, [Facet::Array]))
        }
        fn read_array(
            &self,
            _: &str,
            _: &ArraySelection,
            _: ArrayReadOptions,
        ) -> Result<ArrayBlock> {
            self.started.send(()).unwrap();
            self.release
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            ArrayBlock::new(
                ArrayInfo {
                    dimensions: vec![],
                    shape: vec![],
                    dtype: ArrayDType::Int64,
                    chunk_shape: None,
                    coordinates: Default::default(),
                },
                Arc::new(Int64Array::from(vec![1])),
            )
        }
    }
    let (started, entered) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let source = dispatch::export(dispatch::Object::Source(Arc::new(Blocking {
        started,
        release: Mutex::new(gate),
    })));
    let op = source
        .call(
            READ_ARRAY_ASYNC,
            json!({"path":"a","selection":{},"options":{}}),
            None,
            None,
            None,
        )?
        .handle;
    entered.recv_timeout(Duration::from_secs(5)).unwrap();
    op.json(ASYNC_CANCEL, Value::Null)?;
    let drain = op.call(ASYNC_DRAIN, Value::Null, None, None, None)?.handle;
    assert_eq!(op.json(ASYNC_STATE, Value::Null)?["quiescent"], false);
    release.send(()).unwrap();
    futures::executor::block_on(asynchronous::wait(&drain))?;
    let result = op.call(ASYNC_TAKE, Value::Null, None, None, None);
    assert!(
        matches!(result, Err(InterchangeError::Operation(e)) if e.kind()==ErrorKind::Cancelled)
    );
    Ok(())
}
#[test]
fn connection_schema_discovery_uses_the_selected_factory() -> Result<()> {
    struct Metadata;
    impl DataSourceFactory for Metadata {
        fn open(&self, _: &str, _: &FsOptions) -> Result<OpenedSource> {
            panic!("metadata lookup must not open the source")
        }
        fn storage_options_schema(&self) -> Option<&str> {
            Some(r#"{"type":"object","properties":{"token":{"type":"string","writeOnly":true}}}"#)
        }
    }
    impl DataSinkFactory for Metadata {
        fn open(&self, _: &str, _: &FsOptions) -> Result<RegisteredSink> {
            panic!("metadata lookup must not open the sink")
        }
        fn storage_options_schema(&self) -> Option<&str> {
            Some(r#"{"type":"object","properties":{"layout":{"type":"object"}}}"#)
        }
    }
    let sources = DataSourceRegistry::new();
    sources.set_discovery(Arc::new(|_| Ok(())));
    sources.register("custom", Metadata, false)?;
    assert!(sources
        .storage_options_schema("CUSTOM")?
        .unwrap()
        .contains("writeOnly"));
    assert!(sources.storage_options_schema("missing")?.is_none());
    sources.register(
        "custom",
        |_: &str, _: &FsOptions| -> Result<OpenedSource> { unreachable!() },
        true,
    )?;
    assert!(sources.storage_options_schema("custom")?.is_none());
    let sinks = DataSinkRegistry::new();
    sinks.register("custom", Metadata, false)?;
    assert!(sinks
        .storage_options_schema("custom")?
        .unwrap()
        .contains("layout"));
    assert!(sinks.storage_options_schema("file")?.is_none());
    Ok(())
}
