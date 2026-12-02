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

fn filtered(batch: RecordBatch, expression: serde_json::Value) -> crate::Result<Vec<RecordBatch>> {
    let stream = crate::DecodedStream::new(
        batch.schema(),
        Box::new(vec![Ok(batch)].into_iter()),
        StreamOptions::default(),
        CancellationToken::new(),
    )?;
    let request: ScanRequest = serde_json::from_value(json!({"filter":expression}))?;
    request
        .apply(stream, StreamOptions::default(), CancellationToken::new())?
        .collect_batches()
}

#[test]
fn scalar_filters_preserve_null_and_float_semantics() {
    use arrow::array::{ArrayRef, BooleanArray, Float64Array, UInt64Array};
    let cases: Vec<(ArrayRef, serde_json::Value, Vec<usize>)> = vec![
        (
            Arc::new(BooleanArray::from(vec![Some(false), Some(true), None])),
            json!(true),
            vec![1, 1, 1, 2, 0, 1],
        ),
        (
            Arc::new(UInt64Array::from(vec![Some(0), Some(u64::MAX), None])),
            json!(u64::MAX),
            vec![1, 1, 1, 2, 0, 1],
        ),
        (
            Arc::new(StringArray::from(vec![Some("a"), Some("z"), None])),
            json!("z"),
            vec![1, 1, 1, 2, 0, 1],
        ),
        (
            Arc::new(Float64Array::from(vec![
                Some(-0.0),
                Some(0.0),
                Some(f64::NAN),
                Some(1.0),
                None,
            ])),
            json!(0),
            vec![2, 2, 0, 2, 1, 3],
        ),
    ];
    for (array, value, counts) in cases {
        let batch = RecordBatch::try_from_iter(vec![("x", array)]).unwrap();
        for (op, count) in ["eq", "ne", "lt", "le", "gt", "ge"].into_iter().zip(counts) {
            let result = filtered(
                batch.clone(),
                json!({"op":"compare", "column":"x", "comparison":op, "value":value}),
            )
            .unwrap();
            assert_eq!(
                result.iter().map(|b| b.num_rows()).sum::<usize>(),
                count,
                "{op} {value}"
            );
        }
    }
}

#[test]
fn junction_membership_and_null_filters() {
    let (_, batch) = data(true);
    for (expression, count) in [
        (json!({"op":"is_null","column":"n"}), 2),
        (json!({"op":"is_not_null","column":"n"}), 7),
        (json!({"op":"in","column":"n","values":[1,20]}), 2),
        (json!({"op":"in","column":"n","values":[]}), 0),
        (json!({"op":"and","filters":[]}), 9),
        (json!({"op":"or","filters":[]}), 0),
        (
            json!({"op":"or","filters":[{"op":"is_null","column":"n"},{"op":"in","column":"n","values":[1]}]}),
            3,
        ),
        (
            json!({"op":"and","filters":[{"op":"is_not_null","column":"n"},{"op":"in","column":"n","values":[1]}]}),
            1,
        ),
    ] {
        let batches = filtered(batch.clone(), expression).unwrap();
        assert_eq!(batches.iter().map(|b| b.num_rows()).sum::<usize>(), count);
    }
}

#[test]
fn scalar_validation_rejects_coercion_overflow_and_unsupported_types() {
    use arrow::datatypes::{DataType, Field, Schema};
    for (dtype, value) in [
        (DataType::Boolean, json!(1)),
        (DataType::Int64, json!(true)),
        (DataType::UInt64, json!(-1)),
        (DataType::Float64, json!(9_007_199_254_740_993u64)),
        (DataType::Float64, json!("1")),
        (DataType::Utf8, json!(1)),
        (DataType::Date32, json!(1)),
        (DataType::Int8, json!(128)),
        (DataType::UInt8, json!(256)),
    ] {
        let schema = Schema::new(vec![Field::new("x", dtype, true)]);
        let request: ScanRequest = serde_json::from_value(
            json!({"filter":{"op":"compare","column":"x","comparison":"eq","value":value}}),
        )
        .unwrap();
        assert!(request.validate(&schema).is_err(), "{schema:?} {value}");
    }
    let ambiguous = Schema::new(vec![
        Field::new("x", DataType::Int64, true),
        Field::new("x", DataType::Int64, true),
    ]);
    let request = ScanRequest {
        columns: Some(vec!["x".into()]),
        ..Default::default()
    };
    assert!(matches!(
        request.validate(&ambiguous),
        Err(crate::InterchangeError::AmbiguousField(_))
    ));
}

