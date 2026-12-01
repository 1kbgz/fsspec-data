use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::Arc;

use arrow::{
    array::{ArrayRef, Int64Array, RecordBatch},
    datatypes::SchemaRef,
};
use fsspec_rs::{FileSystem, FilesystemRegistry, FsError, MemoryFs, OpenMode};

use crate::{
    manifest::{ManifestReader, ReadLimits, Selection},
    sink::{SinkOptions, WriteMode},
    *,
};

fn batch(values: Vec<i64>) -> RecordBatch {
    RecordBatch::try_from_iter([("id", Arc::new(Int64Array::from(values)) as ArrayRef)]).unwrap()
}
fn encode(format: DataFormat, values: Vec<i64>) -> Vec<u8> {
    let batch = batch(values);
    let mut bytes = Vec::new();
    DEFAULT_REGISTRY
        .get(format)
        .unwrap()
        .encode_stream(batch.schema(), &mut std::iter::once(Ok(batch)), &mut bytes)
        .unwrap();
    bytes
}
fn table_options() -> ViewOptions {
    ViewOptions {
        mapping: BTreeMap::from([(
            "table".into(),
            ["csv", "jsonl", "parquet", "arrow", "avro", "json"]
                .map(Into::into)
                .to_vec(),
        )]),
        ..Default::default()
    }
}
#[test]
fn filesystem_views_render_seekable_formats_and_register_without_python() {
    let fs = Arc::new(MemoryFs::new());
    fs.pipe_file("orders.parquet", &encode(DataFormat::Parquet, vec![1, 2]))
        .unwrap();
    let view = DataViewFileSystem::from_filesystem(fs, "", table_options()).unwrap();
    let mut registry = FilesystemRegistry::empty();
    registry.register("dataview", view);
    let (view, path) = registry
        .url_to_fs("dataview://orders.csv", &Default::default())
        .unwrap();
    assert_eq!(path, "orders.csv");
    assert_eq!(view.cat_file(&path, None, None).unwrap(), b"id\n1\n2\n");
    for format in [
        DataFormat::Csv,
        DataFormat::JsonLines,
        DataFormat::Arrow,
        DataFormat::Parquet,
        DataFormat::Avro,
    ] {
        let path = format!("orders.{}", format.as_str());
        let bytes = view.cat_file(&path, None, None).unwrap();
        assert_eq!(view.info(&path).unwrap().size, bytes.len() as u64);
        let decoded = DEFAULT_REGISTRY
            .get(format)
            .unwrap()
            .decode_stream(
                bytes,
                Some(batch(vec![]).schema()),
                StreamOptions::default(),
                CancellationToken::new(),
            )
            .unwrap();
        assert_eq!(decoded.map(|b| b.unwrap().num_rows()).sum::<usize>(), 2);
    }
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(
            &view.cat_file("orders.json", None, None).unwrap()
        )
        .unwrap(),
        serde_json::json!([{"id":1},{"id":2}])
    );
    let mut file = view.open(&path, OpenMode::Read, None).unwrap();
    file.seek(SeekFrom::Start(3)).unwrap();
    let mut tail = String::new();
    file.read_to_string(&mut tail).unwrap();
    assert_eq!(tail, "1\n2\n");
}
#[test]
fn raw_bytes_pass_through_and_aliases_cannot_delete_source_data() {
    let fs = Arc::new(MemoryFs::new());
    fs.pipe_file("notes.txt", b"before").unwrap();
    fs.pipe_file("orders.csv", b"id\n1\n").unwrap();
    let view = DataViewFileSystem::from_filesystem(fs.clone(), "", ViewOptions::default()).unwrap();
    view.pipe_file("notes.txt", b"after").unwrap();
    view.pipe_file("new.txt", b"new").unwrap();
    assert_eq!(fs.cat_file("notes.txt", None, None).unwrap(), b"after");
    assert!(view.rm_file("orders.parquet").is_err());
    assert!(view.mv("orders.parquet", "notes.txt").is_err());
    assert_eq!(fs.cat_file("notes.txt", None, None).unwrap(), b"after");
    view.rm_file("new.txt").unwrap();
    assert!(!fs.exists("new.txt").unwrap());
    assert!(view.open("../escape", OpenMode::Write, None).is_err());
}
#[test]
fn native_alias_collisions_fail_and_single_object_roots_work() {
    let fs = Arc::new(MemoryFs::new());
    fs.pipe_file("orders.csv", b"id\n1\n").unwrap();
    fs.pipe_file("orders.jsonl", b"{\"id\":2}\n").unwrap();
    let view = DataViewFileSystem::from_filesystem(fs.clone(), "", table_options()).unwrap();
    assert!(view.ls("", false).is_err());
    let view = DataViewFileSystem::from_filesystem(fs, "orders.csv", table_options()).unwrap();
    assert_eq!(view.ls("", false).unwrap().len(), 6);
    assert_eq!(
        view.cat_file("orders.jsonl", None, None).unwrap(),
        b"{\"id\":1}\n"
    );
}

