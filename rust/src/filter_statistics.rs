//! Convert physical Parquet bounds into the decoded filter column's type.
use std::sync::Arc;

use arrow::array::{ArrayRef, Date32Array, Decimal256Array, Int64Array};
use arrow::compute::{cast_with_options, CastOptions};
use arrow::datatypes::i256;
use arrow::datatypes::{DataType, TimeUnit};
use parquet::basic::{ConvertedType, LogicalType, TimeUnit as ParquetTimeUnit};
use parquet::file::statistics::Statistics;
use parquet::schema::types::ColumnDescriptor;

pub(crate) fn typed_bounds(
    stats: &Statistics,
    descriptor: &ColumnDescriptor,
    data_type: &DataType,
) -> Option<(ArrayRef, ArrayRef)> {
    if stats.physical_type() != descriptor.physical_type() {
        return None;
    }
    let (min, max): (ArrayRef, ArrayRef) = match (data_type, stats) {
        (DataType::Date32 | DataType::Date64, Statistics::Int32(s))
            if descriptor.converted_type() == ConvertedType::DATE =>
        {
            (
                Arc::new(Date32Array::from(vec![*s.min_opt()?])),
                Arc::new(Date32Array::from(vec![*s.max_opt()?])),
            )
        }
        (DataType::Date64, Statistics::Int64(s))
            if descriptor.converted_type() == ConvertedType::NONE
                && descriptor.logical_type_ref().is_none() =>
        {
            (
                Arc::new(Int64Array::from(vec![*s.min_opt()?])),
                Arc::new(Int64Array::from(vec![*s.max_opt()?])),
            )
        }
        (DataType::Timestamp(unit, _), Statistics::Int64(s))
            if timestamp_unit(descriptor).as_ref() == Some(unit) =>
        {
            (
                Arc::new(Int64Array::from(vec![*s.min_opt()?])),
                Arc::new(Int64Array::from(vec![*s.max_opt()?])),
            )
        }
        (
            DataType::Decimal32(precision, scale)
            | DataType::Decimal64(precision, scale)
            | DataType::Decimal128(precision, scale)
            | DataType::Decimal256(precision, scale),
            _,
        ) if descriptor.converted_type() == ConvertedType::DECIMAL
            && descriptor.type_precision() == i32::from(*precision)
            && descriptor.type_scale() == i32::from(*scale) =>
        {
            let (min, max) = match stats {
                Statistics::Int32(s) => (i256::from(*s.min_opt()?), i256::from(*s.max_opt()?)),
                Statistics::Int64(s) => (i256::from(*s.min_opt()?), i256::from(*s.max_opt()?)),
                Statistics::ByteArray(s) => (
                    decimal_bytes(s.min_opt()?.data())?,
                    decimal_bytes(s.max_opt()?.data())?,
                ),
                Statistics::FixedLenByteArray(s) => {
                    let min = s.min_opt()?.data();
                    let max = s.max_opt()?.data();
                    // Page indexes lack exactness flags. Reject truncated fixed-width bounds.
                    if min.len() != usize::try_from(descriptor.type_length()).ok()?
                        || min.len() != max.len()
                    {
                        return None;
                    }
                    (decimal_bytes(min)?, decimal_bytes(max)?)
                }
                _ => return None,
            };
            let array = |value| {
                let array = Decimal256Array::from(vec![value])
                    .with_precision_and_scale(*precision, *scale)
                    .ok()?;
                array.validate_decimal_precision(*precision).ok()?;
                Some(Arc::new(array) as ArrayRef)
            };
            (array(min)?, array(max)?)
        }
        _ => return None,
    };
    let cast = |array: ArrayRef| {
        cast_with_options(
            array.as_ref(),
            data_type,
            &CastOptions {
                safe: false,
                ..Default::default()
            },
        )
        .ok()
    };
    Some((cast(min)?, cast(max)?))
}

