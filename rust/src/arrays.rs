//! Dense arrays in row-major order, independent of their storage backend.
use crate::Result;
use arrow::{
    array::{Array, ArrayRef, FixedSizeListArray, RecordBatch, UInt64Array},
    compute::take,
    datatypes::{DataType, Field, Schema},
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::Arc,
};

pub(crate) fn invalid(message: impl Into<String>) -> crate::InterchangeError {
    fsspec_rs::FsError::InvalidArgument(message.into()).into()
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ArrayDType {
    Bool,
    Int8,
    Int16,
    Int32,
    Int64,
    Uint8,
    Uint16,
    Uint32,
    Uint64,
    Float32,
    Float64,
}
impl ArrayDType {
    pub fn arrow(self) -> DataType {
        match self {
            Self::Bool => DataType::Boolean,
            Self::Int8 => DataType::Int8,
            Self::Int16 => DataType::Int16,
            Self::Int32 => DataType::Int32,
            Self::Int64 => DataType::Int64,
            Self::Uint8 => DataType::UInt8,
            Self::Uint16 => DataType::UInt16,
            Self::Uint32 => DataType::UInt32,
            Self::Uint64 => DataType::UInt64,
            Self::Float32 => DataType::Float32,
            Self::Float64 => DataType::Float64,
        }
    }
    pub fn from_arrow(dtype: &DataType) -> Result<Self> {
        match dtype {
            DataType::Boolean => Ok(Self::Bool),
            DataType::Int8 => Ok(Self::Int8),
            DataType::Int16 => Ok(Self::Int16),
            DataType::Int32 => Ok(Self::Int32),
            DataType::Int64 => Ok(Self::Int64),
            DataType::UInt8 => Ok(Self::Uint8),
            DataType::UInt16 => Ok(Self::Uint16),
            DataType::UInt32 => Ok(Self::Uint32),
            DataType::UInt64 => Ok(Self::Uint64),
            DataType::Float32 => Ok(Self::Float32),
            DataType::Float64 => Ok(Self::Float64),
            _ => Err(invalid(
                "array values must be boolean, integer or float32/float64",
            )),
        }
    }
    pub fn element_bytes(self) -> usize {
        match self {
            Self::Bool | Self::Int8 | Self::Uint8 => 1,
            Self::Int16 | Self::Uint16 => 2,
            Self::Int32 | Self::Uint32 | Self::Float32 => 4,
            _ => 8,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArrayInfo {
    pub dimensions: Vec<String>,
    pub shape: Vec<usize>,
    pub dtype: ArrayDType,
    #[serde(default)]
    pub coordinates: BTreeMap<String, Vec<Value>>,
    #[serde(default)]
    pub chunk_shape: Option<Vec<usize>>,
}
impl ArrayInfo {
    pub fn len(&self) -> Result<usize> {
        self.shape.iter().rev().try_fold(1usize, |n, d| {
            n.checked_mul(*d)
                .ok_or_else(|| invalid("array shape overflows usize"))
        })
    }
    pub fn is_empty(&self) -> bool {
        self.shape.contains(&0)
    }
    pub fn validate(&self) -> Result<()> {
        if self.shape.len() != self.dimensions.len() {
            return Err(invalid(
                "array shape and dimensions must have equal lengths",
            ));
        }
        let mut names = BTreeSet::new();
        for name in &self.dimensions {
            if name.is_empty() || !names.insert(name) {
                return Err(invalid("array dimension names must be nonempty and unique"));
            }
        }
        for (name, values) in &self.coordinates {
            let axis = self
                .dimensions
                .iter()
                .position(|d| d == name)
                .ok_or_else(|| invalid("coordinates refer to an unknown dimension"))?;
            if values.len() != self.shape[axis]
                || values
                    .iter()
                    .any(|v| !matches!(v, Value::Bool(_) | Value::Number(_) | Value::String(_)))
            {
                return Err(invalid(
                    "coordinates must contain one scalar value per dimension index",
                ));
            }
        }
        if self
            .chunk_shape
            .as_ref()
            .is_some_and(|s| s.len() != self.shape.len() || s.contains(&0))
        {
            return Err(invalid(
                "chunk shape must have a positive size for each dimension",
            ));
        }
        self.len()?;
        Ok(())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AxisSelection {
    #[default]
    All,
    Range {
        start: usize,
        stop: usize,
        #[serde(default = "one")]
        step: usize,
    },
    Indices {
        indices: Vec<usize>,
    },
    Coordinates {
        values: Vec<Value>,
    },
}
fn one() -> usize {
    1
}
pub type ArraySelection = BTreeMap<String, AxisSelection>;
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ArrayReadOptions {
    pub max_elements: usize,
    pub max_bytes: usize,
}
impl Default for ArrayReadOptions {
    fn default() -> Self {
        Self {
            max_elements: 16 * 1024 * 1024,
            max_bytes: 64 * 1024 * 1024,
        }
    }
}
impl ArrayReadOptions {
    pub fn check(self, info: &ArrayInfo) -> Result<usize> {
        info.validate()?;
        if self.max_elements == 0 || self.max_bytes == 0 {
            return Err(invalid("array read limits must be positive"));
        }
        let len = info.len()?;
        if len > self.max_elements
            || len
                .checked_mul(info.dtype.element_bytes())
                .is_none_or(|n| n > self.max_bytes)
        {
            return Err(invalid("array read exceeds element or byte limit"));
        }
        Ok(len)
    }
}

pub(crate) enum ResolvedAxis {
    Range {
        start: usize,
        len: usize,
        step: usize,
    },
    Indices(Vec<usize>),
}
impl ResolvedAxis {
    pub fn len(&self) -> usize {
        match self {
            Self::Range { len, .. } => *len,
            Self::Indices(v) => v.len(),
        }
    }
    pub fn at(&self, n: usize) -> usize {
        match self {
            Self::Range { start, step, .. } => start + n * step,
            Self::Indices(v) => v[n],
        }
    }
}
pub(crate) fn resolve(
    info: &ArrayInfo,
    selection: &ArraySelection,
    options: ArrayReadOptions,
) -> Result<(ArrayInfo, Vec<ResolvedAxis>)> {
    info.validate()?;
    if selection.keys().any(|k| !info.dimensions.contains(k)) {
        return Err(invalid("selection refers to an unknown dimension"));
    }
    let mut axes = Vec::new();
    for (dim, size) in info.dimensions.iter().zip(&info.shape) {
        let axis = match selection.get(dim).unwrap_or(&AxisSelection::All) {
            AxisSelection::All => ResolvedAxis::Range {
                start: 0,
                len: *size,
                step: 1,
            },
            AxisSelection::Range { start, stop, step } => {
                if *step == 0 || start > stop || stop > size {
                    return Err(invalid(
                        "array range requires 0 <= start <= stop <= size and positive step",
                    ));
                }
                ResolvedAxis::Range {
                    start: *start,
                    len: (stop - start).div_ceil(*step),
                    step: *step,
                }
            }
            AxisSelection::Indices { indices } => {
                if indices.len() > options.max_elements || indices.iter().any(|n| n >= size) {
                    return Err(invalid(
                        "array index is out of bounds or selection exceeds limit",
                    ));
                }
                ResolvedAxis::Indices(indices.clone())
            }
            AxisSelection::Coordinates { values } => {
                if values.len() > options.max_elements {
                    return Err(invalid("coordinate selection exceeds limit"));
                }
                let coordinates = info
                    .coordinates
                    .get(dim)
                    .ok_or_else(|| invalid("dimension has no coordinates"))?;
                let mut indices = Vec::new();
                for value in values {
                    let mut matches = coordinates
                        .iter()
                        .enumerate()
                        .filter(|(_, v)| *v == value)
                        .map(|(i, _)| i);
                    let index = matches
                        .next()
                        .ok_or_else(|| invalid("coordinate value not found"))?;
                    if matches.next().is_some() {
                        return Err(invalid("coordinate value is ambiguous; select by index"));
                    }
                    indices.push(index);
                }
                ResolvedAxis::Indices(indices)
            }
        };
        axes.push(axis);
    }
    let mut selected = ArrayInfo {
        dimensions: info.dimensions.clone(),
        shape: axes.iter().map(ResolvedAxis::len).collect(),
        dtype: info.dtype,
        coordinates: BTreeMap::new(),
        chunk_shape: None,
    };
    options.check(&selected)?;
    if info.coordinates.keys().any(|name| {
        axes[info.dimensions.iter().position(|d| d == name).unwrap()].len() > options.max_elements
    }) {
        return Err(invalid("selected coordinates exceed element limit"));
    }
    let mut remaining = options.max_bytes;
    for (name, values) in &info.coordinates {
        let axis = &axes[info.dimensions.iter().position(|d| d == name).unwrap()];
        let labels = (0..axis.len())
            .map(|i| {
                let value = &values[axis.at(i)];
                if let Value::String(s) = value {
                    remaining = remaining
                        .checked_sub(s.len())
                        .ok_or_else(|| invalid("selected string coordinates exceed byte limit"))?;
                }
                Ok(value.clone())
            })
            .collect::<Result<Vec<_>>>()?;
        selected.coordinates.insert(name.clone(), labels);
    }
    Ok((selected, axes))
}

#[derive(Clone, Debug)]
pub struct ArrayBlock {
    pub(crate) info: ArrayInfo,
    pub(crate) values: ArrayRef,
}
impl ArrayBlock {
    pub fn info(&self) -> &ArrayInfo {
        &self.info
    }
    pub fn values(&self) -> &ArrayRef {
        &self.values
    }
    pub fn new(info: ArrayInfo, values: ArrayRef) -> Result<Self> {
        info.validate()?;
        if info.dtype.arrow() != *values.data_type()
            || info.len()? != values.len()
            || values.null_count() != 0
        {
            return Err(invalid(
                "array values must match shape and dtype and contain no nulls",
            ));
        }
        Ok(Self { info, values })
    }
    pub fn select(&self, selection: &ArraySelection, options: ArrayReadOptions) -> Result<Self> {
        let (info, axes) = resolve(&self.info, selection, options)?;
        let count = info.len()?;
        let indices = UInt64Array::from(
            (0..count)
                .map(|mut n| {
                    let mut source = 0usize;
                    let mut stride = 1usize;
                    for axis in (0..axes.len()).rev() {
                        let len = axes[axis].len();
                        source += axes[axis].at(n % len) * stride;
                        n /= len;
                        stride *= self.info.shape[axis];
                    }
                    source as u64
                })
                .collect::<Vec<_>>(),
        );
        Self::new(info, take(self.values.as_ref(), &indices, None)?)
    }
    /// One tensor per record batch: the entire block is one row-major tensor.
    pub fn to_tensor(&self) -> Result<RecordBatch> {
        self.info.validate()?;
        let size = i32::try_from(self.values.len())
            .map_err(|_| invalid("tensor exceeds Arrow fixed-size-list limit"))?;
        let item = Arc::new(Field::new("item", self.info.dtype.arrow(), false));
        let array = FixedSizeListArray::try_new_with_length(
            item.clone(),
            size,
            self.values.clone(),
            None,
            1,
        )?;
        let field = Field::new("tensor", DataType::FixedSizeList(item, size), false).with_metadata(
            HashMap::<String, String>::from([
                (
                    "ARROW:extension:name".into(),
                    "arrow.fixed_shape_tensor".into(),
                ),
                (
                    "ARROW:extension:metadata".into(),
                    json!({"shape":self.info.shape,"dim_names":self.info.dimensions}).to_string(),
                ),
            ]),
        );
        let schema = Schema::new_with_metadata(
            vec![field],
            HashMap::<String, String>::from([(
                "fsspec_data.array".into(),
                serde_json::to_string(&self.info)?,
            )]),
        );
        Ok(RecordBatch::try_new(
            Arc::new(schema),
            vec![Arc::new(array)],
        )?)
    }
    pub fn from_tensor(batch: &RecordBatch) -> Result<Self> {
        if batch.num_rows() != 1 || batch.num_columns() != 1 {
            return Err(invalid("array block requires exactly one tensor"));
        }
        let schema = batch.schema();
        let field = schema.field(0);
        if field
            .metadata()
            .get("ARROW:extension:name")
            .map(String::as_str)
            != Some("arrow.fixed_shape_tensor")
        {
            return Err(invalid("expected Arrow fixed-shape tensor extension"));
        }
        let metadata: Value = serde_json::from_str(
            field
                .metadata()
                .get("ARROW:extension:metadata")
                .ok_or_else(|| invalid("missing tensor metadata"))?,
        )?;
        let shape: Vec<usize> = serde_json::from_value(metadata["shape"].clone())?;
        if let Some(permutation) = metadata.get("permutation") {
            let perm: Vec<usize> = serde_json::from_value(permutation.clone())?;
            if perm != (0..shape.len()).collect::<Vec<_>>() {
                return Err(invalid(
                    "permuted tensors must be made row-major before import",
                ));
            }
        }
        let array = batch
            .column(0)
            .as_any()
            .downcast_ref::<FixedSizeListArray>()
            .ok_or_else(|| invalid("tensor storage must be FixedSizeList"))?;
        if array.is_null(0) {
            return Err(invalid("null tensor is not a dense array"));
        }
        let dimensions = match metadata.get("dim_names") {
            Some(v) => serde_json::from_value(v.clone())?,
            None => (0..shape.len()).map(|i| format!("dim_{i}")).collect(),
        };
        let mut info = ArrayInfo {
            dimensions,
            shape,
            dtype: ArrayDType::from_arrow(&array.value_type())?,
            coordinates: BTreeMap::new(),
            chunk_shape: None,
        };
        if let Some(value) = schema.metadata().get("fsspec_data.array") {
            let stored: ArrayInfo = serde_json::from_str(value)?;
            if stored.shape != info.shape
                || stored.dimensions != info.dimensions
                || stored.dtype != info.dtype
            {
                return Err(invalid("array metadata disagrees with tensor metadata"));
            }
            info = stored;
        }
        Self::new(info, array.value(0))
    }
}

pub(crate) fn coordinate_values(array: &dyn Array) -> Result<Vec<Value>> {
    use arrow::array::{BooleanArray, Float64Array, Int64Array, StringArray, UInt64Array};
    use arrow::compute::cast;
    if array.null_count() != 0 {
        return Err(invalid("coordinate columns cannot contain nulls"));
    }
    let dtype = array.data_type();
    if dtype.is_signed_integer() {
        let array = cast(array, &DataType::Int64)?;
        let values = array.as_any().downcast_ref::<Int64Array>().unwrap();
        return Ok(values.values().iter().map(|v| json!(v)).collect());
    }
    if dtype.is_unsigned_integer() {
        let array = cast(array, &DataType::UInt64)?;
        let values = array.as_any().downcast_ref::<UInt64Array>().unwrap();
        return Ok(values.values().iter().map(|v| json!(v)).collect());
    }
    if dtype.is_floating() {
        let array = cast(array, &DataType::Float64)?;
        let values = array.as_any().downcast_ref::<Float64Array>().unwrap();
        return values
            .values()
            .iter()
            .map(|v| {
                serde_json::Number::from_f64(*v)
                    .map(Value::Number)
                    .ok_or_else(|| invalid("coordinates must be finite"))
            })
            .collect();
    }
    if *dtype == DataType::Boolean {
        return Ok(array
            .as_any()
            .downcast_ref::<BooleanArray>()
            .unwrap()
            .values()
            .iter()
            .map(|v| json!(v))
            .collect());
    }
    if matches!(
        dtype,
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
    ) {
        let array = cast(array, &DataType::Utf8)?;
        return Ok(array
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap()
            .iter()
            .map(|v| json!(v.unwrap()))
            .collect());
    }
    Err(invalid(
        "coordinate columns must be strings, booleans or numbers",
    ))
}
impl ArrayBlock {
    /// Pivot a complete Cartesian grid; axes retain first-appearance coordinate order.
    /// Duplicate or missing coordinate tuples are errors, never aggregated or filled.
    pub fn from_coordinate_table(
        batch: &RecordBatch,
        dimensions: &[String],
        value: &str,
    ) -> Result<Self> {
        let names: BTreeSet<_> = batch
            .schema()
            .fields()
            .iter()
            .map(|f| f.name().clone())
            .collect();
        if names.len() != batch.num_columns()
            || dimensions.iter().collect::<BTreeSet<_>>().len() != dimensions.len()
            || dimensions.iter().any(|d| d == value)
        {
            return Err(invalid("coordinate/value column names must be unambiguous"));
        }
        let values = batch
            .column_by_name(value)
            .ok_or_else(|| invalid("missing array value column"))?;
        let dtype = ArrayDType::from_arrow(values.data_type())?;
        let mut coordinates = BTreeMap::new();
        let mut axis_indices = Vec::new();
        let mut shape = Vec::new();
        for name in dimensions {
            let column = batch
                .column_by_name(name)
                .ok_or_else(|| invalid("missing coordinate column"))?;
            let mut lookup = HashMap::new();
            let mut unique = Vec::new();
            let mut indices = Vec::new();
            for coordinate in coordinate_values(column.as_ref())? {
                let index = *lookup.entry(coordinate.to_string()).or_insert_with(|| {
                    let i = unique.len();
                    unique.push(coordinate);
                    i
                });
                indices.push(index);
            }
            shape.push(unique.len());
            coordinates.insert(name.clone(), unique);
            axis_indices.push(indices);
        }
        let info = ArrayInfo {
            dimensions: dimensions.to_vec(),
            shape,
            dtype,
            coordinates,
            chunk_shape: None,
        };
        info.validate()?;
        if info.len()? != batch.num_rows() {
            return Err(invalid(
                "coordinate table is not a complete dense Cartesian grid",
            ));
        }
        let mut indices = vec![u64::MAX; batch.num_rows()];
        for row in 0..batch.num_rows() {
            let index = axis_indices
                .iter()
                .zip(&info.shape)
                .fold(0usize, |i, (axis, size)| i * size + axis[row]);
            if indices[index] != u64::MAX {
                return Err(invalid("duplicate coordinate tuple"));
            }
            indices[index] = row as u64;
        }
        Self::new(
            info,
            take(values.as_ref(), &UInt64Array::from(indices), None)?,
        )
    }
}

#[cfg(test)]
#[path = "array_tests.rs"]
mod tests;
