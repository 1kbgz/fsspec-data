use super::*;
use arrow::array::{BooleanArray, Int64Array, StringArray};

fn block() -> ArrayBlock {
    ArrayBlock::new(
        ArrayInfo {
            dimensions: vec!["x".into(), "y".into()],
            shape: vec![2, 3],
            dtype: ArrayDType::Int64,
            coordinates: [
                ("x".into(), vec![json!("a"), json!("b")]),
                ("y".into(), vec![json!(10), json!(20), json!(30)]),
            ]
            .into(),
            chunk_shape: Some(vec![1, 3]),
        },
        Arc::new(Int64Array::from(vec![0, 1, 2, 3, 4, 5])),
    )
    .unwrap()
}
fn values(block: &ArrayBlock) -> Vec<i64> {
    block
        .values
        .as_any()
        .downcast_ref::<Int64Array>()
        .unwrap()
        .values()
        .to_vec()
}
#[test]
fn tensor_and_array_table_roundtrip_preserve_metadata() {
    let block = block();
    let tensor = block.to_tensor().unwrap();
    assert_eq!(
        tensor.schema().field(0).metadata()["ARROW:extension:name"],
        "arrow.fixed_shape_tensor"
    );
    let restored = ArrayBlock::from_tensor(&tensor).unwrap();
    assert_eq!(restored.info, block.info);
    assert_eq!(values(&restored), values(&block));
    let table = block.to_table().unwrap();
    assert_eq!(table.num_rows(), 2);
    assert_eq!(table.num_columns(), 3);
    let restored = ArrayBlock::from_table(&table).unwrap();
    assert_eq!(restored.info, block.info);
    assert_eq!(values(&restored), values(&block));
}
#[test]
fn scalar_empty_and_boolean_arrays_roundtrip() {
    for shape in [vec![], vec![0], vec![2, 0], vec![0, 3], vec![2, 1]] {
        let info = ArrayInfo {
            dimensions: (0..shape.len()).map(|i| format!("d{i}")).collect(),
            shape,
            dtype: ArrayDType::Bool,
            coordinates: BTreeMap::new(),
            chunk_shape: None,
        };
        let n = info.len().unwrap();
        let block =
            ArrayBlock::new(info.clone(), Arc::new(BooleanArray::from(vec![true; n]))).unwrap();
        assert_eq!(
            ArrayBlock::from_table(&block.to_table().unwrap())
                .unwrap()
                .info,
            info
        );
        assert_eq!(
            ArrayBlock::from_tensor(&block.to_tensor().unwrap())
                .unwrap()
                .info,
            info
        );
    }
}
#[test]
fn selections_preserve_rank_order_and_repeated_indices() {
    let selected = block()
        .select(
            &[
                (
                    "x".into(),
                    AxisSelection::Indices {
                        indices: vec![1, 0, 1],
                    },
                ),
                (
                    "y".into(),
                    AxisSelection::Range {
                        start: 0,
                        stop: 3,
                        step: 2,
                    },
                ),
            ]
            .into(),
            Default::default(),
        )
        .unwrap();
    assert_eq!(selected.info.shape, vec![3, 2]);
    assert_eq!(values(&selected), vec![3, 5, 0, 2, 3, 5]);
    assert_eq!(
        selected.info.coordinates["x"],
        vec![json!("b"), json!("a"), json!("b")]
    );
    let selected = block()
        .select(
            &[
                (
                    "x".into(),
                    AxisSelection::Coordinates {
                        values: vec![json!("b")],
                    },
                ),
                (
                    "y".into(),
                    AxisSelection::Coordinates {
                        values: vec![json!(30), json!(10)],
                    },
                ),
            ]
            .into(),
            Default::default(),
        )
        .unwrap();
    assert_eq!(selected.info.shape, vec![1, 2]);
    assert_eq!(values(&selected), vec![5, 3]);
    let empty = block()
        .select(
            &[("x".into(), AxisSelection::Indices { indices: vec![] })].into(),
            Default::default(),
        )
        .unwrap();
    assert_eq!(empty.info.shape, vec![0, 3]);
    assert!(empty.values.is_empty());
}
#[test]
fn invalid_shapes_values_and_selections_are_errors() {
    let original = block();
    for mutate in [0, 1, 2, 3, 4, 5] {
        let mut info = original.info.clone();
        match mutate {
            0 => info.dimensions.pop().map(|_| ()).unwrap(),
            1 => info.dimensions[1] = "x".into(),
            2 => {
                info.coordinates.insert("missing".into(), vec![]);
            }
            3 => info.chunk_shape = Some(vec![0, 3]),
            4 => info.shape = vec![usize::MAX, 2],
            _ => info.dimensions[0] = "".into(),
        };
        assert!(info.validate().is_err());
    }
    assert!(ArrayBlock::new(
        original.info.clone(),
        Arc::new(Int64Array::from(vec![
            Some(0),
            None,
            Some(2),
            Some(3),
            Some(4),
            Some(5)
        ]))
    )
    .is_err());
    assert!(ArrayBlock::new(
        original.info.clone(),
        Arc::new(BooleanArray::from(vec![true; 6]))
    )
    .is_err());
    for selection in [
        json!({"missing":{"kind":"all"}}),
        json!({"x":{"kind":"range","start":0,"stop":3}}),
        json!({"x":{"kind":"range","start":0,"stop":1,"step":0}}),
        json!({"x":{"kind":"indices","indices":[2]}}),
        json!({"x":{"kind":"coordinates","values":["missing"]}}),
    ] {
        assert!(original
            .select(
                &serde_json::from_value(selection).unwrap(),
                Default::default()
            )
            .is_err());
    }
    assert!(original
        .select(
            &BTreeMap::new(),
            ArrayReadOptions {
                max_elements: 5,
                max_bytes: 1024
            }
        )
        .is_err());
    assert!(original
        .select(
            &BTreeMap::new(),
            ArrayReadOptions {
                max_elements: 100,
                max_bytes: 1
            }
        )
        .is_err());
    let mut duplicate = original.clone();
    duplicate
        .info
        .coordinates
        .insert("x".into(), vec![json!("a"), json!("a")]);
    assert!(duplicate
        .select(
            &[(
                "x".into(),
                AxisSelection::Coordinates {
                    values: vec![json!("a")]
                }
            )]
            .into(),
            Default::default()
        )
        .is_err());
}
#[test]
fn coordinate_pivot_requires_a_complete_unique_grid() {
    let batch = RecordBatch::try_from_iter([
        (
            "x",
            Arc::new(StringArray::from(vec!["b", "a", "b", "a"])) as ArrayRef,
        ),
        (
            "y",
            Arc::new(Int64Array::from(vec![2, 1, 1, 2])) as ArrayRef,
        ),
        (
            "value",
            Arc::new(Int64Array::from(vec![22, 11, 21, 12])) as ArrayRef,
        ),
    ])
    .unwrap();
    let output =
        ArrayBlock::from_coordinate_table(&batch, &["x".into(), "y".into()], "value").unwrap();
    assert_eq!(output.info.coordinates["x"], vec![json!("b"), json!("a")]);
    assert_eq!(values(&output), vec![22, 21, 12, 11]);
    assert!(ArrayBlock::from_coordinate_table(
        &batch.slice(0, 3),
        &["x".into(), "y".into()],
        "value"
    )
    .is_err());
    assert!(ArrayBlock::from_coordinate_table(&batch, &["x".into()], "value").is_err());
    assert!(ArrayBlock::from_coordinate_table(&batch, &["value".into()], "value").is_err());
    assert!(ArrayBlock::from_coordinate_table(&batch, &["missing".into()], "value").is_err());
}

