use arrow::array::{Int64Array, RecordBatch};
use fsspec_data::{
    registry_abi::{install_shared_registry, Handle},
    sink::WriteMode,
    *,
};
use fsspec_rs::{FileSystem, FsOptions, MemoryFs};
use std::{
    ffi::{c_char, CStr},
    sync::Arc,
};

struct OptionsFixture;

impl DataSourceFactory for OptionsFixture {
    fn open(&self, _: &str, _: &FsOptions) -> Result<OpenedSource> {
        panic!("metadata lookup must not open the source")
    }
    fn storage_options_schema(&self) -> Option<&str> {
        Some(r#"{"type":"object","properties":{"token":{"type":"string","writeOnly":true}}}"#)
    }
}

impl DataSinkFactory for OptionsFixture {
    fn open(&self, _: &str, _: &FsOptions) -> Result<RegisteredSink> {
        panic!("metadata lookup must not open the sink")
    }
    fn storage_options_schema(&self) -> Option<&str> {
        Some(r#"{"type":"object","properties":{"layout":{"type":"object"}}}"#)
    }
}

#[no_mangle]
pub unsafe extern "C" fn fixture_storage_options(registry: *const Handle) -> i32 {
    // No schema query is supported by a legacy owner, even after registration.
    let result = (|| {
        install_shared_registry(&*registry)?;
        register_source("options-fixture", OptionsFixture, false)?;
        register_sink("options-fixture", OptionsFixture, false)?;
        Ok::<_, InterchangeError>(
            registry_abi::storage_options_schema("source", "options-fixture")?.is_none()
                && registry_abi::storage_options_schema("sink", "options-fixture")?.is_none(),
        )
    })();
    match result {
        Ok(true) => 0,
        Ok(false) => 1,
        Err(error) => {
            eprintln!("{error}");
            -1
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn fixture_register(registry: *const Handle) -> i32 {
    let result = (|| {
        assert!(DEFAULT_SOURCES.protocols().is_empty());
        install_shared_registry(&*registry)?;
        register_codec(FixtureCodec, false)?;
        register_source("options-fixture", OptionsFixture, false)?;
        register_sink("options-fixture", OptionsFixture, false)?;
        register_source(
            "watch-fixture",
            |_: &str, _: &FsOptions| {
                let fs = Arc::new(MemoryFs::new());
                let batch = RecordBatch::try_from_iter([(
                    "value",
                    Arc::new(Int64Array::from(vec![1, 2, 3])) as arrow::array::ArrayRef,
                )])?;
                let mut writer = sink::FileDataSink::open(
                    fs.clone(),
                    "/table",
                    WriteMode::Create,
                    batch.schema(),
                    sink::SinkOptions::default(),
                )?;
                writer.write_batch(0, "rows", &batch)?;
                writer.finish()?;
                let reader =
                    manifest::ManifestReader::new(fs, "/table", manifest::ReadLimits::default())?;
                Ok((
                    Arc::new(ManifestDataSource::new(reader, "fixture", "rows")?)
                        as Arc<dyn DataSource>,
                    "rows".into(),
                ))
            },
            false,
        )?;
        register_source(
            "async-fixture",
            |_: &str, _: &FsOptions| {
                Ok((Arc::new(AsyncFixture) as Arc<dyn DataSource>, "rows".into()))
            },
            false,
        )?;
        register_source(
            "zarr-fixture",
            |_: &str, _: &FsOptions| {
                let fs = Arc::new(MemoryFs::new());
                fs.pipe_file("/zarr.json", br#"{"zarr_format":3,"node_type":"array","shape":[2,3],"data_type":"int64","chunk_grid":{"name":"regular","configuration":{"chunk_shape":[2,3]}},"chunk_key_encoding":{"name":"default","configuration":{"separator":"/"}},"fill_value":0,"codecs":[{"name":"bytes","configuration":{"endian":"little"}}],"dimension_names":["x","y"],"attributes":{}}"#)?;
                fs.pipe_file(
                    "/c/0/0",
                    &[1i64, 2, 3, 4, 5, 6]
                        .iter()
                        .flat_map(|n| n.to_le_bytes())
                        .collect::<Vec<_>>(),
                )?;
                Ok((
                    Arc::new(ZarrDataSource::new(Arc::new(FileDataSource::new(fs)), "/")?)
                        as Arc<dyn DataSource>,
                    "".into(),
                ))
            },
            false,
        )?;
        register_extensions()?;
        register_view_renderer(
            "metadata",
            "rust-text",
            |value: &serde_json::Value| Ok(format!("size={}", value["size"]).into_bytes()),
            false,
        )?;
        register_source(
            "rust-fixture",
            |_: &str, _: &FsOptions| {
                let fs = Arc::new(MemoryFs::new());
                fs.pipe_file("/rows.csv", b"value\n1\n2\n")?;
                Ok((
                    Arc::new(FileDataSource::new(fs)) as Arc<dyn DataSource>,
                    "/rows.csv".into(),
                ))
            },
            false,
        )?;
        assert!(DEFAULT_SOURCES.protocols().is_empty());
        Ok::<_, InterchangeError>(())
    })();
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{e}");
            -1
        }
    }
}
#[no_mangle]
pub unsafe extern "C" fn fixture_scan(url: *const c_char, options: *const c_char) -> i64 {
    let result = (|| {
        let options: FsOptions = serde_json::from_str(CStr::from_ptr(options).to_str().unwrap())?;
        let (source, path) = open_source(CStr::from_ptr(url).to_str().unwrap(), &options)?;
        let mut stream = source.scan(&path, StreamOptions::default(), CancellationToken::new())?;
        stream.try_fold(0i64, |n, b| {
            Ok::<_, InterchangeError>(n + b?.num_rows() as i64)
        })
    })();
    match result {
        Ok(n) => n,
        Err(e) => {
            eprintln!("{e}");
            -1
        }
    }
}
#[no_mangle]
pub unsafe extern "C" fn fixture_write(url: *const c_char, options: *const c_char) -> i64 {
    let result = (|| {
        let options: FsOptions = serde_json::from_str(CStr::from_ptr(options).to_str().unwrap())?;
        let sink = open_sink(CStr::from_ptr(url).to_str().unwrap(), &options)?;
        let batch =
            RecordBatch::try_from_iter([("value", Arc::new(Int64Array::from(vec![11, 22])) as _)])?;
        let mut writer =
            sink.open_writer(batch.schema(), WriteMode::Create, serde_json::json!({}))?;
        writer.write_batch(0, "fixture", &batch)?;
        writer.write_batch(0, "fixture", &batch)?;
        let receipt = writer.commit()?;
        assert_eq!(receipt["progress"], 2);
        Ok::<_, InterchangeError>(writer.position() as i64)
    })();
    match result {
        Ok(n) => n,
        Err(e) => {
            eprintln!("{e}");
            -1
        }
    }
}
#[no_mangle]
pub unsafe extern "C" fn fixture_render_csv(
    url: *const c_char,
    options: *const c_char,
    output: *mut u8,
    capacity: usize,
) -> i64 {
    let result = (|| {
        let options: FsOptions = serde_json::from_str(CStr::from_ptr(options).to_str().unwrap())?;
        let (source, path) = open_source(CStr::from_ptr(url).to_str().unwrap(), &options)?;
        let mut options = ViewOptions::default();
        options.mapping.insert("table".into(), vec!["csv".into()]);
        let view = DataViewFileSystem::new(source, "", options)?;
        let bytes = view.cat_file(&format!("{path}.csv"), None, None)?;
        if bytes.len() > capacity {
            return Err(InterchangeError::Io(std::io::Error::other(
                "output too small",
            )));
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), output, bytes.len());
        Ok::<_, InterchangeError>(bytes.len() as i64)
    })();
    match result {
        Ok(n) => n,
        Err(e) => {
            eprintln!("{e}");
            -1
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn fixture_replace(protocol: *const c_char) -> i32 {
    let result = register_source(
        CStr::from_ptr(protocol).to_str().unwrap(),
        |_: &str, _: &FsOptions| {
            let fs = Arc::new(MemoryFs::new());
            fs.pipe_file("/rows.csv", b"value\n99\n")?;
            Ok((
                Arc::new(FileDataSource::new(fs)) as Arc<dyn DataSource>,
                "/rows.csv".into(),
            ))
        },
        true,
    );
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{e}");
            -1
        }
    }
}

struct FixtureCodec;
impl Codec for FixtureCodec {
    fn format(&self) -> DataFormat {
        DataFormat::new("rust-arrow").unwrap()
    }
    fn capabilities(&self) -> CodecCapabilities {
        ArrowIpcCodec.capabilities()
    }
    fn start_owned_writer(
        &self,
        schema: arrow::datatypes::SchemaRef,
        output: Box<dyn std::io::Write + Send>,
    ) -> Result<Box<dyn CodecWriter>> {
        ArrowIpcCodec.start_owned_writer(schema, output)
    }
    fn decode_stream(
        &self,
        data: Vec<u8>,
        schema: Option<arrow::datatypes::SchemaRef>,
        options: StreamOptions,
        cancel: CancellationToken,
    ) -> Result<DecodedStream> {
        ArrowIpcCodec.decode_stream(data, schema, options, cancel)
    }
    fn decode_reader(
        &self,
        reader: Box<dyn CodecReader>,
        schema: Option<arrow::datatypes::SchemaRef>,
        options: StreamOptions,
        cancel: CancellationToken,
    ) -> Result<DecodedStream> {
        ArrowIpcCodec.decode_reader(reader, schema, options, cancel)
    }
}
#[no_mangle]
pub unsafe extern "C" fn fixture_codec_view(
    name: *const c_char,
    input: *const u8,
    len: usize,
    output: *mut u8,
    capacity: usize,
) -> i64 {
    let result = (|| {
        let name = CStr::from_ptr(name).to_str().unwrap();
        let fs = Arc::new(MemoryFs::new());
        fs.pipe_file(
            &format!("rows.{name}"),
            std::slice::from_raw_parts(input, len),
        )?;
        let source = Arc::new(FileDataSource::new(fs));
        let mut options = ViewOptions::default();
        options.mapping.insert("table".into(), vec![name.into()]);
        options.provided_schema = Some(source.schema(&format!("rows.{name}"))?);
        let view = DataViewFileSystem::new(source, "", options)?;
        let bytes = view.cat_file(&format!("rows.{name}"), None, None)?;
        if bytes.len() > capacity {
            return Err(InterchangeError::Io(std::io::Error::other(
                "output too small",
            )));
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), output, bytes.len());
        Ok::<_, InterchangeError>(bytes.len() as i64)
    })();
    match result {
        Ok(n) => n,
        Err(e) => {
            eprintln!("{e}");
            -1
        }
    }
}

struct FixtureConverter;
impl Converter for FixtureConverter {
    fn source_type(&self) -> &str {
        "rust-resource"
    }
    fn target_type(&self) -> &str {
        "text"
    }
    fn convert(
        &self,
        source: &ConversionEndpoint,
        target: &ConversionEndpoint,
        options: &std::collections::HashMap<String, String>,
    ) -> Result<()> {
        std::fs::write(
            &target.url,
            format!(
                "{}:{}:{}",
                source.options["scope"], target.options["scope"], options["mode"]
            ),
        )?;
        Ok(())
    }
}
fn register_extensions() -> Result<()> {
    DEFAULT_SCHEMA_RESOLVERS.register_format(
        SchemaFormat::parse("rust-schema")?,
        Arc::new(|bytes| {
            Ok(Arc::new(arrow::datatypes::Schema::new(vec![
                arrow::datatypes::Field::new(
                    std::str::from_utf8(bytes).unwrap(),
                    arrow::datatypes::DataType::Int64,
                    true,
                ),
            ])))
        }),
        false,
    )?;
    DEFAULT_SCHEMA_RESOLVERS.register_provider_shared(
        "rust-catalog",
        Arc::new(|reference: &SchemaReference| {
            assert_eq!(reference.options["scope"], "schema-reader");
            Ok(SchemaDocument {
                data: b"native".to_vec(),
                format: SchemaFormat::parse("rust-schema")?,
                provenance: SchemaProvenance {
                    source: reference.url.clone(),
                    format: "rust-schema".into(),
                    provider: "rust-catalog".into(),
                    identifier: Some("123".into()),
                    version: Some("7".into()),
                },
            })
        }),
        false,
    )?;
    DEFAULT_CONVERTERS.register(FixtureConverter, false)?;
    Ok(())
}
#[no_mangle]
pub unsafe extern "C" fn fixture_schema(url: *const c_char) -> i64 {
    let result = DEFAULT_SCHEMA_RESOLVERS.resolve(
        &SchemaReference::new(CStr::from_ptr(url).to_str().unwrap())
            .with_option("scope", "schema-reader"),
    );
    match result {
        Ok(schema) => schema.schema.fields().len() as i64,
        Err(e) => {
            eprintln!("{e}");
            -1
        }
    }
}
#[no_mangle]
pub unsafe extern "C" fn fixture_convert(source: *const c_char, target: *const c_char) -> i32 {
    let result = DEFAULT_CONVERTERS.convert(
        CStr::from_ptr(source).to_str().unwrap(),
        CStr::from_ptr(target).to_str().unwrap(),
        &ConversionEndpoint::new("input").with_option("scope", "reader"),
        &ConversionEndpoint::new("output").with_option("scope", "writer"),
        &[("mode".into(), "safe".into())].into(),
    );
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{e}");
            -1
        }
    }
}
#[no_mangle]
pub unsafe extern "C" fn fixture_configured_csv() -> i32 {
    let result = (|| {
        let codec = DEFAULT_REGISTRY.get_with_options(
            "csv",
            &[("delimiter".into(), serde_json::json!("|"))].into(),
        )?;
        assert_eq!(codec.encoding().options["delimiter"], "|");
        let batch = RecordBatch::try_from_iter([
            ("a", Arc::new(Int64Array::from(vec![1])) as _),
            ("b", Arc::new(Int64Array::from(vec![2])) as _),
        ])?;
        assert_eq!(codec.encode(batch.schema(), &[batch])?, b"a|b\n1|2\n");
        Ok::<_, InterchangeError>(())
    })();
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{e}");
            -1
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn fixture_renderer_view(
    name: *const c_char,
    output: *mut u8,
    capacity: usize,
) -> i64 {
    let result = (|| {
        let name = CStr::from_ptr(name).to_str().unwrap();
        let fs = Arc::new(MemoryFs::new());
        fs.pipe_file("notes.txt", b"hello")?;
        let mut options = ViewOptions::default();
        options.mapping.insert("metadata".into(), vec![name.into()]);
        let view = DataViewFileSystem::from_filesystem(fs, "", options)?;
        assert!(DEFAULT_VIEW_RENDERERS
            .names()?
            .contains(&("metadata".into(), name.into())));
        let bytes = view.cat_file(&format!("notes.txt.metadata.{name}"), None, None)?;
        if bytes.len() > capacity {
            return Err(InterchangeError::Io(std::io::Error::other(
                "output too small",
            )));
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), output, bytes.len());
        Ok::<_, InterchangeError>(bytes.len() as i64)
    })();
    match result {
        Ok(n) => n,
        Err(e) => {
            eprintln!("{e}");
            -1
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn fixture_scan_request(url: *const c_char, request: *const c_char) -> i64 {
    let result = (|| {
        let request: fsspec_data::ScanRequest =
            serde_json::from_str(CStr::from_ptr(request).to_str().unwrap())?;
        let (source, path) = open_source(CStr::from_ptr(url).to_str().unwrap(), &FsOptions::new())?;
        let stream = source.scan_request(
            &path,
            &request,
            StreamOptions {
                row_limit: Some(1),
                ..Default::default()
            },
            CancellationToken::new(),
        )?;
        let mut sum = 0;
        for batch in stream {
            let batch = batch?;
            sum += batch
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .unwrap()
                .iter()
                .flatten()
                .sum::<i64>();
        }
        Ok::<_, InterchangeError>(sum)
    })();
    result.unwrap_or_else(|error| {
        eprintln!("{error}");
        -1
    })
}

struct AsyncFixture;
impl DataSource for AsyncFixture {
    fn describe(&self, path: &str) -> Result<Node> {
        Ok(Node::new(path, [Facet::Table]))
    }
    fn scan_async(
        self: Arc<Self>,
        path: String,
        request: ScanRequest,
        options: SourceScanOptions,
        cancellation: CancellationToken,
    ) -> futures::future::BoxFuture<'static, Result<AsyncSourceStream>> {
        Box::pin(async move {
            futures_timer::Delay::new(std::time::Duration::from_millis(5)).await;
            let batch = RecordBatch::try_from_iter([(
                "value",
                Arc::new(Int64Array::from(vec![1, 2, 3])) as _,
            )])?;
            let source = DecodedStream::new(
                batch.schema(),
                Box::new(vec![Ok(batch)].into_iter()),
                StreamOptions::default(),
                cancellation.clone(),
            )?;
            let source = request.apply(source, options.stream, cancellation.clone())?;
            AsyncSourceStream::new(
                source.schema.clone(),
                Box::new(AsyncFixtureReader(source, path == "error")),
                options,
                cancellation,
            )
        })
    }
}
struct AsyncFixtureReader(DecodedStream, bool);
impl AsyncBatchReader for AsyncFixtureReader {
    fn next(&mut self) -> futures::future::BoxFuture<'_, Result<Option<RecordBatch>>> {
        Box::pin(async move {
            futures_timer::Delay::new(std::time::Duration::from_millis(5)).await;
            if self.1 {
                return Err(fsspec_rs::OperationError::Detailed {
                    kind: fsspec_rs::ErrorKind::Unavailable,
                    message: "fixture unavailable".into(),
                    retry_safe: true,
                }
                .into());
            }
            self.0.next().transpose()
        })
    }
    fn close(&mut self) -> futures::future::BoxFuture<'_, Result<()>> {
        Box::pin(async { Ok(()) })
    }
}
#[no_mangle]
pub unsafe extern "C" fn fixture_scan_async(url: *const c_char) -> i64 {
    let result = (|| {
        let (source, path) = open_source(CStr::from_ptr(url).to_str().unwrap(), &FsOptions::new())?;
        futures::executor::block_on(async move {
            let mut stream = source
                .scan_async(
                    path,
                    ScanRequest::default(),
                    SourceScanOptions::default(),
                    CancellationToken::new(),
                )
                .await?;
            let mut rows = 0;
            while let Some(batch) = stream.next().await? {
                rows += batch.num_rows() as i64;
            }
            stream.close().await?;
            Ok::<_, InterchangeError>(rows)
        })
    })();
    match result {
        Ok(rows) => rows,
        Err(e) => {
            eprintln!("{e}");
            -1
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn fixture_array(url: *const c_char) -> i64 {
    let result = (|| {
        let (source, path) =
            open_source(CStr::from_ptr(url).to_str().unwrap(), &FsOptions::default())?;
        let info = source.array_info(&path)?;
        assert_eq!(info.dimensions, vec!["x", "y"]);
        let selection = [("x".into(), AxisSelection::Indices { indices: vec![1] })].into();
        let block = source.read_array(&path, &selection, ArrayReadOptions::default())?;
        Ok::<_, InterchangeError>(
            block
                .values()
                .as_any()
                .downcast_ref::<Int64Array>()
                .unwrap()
                .values()
                .iter()
                .sum(),
        )
    })();
    result.unwrap_or_else(|e| {
        eprintln!("{e}");
        -1
    })
}

#[no_mangle]
pub unsafe extern "C" fn fixture_watch(url: *const c_char) -> i64 {
    let result = (|| -> Result<i64> {
        let (source, path) = open_source(CStr::from_ptr(url).to_str().unwrap(), &FsOptions::new())?;
        let mut stream = source.watch(
            &path,
            WatchRequest {
                batch_size: 1,
                idle_timeout_ms: Some(500),
                ..WatchRequest::default()
            },
            CancellationToken::new(),
        )?;
        let mut rows = 0;
        for item in stream.by_ref() {
            rows += item?.batch.num_rows() as i64;
        }
        assert!(stream.end_reason().is_some());
        Ok(rows)
    })();
    result.unwrap_or_else(|e| {
        eprintln!("{e}");
        -1
    })
}

#[no_mangle]
pub unsafe extern "C" fn fixture_watch_async(url: *const c_char) -> i64 {
    let result = futures::executor::block_on(async {
        let (source, path) = open_source(CStr::from_ptr(url).to_str().unwrap(), &FsOptions::new())?;
        let mut stream = AsyncWatchStream::open(
            source,
            path,
            WatchRequest {
                batch_size: 1,
                idle_timeout_ms: Some(500),
                ..Default::default()
            },
            None,
            CancellationToken::new(),
        )
        .await?;
        let mut rows = 0;
        let result = async {
            while let Some(item) = stream.next().await? {
                rows += item.batch.num_rows() as i64;
            }
            assert!(stream.end_reason().is_some());
            Ok::<_, InterchangeError>(rows)
        }
        .await;
        stream.close().await?;
        result
    });
    result.unwrap_or_else(|e| {
        eprintln!("{e}");
        -1
    })
}

#[no_mangle]
pub unsafe extern "C" fn fixture_array_async(url: *const c_char) -> i64 {
    let result = futures::executor::block_on(async {
        let (source, path) =
            open_source(CStr::from_ptr(url).to_str().unwrap(), &FsOptions::default())?;
        let selection = [("x".into(), AxisSelection::Indices { indices: vec![1] })].into();
        let block = source
            .read_array_async(
                path,
                selection,
                ArrayReadOptions::default(),
                Default::default(),
            )
            .await?;
        Ok::<_, InterchangeError>(
            block
                .values()
                .as_any()
                .downcast_ref::<Int64Array>()
                .unwrap()
                .values()
                .iter()
                .sum(),
        )
    });
    result.unwrap_or_else(|e| {
        eprintln!("{e}");
        -1
    })
}

#[no_mangle]
pub unsafe extern "C" fn fixture_copy_watch(
    source_url: *const c_char,
    sink_url: *const c_char,
) -> i64 {
    let result = (|| -> Result<i64> {
        let options = FsOptions::default();
        let (source, path) = open_source(CStr::from_ptr(source_url).to_str().unwrap(), &options)?;
        let sink = open_sink(CStr::from_ptr(sink_url).to_str().unwrap(), &options)?;
        let stream = source.watch(&path, WatchRequest::default(), CancellationToken::new())?;
        let mut writer = sink.open_writer(
            stream.schema.clone(),
            WriteMode::Append,
            serde_json::json!({}),
        )?;
        for item in stream {
            let position = writer.position();
            writer.write_batch(position, &position.to_string(), &item?.batch)?;
        }
        writer.finish()?;
        Ok(writer.position() as i64)
    })();
    result.unwrap_or_else(|e| {
        eprintln!("{e}");
        -1
    })
}

#[no_mangle]
pub unsafe extern "C" fn fixture_scan_metadata(
    url: *const c_char,
    key: *const c_char,
    value: *const c_char,
) -> i64 {
    let result = (|| -> Result<i64> {
        let (source, path) = open_source(CStr::from_ptr(url).to_str().unwrap(), &FsOptions::new())?;
        let key = CStr::from_ptr(key).to_str().unwrap();
        let value = CStr::from_ptr(value).to_str().unwrap();
        let matches = |schema: &arrow::datatypes::Schema| {
            schema.metadata().get(key).map(String::as_str) == Some(value)
        };
        let stream = source.scan(&path, StreamOptions::default(), CancellationToken::new())?;
        if !matches(source.schema(&path)?.as_ref()) || !matches(&stream.schema) {
            return Ok(-1);
        }
        let mut rows = 0;
        for batch in stream {
            let batch = batch?;
            if !matches(&batch.schema()) {
                return Ok(-1);
            }
            rows += batch.num_rows() as i64;
        }
        Ok(rows)
    })();
    result.unwrap_or_else(|e| {
        eprintln!("{e}");
        -1
    })
}
