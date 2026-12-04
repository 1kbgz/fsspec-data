//! Structured filters shared by source scans and Parquet statistics pruning.
use std::sync::Arc;

use arrow::array::{
    Array, ArrayRef, BooleanArray, Float64Array, Int64Array, RecordBatch, Scalar, StringArray,
    UInt64Array,
};
use arrow::compute::kernels::cmp;
use arrow::compute::{
    and_kleene, cast_with_options, filter_record_batch, is_not_null, is_null, or_kleene,
    CastOptions,
};
use arrow::datatypes::{DataType, Schema};
use arrow::error::ArrowError;
use parquet::file::metadata::RowGroupMetaData;
use parquet::file::statistics::Statistics;
use parquet::schema::types::ColumnDescriptor;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    CancellationToken, DecodedStream, InterchangeError, Result, ScanSelection, StreamOptions,
};

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Comparison {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum FilterExpr {
    Compare {
        column: String,
        comparison: Comparison,
        value: Value,
    },
    In {
        column: String,
        values: Vec<Value>,
    },
    IsNull {
        column: String,
    },
    IsNotNull {
        column: String,
    },
    And {
        filters: Vec<FilterExpr>,
    },
    Or {
        filters: Vec<FilterExpr>,
    },
}

/// Exact backend filtering and the remaining local filter. Pruning hints must
/// remain residual because they do not establish that every returned row matches.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct FilterPlan {
    pub accepted: Option<FilterExpr>,
    pub residual: Option<FilterExpr>,
}

impl FilterExpr {
    /// Split conjunctions using a backend's exact-support predicate. An OR is
    /// indivisible: accepting one arm would discard rows matched by another arm.
    pub fn partition(&self, accepts: &impl Fn(&Self) -> bool) -> FilterPlan {
        if accepts(self) {
            return FilterPlan {
                accepted: Some(self.clone()),
                residual: None,
            };
        }
        if let Self::And { filters } = self {
            // Preserve empty AND (true), including when the backend rejects it.
            if !filters.is_empty() {
                let mut accepted = Vec::new();
                let mut residual = Vec::new();
                for filter in filters {
                    let plan = filter.partition(accepts);
                    accepted.extend(plan.accepted);
                    residual.extend(plan.residual);
                }
                return FilterPlan {
                    accepted: conjunction(accepted),
                    residual: conjunction(residual),
                };
            }
        }
        FilterPlan {
            accepted: None,
            residual: Some(self.clone()),
        }
    }
}

fn conjunction(mut filters: Vec<FilterExpr>) -> Option<FilterExpr> {
    match filters.len() {
        0 => None,
        1 => filters.pop(),
        _ => Some(FilterExpr::And { filters }),
    }
}

/// Filters run before row_offset, projection and output limits. Old ScanSelection
/// APIs keep their source-row offset semantics.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ScanRequest {
    pub columns: Option<Vec<String>>,
    pub row_offset: usize,
    pub filter: Option<FilterExpr>,
}

impl ScanRequest {
    /// Validate fields and scalar types before a backend selects input columns.
    pub fn validate(&self, schema: &Schema) -> Result<()> {
        if let Some(columns) = &self.columns {
            for column in columns {
                column_index(schema, column)?;
            }
        }
        if let Some(filter) = &self.filter {
            filter.prepare(schema)?;
        }
        Ok(())
    }

    pub(crate) fn read_selection(&self) -> ScanSelection {
        let mut columns = self.columns.as_ref().map(|names| {
            let mut unique = Vec::new();
            for name in names {
                if !unique.contains(name) {
                    unique.push(name.clone());
                }
            }
            unique
        });
        if let (Some(columns), Some(filter)) = (&mut columns, &self.filter) {
            filter.columns(columns);
        }
        ScanSelection {
            columns,
            row_offset: 0,
        }
    }

