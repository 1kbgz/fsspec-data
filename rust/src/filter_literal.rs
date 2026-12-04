//! Typed JSON literals with exact temporal and decimal conversion.
use std::sync::Arc;

use arrow::array::{ArrayRef, Int64Array, StringArray};
use arrow::compute::{cast_with_options, CastOptions};
use arrow::datatypes::{DataType, TimeUnit};
use serde::Deserialize;
use serde_json::Value;

use crate::{InterchangeError, Result};

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Literal {
    Date {
        value: String,
    },
    Timestamp {
        value: i64,
        unit: Unit,
        timezone: Option<String>,
    },
    Decimal {
        value: String,
    },
}

#[derive(Deserialize)]
enum Unit {
    #[serde(rename = "s")]
    Second,
    #[serde(rename = "ms")]
    Millisecond,
    #[serde(rename = "us")]
    Microsecond,
    #[serde(rename = "ns")]
    Nanosecond,
}

fn invalid(message: &str) -> InterchangeError {
    InterchangeError::InvalidFilter(message.into())
}

pub(crate) fn typed_literal(value: &Value, data_type: &DataType) -> Result<ArrayRef> {
    let literal: Literal = serde_json::from_value(value.clone())
        .map_err(|error| InterchangeError::InvalidFilter(error.to_string()))?;
    let array: ArrayRef = match (literal, data_type) {
        (Literal::Date { value }, DataType::Date32 | DataType::Date64) => {
            if value.len() != 10
                || !value.bytes().enumerate().all(|(i, b)| {
                    if i == 4 || i == 7 {
                        b == b'-'
                    } else {
                        b.is_ascii_digit()
                    }
                })
            {
                return Err(invalid("date literal requires YYYY-MM-DD"));
            }
            Arc::new(StringArray::from(vec![value]))
        }
        (
            Literal::Timestamp {
                value,
                unit,
                timezone,
            },
            DataType::Timestamp(target_unit, target_timezone),
        ) => {
            if timezone.as_deref() != target_timezone.as_deref() {
                return Err(invalid("timestamp literal timezone must match the column"));
            }
            let factor: i128 = match unit {
                Unit::Second => 1_000_000_000,
                Unit::Millisecond => 1_000_000,
                Unit::Microsecond => 1_000,
                Unit::Nanosecond => 1,
            };
            let divisor: i128 = match target_unit {
                TimeUnit::Second => 1_000_000_000,
                TimeUnit::Millisecond => 1_000_000,
                TimeUnit::Microsecond => 1_000,
                TimeUnit::Nanosecond => 1,
            };
            let ticks = i128::from(value) * factor;
            if ticks % divisor != 0 {
                return Err(invalid(
                    "timestamp literal loses precision in the column unit",
                ));
            }
            let ticks = i64::try_from(ticks / divisor)
                .map_err(|_| invalid("timestamp literal exceeds the column range"))?;
            Arc::new(Int64Array::from(vec![ticks]))
        }
        (
            Literal::Decimal { value },
            DataType::Decimal32(_, scale)
            | DataType::Decimal64(_, scale)
            | DataType::Decimal128(_, scale)
            | DataType::Decimal256(_, scale),
        ) => {
            exact_decimal(&value, *scale)?;
            Arc::new(StringArray::from(vec![value]))
        }
        _ => return Err(invalid("typed literal does not match the column type")),
    };
    cast_with_options(
        array.as_ref(),
        data_type,
        &CastOptions {
            safe: false,
            ..Default::default()
        },
    )
    .map_err(|error| InterchangeError::InvalidFilter(error.to_string()))
}