fn timestamp_unit(descriptor: &ColumnDescriptor) -> Option<TimeUnit> {
    match descriptor.logical_type_ref() {
        Some(LogicalType::Timestamp(timestamp)) => match timestamp.unit {
            ParquetTimeUnit::MILLIS => Some(TimeUnit::Millisecond),
            ParquetTimeUnit::MICROS => Some(TimeUnit::Microsecond),
            ParquetTimeUnit::NANOS => Some(TimeUnit::Nanosecond),
        },
        None => match descriptor.converted_type() {
            ConvertedType::TIMESTAMP_MILLIS => Some(TimeUnit::Millisecond),
            ConvertedType::TIMESTAMP_MICROS => Some(TimeUnit::Microsecond),
            _ => None,
        },
        _ => None,
    }
}

fn decimal_bytes(bytes: &[u8]) -> Option<i256> {
    if bytes.is_empty() || bytes.len() > 32 {
        return None;
    }
    let mut padded = [if bytes[0] & 0x80 == 0 { 0 } else { 0xff }; 32];
    padded[32 - bytes.len()..].copy_from_slice(bytes);
    Some(i256::from_be_bytes(padded))
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::datatypes::{Field, Schema};
    use parquet::file::statistics::ValueStatistics;
    use parquet::schema::{parser::parse_message_type, types::SchemaDescriptor};
    use serde_json::json;

    fn descriptor(field: &str) -> SchemaDescriptor {
        SchemaDescriptor::new(Arc::new(
            parse_message_type(&format!("message m {{ {field} }}")).unwrap(),
        ))
    }
    fn may_match(
        stats: &Statistics,
        descriptor: &ColumnDescriptor,
        dtype: DataType,
        literal: serde_json::Value,
    ) -> bool {
        let filter: crate::FilterExpr = serde_json::from_value(json!({
            "op":"compare","column":"v","comparison":"eq","value":literal
        }))
        .unwrap();
        filter
            .prepare(&Schema::new(vec![Field::new("v", dtype, true)]))
            .unwrap()
            .may_match_statistics(10, &|_| Some((stats, descriptor)))
    }

    #[test]
    fn decimal_bytes_preserve_sign_and_full_width() {
        assert_eq!(decimal_bytes(&[0xff]), Some(i256::from(-1)));
        assert_eq!(decimal_bytes(&[0x80]), Some(i256::from(-128)));
        assert_eq!(decimal_bytes(&[0, 0x80]), Some(i256::from(128)));
        assert!(decimal_bytes(&[]).is_none());
        assert!(decimal_bytes(&[0; 33]).is_none());
        let schema = descriptor("OPTIONAL FIXED_LEN_BYTE_ARRAY(26) v (DECIMAL(60,2));");
        let value: i256 = "-123456789012345678901234567890123456789012345678901234"
            .parse()
            .unwrap();
        let encoded = value.to_be_bytes()[6..].to_vec();
        let stats = Statistics::fixed_len_byte_array(
            Some(encoded.clone().into()),
            Some(encoded.into()),
            None,
            Some(0),
            false,
        );
        assert!(may_match(
            &stats,
            schema.column(0).as_ref(),
            DataType::Decimal256(60, 2),
            json!({"type":"decimal","value":"-1234567890123456789012345678901234567890123456789012.34"})
        ));
        assert!(!may_match(
            &stats,
            schema.column(0).as_ref(),
            DataType::Decimal256(60, 2),
            json!({"type":"decimal","value":"0"})
        ));
        let variable = descriptor("OPTIONAL BINARY v (DECIMAL(10,2));");
        let stats = Statistics::byte_array(
            Some(vec![0xff].into()),
            Some(vec![0xff].into()),
            None,
            Some(0),
            false,
        );
        assert!(may_match(
            &stats,
            variable.column(0).as_ref(),
            DataType::Decimal128(10, 2),
            json!({"type":"decimal","value":"-0.01"})
        ));
        assert!(!may_match(
            &stats,
            variable.column(0).as_ref(),
            DataType::Decimal128(10, 2),
            json!({"type":"decimal","value":"0"})
        ));
    }

    #[test]
    fn unusable_decimal_bounds_keep_rows() {
        let schema = descriptor("OPTIONAL INT32 v (DECIMAL(7,2));");
        let column = schema.column(0);
        let literal = json!({"type":"decimal","value":"0"});
        for stats in [
            Statistics::int32(None, Some(20), None, Some(0), false),
            Statistics::int32(Some(20), Some(10), None, Some(0), false),
            Statistics::int32(Some(10), Some(20), None, Some(0), true),
            Statistics::Int32(
                ValueStatistics::new(Some(10), Some(20), None, Some(0), false)
                    .with_min_is_exact(false),
            ),
            Statistics::Int32(
                ValueStatistics::new(Some(10), Some(20), None, Some(0), false)
                    .with_max_is_exact(false),
            ),
            Statistics::int32(Some(10_000_000), Some(20_000_000), None, Some(0), false),
            Statistics::int64(Some(10), Some(20), None, Some(0), false),
        ] {
            assert!(
                may_match(&stats, &column, DataType::Decimal32(7, 2), literal.clone()),
                "{stats:?}"
            );
        }
        let stats = Statistics::int32(Some(10), Some(20), None, Some(0), false);
        for dtype in [DataType::Decimal64(8, 2), DataType::Decimal128(7, 1)] {
            assert!(may_match(&stats, &column, dtype, literal.clone()));
        }
        let schema = descriptor("OPTIONAL FIXED_LEN_BYTE_ARRAY(5) v (DECIMAL(10,2));");
        for bytes in [vec![], vec![1], vec![0; 6]] {
            let stats = Statistics::fixed_len_byte_array(
                Some(bytes.clone().into()),
                Some(bytes.into()),
                None,
                Some(0),
                false,
            );
            assert!(may_match(
                &stats,
                schema.column(0).as_ref(),
                DataType::Decimal128(10, 2),
                literal.clone()
            ));
        }
    }

    #[test]
    fn temporal_bounds_require_compatible_units_and_annotations() {
        let schema = descriptor("OPTIONAL INT64 v (TIMESTAMP(MICROS,true));");
        let stats = Statistics::int64(Some(1000), Some(2000), None, Some(0), false);
        assert!(may_match(
            &stats,
            schema.column(0).as_ref(),
            DataType::Timestamp(TimeUnit::Nanosecond, None),
            json!({"type":"timestamp","value":0,"unit":"ns"})
        ));
        assert!(!may_match(
            &stats,
            schema.column(0).as_ref(),
            DataType::Timestamp(TimeUnit::Microsecond, None),
            json!({"type":"timestamp","value":0,"unit":"ns"})
        ));
        let schema = descriptor("OPTIONAL INT32 v;");
        let stats = Statistics::int32(Some(10), Some(20), None, Some(0), false);
        assert!(may_match(
            &stats,
            schema.column(0).as_ref(),
            DataType::Date32,
            json!({"type":"date","value":"1970-01-01"})
        ));
        let schema = descriptor("OPTIONAL INT32 v (DATE);");
        let (min, _) = typed_bounds(&stats, schema.column(0).as_ref(), &DataType::Date64).unwrap();
        assert_eq!(
            min.as_any()
                .downcast_ref::<arrow::array::Date64Array>()
                .unwrap()
                .value(0),
            864_000_000
        );
        let schema = descriptor("OPTIONAL INT64 v (TIMESTAMP_MILLIS);");
        assert_eq!(
            timestamp_unit(schema.column(0).as_ref()),
            Some(TimeUnit::Millisecond)
        );
        let schema = descriptor("OPTIONAL INT96 v;");
        assert!(timestamp_unit(schema.column(0).as_ref()).is_none());
    }
}