#[test]
fn tensor_import_rejects_malformed_metadata_and_accepts_standard_arrow_metadata() {
    let tensor = block().to_tensor().unwrap();
    let rewrite = |metadata: Value| {
        let mut field = tensor.schema().field(0).clone();
        let mut annotations = field.metadata().clone();
        annotations.insert("ARROW:extension:metadata".to_owned(), metadata.to_string());
        field = field.with_metadata(annotations);
        RecordBatch::try_new(
            Arc::new(Schema::new(vec![field])),
            tensor.columns().to_vec(),
        )
        .unwrap()
    };
    let restored = ArrayBlock::from_tensor(&rewrite(json!({"shape":[2,3]}))).unwrap();
    assert_eq!(restored.info.dimensions, vec!["dim_0", "dim_1"]);
    assert_eq!(values(&restored), vec![0, 1, 2, 3, 4, 5]);
    for metadata in [
        json!({"shape":[2,3],"permutation":[1,0]}),
        json!({"shape":[2,4]}),
        json!({"shape":[2,3],"dim_names":["x","x"]}),
    ] {
        assert!(ArrayBlock::from_tensor(&rewrite(metadata)).is_err());
    }
    assert!(ArrayBlock::from_tensor(&tensor.slice(0, 0)).is_err());
    let mut metadata = tensor.schema().metadata().clone();
    let mut info = block().info;
    info.shape = vec![3, 2];
    metadata.insert(
        "fsspec_data.array".to_owned(),
        serde_json::to_string(&info).unwrap(),
    );
    let batch = RecordBatch::try_new(
        Arc::new(tensor.schema().as_ref().clone().with_metadata(metadata)),
        tensor.columns().to_vec(),
    )
    .unwrap();
    assert!(ArrayBlock::from_tensor(&batch).is_err());
    let table = block().to_table().unwrap();
    assert!(ArrayBlock::from_table(&table.slice(0, 1)).is_err());
    assert!(ArrayBlock::from_table(&table.project(&[0, 1]).unwrap()).is_err());
    let bad = RecordBatch::try_new(
        Arc::new(
            table
                .schema()
                .as_ref()
                .clone()
                .with_metadata(HashMap::from([(
                    "fsspec_data.array_table".into(),
                    json!({"version":99,"info":block().info}).to_string(),
                )])),
        ),
        table.columns().to_vec(),
    )
    .unwrap();
    assert!(ArrayBlock::from_table(&bad).is_err());
}