struct Tables {
    fs: Arc<MemoryFs>,
}
impl Tables {
    fn snapshot(&self) -> Arc<manifest::Snapshot> {
        Arc::new(
            ManifestReader::new(self.fs.clone(), "storage/orders", ReadLimits::default())
                .unwrap()
                .read(Selection::Latest)
                .unwrap(),
        )
    }
}
impl DataSource for Tables {
    fn describe(&self, path: &str) -> Result<Node> {
        match path {
            "" => Ok(Node::new("", [Facet::Children])),
            "orders" | "alias" => Ok(Node::new("orders", [Facet::Table, Facet::Metadata])),
            _ => Err(FsError::NotFound(path.into()).into()),
        }
    }
    fn children(&self, _: &str) -> Result<Vec<Node>> {
        Ok(vec![self.describe("orders")?])
    }
    fn schema(&self, _: &str) -> Result<SchemaRef> {
        Ok(Arc::new(self.snapshot().manifest().schema.clone()))
    }
    fn scan(
        &self,
        _: &str,
        options: StreamOptions,
        cancellation: CancellationToken,
    ) -> Result<DecodedStream> {
        self.snapshot()
            .scan(Default::default(), options, cancellation)
    }
    fn metadata(&self, _: &str) -> Result<Metadata> {
        Ok(self.snapshot().state())
    }
}
fn source() -> Arc<SinkDataSource<ManifestTableSink>> {
    let fs = Arc::new(MemoryFs::new());
    let sink = ManifestTableSink::new(fs.clone(), "storage/orders");
    let batch = batch(vec![1, 2]);
    let mut writer = sink
        .open_writer(batch.schema(), WriteMode::Create, SinkOptions::default())
        .unwrap();
    writer.write_batch(0, "seed", &batch).unwrap();
    writer.commit().unwrap();
    Arc::new(SinkDataSource::new(
        Arc::new(Tables { fs }),
        BTreeMap::from([(
            "orders".into(),
            SinkBinding::new(sink, [WriteMode::Append, WriteMode::Replace]).unwrap(),
        )]),
    ))
}
fn rows(source: &dyn DataSource) -> Vec<i64> {
    source
        .scan("orders", StreamOptions::default(), CancellationToken::new())
        .unwrap()
        .flat_map(|b| {
            b.unwrap()
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .unwrap()
                .values()
                .to_vec()
        })
        .collect()
}
#[test]
fn rendered_writes_commit_once_and_refresh_views_for_all_formats() {
    for format in [
        DataFormat::Csv,
        DataFormat::JsonLines,
        DataFormat::Arrow,
        DataFormat::Parquet,
        DataFormat::Avro,
    ] {
        let source = source();
        let view = DataViewFileSystem::writable(
            source.clone(),
            "",
            table_options(),
            SinkOptions::default(),
            TableWriteOptions {
                spool_max_size: 1,
                ..Default::default()
            },
        )
        .unwrap();
        let path = format!("orders.{}", format.as_str());
        let mut file = view.open(&path, OpenMode::Write, None).unwrap();
        file.write_all(&encode(format.clone(), vec![3, 4])).unwrap();
        file.flush().unwrap();
        assert_eq!(rows(source.as_ref()), [1, 2]);
        file.commit().unwrap();
        file.commit().unwrap();
        assert_eq!(rows(source.as_ref()), [3, 4]);
        assert_eq!(
            view.cat_file("orders.csv", None, None).unwrap(),
            b"id\n3\n4\n"
        );
        let mut append = view.open(&path, OpenMode::Append, None).unwrap();
        append.write_all(&encode(format.clone(), vec![5])).unwrap();
        append.commit().unwrap();
        assert_eq!(rows(source.as_ref()), [3, 4, 5]);
        let mut discarded = view.open(&path, OpenMode::Write, None).unwrap();
        discarded
            .write_all(&encode(format.clone(), vec![9]))
            .unwrap();
        drop(discarded);
        assert_eq!(rows(source.as_ref()), [3, 4, 5]);
    }
}
#[test]
fn append_retries_bind_bytes_and_position_and_resolve_unlisted_aliases() {
    let source = source();
    let view = DataViewFileSystem::writable(
        source.clone(),
        "",
        table_options(),
        SinkOptions::default(),
        TableWriteOptions {
            retry: Some((2, "retry".into())),
            ..Default::default()
        },
    )
    .unwrap();
    for _ in 0..2 {
        let mut file = view.open("alias.csv", OpenMode::Append, None).unwrap();
        file.write_all(&encode(DataFormat::Csv, vec![3, 4]))
            .unwrap();
        file.commit().unwrap();
    }
    assert_eq!(rows(source.as_ref()), [1, 2, 3, 4]);
    let mut changed = view.open("orders.csv", OpenMode::Append, None).unwrap();
    changed
        .write_all(&encode(DataFormat::Csv, vec![8, 9]))
        .unwrap();
    assert!(changed.commit().is_err());
    assert_eq!(rows(source.as_ref()), [1, 2, 3, 4]);
    assert!(view.open("orders.csv", OpenMode::Write, None).is_err());
}
#[test]
fn invalid_inputs_abort_and_limits_do_not_truncate_writes() {
    let source = source();
    let mut options = table_options();
    options.stream.row_limit = Some(1);
    let view = DataViewFileSystem::writable(
        source.clone(),
        "",
        options,
        SinkOptions::default(),
        TableWriteOptions::default(),
    )
    .unwrap();
    for (path, data) in [
        ("orders.csv", b"other\n5\n".as_slice()),
        ("orders.jsonl", b"{\"id\":5,\"extra\":9}\n".as_slice()),
        ("orders.parquet", b"bad".as_slice()),
    ] {
        let mut file = view.open(path, OpenMode::Write, None).unwrap();
        file.write_all(data).unwrap();
        assert!(file.commit().is_err());
        assert_eq!(rows(source.as_ref()), [1, 2]);
    }
    let mut file = view.open("orders.csv", OpenMode::Write, None).unwrap();
    file.write_all(&encode(DataFormat::Csv, vec![3, 4, 5]))
        .unwrap();
    file.commit().unwrap();
    assert_eq!(rows(source.as_ref()), [3, 4, 5]);
    let limited = DataViewFileSystem::writable(
        source.clone(),
        "",
        table_options(),
        SinkOptions::default(),
        TableWriteOptions {
            max_input_bytes: 3,
            ..Default::default()
        },
    )
    .unwrap();
    let mut file = limited.open("orders.csv", OpenMode::Write, None).unwrap();
    assert!(file.write_all(b"id\n5\n").is_err());
    assert!(file.commit().is_err());
    assert_eq!(rows(source.as_ref()), [3, 4, 5]);
}
#[test]
fn schema_conversion_is_read_only_and_metadata_renders() {
    let source = source();
    let mut options = ViewOptions::default();
    options.mapping.insert("table".into(), vec!["csv".into()]);
    options.provided_schema = Some(batch(vec![]).schema());
    let view = DataViewFileSystem::writable(
        source,
        "",
        options,
        SinkOptions::default(),
        TableWriteOptions::default(),
    )
    .unwrap();
    assert_eq!(
        view.cat_file("orders.csv", None, None).unwrap(),
        b"id\n1\n2\n"
    );
    assert!(view.open("orders.csv", OpenMode::Write, None).is_err());
    for path in ["orders.schema.json", "orders.metadata.json", ".json"] {
        serde_json::from_slice::<serde_json::Value>(&view.cat_file(path, None, None).unwrap())
            .unwrap();
        assert!(view.open(path, OpenMode::Write, None).is_err());
    }
}

