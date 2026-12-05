//! Array tables: leading dimensions become rows, the last dimension becomes columns.
use crate::{arrays::invalid, ArrayBlock, ArrayInfo, ArrayReadOptions, Result};
use arrow::array::ArrayData;
use arrow::array::MutableArrayData;
use arrow::{
    array::{
        new_empty_array, Array, ArrayRef, RecordBatch, RecordBatchOptions, UInt64Array, UInt8Array,
    },
    compute::take,
    datatypes::{DataType, Field, Schema, SchemaRef},
};
use serde_json::{json, Value};
use std::{collections::HashMap, sync::Arc};

const KEY: &str = "fsspec_data.array_table";
fn column(index: usize) -> String {
    format!("__array_{index}")
}
fn width(info: &ArrayInfo) -> usize {
    info.shape.last().copied().unwrap_or(1)
}
fn row_count(info: &ArrayInfo) -> usize {
    if info.is_empty() {
        return 0;
    }
    info.shape[..info.shape.len().saturating_sub(1)]
        .iter()
        .product()
}

impl ArrayBlock {
    /// A versioned wide table suitable for Parquet or Arrow IPC storage.
    pub fn to_table(&self) -> Result<RecordBatch> {
        self.info.validate()?;
        let width = width(&self.info);
        let rows = row_count(&self.info);
        let (fields, arrays): (Vec<_>, Vec<ArrayRef>) = if width == 0 {
            (
                vec![Field::new("__array_empty", DataType::UInt8, false)],
                vec![Arc::new(UInt8Array::from(vec![0u8; rows]))],
            )
        } else {
            let mut fields = Vec::new();
            let mut arrays = Vec::new();
            for c in 0..width {
                let indices = UInt64Array::from(
                    (0..rows)
                        .map(|r| (r * width + c) as u64)
                        .collect::<Vec<_>>(),
                );
                fields.push(Field::new(column(c), self.info.dtype.arrow(), false));
                arrays.push(take(self.values.as_ref(), &indices, None)?);
            }
            (fields, arrays)
        };
        let metadata = HashMap::<String, String>::from([(
            KEY.into(),
            json!({"version":1,"info":self.info}).to_string(),
        )]);
        Ok(RecordBatch::try_new_with_options(
            Arc::new(Schema::new_with_metadata(fields, metadata)),
            arrays,
            &RecordBatchOptions::new().with_row_count(Some(rows)),
        )?)
    }
    pub fn from_table(batch: &RecordBatch) -> Result<Self> {
        let info = table_info(batch.schema().as_ref())?;
        if batch.num_rows() != row_count(&info) {
            return Err(invalid("array table row count does not match shape"));
        }
        let values = if width(&info) == 0 {
            new_empty_array(&info.dtype.arrow())
        } else {
            let data: Vec<ArrayData> = batch.columns().iter().map(|a| a.to_data()).collect();
            let mut output = MutableArrayData::new(data.iter().collect(), false, info.len()?);
            for row in 0..batch.num_rows() {
                for col in 0..batch.num_columns() {
                    output.try_extend(col, row, row + 1)?;
                }
            }
            arrow::array::make_array(output.freeze())
        };
        Self::new(info, values)
    }
}
pub(crate) fn table_info(schema: &Schema) -> Result<ArrayInfo> {
    let metadata: Value = serde_json::from_str(
        schema
            .metadata()
            .get(KEY)
            .ok_or_else(|| invalid("table has no array layout metadata"))?,
    )?;
    if metadata["version"] != 1 {
        return Err(invalid("unsupported array table layout version"));
    }
    let info: ArrayInfo = serde_json::from_value(metadata["info"].clone())?;
    info.validate()?;
    let width = width(&info);
    if schema.fields().len() != width.max(1) {
        return Err(invalid("array table has wrong number of columns"));
    }
    for (i, field) in schema.fields().iter().enumerate() {
        let (name, dtype) = if width == 0 {
            ("__array_empty".to_owned(), DataType::UInt8)
        } else {
            (column(i), info.dtype.arrow())
        };
        if field.name() != &name || field.data_type() != &dtype {
            return Err(invalid("array table columns do not match declared layout"));
        }
    }
    Ok(info)
}

pub(crate) fn table_schema(info: &ArrayInfo) -> Result<SchemaRef> {
    info.validate()?;
    if width(info) > ArrayReadOptions::default().max_elements {
        return Err(invalid("array table width exceeds limit"));
    }
    let fields = if width(info) == 0 {
        vec![Field::new("__array_empty", DataType::UInt8, false)]
    } else {
        (0..width(info))
            .map(|c| Field::new(column(c), info.dtype.arrow(), false))
            .collect()
    };
    Ok(Arc::new(Schema::new_with_metadata(
        fields,
        HashMap::from([(KEY.into(), json!({"version":1,"info":info}).to_string())]),
    )))
}
