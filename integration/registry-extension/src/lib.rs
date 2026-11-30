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

#[no_mangle]
pub unsafe extern "C" fn fixture_register(registry: *const Handle) -> i32 {
    let result = (|| {
        assert!(DEFAULT_SOURCES.protocols().is_empty());
        install_shared_registry(&*registry)?;
        register_codec(FixtureCodec, false)?;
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