#[test]
fn batch_limits_and_trailing_ipc_bytes_abort_before_publication() {
    let source = source();
    let view = DataViewFileSystem::writable(
        source.clone(),
        "",
        table_options(),
        SinkOptions::default(),
        TableWriteOptions {
            max_batch_bytes: 1,
            ..Default::default()
        },
    )
    .unwrap();
    let mut file = view.open("orders.csv", OpenMode::Write, None).unwrap();
    file.write_all(b"id\n5\n").unwrap();
    assert!(file.commit().is_err());
    let view = DataViewFileSystem::writable(
        source.clone(),
        "",
        table_options(),
        SinkOptions::default(),
        TableWriteOptions::default(),
    )
    .unwrap();
    let mut bytes = encode(DataFormat::Arrow, vec![5]);
    bytes.extend(b"extra");
    let mut file = view.open("orders.arrow", OpenMode::Write, None).unwrap();
    file.write_all(&bytes).unwrap();
    assert!(file.commit().is_err());
    assert_eq!(rows(source.as_ref()), [1, 2]);
}

#[test]
fn typed_handles_resolve_publication_without_resending_batches() {
    use crate::sink::RecoveryAction;
    use fsspec_rs::{ErrorKind, OperationError};
    use std::sync::Mutex;
    #[derive(Default)]
    struct Counts {
        batches: u64,
        commits: u64,
        aborted: u64,
    }
    struct Writer {
        counts: Arc<Mutex<Counts>>,
    }
    impl DataWriter for Writer {
        type BatchReceipt = ();
        type PublicationReceipt = u64;
        type RecoveryToken = &'static str;
        fn schema(&self) -> SchemaRef {
            batch(vec![]).schema()
        }
        fn progress_unit(&self) -> &str {
            "rows"
        }
        fn position(&self) -> u64 {
            0
        }
        fn recovery_token(&self) -> Self::RecoveryToken {
            "attempt-1"
        }
        fn write_batch(
            &mut self,
            _: u64,
            _: &str,
            _: &RecordBatch,
        ) -> std::result::Result<(), OperationError> {
            self.counts.lock().unwrap().batches += 1;
            Ok(())
        }
        fn flush(&mut self) -> std::result::Result<(), OperationError> {
            Ok(())
        }
        fn commit(&mut self) -> std::result::Result<u64, OperationError> {
            self.counts.lock().unwrap().commits += 1;
            Err(OperationError::Detailed {
                kind: ErrorKind::UnknownOutcome,
                message: "lost acknowledgement".into(),
                retry_safe: false,
            })
        }
        fn finish(&mut self) -> std::result::Result<u64, OperationError> {
            panic!("view writes cannot finish the table")
        }
        fn resolve(&mut self, _: RecoveryAction) -> std::result::Result<u64, OperationError> {
            Ok(7)
        }
        fn abort(&mut self) -> std::result::Result<(), OperationError> {
            self.counts.lock().unwrap().aborted += 1;
            Ok(())
        }
        fn close(&mut self) -> std::result::Result<(), OperationError> {
            Ok(())
        }
    }
    let counts = Arc::new(Mutex::new(Counts::default()));
    let mut file = EncodedTableFile::new(
        Writer {
            counts: counts.clone(),
        },
        DataFormat::Csv,
        TableWriteOptions::default(),
    )
    .unwrap();
    file.write_all(b"id\n1\n").unwrap();
    assert_eq!(file.recovery_token(), "attempt-1");
    assert!(file.publish().is_err());
    assert!(file.publish().is_err());
    assert!(file.abort().is_err());
    assert_eq!(*file.resolve(RecoveryAction::Observe).unwrap(), 7);
    assert_eq!(*file.publish().unwrap(), 7);
    drop(file);
    let counts = counts.lock().unwrap();
    assert_eq!((counts.batches, counts.commits, counts.aborted), (1, 1, 0));
}