    /// Apply the complete filter locally, then offset, projection and limits.
    /// The input stream must not have applied output row or byte limits.
    pub fn apply(
        &self,
        stream: DecodedStream,
        options: StreamOptions,
        cancellation: CancellationToken,
    ) -> Result<DecodedStream> {
        let filter = self
            .filter
            .as_ref()
            .map(|f| f.prepare(&stream.schema))
            .transpose()?;
        let indices = self
            .columns
            .as_ref()
            .map(|columns| {
                columns
                    .iter()
                    .map(|c| column_index(&stream.schema, c))
                    .collect::<Result<Vec<_>>>()
            })
            .transpose()?;
        let schema = match &indices {
            Some(indices) => Arc::new(stream.schema.project(indices)?),
            None => stream.schema.clone(),
        };
        let input_schema = stream.schema.clone();
        let batches = stream.map(move |batch| {
            let mut batch = batch?;
            if batch.schema() != input_schema {
                return Err(invalid("source batch schema changed during scan"));
            }
            if let Some(filter) = &filter {
                batch = filter_record_batch(&batch, &filter.evaluate(&batch)?)?;
            }
            if let Some(indices) = &indices {
                batch = batch.project(indices)?;
            }
            Ok(batch)
        });
        DecodedStream::new_with_offset(
            schema,
            Box::new(batches),
            options,
            cancellation,
            self.row_offset,
        )
    }
}

fn invalid(message: impl Into<String>) -> InterchangeError {
    InterchangeError::InvalidFilter(message.into())
}

pub(crate) fn column_index(schema: &Schema, column: &str) -> Result<usize> {
    let indices: Vec<_> = schema
        .fields()
        .iter()
        .enumerate()
        .filter(|(_, f)| f.name() == column)
        .map(|(i, _)| i)
        .collect();
    match indices.as_slice() {
        [index] => Ok(*index),
        [] => Err(InterchangeError::MissingField(column.into())),
        _ => Err(InterchangeError::AmbiguousField(column.into())),
    }
}

fn literal(value: &Value, data_type: &DataType) -> Result<ArrayRef> {
    if value.is_object() {
        return crate::filter_literal::typed_literal(value, data_type);
    }
    let array: ArrayRef = match data_type {
        DataType::Boolean => Arc::new(BooleanArray::from(vec![value
            .as_bool()
            .ok_or_else(|| invalid("boolean filter requires a boolean literal"))?])),
        DataType::Int8 | DataType::Int16 | DataType::Int32 | DataType::Int64 => {
            Arc::new(Int64Array::from(vec![value.as_i64().ok_or_else(|| {
                invalid("signed integer filter requires an integer literal")
            })?]))
        }
        DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64 => {
            Arc::new(UInt64Array::from(vec![value.as_u64().ok_or_else(
                || invalid("unsigned integer filter requires a nonnegative integer literal"),
            )?]))
        }
        DataType::Float64 => {
            if value
                .as_i64()
                .is_some_and(|n| n.unsigned_abs() > 9_007_199_254_740_992)
                || value.as_u64().is_some_and(|n| n > 9_007_199_254_740_992)
            {
                return Err(invalid("integer literal exceeds exact float64 range"));
            }
            let number = value
                .as_f64()
                .filter(|n| n.is_finite())
                .ok_or_else(|| invalid("float64 filter requires a finite numeric literal"))?;
            Arc::new(Float64Array::from(vec![number]))
        }
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View => {
            Arc::new(StringArray::from(vec![value.as_str().ok_or_else(
                || invalid("string filter requires a string literal"),
            )?]))
        }
        _ => {
            return Err(invalid(format!(
                "comparison is unsupported for {data_type}"
            )))
        }
    };
    Ok(cast_with_options(
        array.as_ref(),
        data_type,
        &CastOptions {
            safe: false,
            ..Default::default()
        },
    )?)
}

impl FilterExpr {
    pub(crate) fn columns(&self, columns: &mut Vec<String>) {
        match self {
            Self::And { filters } | Self::Or { filters } => {
                for filter in filters {
                    filter.columns(columns);
                }
            }
            Self::Compare { column, .. }
            | Self::In { column, .. }
            | Self::IsNull { column }
            | Self::IsNotNull { column } => {
                if !columns.contains(column) {
                    columns.push(column.clone());
                }
            }
        }
    }

