// Copyright 2026 ShirokumaLH contributors
// Licensed under the Apache License, Version 2.0

use std::sync::Arc;

use adbc_core::error::Result;
use arrow_array::builder::{
    BinaryBuilder, BooleanBuilder, Int64Builder, StringBuilder, TimestampMicrosecondBuilder,
};
use arrow_array::{
    Array, ArrayRef, Date32Array, Decimal128Array, Float64Array, RecordBatch, StringArray,
    Time64MicrosecondArray,
};
use arrow_schema::{DataType, Field, Schema, SchemaRef, TimeUnit};
use serde_json::Value;

use crate::error::{invalid_data, not_implemented};

#[derive(Clone, Debug)]
pub struct TableData {
    pub schema: SchemaRef,
    pub batches: Vec<RecordBatch>,
}

fn with_query_id(mut message: String, query_id: Option<&str>) -> adbc_core::error::Error {
    if let Some(id) = query_id {
        message.push_str(&format!(" (query_id={id})"));
    }
    let mut error = invalid_data(message);
    if let Some(id) = query_id {
        error
            .details
            .get_or_insert_with(Vec::new)
            .push(("query_id".to_owned(), id.as_bytes().to_vec()));
    }
    error
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ControlType {
    Text,
    Int,
    Bool,
    Timestamp,
    Float,
    Decimal(u8, u8),
    Binary,
    Date,
    Time,
}

impl ControlType {
    fn arrow_type(self) -> DataType {
        match self {
            Self::Text => DataType::Utf8,
            Self::Int => DataType::Int64,
            Self::Bool => DataType::Boolean,
            Self::Timestamp => DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            Self::Float => DataType::Float64,
            Self::Decimal(precision, scale) => DataType::Decimal128(precision, scale as i8),
            Self::Binary => DataType::Binary,
            Self::Date => DataType::Date32,
            Self::Time => DataType::Time64(TimeUnit::Microsecond),
        }
    }
}

fn decimal_args(kind: &str, args: Option<&str>) -> std::result::Result<(u8, u8), String> {
    let invalid = || format!("invalid control column type '{kind}'");
    let (precision, scale) = match args {
        None => (38u32, 0u32),
        Some(inner) => {
            if inner.trim().is_empty() {
                return Err(invalid());
            }
            let mut parts = inner.split(',');
            let precision = parts
                .next()
                .and_then(|part| part.trim().parse::<u32>().ok())
                .ok_or_else(invalid)?;
            let scale = match parts.next() {
                Some(part) => part.trim().parse::<u32>().map_err(|_| invalid())?,
                None => 0,
            };
            if parts.next().is_some() {
                return Err(invalid());
            }
            (precision, scale)
        }
    };
    if precision == 0 || precision > 38 || scale > precision {
        return Err(format!(
            "unsupported control column type '{kind}': precision/scale out of range"
        ));
    }
    Ok((precision as u8, scale as u8))
}

fn parse_control_type(kind: &str) -> std::result::Result<ControlType, String> {
    let trimmed = kind.trim();
    if trimmed.is_empty() {
        return Err("unsupported control column type ''".to_owned());
    }
    let lower = trimmed.to_ascii_lowercase();
    let (base_raw, args) = match lower.find('(') {
        Some(index) => {
            let rest = lower[index + 1..]
                .strip_suffix(')')
                .ok_or_else(|| format!("invalid control column type '{kind}'"))?;
            (lower[..index].trim(), Some(rest))
        }
        None => (lower.as_str(), None),
    };
    let base = base_raw.split_whitespace().collect::<Vec<_>>().join(" ");
    match base.as_str() {
        "text" | "varchar" | "string" | "utf8" | "char" | "character" | "character varying"
        | "char varying" | "nvarchar" | "nchar" | "varchar2" | "variant" | "object" | "array" => {
            Ok(ControlType::Text)
        }
        "int" | "integer" | "bigint" | "int64" | "long" | "smallint" | "tinyint" | "byteint"
        | "int32" | "int16" | "int8" => Ok(ControlType::Int),
        "bool" | "boolean" => Ok(ControlType::Bool),
        "timestamp"
        | "timestamp_ltz"
        | "timestamp_ntz"
        | "timestamp_tz"
        | "timestamptz"
        | "datetime"
        | "timestamp with time zone"
        | "timestamp without time zone"
        | "timestamp with local time zone" => Ok(ControlType::Timestamp),
        "float" | "float4" | "float8" | "double" | "double precision" | "real" => {
            Ok(ControlType::Float)
        }
        "binary" | "varbinary" | "bytea" => Ok(ControlType::Binary),
        "date" => Ok(ControlType::Date),
        "time" | "time with time zone" | "time without time zone" => Ok(ControlType::Time),
        "number" | "decimal" | "decimal128" | "numeric" | "dec" | "fixed" => {
            let (precision, scale) = decimal_args(kind, args)?;
            Ok(ControlType::Decimal(precision, scale))
        }
        _ => Err(format!("unsupported control column type '{kind}'")),
    }
}

fn parse_i64(value: &Value, column: &str) -> std::result::Result<Option<i64>, String> {
    match value {
        Value::Null => Ok(None),
        Value::Number(number) => number
            .as_i64()
            .map(Some)
            .ok_or_else(|| format!("column '{column}' contains a non-integer value")),
        Value::String(text) => text
            .parse::<i64>()
            .map(Some)
            .map_err(|_| format!("column '{column}' contains a non-integer value")),
        _ => Err(format!("column '{column}' contains a non-integer value")),
    }
}

fn parse_float(value: &Value, column: &str) -> std::result::Result<Option<f64>, String> {
    let parsed = match value {
        Value::Null => return Ok(None),
        Value::Number(number) => number
            .as_f64()
            .ok_or_else(|| format!("column '{column}' contains a non-numeric value"))?,
        Value::String(text) => text
            .parse::<f64>()
            .map_err(|_| format!("column '{column}' contains a non-numeric value"))?,
        _ => return Err(format!("column '{column}' contains a non-numeric value")),
    };
    if !parsed.is_finite() {
        return Err(format!("column '{column}' contains a non-finite value"));
    }
    Ok(Some(parsed))
}

fn parse_bool(value: &Value, column: &str) -> std::result::Result<Option<bool>, String> {
    match value {
        Value::Null => Ok(None),
        Value::Bool(value) => Ok(Some(*value)),
        _ => Err(format!("column '{column}' contains a non-boolean value")),
    }
}

fn parse_text(value: &Value, column: &str) -> std::result::Result<Option<String>, String> {
    match value {
        Value::Null => Ok(None),
        Value::String(text) => Ok(Some(text.clone())),
        _ => Err(format!("column '{column}' contains a non-string value")),
    }
}

fn parse_binary(value: &Value, column: &str) -> std::result::Result<Option<Vec<u8>>, String> {
    match value {
        Value::Null => Ok(None),
        Value::String(text) => Ok(Some(text.as_bytes().to_vec())),
        _ => Err(format!("column '{column}' contains a non-binary value")),
    }
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let yoe = year - era * 400;
    let month_i = i64::from(month);
    let mp = if month > 2 { month_i - 3 } else { month_i + 9 };
    let doy = (153 * mp + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn parse_date(value: &Value, column: &str) -> std::result::Result<Option<i32>, String> {
    match value {
        Value::Null => Ok(None),
        Value::Number(number) => number
            .as_i64()
            .and_then(|days| i32::try_from(days).ok())
            .map(Some)
            .ok_or_else(|| format!("column '{column}' contains an invalid date")),
        Value::String(text) => {
            let mut parts = text.split('-');
            let year = parts
                .next()
                .and_then(|part| part.parse::<i64>().ok())
                .ok_or_else(|| format!("column '{column}' contains an invalid date"))?;
            let month = parts
                .next()
                .and_then(|part| part.parse::<u32>().ok())
                .ok_or_else(|| format!("column '{column}' contains an invalid date"))?;
            let day = parts
                .next()
                .and_then(|part| part.parse::<u32>().ok())
                .ok_or_else(|| format!("column '{column}' contains an invalid date"))?;
            if parts.next().is_some()
                || !(1..=12).contains(&month)
                || day == 0
                || day > days_in_month(year, month)
            {
                return Err(format!("column '{column}' contains an invalid date"));
            }
            let days = days_from_civil(year, month, day);
            i32::try_from(days)
                .map(Some)
                .map_err(|_| format!("column '{column}' contains an out-of-range date"))
        }
        _ => Err(format!("column '{column}' contains an invalid date")),
    }
}

fn parse_time_micros(text: &str) -> Option<i64> {
    let (clock, fraction) = match text.split_once('.') {
        Some((clock, fraction)) => (clock, Some(fraction)),
        None => (text, None),
    };
    let mut parts = clock.split(':');
    let hour = parts.next()?.parse::<i64>().ok()?;
    let minute = parts.next()?.parse::<i64>().ok()?;
    let second = parts.next()?.parse::<i64>().ok()?;
    if parts.next().is_some()
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=59).contains(&second)
    {
        return None;
    }
    let micros = match fraction {
        None => 0i64,
        Some(fraction) => {
            if fraction.is_empty()
                || fraction.len() > 6
                || !fraction.bytes().all(|b| b.is_ascii_digit())
            {
                return None;
            }
            let value = fraction.parse::<i64>().ok()?;
            value * 10i64.pow((6 - fraction.len()) as u32)
        }
    };
    Some(((hour * 60 + minute) * 60 + second) * 1_000_000 + micros)
}

fn parse_time(value: &Value, column: &str) -> std::result::Result<Option<i64>, String> {
    match value {
        Value::Null => Ok(None),
        Value::Number(number) => number
            .as_i64()
            .filter(|micros| (0..86_400_000_000).contains(micros))
            .map(Some)
            .ok_or_else(|| format!("column '{column}' contains an invalid time")),
        Value::String(text) => parse_time_micros(text)
            .map(Some)
            .ok_or_else(|| format!("column '{column}' contains an invalid time")),
        _ => Err(format!("column '{column}' contains an invalid time")),
    }
}

fn decimal_to_scaled(
    text: &str,
    precision: u8,
    scale: u8,
    column: &str,
) -> std::result::Result<i128, String> {
    let error = || format!("column '{column}' contains an invalid fixed-decimal value");
    if text.is_empty() || text.trim() != text {
        return Err(error());
    }
    let (negative, unsigned) = if let Some(rest) = text.strip_prefix('-') {
        (true, rest)
    } else if let Some(rest) = text.strip_prefix('+') {
        (false, rest)
    } else {
        (false, text)
    };
    let (mantissa, exponent) = match unsigned.find(['e', 'E']) {
        Some(index) => {
            let exponent_text = &unsigned[index + 1..];
            if exponent_text.is_empty() {
                return Err(error());
            }
            let exponent = exponent_text.parse::<i64>().map_err(|_| error())?;
            (&unsigned[..index], exponent)
        }
        None => (unsigned, 0),
    };
    if mantissa.contains(['e', 'E']) {
        return Err(error());
    }
    let (integer_part, fraction_part) = match mantissa.split_once('.') {
        Some((integer, fraction)) => (integer, fraction),
        None => (mantissa, ""),
    };
    if integer_part.is_empty() && fraction_part.is_empty() {
        return Err(error());
    }
    if !integer_part.bytes().all(|b| b.is_ascii_digit())
        || !fraction_part.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(error());
    }
    let digits = format!("{integer_part}{fraction_part}");
    let trimmed = digits.trim_start_matches('0');
    if trimmed.is_empty() {
        return Ok(0);
    }
    let mut significant: Vec<u8> = trimmed.bytes().collect();
    let fraction_len = i64::try_from(fraction_part.len()).map_err(|_| error())?;
    let scale_i = i64::from(scale);
    let mut shift = scale_i
        .checked_sub(fraction_len)
        .and_then(|value| value.checked_add(exponent))
        .ok_or_else(error)?;
    if shift > i64::from(precision) {
        return Err(error());
    }
    if shift < 0 {
        let drop = usize::try_from(-shift).map_err(|_| error())?;
        if drop >= significant.len() {
            return Err(error());
        }
        let split = significant.len() - drop;
        if significant[split..].iter().any(|digit| *digit != b'0') {
            return Err(error());
        }
        significant.truncate(split);
        shift = 0;
    }
    if significant.len() + shift as usize > precision as usize {
        return Err(error());
    }
    significant.extend(std::iter::repeat_n(b'0', shift as usize));
    let mut value = 0i128;
    for digit in significant {
        value = value
            .checked_mul(10)
            .and_then(|current| current.checked_add(i128::from(digit - b'0')))
            .ok_or_else(error)?;
    }
    Ok(if negative { -value } else { value })
}

fn parse_decimal(
    value: &Value,
    precision: u8,
    scale: u8,
    column: &str,
) -> std::result::Result<Option<i128>, String> {
    match value {
        Value::Null => Ok(None),
        Value::String(text) => decimal_to_scaled(text, precision, scale, column).map(Some),
        Value::Number(number) => {
            decimal_to_scaled(&number.to_string(), precision, scale, column).map(Some)
        }
        _ => Err(format!(
            "column '{column}' contains an invalid fixed-decimal value"
        )),
    }
}

fn convert_value<T>(
    value: &Value,
    column: &str,
    query_id: Option<&str>,
    parser: impl Fn(&Value, &str) -> std::result::Result<Option<T>, String>,
) -> Result<Option<T>> {
    parser(value, column).map_err(|message| with_query_id(message, query_id))
}

/// Convert an Edge control-plane JSON result (`{columns:[{name,type}], rows}`)
/// into typed Arrow data. The core types (`text`, `int`, `bool`, `timestamp`)
/// and SQL type names emitted by the edge (for example `VARCHAR`,
/// `NUMBER(38,9)`, `DECIMAL(10,2)`, `BIGINT`, `TIMESTAMP_LTZ`) are accepted.
pub fn control_to_table(body: &[u8], query_id: Option<&str>) -> Result<TableData> {
    let value: Value = serde_json::from_slice(body)
        .map_err(|_| with_query_id("response is not valid JSON".into(), query_id))?;
    let Some(object) = value.as_object() else {
        return Err(with_query_id(
            "JSON response is not an object".into(),
            query_id,
        ));
    };
    if object.contains_key("transfer") {
        return Err({
            let mut error =
                not_implemented("transfer responses are not supported by this ADBC driver");
            if let Some(id) = query_id {
                error.message.push_str(&format!(" (query_id={id})"));
                error.details = Some(vec![("query_id".to_owned(), id.as_bytes().to_vec())]);
            }
            error
        });
    }
    let columns = object
        .get("columns")
        .and_then(Value::as_array)
        .ok_or_else(|| with_query_id("JSON response has no columns array".into(), query_id))?;
    let rows = object
        .get("rows")
        .and_then(Value::as_array)
        .ok_or_else(|| with_query_id("JSON response has no rows array".into(), query_id))?;

    let mut fields = Vec::with_capacity(columns.len());
    let mut specs: Vec<(String, ControlType)> = Vec::with_capacity(columns.len());
    for column in columns {
        let Some(column) = column.as_object() else {
            return Err(with_query_id(
                "column entry is not an object".into(),
                query_id,
            ));
        };
        let name = column
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| with_query_id("column entry has no name".into(), query_id))?;
        let kind = column
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| with_query_id("column entry has no type".into(), query_id))?;
        let control_type =
            parse_control_type(kind).map_err(|message| with_query_id(message, query_id))?;
        fields.push(Field::new(name, control_type.arrow_type(), true));
        specs.push((name.to_owned(), control_type));
    }
    let schema = Arc::new(Schema::new(fields));

    for (row_index, row) in rows.iter().enumerate() {
        let Some(row) = row.as_array() else {
            return Err(with_query_id(
                format!("row {row_index} is not an array"),
                query_id,
            ));
        };
        if row.len() != specs.len() {
            return Err(with_query_id(
                format!(
                    "row {row_index} has {} values but {} columns",
                    row.len(),
                    specs.len()
                ),
                query_id,
            ));
        }
    }

    let mut arrays: Vec<ArrayRef> = Vec::with_capacity(specs.len());
    for (column_index, (name, control_type)) in specs.iter().enumerate() {
        let values = rows.iter().map(|row| &row[column_index]);
        let array: ArrayRef = match control_type {
            ControlType::Text => {
                let mut builder = StringBuilder::new();
                for value in values {
                    match parse_text(value, name)
                        .map_err(|message| with_query_id(message, query_id))?
                    {
                        Some(text) => builder.append_value(text),
                        None => builder.append_null(),
                    }
                }
                Arc::new(builder.finish())
            }
            ControlType::Int => {
                let mut builder = Int64Builder::new();
                for value in values {
                    match convert_value(value, name, query_id, parse_i64)? {
                        Some(number) => builder.append_value(number),
                        None => builder.append_null(),
                    }
                }
                Arc::new(builder.finish())
            }
            ControlType::Bool => {
                let mut builder = BooleanBuilder::new();
                for value in values {
                    match convert_value(value, name, query_id, parse_bool)? {
                        Some(flag) => builder.append_value(flag),
                        None => builder.append_null(),
                    }
                }
                Arc::new(builder.finish())
            }
            ControlType::Timestamp => {
                let mut builder = TimestampMicrosecondBuilder::new().with_timezone("UTC");
                for value in values {
                    match convert_value(value, name, query_id, parse_i64)? {
                        Some(micros) => builder.append_value(micros),
                        None => builder.append_null(),
                    }
                }
                Arc::new(builder.finish())
            }
            ControlType::Float => {
                let mut parsed = Vec::new();
                for value in values {
                    parsed.push(convert_value(value, name, query_id, parse_float)?);
                }
                Arc::new(Float64Array::from(parsed))
            }
            ControlType::Decimal(precision, scale) => {
                let mut parsed = Vec::new();
                for value in values {
                    parsed.push(
                        parse_decimal(value, *precision, *scale, name)
                            .map_err(|message| with_query_id(message, query_id))?,
                    );
                }
                let array = Decimal128Array::from(parsed)
                    .with_precision_and_scale(*precision, *scale as i8)
                    .map_err(|e| {
                        with_query_id(
                            format!("cannot build fixed-decimal column '{name}': {e}"),
                            query_id,
                        )
                    })?;
                Arc::new(array)
            }
            ControlType::Binary => {
                let mut builder = BinaryBuilder::new();
                for value in values {
                    match convert_value(value, name, query_id, parse_binary)? {
                        Some(bytes) => builder.append_value(bytes),
                        None => builder.append_null(),
                    }
                }
                Arc::new(builder.finish())
            }
            ControlType::Date => {
                let mut parsed = Vec::new();
                for value in values {
                    parsed.push(convert_value(value, name, query_id, parse_date)?);
                }
                Arc::new(Date32Array::from(parsed))
            }
            ControlType::Time => {
                let mut parsed = Vec::new();
                for value in values {
                    parsed.push(convert_value(value, name, query_id, parse_time)?);
                }
                Arc::new(Time64MicrosecondArray::from(parsed))
            }
        };
        arrays.push(array);
    }

    let batches = if schema.fields().is_empty() {
        Vec::new()
    } else {
        vec![
            RecordBatch::try_new(Arc::clone(&schema), arrays).map_err(|e| {
                with_query_id(format!("cannot build control result: {e}"), query_id)
            })?,
        ]
    };
    Ok(TableData { schema, batches })
}

