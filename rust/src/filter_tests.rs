use crate::{CancellationToken, Codec, ParquetCodec, ScanRequest, StreamOptions};
use arrow::array::{Int64Array, RecordBatch, StringArray};
use bytes::Bytes;
use parquet::arrow::{arrow_reader::ParquetRecordBatchReaderBuilder, ArrowWriter};
use parquet::file::properties::{EnabledStatistics, WriterProperties};
use serde_json::json;
use std::io::Cursor;
use std::sync::{Arc, Mutex};

fn data(statistics: bool) -> (Vec<u8>, RecordBatch) {
    let batch = RecordBatch::try_from_iter(vec![
        (
            "n",
            Arc::new(Int64Array::from(vec![
                Some(0),
                Some(1),
                None,
                Some(10),
                Some(11),
                None,
                Some(20),
                Some(21),
                Some(22),
            ])) as _,
        ),
        (
            "label",
            Arc::new(StringArray::from(vec![
                "a", "b", "c", "d", "e", "f", "g", "h", "i",
            ])) as _,
        ),
    ])
    .unwrap();
    let mut bytes = Vec::new();
    let properties = WriterProperties::builder()
        .set_max_row_group_row_count(Some(3))
        .set_statistics_enabled(if statistics {
            EnabledStatistics::Chunk
        } else {
            EnabledStatistics::None
        })
        .build();
    let mut writer = ArrowWriter::try_new(&mut bytes, batch.schema(), Some(properties)).unwrap();
    writer.write(&batch).unwrap();
    writer.close().unwrap();
    (bytes, batch)
}

fn request(filter: serde_json::Value) -> ScanRequest {
    serde_json::from_value(
        json!({"filter": filter, "columns": ["label", "label"], "row_offset": 1}),
    )
    .unwrap()
}

#[test]
fn parquet_request_filters_before_offset_projection_and_limit() {
    for statistics in [false, true] {
        let (bytes, _) = data(statistics);
        let request = request(json!({"op":"compare", "column":"n", "comparison":"ge", "value":10}));
        let stream = ParquetCodec
            .decode_reader_request(
                Box::new(Cursor::new(bytes)),
                None,
                &request,
                StreamOptions {
                    batch_size: 1,
                    row_limit: Some(2),
                    byte_limit: None,
                },
                CancellationToken::new(),
            )
            .unwrap();
        let batches = stream.collect_batches().unwrap();
        let labels: Vec<_> = batches
            .iter()
            .flat_map(|b| {
                b.column(0)
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .unwrap()
                    .iter()
                    .collect::<Vec<_>>()
            })
            .collect();
        assert_eq!(labels, vec![Some("e"), Some("g")]);
        assert!(batches
            .iter()
            .all(|b| b.num_columns() == 2 && b.column(0) == b.column(1)));
    }
}

#[test]
fn range_requests_exclude_impossible_row_groups_and_unused_columns() {
    let (bytes, _) = data(true);
    let metadata = ParquetRecordBatchReaderBuilder::try_new(Bytes::from(bytes.clone()))
        .unwrap()
        .metadata()
        .clone();
    let reads = Arc::new(Mutex::new(Vec::new()));
    let recorded = reads.clone();
    let length = bytes.len() as i64;
    let request = request(json!({"op":"compare", "column":"n", "comparison":"ge", "value":20}));
    let stream = ParquetCodec
        .decode_ranges_request(
            move |ranges| {
                Ok(ranges
                    .iter()
                    .map(|r| {
                        let start = r.start.unwrap_or(0);
                        let start = if start < 0 { length + start } else { start };
                        let end = r.end.unwrap_or(length);
                        recorded.lock().unwrap().push((start as u64, end as u64));
                        bytes[start as usize..end as usize].to_vec()
                    })
                    .collect())
            },
            &request,
            StreamOptions::default(),
            CancellationToken::new(),
        )
        .unwrap();
    assert_eq!(
        stream
            .collect_batches()
            .unwrap()
            .iter()
            .map(|b| b.num_rows())
            .sum::<usize>(),
        2
    );
    let reads = reads.lock().unwrap();
    for group in &metadata.row_groups()[..2] {
        for column in group.columns() {
            let (start, len) = column.byte_range();
            assert!(
                !reads.iter().any(|(a, b)| *a < start + len && *b > start),
                "read pruned column {start}..{}: {reads:?}",
                start + len
            );
        }
    }
}

#[test]
fn statistics_never_prune_matching_rows() {
    let (bytes, batch) = data(true);
    let metadata = ParquetRecordBatchReaderBuilder::try_new(Bytes::from(bytes))
        .unwrap()
        .metadata()
        .clone();
    for op in ["eq", "ne", "lt", "le", "gt", "ge"] {
        for value in [-1, 0, 1, 9, 10, 11, 12, 20, 21, 22, 23] {
            let filter: crate::FilterExpr = serde_json::from_value(
                json!({"op":"compare", "column":"n", "comparison":op,"value":value}),
            )
            .unwrap();
            let prepared = filter.prepare(&batch.schema()).unwrap();
            for (index, group) in metadata.row_groups().iter().enumerate() {
                let part = batch.slice(index * 3, 3);
                let input = crate::DecodedStream::new(
                    part.schema(),
                    Box::new(vec![Ok(part)].into_iter()),
                    StreamOptions::default(),
                    CancellationToken::new(),
                )
                .unwrap();
                let result = ScanRequest {
                    filter: Some(filter.clone()),
                    ..Default::default()
                }
                .apply(input, StreamOptions::default(), CancellationToken::new())
                .unwrap()
                .collect_batches()
                .unwrap();
                if !result.is_empty() {
                    assert!(prepared.may_match(group), "{op} {value}, group {index}");
                }
            }
        }
    }
}

#[test]
fn request_rejects_bad_types_even_for_empty_output() {
    let (bytes, _) = data(true);
    for filter in [
        json!({"op":"compare","column":"n","comparison":"eq","value":"1"}),
        json!({"op":"is_null","column":"missing"}),
    ] {
        assert!(ParquetCodec
            .decode_reader_request(
                Box::new(Cursor::new(bytes.clone())),
                None,
                &request(filter),
                StreamOptions {
                    row_limit: Some(0),
                    ..Default::default()
                },
                CancellationToken::new()
            )
            .is_err());
    }
}

#[test]
fn native_file_sources_filter_parquet_and_other_codecs() {
    use crate::{DataSource, FileDataSource};
    use fsspec_rs::{FileSystem, MemoryFs};
    let fs = MemoryFs::new();
    fs.pipe_file("rows.parquet", &data(true).0).unwrap();
    fs.pipe_file(
        "rows.csv",
        b"n,label\n0,a\n1,b\n10,d\n11,e\n20,g\n21,h\n22,i\n",
    )
    .unwrap();
    let source = FileDataSource::new(Arc::new(fs));
    let request = request(json!({"op":"compare", "column":"n", "comparison":"ge", "value":10}));
    for path in ["rows.parquet", "rows.csv"] {
        let batches = source
            .scan_request(
                path,
                &request,
                StreamOptions {
                    row_limit: Some(1),
                    ..Default::default()
                },
                CancellationToken::new(),
            )
            .unwrap()
            .collect_batches()
            .unwrap();
        assert_eq!(batches.len(), 1);
        assert_eq!(
            batches[0]
                .column(0)
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap()
                .value(0),
            "e"
        );
    }
}