#[test]
fn coordinate_pivots_preserve_numeric_types_and_reject_invalid_coordinates() {
    use arrow::array::{Float64Array, UInt64Array};
    let values: ArrayRef = Arc::new(Int64Array::from(vec![1, 2]));
    for coords in [
        Arc::new(UInt64Array::from(vec![u64::MAX, 0])) as ArrayRef,
        Arc::new(Float64Array::from(vec![1.5, -2.5])),
        Arc::new(BooleanArray::from(vec![false, true])),
    ] {
        let batch =
            RecordBatch::try_from_iter([("x", coords.clone()), ("value", values.clone())]).unwrap();
        let block = ArrayBlock::from_coordinate_table(&batch, &["x".into()], "value").unwrap();
        assert_eq!(
            block.info.coordinates["x"],
            coordinate_values(coords.as_ref()).unwrap()
        );
        assert_eq!(block.values.to_data(), values.to_data());
    }
    for coords in [
        Arc::new(Float64Array::from(vec![f64::NAN, 1.0])) as ArrayRef,
        Arc::new(StringArray::from(vec![Some("a"), None])),
        Arc::new(arrow::array::BinaryArray::from(vec![
            b"a".as_slice(),
            b"b".as_slice(),
        ])),
    ] {
        let batch = RecordBatch::try_from_iter([("x", coords), ("value", values.clone())]).unwrap();
        assert!(ArrayBlock::from_coordinate_table(&batch, &["x".into()], "value").is_err());
    }
    let batch = RecordBatch::try_from_iter([
        (
            "x",
            Arc::new(Int64Array::from(vec![0, 0, 1, 1])) as ArrayRef,
        ),
        ("y", Arc::new(Int64Array::from(vec![0, 0, 1, 1]))),
        ("value", Arc::new(Int64Array::from(vec![0, 1, 2, 3]))),
    ])
    .unwrap();
    assert!(
        ArrayBlock::from_coordinate_table(&batch, &["x".into(), "y".into()], "value")
            .unwrap_err()
            .to_string()
            .contains("duplicate")
    );
}