    pub(crate) fn prepare(&self, schema: &Schema) -> Result<PreparedFilter> {
        Ok(match self {
            Self::Compare {
                column,
                comparison,
                value,
            } => {
                let index = column_index(schema, column)?;
                PreparedFilter::Compare {
                    column: column.clone(),
                    index,
                    comparison: *comparison,
                    value: literal(value, schema.field(index).data_type())?,
                }
            }
            Self::In { column, values } => {
                let index = column_index(schema, column)?;
                PreparedFilter::In {
                    column: column.clone(),
                    index,
                    values: values
                        .iter()
                        .map(|v| literal(v, schema.field(index).data_type()))
                        .collect::<Result<_>>()?,
                }
            }
            Self::IsNull { column } | Self::IsNotNull { column } => PreparedFilter::Null {
                column: column.clone(),
                index: column_index(schema, column)?,
                is_null: matches!(self, Self::IsNull { .. }),
            },
            Self::And { filters } | Self::Or { filters } => PreparedFilter::Junction {
                and: matches!(self, Self::And { .. }),
                filters: filters
                    .iter()
                    .map(|f| f.prepare(schema))
                    .collect::<Result<_>>()?,
            },
        })
    }
}

pub(crate) enum PreparedFilter {
    Compare {
        column: String,
        index: usize,
        comparison: Comparison,
        value: ArrayRef,
    },
    In {
        column: String,
        index: usize,
        values: Vec<ArrayRef>,
    },
    Null {
        column: String,
        index: usize,
        is_null: bool,
    },
    Junction {
        and: bool,
        filters: Vec<PreparedFilter>,
    },
}

fn compare(
    array: &dyn Array,
    op: Comparison,
    value: &ArrayRef,
) -> std::result::Result<BooleanArray, ArrowError> {
    if let Some(array) = array.as_any().downcast_ref::<Float64Array>() {
        let literal = value
            .as_any()
            .downcast_ref::<Float64Array>()
            .unwrap()
            .value(0);
        return Ok(array
            .iter()
            .map(|value| {
                value.map(|value| match op {
                    Comparison::Eq => value == literal,
                    Comparison::Ne => value != literal,
                    Comparison::Lt => value < literal,
                    Comparison::Le => value <= literal,
                    Comparison::Gt => value > literal,
                    Comparison::Ge => value >= literal,
                })
            })
            .collect());
    }
    let scalar = Scalar::new(value.clone());
    match op {
        Comparison::Eq => cmp::eq(&array, &scalar),
        Comparison::Ne => cmp::neq(&array, &scalar),
        Comparison::Lt => cmp::lt(&array, &scalar),
        Comparison::Le => cmp::lt_eq(&array, &scalar),
        Comparison::Gt => cmp::gt(&array, &scalar),
        Comparison::Ge => cmp::gt_eq(&array, &scalar),
    }
}

impl PreparedFilter {
    pub(crate) fn evaluate(&self, batch: &RecordBatch) -> Result<BooleanArray> {
        Ok(match self {
            Self::Compare {
                index,
                comparison,
                value,
                ..
            } => compare(batch.column(*index).as_ref(), *comparison, value)?,
            Self::In { index, values, .. } => {
                let mut result = BooleanArray::from(vec![false; batch.num_rows()]);
                for value in values {
                    result = or_kleene(
                        &result,
                        &compare(batch.column(*index).as_ref(), Comparison::Eq, value)?,
                    )?;
                }
                result
            }
            Self::Null {
                index,
                is_null: null,
                ..
            } => {
                if *null {
                    is_null(batch.column(*index).as_ref())?
                } else {
                    is_not_null(batch.column(*index).as_ref())?
                }
            }
            Self::Junction { and, filters } => {
                let mut result = BooleanArray::from(vec![*and; batch.num_rows()]);
                for filter in filters {
                    let next = filter.evaluate(batch)?;
                    result = if *and {
                        and_kleene(&result, &next)?
                    } else {
                        or_kleene(&result, &next)?
                    };
                }
                result
            }
        })
    }

    /// Statistics only prove absence. All surviving rows need evaluate().
    pub(crate) fn may_match(&self, group: &RowGroupMetaData) -> bool {
        self.may_match_statistics(group.num_rows() as u64, &|column| statistics(group, column))
    }