pub fn field_index(schema: &Schema, name: &str) -> Result<usize> {
    schema
        .fields()
        .iter()
        .position(|f| f.name() == name)
        .ok_or_else(|| invalid_data(format!("result is missing column '{name}'")))
}

pub fn string_values(table: &TableData, name: &str) -> Result<Vec<Option<String>>> {
    let index = field_index(&table.schema, name)?;
    let mut out = Vec::new();
    for batch in &table.batches {
        let column = batch.column(index);
        let Some(array) = column.as_any().downcast_ref::<StringArray>() else {
            return Err(invalid_data(format!(
                "column '{name}' is not a UTF-8 string column"
            )));
        };
        for row in 0..array.len() {
            out.push(if array.is_null(row) {
                None
            } else {
                Some(array.value(row).to_owned())
            });
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow_array::types::TimestampMicrosecondType;
    use arrow_array::{Array, BooleanArray, Int64Array, PrimitiveArray};

    #[test]
    fn converts_control_types_and_nulls() {
        let body = br#"{
            "columns":[
                {"name":"txt","type":"text"},
                {"name":"n","type":"int"},
                {"name":"flag","type":"bool"},
                {"name":"ts","type":"timestamp"}
            ],
            "rows":[
                ["a","42",true,"1798243200000000"],
                [null,null,null,null]
            ]
        }"#;
        let data = control_to_table(body, Some("qid")).unwrap();
        assert_eq!(data.schema.field(0).data_type(), &DataType::Utf8);
        assert_eq!(data.schema.field(1).data_type(), &DataType::Int64);
        assert_eq!(data.schema.field(2).data_type(), &DataType::Boolean);
        assert_eq!(
            data.schema.field(3).data_type(),
            &DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into()))
        );
        let batch = &data.batches[0];
        assert_eq!(batch.num_rows(), 2);
        let txt = batch
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        assert_eq!(txt.value(0), "a");
        assert!(txt.is_null(1));
        let n = batch
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .unwrap();
        assert_eq!(n.value(0), 42);
        assert!(n.is_null(1));
        let flag = batch
            .column(2)
            .as_any()
            .downcast_ref::<BooleanArray>()
            .unwrap();
        assert!(flag.value(0));
        assert!(flag.is_null(1));
        let ts = batch
            .column(3)
            .as_any()
            .downcast_ref::<PrimitiveArray<TimestampMicrosecondType>>()
            .unwrap();
        assert_eq!(ts.value(0), 1798243200000000);
        assert!(ts.is_null(1));
    }

    #[test]
    fn converts_sql_type_names_and_fixed_decimals() {
        let body = br#"{
            "columns":[
                {"name":"v","type":"VARCHAR"},
                {"name":"b","type":"BIGINT"},
                {"name":"f","type":"DOUBLE"},
                {"name":"fixed","type":"NUMBER(38,9)"},
                {"name":"dec","type":"DECIMAL(10,2)"},
                {"name":"d","type":"DATE"},
                {"name":"t","type":"TIME"},
                {"name":"flag","type":"BOOLEAN"},
                {"name":"ts","type":"TIMESTAMP_LTZ"}
            ],
            "rows":[
                ["hello","9007199254740993",1.5,"12345678901234567890123456789.123456789","123.45","2026-12-26","12:34:56.789012",true,"1798243200000000"],
                [null,null,null,null,null,null,null,null,null]
            ]
        }"#;
        let data = control_to_table(body, Some("qid")).unwrap();
        assert_eq!(data.schema.field(0).data_type(), &DataType::Utf8);
        assert_eq!(data.schema.field(1).data_type(), &DataType::Int64);
        assert_eq!(data.schema.field(2).data_type(), &DataType::Float64);
        assert_eq!(
            data.schema.field(3).data_type(),
            &DataType::Decimal128(38, 9)
        );
        assert_eq!(
            data.schema.field(4).data_type(),
            &DataType::Decimal128(10, 2)
        );
        assert_eq!(data.schema.field(5).data_type(), &DataType::Date32);
        assert_eq!(
            data.schema.field(6).data_type(),
            &DataType::Time64(TimeUnit::Microsecond)
        );
        assert_eq!(data.schema.field(7).data_type(), &DataType::Boolean);
        assert_eq!(
            data.schema.field(8).data_type(),
            &DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into()))
        );
        let batch = &data.batches[0];
        let n = batch
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .unwrap();
        assert_eq!(n.value(0), 9_007_199_254_740_993);
        let fixed = batch
            .column(3)
            .as_any()
            .downcast_ref::<Decimal128Array>()
            .unwrap();
        assert_eq!(
            fixed.value_as_string(0),
            "12345678901234567890123456789.123456789"
        );
        let dec = batch
            .column(4)
            .as_any()
            .downcast_ref::<Decimal128Array>()
            .unwrap();
        assert_eq!(dec.value_as_string(0), "123.45");
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        let date = batch
            .column(5)
            .as_any()
            .downcast_ref::<Date32Array>()
            .unwrap();
        assert_eq!(date.value(0), days_from_civil(2026, 12, 26) as i32);
        let time = batch
            .column(6)
            .as_any()
            .downcast_ref::<Time64MicrosecondArray>()
            .unwrap();
        assert_eq!(time.value(0), 45_296_789_012);
        assert!(batch.column(0).is_null(1));
        assert!(batch.column(3).is_null(1));

        let numeric = br#"{
            "columns":[
                {"name":"raw_number","type":"NUMBER(38,9)"},
                {"name":"short","type":"DECIMAL(10,2)"},
                {"name":"negative","type":"DECIMAL(10,2)"}
            ],
            "rows":[["12345678901234567890123456789.123456789","12.3",-0.5]]
        }"#;
        let data = control_to_table(numeric, None).unwrap();
        let batch = &data.batches[0];
        let raw = batch
            .column(0)
            .as_any()
            .downcast_ref::<Decimal128Array>()
            .unwrap();
        assert_eq!(
            raw.value_as_string(0),
            "12345678901234567890123456789.123456789"
        );
        let short = batch
            .column(1)
            .as_any()
            .downcast_ref::<Decimal128Array>()
            .unwrap();
        assert_eq!(short.value_as_string(0), "12.30");
        let negative = batch
            .column(2)
            .as_any()
            .downcast_ref::<Decimal128Array>()
            .unwrap();
        assert_eq!(negative.value_as_string(0), "-0.50");
    }

    #[test]
    fn rejects_invalid_control_payloads() {
        let unknown = br#"{"columns":[{"name":"x","type":"geography"}],"rows":[]}"#;
        let error = control_to_table(unknown, Some("qid")).unwrap_err();
        assert!(error.message.contains("unsupported control column type"));
        let bad_decimal = br#"{"columns":[{"name":"x","type":"NUMBER(5,2)"}],"rows":[["1.234"]]}"#;
        assert!(control_to_table(bad_decimal, Some("qid")).is_err());
        let width = br#"{"columns":[{"name":"x","type":"text"}],"rows":[["a","b"]]}"#;
        let error = control_to_table(width, Some("qid")).unwrap_err();
        assert!(error.message.contains("qid"));
        let transfer = br#"{"transfer":"ticket"}"#;
        assert_eq!(
            control_to_table(transfer, None).unwrap_err().status,
            adbc_core::error::Status::NotImplemented
        );
    }
}
