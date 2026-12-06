use super::*;
use crate::{AxisSelection, FileDataSource};
use fsspec_rs::{FileSystem, MemoryFs};
use serde_json::json;

fn metadata(shape: &[usize], chunks: &[usize], dtype: &str, dims: &[&str]) -> Value {
    json!({"zarr_format":3,"node_type":"array","shape":shape,"data_type":dtype,
        "chunk_grid":{"name":"regular","configuration":{"chunk_shape":chunks}},
        "chunk_key_encoding":{"name":"default","configuration":{"separator":"/"}},
        "fill_value":0,"codecs":[{"name":"bytes","configuration":{"endian":"little"}}],
        "dimension_names":dims,"attributes":{"units":"test"}})
}
fn source() -> (Arc<MemoryFs>, ZarrDataSource) {
    let fs = Arc::new(MemoryFs::new());
    fs.pipe_file(
        "/z/zarr.json",
        br#"{"zarr_format":3,"node_type":"group","attributes":{}}"#,
    )
    .unwrap();
    fs.pipe_file(
        "/z/data/zarr.json",
        metadata(&[3, 4], &[2, 2], "int64", &["x", "y"])
            .to_string()
            .as_bytes(),
    )
    .unwrap();
    for (key, values) in [
        ("0/0", [0i64, 1, 4, 5]),
        ("0/1", [2, 3, 6, 7]),
        ("1/0", [8, 9, 0, 0]),
    ] {
        fs.pipe_file(
            &format!("/z/data/c/{key}"),
            &values
                .iter()
                .flat_map(|v| v.to_le_bytes())
                .collect::<Vec<_>>(),
        )
        .unwrap();
    }
    (
        fs.clone(),
        ZarrDataSource::new(Arc::new(FileDataSource::new(fs)), "/z").unwrap(),
    )
}
fn ints(block: &ArrayBlock) -> Vec<i64> {
    block
        .values()
        .as_any()
        .downcast_ref::<Int64Array>()
        .unwrap()
        .values()
        .to_vec()
}
#[test]
fn zarr_partial_chunks_fill_values_and_views() {
    let (_, source) = source();
    assert!(source.describe("").unwrap().has(Facet::Children));
    assert!(source
        .children("")
        .unwrap()
        .iter()
        .any(|n| n.path == "data" && n.has(Facet::Array)));
    assert_eq!(source.metadata("data").unwrap()["units"], "test");
    assert_eq!(source.metadata("").unwrap(), Metadata::new());
    assert_eq!(
        source.array_info("data").unwrap().chunk_shape,
        Some(vec![2, 2])
    );
    let block = source
        .read_array("data", &ArraySelection::new(), Default::default())
        .unwrap();
    assert_eq!(ints(&block), vec![0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 0, 0]);
    let selection = [
        (
            "x".into(),
            AxisSelection::Indices {
                indices: vec![2, 0, 2],
            },
        ),
        (
            "y".into(),
            AxisSelection::Range {
                start: 1,
                stop: 4,
                step: 2,
            },
        ),
    ]
    .into();
    assert_eq!(
        ints(
            &source
                .read_array("data", &selection, Default::default())
                .unwrap()
        ),
        vec![9, 0, 1, 3, 9, 0]
    );
    assert_eq!(
        source.schema("data").unwrap(),
        block.to_table().unwrap().schema()
    );
    assert_eq!(
        source
            .scan("data", StreamOptions::default(), CancellationToken::new())
            .unwrap()
            .map(|b| b.unwrap().num_rows())
            .sum::<usize>(),
        3
    );
    assert!(source.describe("../escape").is_err());
    assert_eq!(
        kind(
            &source
                .read_array("missing", &ArraySelection::new(), Default::default())
                .unwrap_err()
        ),
        ErrorKind::NotFound
    );
}
#[test]
fn zarr_reads_only_selected_chunks_and_enforces_limits() {
    let (fs, source) = source();
    fs.pipe_file("/z/data/c/1/0", b"broken").unwrap();
    let select = [("x".into(), AxisSelection::Indices { indices: vec![0] })].into();
    assert_eq!(
        ints(
            &source
                .read_array("data", &select, Default::default())
                .unwrap()
        ),
        vec![0, 1, 2, 3]
    );
    assert_eq!(
        kind(
            &source
                .read_array("data", &ArraySelection::new(), Default::default())
                .unwrap_err()
        ),
        ErrorKind::Corrupt
    );
    assert!(source
        .read_array(
            "data",
            &select,
            ArrayReadOptions {
                max_elements: 1,
                ..Default::default()
            }
        )
        .unwrap_err()
        .to_string()
        .contains("limit"));
    let store = source.store(16, None);
    let array = source.open("data", source.store(1024, None)).unwrap();
    assert!(read(
        &array,
        &store,
        ZarrDataSource::info(&array).unwrap(),
        &select,
        ArrayReadOptions {
            max_bytes: 16,
            ..Default::default()
        }
    )
    .unwrap_err()
    .to_string()
    .contains("limit"));
    let empty = [("x".into(), AxisSelection::Indices { indices: vec![] })].into();
    assert_eq!(
        source
            .read_array("data", &empty, Default::default())
            .unwrap()
            .values()
            .len(),
        0
    );
    let key = StoreKey::new("data/zarr.json").unwrap();
    assert!(store.get(&key).is_err());
    assert_eq!(
        source.store(1024, None).size_key(&key).unwrap(),
        Some(fs.cat_file("/z/data/zarr.json", None, None).unwrap().len() as u64)
    );
    assert!(store
        .get_partial(&key, ByteRange::Suffix(u64::MAX))
        .is_err());
    assert!(store
        .get_partial(&key, ByteRange::FromStart(u64::MAX, Some(1)))
        .is_err());
    assert!(store.supports_get_partial());
}
#[test]
fn zarr_numeric_coordinate_arrays_support_labels() {
    let (fs, source) = source();
    fs.pipe_file(
        "/z/x/zarr.json",
        metadata(&[3], &[3], "int64", &["x"]).to_string().as_bytes(),
    )
    .unwrap();
    fs.pipe_file(
        "/z/x/c/0",
        &[10i64, 20, 30]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let selection = [(
        "x".into(),
        AxisSelection::Coordinates {
            values: vec![json!(30), json!(10)],
        },
    )]
    .into();
    let result = source
        .read_array("data", &selection, Default::default())
        .unwrap();
    assert_eq!(result.info().coordinates["x"], vec![json!(30), json!(10)]);
    assert_eq!(ints(&result), vec![8, 9, 0, 0, 0, 1, 2, 3]);
}
#[test]
fn zarr_dtypes_scalars_empty_and_invalid_metadata() {
    let (fs, source) = source();
    for dtype in [
        "bool", "int8", "int16", "int32", "int64", "uint8", "uint16", "uint32", "uint64",
        "float32", "float64",
    ] {
        let mut doc = metadata(&[], &[], dtype, &[]);
        if dtype == "bool" {
            doc["fill_value"] = json!(false);
        }
        fs.pipe_file("/z/scalar/zarr.json", doc.to_string().as_bytes())
            .unwrap();
        let block = source
            .read_array("scalar", &ArraySelection::new(), Default::default())
            .unwrap();
        assert_eq!(block.values().len(), 1);
        assert_eq!(block.info().shape, Vec::<usize>::new());
    }
    fs.pipe_file(
        "/z/empty/zarr.json",
        metadata(&[0], &[2], "int64", &["z"]).to_string().as_bytes(),
    )
    .unwrap();
    assert!(source
        .read_array("empty", &ArraySelection::new(), Default::default())
        .unwrap()
        .info()
        .is_empty());
    fs.pipe_file("/z/broken/zarr.json", b"not json").unwrap();
    assert_eq!(
        kind(&source.describe("broken").unwrap_err()),
        ErrorKind::Corrupt
    );
    fs.pipe_file(
        "/z/unsupported/zarr.json",
        metadata(&[1], &[1], "float16", &["x"])
            .to_string()
            .as_bytes(),
    )
    .unwrap();
    assert!(source
        .array_info("unsupported")
        .unwrap_err()
        .to_string()
        .contains("dtype"));
    assert!(source.children("data").is_err());
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert!(matches!(
        source.scan("data", StreamOptions::default(), cancelled),
        Err(InterchangeError::StreamCancelled)
    ));
}
#[test]
fn zarr_table_view_renders_parquet() {
    let (_, source) = source();
    let view =
        crate::view::DataViewFileSystem::new(Arc::new(source), "", Default::default()).unwrap();
    let bytes = view.cat_file("data.parquet", None, None).unwrap();
    let decoded = crate::DEFAULT_REGISTRY
        .get("parquet")
        .unwrap()
        .decode(&bytes, None)
        .unwrap();
    let block = ArrayBlock::from_table(&decoded.batches[0]).unwrap();
    assert_eq!(ints(&block), vec![0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 0, 0]);
}

#[test]
fn zarr_preserves_storage_failures() {
    struct Denied;
    impl DataSource for Denied {
        fn describe(&self, _: &str) -> Result<Node> {
            unreachable!()
        }
        fn open_raw(&self, _: &str) -> Result<Box<dyn CodecReader>> {
            Err(OperationError::Detailed {
                kind: ErrorKind::Unavailable,
                message: "offline".into(),
                retry_safe: true,
            }
            .into())
        }
    }
    let source = ZarrDataSource::new(Arc::new(Denied), "").unwrap();
    let err = source.array_info("data").unwrap_err();
    assert!(matches!(
        err,
        InterchangeError::Operation(OperationError::Detailed {
            kind: ErrorKind::Unavailable,
            retry_safe: true,
            ..
        })
    ));
}

#[test]
fn zarr_v2_big_endian_and_generated_dimension_names() {
    let fs = Arc::new(MemoryFs::new());
    fs.pipe_file("/legacy/.zgroup", br#"{"zarr_format":2}"#)
        .unwrap();
    fs.pipe_file("/legacy/a/.zarray", br#"{"zarr_format":2,"shape":[2],"chunks":[2],"dtype":">i8","compressor":null,"fill_value":0,"order":"C","filters":null}"#).unwrap();
    fs.pipe_file(
        "/legacy/a/.zattrs",
        br#"{"_ARRAY_DIMENSIONS":["t"],"units":"seconds"}"#,
    )
    .unwrap();
    fs.pipe_file(
        "/legacy/a/0",
        &[17i64, -19]
            .iter()
            .flat_map(|n| n.to_be_bytes())
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let source = ZarrDataSource::new(Arc::new(FileDataSource::new(fs.clone())), "/legacy").unwrap();
    assert!(source.describe("").unwrap().has(Facet::Children));
    assert_eq!(source.metadata("").unwrap(), Metadata::new());
    assert_eq!(source.metadata("a").unwrap()["units"], "seconds");
    let block = source
        .read_array("a", &ArraySelection::new(), Default::default())
        .unwrap();
    assert_eq!(ints(&block), vec![17, -19]);
    assert_eq!(block.info.dimensions, vec!["t"]);
    fs.pipe_file("/legacy/a/.zattrs", b"{}").unwrap();
    assert_eq!(source.array_info("a").unwrap().dimensions, vec!["dim_0"]);
    let store = source.store(1024, None);
    let key = StoreKey::new("a/0").unwrap();
    assert_eq!(
        store
            .get_partial(&key, ByteRange::Suffix(8))
            .unwrap()
            .unwrap()
            .as_ref(),
        &(-19i64).to_be_bytes()
    );
    assert_eq!(
        store.size_key(&StoreKey::new("absent").unwrap()).unwrap(),
        None
    );
}

#[test]
fn zarr_rejects_malformed_group_metadata() {
    let (fs, source) = source();
    fs.pipe_file(
        "/z/bad/zarr.json",
        br#"{"node_type":"group","zarr_format":99,"attributes":{}}"#,
    )
    .unwrap();
    assert_eq!(
        kind(&source.describe("bad").unwrap_err()),
        ErrorKind::Corrupt
    );
    fs.pipe_file("/z/legacy/.zgroup", b"not json").unwrap();
    assert_eq!(
        kind(&source.describe("legacy").unwrap_err()),
        ErrorKind::Corrupt
    );
}

#[test]
fn async_array_selection_preserves_order_and_checks_control() {
    futures::executor::block_on(async {
        let (_, source) = source();
        let source = Arc::new(source);
        let selection: ArraySelection = [(
            "x".into(),
            AxisSelection::Indices {
                indices: vec![2, 0, 2],
            },
        )]
        .into();
        let expected = source
            .read_array("data", &selection, Default::default())
            .unwrap();
        let actual = source
            .clone()
            .read_array_async(
                "data".into(),
                selection.clone(),
                Default::default(),
                Default::default(),
            )
            .await
            .unwrap();
        assert_eq!(ints(&actual), ints(&expected));
        for timeout in [false, true] {
            let mut control = crate::ArrayReadControl::default();
            if timeout {
                control.deadline = Some(std::time::Instant::now());
            } else {
                control.cancellation.cancel();
            }
            let result = source
                .clone()
                .read_array_async(
                    "missing".into(),
                    selection.clone(),
                    Default::default(),
                    control,
                )
                .await;
            assert!(matches!(
                (timeout, result),
                (true, Err(InterchangeError::StreamDeadlineExceeded))
                    | (false, Err(InterchangeError::StreamCancelled))
            ));
        }
    });
}

#[test]
fn cancelling_mid_read_stops_before_the_next_zarr_chunk() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct CancelAtChunk {
        inner: FileDataSource,
        token: CancellationToken,
        chunks: Arc<AtomicUsize>,
    }
    impl DataSource for CancelAtChunk {
        fn describe(&self, path: &str) -> Result<Node> {
            self.inner.describe(path)
        }
        fn open_raw(&self, path: &str) -> Result<Box<dyn CodecReader>> {
            if path.contains("/c/") {
                self.chunks.fetch_add(1, Ordering::SeqCst);
                self.token.cancel();
            }
            self.inner.open_raw(path)
        }
    }
    let (fs, _) = source();
    let control = crate::ArrayReadControl::default();
    let chunks = Arc::new(AtomicUsize::new(0));
    let raw = CancelAtChunk {
        inner: FileDataSource::new(fs),
        token: control.cancellation.clone(),
        chunks: chunks.clone(),
    };
    let source = Arc::new(ZarrDataSource::new(Arc::new(raw), "/z").unwrap());
    let result = futures::executor::block_on(source.read_array_async(
        "data".into(),
        Default::default(),
        Default::default(),
        control,
    ));
    assert!(matches!(result, Err(InterchangeError::StreamCancelled)));
    assert_eq!(chunks.load(Ordering::SeqCst), 1);
}