    pub(crate) fn may_match_statistics<'a>(
        &self,
        rows: u64,
        statistics: &impl Fn(&str) -> Option<(&'a Statistics, &'a ColumnDescriptor)>,
    ) -> bool {
        match self {
            Self::Junction { and, filters } => {
                if *and {
                    filters
                        .iter()
                        .all(|f| f.may_match_statistics(rows, statistics))
                } else {
                    filters
                        .iter()
                        .any(|f| f.may_match_statistics(rows, statistics))
                }
            }
            Self::Null {
                column, is_null, ..
            } => match statistics(column).and_then(|(s, _)| s.null_count_opt()) {
                Some(count) if count <= rows => {
                    if *is_null {
                        count != 0
                    } else {
                        count != rows
                    }
                }
                _ => true,
            },
            Self::Compare {
                column,
                comparison,
                value,
                ..
            } => may_compare(statistics(column), rows, *comparison, value),
            Self::In { column, values, .. } => values
                .iter()
                .any(|value| may_compare(statistics(column), rows, Comparison::Eq, value)),
        }
    }
}

fn statistics<'a>(
    group: &'a RowGroupMetaData,
    name: &str,
) -> Option<(&'a Statistics, &'a ColumnDescriptor)> {
    let column = group.columns().iter().find(|c| {
        c.column_descr().path().parts() == [name] && c.column_descr().max_rep_level() == 0
    })?;
    Some((column.statistics()?, column.column_descr()))
}

fn bounds(
    stats: &Statistics,
    descriptor: &ColumnDescriptor,
    data_type: &DataType,
) -> Option<(ArrayRef, ArrayRef)> {
    if stats.is_min_max_deprecated() || !stats.min_is_exact() || !stats.max_is_exact() {
        return None;
    }
    let (min, max) = if data_type.is_temporal() || data_type.is_decimal() {
        crate::filter_statistics::typed_bounds(stats, descriptor, data_type)?
    } else {
        let (min, max) = match (data_type, stats) {
            (DataType::Int8 | DataType::Int16 | DataType::Int32, Statistics::Int32(s)) => {
                (Value::from(*s.min_opt()?), Value::from(*s.max_opt()?))
            }
            (DataType::Int64, Statistics::Int64(s)) => {
                (Value::from(*s.min_opt()?), Value::from(*s.max_opt()?))
            }
            (DataType::Boolean, Statistics::Boolean(s)) => {
                (Value::from(*s.min_opt()?), Value::from(*s.max_opt()?))
            }
            (
                DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View,
                Statistics::ByteArray(s),
            ) => (
                Value::from(std::str::from_utf8(s.min_opt()?.data()).ok()?),
                Value::from(std::str::from_utf8(s.max_opt()?.data()).ok()?),
            ),
            // Float statistics do not describe NaNs; unsigned values have signed physical storage.
            _ => return None,
        };
        let min = literal(&min, data_type).ok()?;
        let max = literal(&max, data_type).ok()?;
        (min, max)
    };
    if !cmp::lt_eq(&min.as_ref(), &max.as_ref()).ok()?.value(0) {
        return None;
    }
    Some((min, max))
}

fn may_compare(
    stats: Option<(&Statistics, &ColumnDescriptor)>,
    rows: u64,
    op: Comparison,
    value: &ArrayRef,
) -> bool {
    let Some((stats, descriptor)) = stats else {
        return true;
    };
    if stats.null_count_opt() == Some(rows) {
        return false;
    }
    let Some((min, max)) = bounds(stats, descriptor, value.data_type()) else {
        return true;
    };
    let check = |bound: &ArrayRef, op| {
        compare(bound.as_ref(), op, value)
            .map(|b| b.value(0))
            .unwrap_or(true)
    };
    match op {
        Comparison::Eq => check(&min, Comparison::Le) && check(&max, Comparison::Ge),
        Comparison::Ne => !(check(&min, Comparison::Eq) && check(&max, Comparison::Eq)),
        Comparison::Lt | Comparison::Le => check(&min, op),
        Comparison::Gt | Comparison::Ge => check(&max, op),
    }
}