fn exact_decimal(value: &str, scale: i8) -> Result<()> {
    let unsigned = value.strip_prefix(['-', '+']).unwrap_or(value);
    let (integer, fraction) = unsigned.split_once('.').unwrap_or((unsigned, ""));
    if integer.is_empty()
        || !integer.bytes().all(|b| b.is_ascii_digit())
        || !fraction.bytes().all(|b| b.is_ascii_digit())
        || (unsigned.contains('.') && fraction.is_empty())
    {
        return Err(invalid(
            "decimal literal requires a fixed-point decimal string",
        ));
    }
    let fractional_limit = usize::try_from(scale).unwrap_or(0);
    let loses_fraction = fraction.bytes().skip(fractional_limit).any(|b| b != b'0');
    let loses_integer = scale < 0
        && integer
            .bytes()
            .rev()
            .take(scale.unsigned_abs() as usize)
            .any(|b| b != b'0');
    if loses_fraction || loses_integer {
        return Err(invalid(
            "decimal literal loses precision at the column scale",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::{
        Array, Date32Array, Date64Array, Decimal128Array, TimestampNanosecondArray,
    };
    use serde_json::json;

    #[test]
    fn dates_and_timestamps_convert_without_precision_loss() {
        let date = json!({"type":"date", "value":"1969-12-31"});
        let array = typed_literal(&date, &DataType::Date32).unwrap();
        assert_eq!(
            array
                .as_any()
                .downcast_ref::<Date32Array>()
                .unwrap()
                .value(0),
            -1
        );
        let array = typed_literal(&date, &DataType::Date64).unwrap();
        assert_eq!(
            array
                .as_any()
                .downcast_ref::<Date64Array>()
                .unwrap()
                .value(0),
            -86_400_000
        );
        for (unit, value) in [
            ("s", -1),
            ("ms", -1000),
            ("us", -1_000_000),
            ("ns", -1_000_000_000),
        ] {
            let array = typed_literal(
                &json!({"type":"timestamp","value":value,"unit":unit,"timezone":"UTC"}),
                &DataType::Timestamp(TimeUnit::Nanosecond, Some("UTC".into())),
            )
            .unwrap();
            assert_eq!(
                array
                    .as_any()
                    .downcast_ref::<TimestampNanosecondArray>()
                    .unwrap()
                    .value(0),
                -1_000_000_000
            );
        }
        for unit in [
            TimeUnit::Second,
            TimeUnit::Millisecond,
            TimeUnit::Microsecond,
            TimeUnit::Nanosecond,
        ] {
            let array = typed_literal(
                &json!({"type":"timestamp","value":0,"unit":"ns"}),
                &DataType::Timestamp(unit, None),
            )
            .unwrap();
            assert_eq!(array.null_count(), 0);
        }
    }

    #[test]
    fn decimal_literals_are_exact_at_positive_and_negative_scales() {
        for dtype in [
            DataType::Decimal32(7, 2),
            DataType::Decimal64(7, 2),
            DataType::Decimal128(7, 2),
            DataType::Decimal256(7, 2),
        ] {
            let array =
                typed_literal(&json!({"type":"decimal","value":"-123.4500"}), &dtype).unwrap();
            assert_eq!(array.data_type(), &dtype);
            assert_eq!(array.null_count(), 0);
        }
        let array = typed_literal(
            &json!({"type":"decimal","value":"1200.00"}),
            &DataType::Decimal128(2, -2),
        )
        .unwrap();
        assert_eq!(
            array
                .as_any()
                .downcast_ref::<Decimal128Array>()
                .unwrap()
                .value(0),
            12
        );
        for value in ["0", "0.000", "+0.00", "-0.0"] {
            typed_literal(
                &json!({"type":"decimal","value":value}),
                &DataType::Decimal256(1, -10),
            )
            .unwrap();
        }
        typed_literal(&json!({"type":"decimal","value":"9999999999999999999999999999999999999999999999999999999999999999999999999999"}), &DataType::Decimal256(76, 0)).unwrap();
    }

    #[test]
    fn typed_literals_reject_coercion_rounding_and_overflow() {
        let mut cases = vec![
            (
                json!({"type":"date","value":"2026-02-30"}),
                DataType::Date32,
            ),
            (json!({"type":"date","value":"2026-1-01"}), DataType::Date32),
            (
                json!({"type":"date","value":"2026-01-01","extra":true}),
                DataType::Date32,
            ),
            (json!({"type":"date","value":0}), DataType::Date64),
            (json!({"type":"date","value":"2026-01-01"}), DataType::Int32),
            (
                json!({"type":"timestamp","value":1,"unit":"ns"}),
                DataType::Timestamp(TimeUnit::Microsecond, None),
            ),
            (
                json!({"type":"timestamp","value":-1,"unit":"ns"}),
                DataType::Timestamp(TimeUnit::Second, None),
            ),
            (
                json!({"type":"timestamp","value":i64::MAX,"unit":"s"}),
                DataType::Timestamp(TimeUnit::Nanosecond, None),
            ),
            (
                json!({"type":"timestamp","value":1,"unit":"us","timezone":"UTC"}),
                DataType::Timestamp(TimeUnit::Microsecond, None),
            ),
            (
                json!({"type":"timestamp","value":1,"unit":"us"}),
                DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            ),
            (
                json!({"type":"timestamp","value":1.5,"unit":"us"}),
                DataType::Timestamp(TimeUnit::Microsecond, None),
            ),
            (
                json!({"type":"timestamp","value":1,"unit":"minutes"}),
                DataType::Timestamp(TimeUnit::Microsecond, None),
            ),
            (
                json!({"type":"decimal","value":"999.99"}),
                DataType::Decimal128(4, 2),
            ),
            (
                json!({"type":"decimal","value":"12.001"}),
                DataType::Decimal128(6, 2),
            ),
            (
                json!({"type":"decimal","value":"1201"}),
                DataType::Decimal128(6, -2),
            ),
            (
                json!({"type":"decimal","value":1.23}),
                DataType::Decimal128(6, 2),
            ),
            (json!({"type":"decimal","value":"1.23"}), DataType::Utf8),
        ];
        for value in [
            "1e2", "NaN", "Infinity", " 1", "1.", ".1", "--1", "1.2.3", "",
        ] {
            cases.push((
                json!({"type":"decimal","value":value}),
                DataType::Decimal128(6, 2),
            ));
        }
        for (literal, dtype) in cases {
            assert!(
                matches!(
                    typed_literal(&literal, &dtype),
                    Err(InterchangeError::InvalidFilter(_))
                ),
                "{literal} {dtype}"
            );
        }
    }
}
