//! 論理型とIcebergの型の対応（仕様書 §10.1）。段階0で使う型だけを扱う。

use iceberg::spec::{PrimitiveType, Type};

use crate::error::{EngineError, Result};

/// 論理型の名前（`BIGINT`、`NUMBER(10,2)`、`VARCHAR(20)` など）からIcebergの型を決める。
pub fn iceberg_type(logical: &str) -> Result<Type> {
    let upper = logical.trim().to_ascii_uppercase();
    let (base, args) = match upper.find('(') {
        Some(i) => {
            let inner = upper[i + 1..]
                .strip_suffix(')')
                .ok_or_else(|| EngineError::syntax(format!("invalid type: {logical}")))?;
            (upper[..i].trim().to_string(), Some(inner.to_string()))
        }
        None => (upper.clone(), None),
    };
    let nums = || -> Result<Vec<u32>> {
        args.as_deref()
            .unwrap_or("")
            .split(',')
            .filter(|s| !s.trim().is_empty())
            .map(|s| {
                s.trim()
                    .parse::<u32>()
                    .map_err(|_| EngineError::syntax(format!("invalid type: {logical}")))
            })
            .collect()
    };
    let p = match base.as_str() {
        "NUMBER" | "DECIMAL" | "NUMERIC" => {
            let n = nums()?;
            let precision = n.first().copied().unwrap_or(38);
            let scale = n.get(1).copied().unwrap_or(0);
            if precision == 0 || precision > 38 || scale > precision {
                return Err(EngineError::syntax(format!(
                    "invalid precision or scale: {logical}"
                )));
            }
            PrimitiveType::Decimal { precision, scale }
        }
        "INT" | "INTEGER" | "BIGINT" | "SMALLINT" | "TINYINT" | "BYTEINT" => PrimitiveType::Long,
        "FLOAT" | "FLOAT4" | "FLOAT8" | "DOUBLE" | "DOUBLE PRECISION" | "REAL" => {
            PrimitiveType::Double
        }
        "VARCHAR" | "STRING" | "TEXT" | "CHAR" | "CHARACTER" => {
            if let Some(length) = args
                && !matches!(length.trim().parse::<u32>(), Ok(1..))
            {
                return Err(EngineError::syntax(format!(
                    "invalid character length: {logical}"
                )));
            }
            PrimitiveType::String
        }
        "VARIANT" | "OBJECT" | "ARRAY" => {
            if args.is_some() {
                return Err(EngineError::syntax(format!("invalid type: {logical}")));
            }
            PrimitiveType::String
        }
        "BINARY" | "VARBINARY" => PrimitiveType::Binary,
        "BOOLEAN" => PrimitiveType::Boolean,
        "DATE" => PrimitiveType::Date,
        "TIME" => PrimitiveType::Time,
        "TIMESTAMP" | "TIMESTAMP_NTZ" | "DATETIME" => PrimitiveType::Timestamp,
        "TIMESTAMP_LTZ" | "TIMESTAMP_TZ" => PrimitiveType::Timestamptz,
        _ => {
            return Err(EngineError::unsupported(format!(
                "type {logical} is not supported yet"
            )));
        }
    };
    Ok(Type::Primitive(p))
}
