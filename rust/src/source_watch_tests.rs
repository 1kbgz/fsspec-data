use crate::{
    manifest::{ManifestReader, ReadLimits},
    sink::{FileDataSink, SinkOptions, WriteMode},
    watch::WatchEnd,
    *,
};
use arrow::array::{Int64Array, RecordBatch};
use fsspec_rs::MemoryFs;
use std::sync::Arc;

pub(crate) fn table() -> (Arc<MemoryFs>, ManifestDataSource, FileDataSink) {
    let fs = Arc::new(MemoryFs::new());
    let batch = batch(&[1, 2]);
    let mut writer = FileDataSink::open(
        fs.clone(),
        "/table",
        WriteMode::Create,
        batch.schema(),
        SinkOptions::default(),
    )
    .unwrap();
    writer.write_batch(0, "first", &batch).unwrap();
    writer.commit().unwrap();
    let source = ManifestDataSource::new(
        ManifestReader::new(fs.clone(), "/table", ReadLimits::default()).unwrap(),
        "fixture",
        "table",
    )
    .unwrap();
    (fs, source, writer)
}
pub(crate) fn batch(values: &[i64]) -> RecordBatch {
    RecordBatch::try_from_iter([(
        "value",
        Arc::new(Int64Array::from(values.to_vec())) as arrow::array::ArrayRef,
    )])
    .unwrap()
}
#[test]
fn resume_across_appends_and_completion_without_duplicates() {
    let (_, source, mut writer) = table();
    assert!(source.describe("table").unwrap().has(Facet::Watch));
    let request = WatchRequest {
        batch_size: 1,
        ..WatchRequest::default()
    };
    let mut watch = source
        .watch("table", request.clone(), CancellationToken::new())
        .unwrap();
    let first = watch.next().unwrap().unwrap();
    watch.close().unwrap();
    writer.write_batch(2, "second", &batch(&[3])).unwrap();
    writer.finish().unwrap();
    let start = serde_json::from_str(&serde_json::to_string(&first.position).unwrap()).unwrap();
    let mut resumed = source
        .watch(
            "table",
            WatchRequest {
                start: Some(start),
                ..request
            },
            CancellationToken::new(),
        )
        .unwrap();
    let rows = resumed
        .by_ref()
        .map(|b| {
            b.unwrap()
                .batch
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .unwrap()
                .value(0)
        })
        .collect::<Vec<_>>();
    assert_eq!(rows, [2, 3]);
    assert_eq!(resumed.end_reason(), Some(WatchEnd::Complete));
}
#[test]
fn replacement_idle_cancel_and_cross_source_resume() {
    let (fs, source, _) = table();
    let mut watch = source
        .watch("table", WatchRequest::default(), CancellationToken::new())
        .unwrap();
    let checkpoint = watch.next().unwrap().unwrap().position;
    for field in 0..4 {
        let mut bad = checkpoint.clone();
        match field {
            0 => bad.source = "other".into(),
            1 => bad.path = "other".into(),
            2 => bad.generation = "100".into(),
            _ => bad.cursor["progress"] = 100.into(),
        }
        assert!(source
            .watch(
                "table",
                WatchRequest {
                    start: Some(bad),
                    ..WatchRequest::default()
                },
                CancellationToken::new()
            )
            .is_err());
    }
    let mut idle = source
        .watch(
            "table",
            WatchRequest {
                start: Some(checkpoint.clone()),
                idle_timeout_ms: Some(0),
                ..WatchRequest::default()
            },
            CancellationToken::new(),
        )
        .unwrap();
    assert!(idle.next().is_none());
    assert_eq!(idle.end_reason(), Some(WatchEnd::IdleTimeout));
    let cancel = CancellationToken::new();
    let mut cancelled = source
        .watch("table", WatchRequest::default(), cancel.clone())
        .unwrap();
    cancel.cancel();
    assert!(cancelled.next().is_none());
    assert_eq!(cancelled.end_reason(), Some(WatchEnd::Cancelled));
    let mut replacement = FileDataSink::open(
        fs,
        "/table",
        WriteMode::Replace,
        batch(&[4]).schema(),
        SinkOptions::default(),
    )
    .unwrap();
    replacement
        .write_batch(0, "replacement", &batch(&[4]))
        .unwrap();
    replacement.commit().unwrap();
    assert!(watch.next().is_none());
    assert_eq!(watch.end_reason(), Some(WatchEnd::Replaced));
    assert_eq!(watch.position(), &checkpoint);
}
#[test]
fn oversized_batch_does_not_advance_position() {
    let (_, source, _) = table();
    let mut watch = source
        .watch(
            "table",
            WatchRequest {
                max_batch_bytes: 1,
                ..WatchRequest::default()
            },
            CancellationToken::new(),
        )
        .unwrap();
    let before = watch.position().clone();
    assert!(watch.next().unwrap().is_err());
    assert_eq!(watch.position(), &before);
    assert!(watch.next().is_none());
}
