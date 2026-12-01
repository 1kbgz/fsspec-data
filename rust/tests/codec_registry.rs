use arrow::{
    array::{Int64Array, RecordBatch},
    datatypes::SchemaRef,
};
use fsspec_data::*;
use fsspec_rs::{FileSystem, MemoryFs};
use std::{
    io::{Cursor, Write},
    sync::Arc,
};

struct CustomArrow {
    name: &'static str,
    suffix: &'static str,
}
impl Codec for CustomArrow {
    fn format(&self) -> DataFormat {
        DataFormat::new(self.name).unwrap()
    }
    fn capabilities(&self) -> CodecCapabilities {
        ArrowIpcCodec.capabilities()
    }
    fn descriptor(&self) -> CodecDescriptor {
        CodecDescriptor {
            name: self.name.into(),
            suffixes: vec![self.suffix.into()],
            media_type: "application/x-custom-arrow".into(),
            capabilities: self.capabilities(),
        }
    }
    fn start_owned_writer(
        &self,
        schema: SchemaRef,
        output: Box<dyn Write + Send>,
    ) -> Result<Box<dyn CodecWriter>> {
        ArrowIpcCodec.start_owned_writer(schema, output)
    }
    fn decode_stream(
        &self,
        data: Vec<u8>,
        schema: Option<SchemaRef>,
        options: StreamOptions,
        cancel: CancellationToken,
    ) -> Result<DecodedStream> {
        self.decode_reader(Box::new(Cursor::new(data)), schema, options, cancel)
    }
    fn decode_reader(
        &self,
        reader: Box<dyn CodecReader>,
        schema: Option<SchemaRef>,
        options: StreamOptions,
        cancel: CancellationToken,
    ) -> Result<DecodedStream> {
        ArrowIpcCodec.decode_reader(reader, schema, options, cancel)
    }
}
#[test]
fn normalized_names_suffix_conflicts_and_replacement() -> Result<()> {
    let registry = CodecRegistry::with_builtins();
    registry.register(
        CustomArrow {
            name: "custom",
            suffix: "custom.gz",
        },
        false,
    )?;
    assert_eq!(registry.get(" CUSTOM ")?.format().as_str(), "custom");
    assert_eq!(
        registry.from_path("/a.DATA.CUSTOM.GZ")?.unwrap().as_str(),
        "custom"
    );
    assert!(registry
        .register(
            CustomArrow {
                name: "other",
                suffix: "custom.gz"
            },
            false
        )
        .is_err());
    assert!(registry
        .register(
            CustomArrow {
                name: "custom",
                suffix: "new"
            },
            false
        )
        .is_err());
    registry.register(
        CustomArrow {
            name: "custom",
            suffix: "new",
        },
        true,
    )?;
    assert!(registry.from_path("a.custom.gz")?.is_none());
    assert_eq!(registry.from_path("a.new")?.unwrap().as_str(), "custom");
    assert!(CodecRegistry::new().get("custom").is_err());
    assert!(DataFormat::new("../bad").is_err());
    assert!(registry
        .register(
            CustomArrow {
                name: "bad",
                suffix: "../bad"
            },
            false
        )
        .is_err());
    Ok(())
}
#[test]
fn discovery_runs_without_registry_lock_and_explicit_entries_win() -> Result<()> {
    let registry = Arc::new(CodecRegistry::with_builtins());
    let weak = Arc::downgrade(&registry);
    registry.set_discovery(Arc::new(move |name| {
        let registry = weak.upgrade().unwrap();
        registry.register(
            CustomArrow {
                name: "discovered",
                suffix: "disc",
            },
            false,
        )?;
        assert_eq!(name, "discovered");
        Ok(())
    }));
    assert_eq!(registry.descriptors()?.len(), 8);
    registry.get("discovered")?;
    // A second lookup does not invoke discovery or encounter a duplicate.
    registry.get("discovered")?;
    Ok(())
}
#[test]
fn custom_codec_reads_and_writes_native_views() -> Result<()> {
    register_codec(
        CustomArrow {
            name: "native-custom",
            suffix: "native-custom",
        },
        false,
    )?;
    let batch =
        RecordBatch::try_from_iter([("value", Arc::new(Int64Array::from(vec![1, 2])) as _)])?;
    let fs = Arc::new(MemoryFs::new());
    fs.pipe_file(
        "rows.native-custom",
        &DEFAULT_REGISTRY
            .get("native-custom")?
            .encode(batch.schema(), std::slice::from_ref(&batch))?,
    )?;
    let source = Arc::new(FileDataSource::new(fs.clone()));
    assert_eq!(source.schema("rows.native-custom")?, batch.schema());
    let rows = source
        .scan_selected(
            "rows.native-custom",
            &ScanSelection {
                row_offset: 1,
                columns: Some(vec!["value".into()]),
            },
            StreamOptions::default(),
            CancellationToken::new(),
        )?
        .collect_batches()?;
    assert_eq!(rows, vec![batch.slice(1, 1)]);
    let sink = ManifestTableSink::new(fs.clone(), "table");
    use fsspec_data::sink::WriteMode;
    let writer = sink.open_writer(batch.schema(), WriteMode::Create, Default::default())?;
    let mut output = EncodedTableFile::new(
        writer,
        DataFormat::new("native-custom")?,
        TableWriteOptions::default(),
    )?;
    output.write_all(
        &DEFAULT_REGISTRY
            .get("native-custom")?
            .encode(batch.schema(), &[batch])?,
    )?;
    output.publish()?;
    let mut options = ViewOptions::default();
    options
        .mapping
        .insert("table".into(), vec!["native-custom".into()]);
    let view = DataViewFileSystem::new(source, "", options)?;
    let encoded = view.cat_file("rows.native-custom", None, None)?;
    assert_eq!(
        DEFAULT_REGISTRY
            .get("native-custom")?
            .decode(&encoded, None)?
            .batches[0]
            .num_rows(),
        2
    );
    Ok(())
}