#[test]
fn partition_only_splits_conjunctions() {
    use crate::FilterExpr;
    let accepted: FilterExpr =
        serde_json::from_value(json!({"op":"is_null","column":"n"})).unwrap();
    let residual: FilterExpr =
        serde_json::from_value(json!({"op":"in","column":"n","values":[1]})).unwrap();
    let or = FilterExpr::Or {
        filters: vec![accepted.clone(), residual.clone()],
    };
    let expression = FilterExpr::And {
        filters: vec![
            accepted.clone(),
            FilterExpr::And {
                filters: vec![residual.clone(), or.clone()],
            },
        ],
    };
    let plan = expression.partition(&|f| matches!(f, FilterExpr::IsNull { .. }));
    assert_eq!(plan.accepted, Some(accepted));
    assert_eq!(
        plan.residual,
        Some(FilterExpr::And {
            filters: vec![residual, or.clone()]
        })
    );
    assert_eq!(or.partition(&|_| false).residual, Some(or));
    assert_eq!(expression.partition(&|_| true).accepted, Some(expression));
    let empty = FilterExpr::And { filters: vec![] };
    assert_eq!(empty.partition(&|_| false).residual, Some(empty));
}

#[test]
fn partitioned_execution_matches_complete_filter() {
    use crate::FilterExpr;
    let (_, batch) = data(true);
    let expression: FilterExpr = serde_json::from_value(json!({"op":"and","filters":[
        {"op":"compare","column":"n","comparison":"ge","value":10},
        {"op":"or","filters":[{"op":"in","column":"n","values":[10,21]},{"op":"is_null","column":"n"}]}
    ]})).unwrap();
    let plan = expression.partition(&|f| matches!(f, FilterExpr::Compare { .. }));
    let expected = filtered(batch.clone(), serde_json::to_value(expression).unwrap()).unwrap();
    let accepted = filtered(batch, serde_json::to_value(plan.accepted.unwrap()).unwrap()).unwrap();
    let actual = filtered(
        accepted[0].clone(),
        serde_json::to_value(plan.residual.unwrap()).unwrap(),
    )
    .unwrap();
    assert_eq!(actual, expected);
}

