use std::{collections::BTreeMap, sync::Arc};

use arrow::{
    array::{Int64Array, RecordBatch},
    datatypes::SchemaRef,
};
use fsspec_data::{
    manifest::{ManifestReader, ReadLimits, Selection, Snapshot},
    sink::{SinkOptions, WriteMode},
    CancellationToken, DataSink, DataSource, DecodedStream, Facet, ManifestTableSink, Node, Result,
    SinkBinding, SinkDataSource, StreamOptions, WritableDataSource,
};
use fsspec_rs::MemoryFs;

struct DailyTables {
    fs: Arc<MemoryFs>,
}
impl DailyTables {
    fn snapshot(&self, path: &str) -> Result<Arc<Snapshot>> {
        Ok(Arc::new(
            ManifestReader::new(self.fs.clone(), path, ReadLimits::default())?
                .read(Selection::Latest)?,
        ))
    }
}
impl DataSource for DailyTables {
    fn describe(&self, path: &str) -> Result<Node> {
        self.snapshot(path)?;
        Ok(Node::new(path, [Facet::Table]))
    }
    fn schema(&self, path: &str) -> Result<SchemaRef> {
        Ok(Arc::new(self.snapshot(path)?.manifest().schema.clone()))
    }
    fn scan(
        &self,
        path: &str,
        options: StreamOptions,
        cancellation: CancellationToken,
    ) -> Result<DecodedStream> {
        self.snapshot(path)?
            .scan(Default::default(), options, cancellation)
    }
}
impl WritableDataSource for DailyTables {
    type Sink = ManifestTableSink;
    fn sink(&self, path: &str) -> Result<Arc<Self::Sink>> {
        Ok(Arc::new(ManifestTableSink::new(self.fs.clone(), path)))
    }
}
fn batch(value: i64) -> RecordBatch {
    RecordBatch::try_from_iter([("value", Arc::new(Int64Array::from(vec![value])) as _)]).unwrap()
}

#[test]
fn new_date_sinks_can_be_created_without_retaining_them_in_the_source() -> Result<()> {
    let fs = Arc::new(MemoryFs::new());
    let source = DailyTables { fs: fs.clone() };
    assert!(source.describe("2026-11-29").is_err());
    assert!(source.describe("2026-11-30").is_err());
    let first = source.sink("2026-11-29")?;
    let second = source.sink("2026-11-30")?;
    drop(source);

    for (sink, value) in [(first, 29), (second, 30)] {
        let batch = batch(value);
        let mut writer =
            sink.open_writer(batch.schema(), WriteMode::Create, SinkOptions::default())?;
        drop(sink);
        writer.write_batch(0, "first", &batch)?;
        writer.commit()?;
    }
    let reader = DailyTables { fs };
    for (path, value) in [("2026-11-29", 29), ("2026-11-30", 30)] {
        let batches = reader
            .scan(path, StreamOptions::default(), CancellationToken::new())?
            .collect_batches()?;
        assert_eq!(batches, vec![batch(value)]);
        assert!(!reader.snapshot(path)?.manifest().complete);
    }
    Ok(())
}

#[test]
fn bound_sink_handles_are_shared_and_outlive_the_source() -> Result<()> {
    let fs = Arc::new(MemoryFs::new());
    let source = SinkDataSource::new(
        Arc::new(DailyTables { fs: fs.clone() }),
        BTreeMap::from([(
            "2026-11-29".into(),
            SinkBinding::new(
                ManifestTableSink::new(fs.clone(), "2026-11-29"),
                [WriteMode::Create],
            )?,
        )]),
    );
    let sink = source.sink("2026-11-29")?;
    assert!(Arc::ptr_eq(&sink, &source.sink("2026-11-29")?));
    drop(source);
    let batch = batch(29);
    let mut writer = sink.open_writer(batch.schema(), WriteMode::Create, SinkOptions::default())?;
    writer.write_batch(0, "first", &batch)?;
    assert_eq!(writer.commit()?.progress, 1);
    assert!(sink
        .open_writer(batch.schema(), WriteMode::Replace, SinkOptions::default())
        .is_err());
    Ok(())
}