#[test]
fn document_renderers_work_in_native_views() -> Result<()> {
    let fs = Arc::new(MemoryFs::new());
    fs.pipe_file("orders.csv", b"id\n1\n2\n")?;
    let renderers = Arc::new(ViewRendererRegistry::new());
    renderers.register(
        "metadata",
        "pretty.txt",
        |value: &serde_json::Value| Ok(format!("size={}", value["size"]).into_bytes()),
        false,
    )?;
    renderers.register(
        "schema",
        "txt",
        |value: &serde_json::Value| {
            Ok(value["fields"][0]["name"]
                .as_str()
                .unwrap()
                .as_bytes()
                .to_vec())
        },
        false,
    )?;
    renderers.register(
        "index",
        "txt",
        |value: &serde_json::Value| Ok(value[0]["name"].as_str().unwrap().as_bytes().to_vec()),
        false,
    )?;
    let view = DataViewFileSystem::from_filesystem(
        fs,
        "",
        ViewOptions {
            renderers,
            mapping: BTreeMap::from([
                ("metadata".into(), vec!["pretty.txt".into()]),
                ("schema".into(), vec!["txt".into()]),
                ("index".into(), vec!["txt".into()]),
            ]),
            ..Default::default()
        },
    )?;
    assert_eq!(
        view.cat_file("orders.metadata.pretty.txt", None, None)?,
        b"size=7"
    );
    assert_eq!(view.cat_file("orders.schema.txt", None, None)?, b"id");
    assert_eq!(view.cat_file(".txt", None, None)?, b"orders.csv");
    assert!(view
        .open("orders.metadata.pretty.txt", OpenMode::Write, None)
        .is_err());
    assert!(view.rm_file("orders.schema.txt").is_err());
    Ok(())
}