#[test]
fn typed_statistics_pruning_agrees_with_row_filtering() {
    use arrow::array::{ArrayRef, BooleanArray, Float64Array, Int32Array, UInt32Array};
    let arrays: Vec<(ArrayRef, serde_json::Value)> = vec![
        (
            Arc::new(BooleanArray::from(vec![
                None,
                None,
                Some(false),
                Some(false),
                Some(true),
                Some(true),
            ])),
            json!(true),
        ),
        (
            Arc::new(Int32Array::from(vec![
                None,
                None,
                Some(1),
                Some(2),
                Some(10),
                Some(11),
            ])),
            json!(10),
        ),
        (
            Arc::new(StringArray::from(vec![
                None,
                None,
                Some("a"),
                Some("b"),
                Some("y"),
                Some("z"),
            ])),
            json!("y"),
        ),
        (
            Arc::new(UInt32Array::from(vec![
                None,
                None,
                Some(0),
                Some(1),
                Some(u32::MAX),
                Some(u32::MAX),
            ])),
            json!(u32::MAX),
        ),
        (
            Arc::new(Float64Array::from(vec![
                None,
                None,
                Some(-0.0),
                Some(0.0),
                Some(f64::NAN),
                Some(1.0),
            ])),
            json!(0),
        ),
    ];
    for (array, value) in arrays {
        let batch = RecordBatch::try_from_iter(vec![("x", array)]).unwrap();
        let mut bytes = Vec::new();
        let properties = WriterProperties::builder()
            .set_max_row_group_row_count(Some(2))
            .build();
        let mut writer =
            ArrowWriter::try_new(&mut bytes, batch.schema(), Some(properties)).unwrap();
        writer.write(&batch).unwrap();
        writer.close().unwrap();
        let expressions = [
            json!({"op":"is_null","column":"x"}),
            json!({"op":"is_not_null","column":"x"}),
            json!({"op":"in","column":"x","values":[value]}),
            json!({"op":"and","filters":[{"op":"is_not_null","column":"x"},{"op":"compare","column":"x","comparison":"eq","value":value}]}),
            json!({"op":"or","filters":[{"op":"is_null","column":"x"},{"op":"compare","column":"x","comparison":"ne","value":value}]}),
        ];
        for expression in expressions {
            let expected = filtered(batch.clone(), expression.clone())
                .unwrap()
                .iter()
                .map(|b| b.num_rows())
                .sum::<usize>();
            let request: ScanRequest =
                serde_json::from_value(json!({"filter":expression})).unwrap();
            let result = ParquetCodec
                .decode_reader_request(
                    Box::new(Cursor::new(bytes.clone())),
                    None,
                    &request,
                    StreamOptions::default(),
                    CancellationToken::new(),
                )
                .unwrap()
                .collect_batches()
                .unwrap();
            assert_eq!(result.iter().map(|b| b.num_rows()).sum::<usize>(), expected);
        }
    }
}

#[test]
fn scan_rejects_schema_changes_and_preserves_source_errors() {
    let (_, batch) = data(true);
    let other = RecordBatch::try_from_iter(vec![(
        "other",
        Arc::new(Int64Array::from(vec![1])) as arrow::array::ArrayRef,
    )])
    .unwrap();
    for item in [
        Ok(other),
        Err(crate::InterchangeError::InvalidFilter(
            "source failed".into(),
        )),
    ] {
        let stream = crate::DecodedStream::new(
            batch.schema(),
            Box::new(vec![item].into_iter()),
            StreamOptions::default(),
            CancellationToken::new(),
        )
        .unwrap();
        assert!(ScanRequest::default()
            .apply(stream, StreamOptions::default(), CancellationToken::new())
            .unwrap()
            .collect_batches()
            .is_err());
    }
}

#[test]
fn generic_and_sink_bound_sources_filter_before_limits() {
    use crate::{DataSource, DecodedStream, Facet, Node, Result, SinkDataSource};
    struct Records(RecordBatch);
    impl DataSource for Records {
        fn describe(&self, path: &str) -> Result<Node> {
            Ok(Node::new(path, [Facet::Table]))
        }
        fn schema(&self, _: &str) -> Result<arrow::datatypes::SchemaRef> {
            Ok(self.0.schema())
        }
        fn scan(
            &self,
            _: &str,
            options: StreamOptions,
            cancellation: CancellationToken,
        ) -> Result<DecodedStream> {
            assert_eq!(options.row_limit, None);
            assert_eq!(options.byte_limit, None);
            DecodedStream::new(
                self.0.schema(),
                Box::new(vec![Ok(self.0.clone())].into_iter()),
                options,
                cancellation,
            )
        }
    }
    let source = SinkDataSource::<crate::sink::ManifestTableSink>::new(
        Arc::new(Records(data(true).1)),
        Default::default(),
    );
    let request = request(json!({"op":"compare","column":"n","comparison":"ge","value":10}));
    let batches = source
        .scan_request(
            "rows",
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
    assert_eq!(batches[0].num_rows(), 1);
    assert_eq!(batches[0].num_columns(), 2);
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
