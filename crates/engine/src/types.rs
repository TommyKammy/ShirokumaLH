//! 論理型とIcebergの型の対応（仕様書 §10.1）。段階0で使う型だけを扱う。

use std::sync::Arc;

use iceberg::spec::{ListType, NestedField, PrimitiveType, Type};
use shirokuma_core::vector::{VECTOR_ELEMENT_TYPE, VectorType};

use crate::error::{EngineError, ErrorCode, Result};

/// `VECTOR(FLOAT, n)` の次元を返す。別の型なら `None`。
/// 不正な `VECTOR` 宣言は仕様のとおり構文エラーまたは引数エラーにする。
pub(crate) fn vector_dimension(logical: &str) -> Result<Option<u32>> {
    let upper = logical.trim().to_ascii_uppercase();
    let base = upper
        .split_once('(')
        .map_or(upper.as_str(), |(b, _)| b.trim());
    if base != "VECTOR" {
        return Ok(None);
    }
    let invalid = || EngineError::syntax(format!("invalid type: {logical}"));
    let Some(open) = upper.find('(') else {
        return Err(invalid());
    };
    let inner = upper[open + 1..].strip_suffix(')').ok_or_else(invalid)?;
    let mut parts = inner.split(',').map(str::trim);
    let element = parts.next().ok_or_else(invalid)?;
    let dimension = parts.next().ok_or_else(invalid)?;
    if parts.next().is_some() {
        return Err(invalid());
    }
    if element != VECTOR_ELEMENT_TYPE {
        return Err(EngineError::new(
            ErrorCode::InvalidParameterValue,
            format!("VECTOR element type must be {VECTOR_ELEMENT_TYPE}."),
        ));
    }
    if dimension.is_empty() || !dimension.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid());
    }
    let dimension: u32 = dimension.parse().map_err(|_| invalid())?;
    let vector_type =
        VectorType::new(dimension).map_err(|err| EngineError::new(err.code, err.message))?;
    Ok(Some(vector_type.dimension()))
}

/// VECTORのIceberg型。要素は必須の単精度浮動小数点で、一意な要素フィールドIDを持つ。
pub(crate) fn vector_iceberg_type(element_id: i32) -> Type {
    Type::List(ListType::new(Arc::new(NestedField::list_element(
        element_id,
        Type::Primitive(PrimitiveType::Float),
        true,
    ))))
}

/// 新しく割り当てるフィールドIDを使ってIceberg型を作る。
/// `next_id` はVECTORの要素フィールドIDの割り当てにだけ進める。
pub(crate) fn iceberg_type_with_next_id(logical: &str, next_id: &mut i32) -> Result<Type> {
    if logical
        .split('(')
        .next()
        .unwrap_or_default()
        .trim()
        .eq_ignore_ascii_case("TIMESTAMP_TZ")
    {
        let id = *next_id;
        *next_id = id
            .checked_add(2)
            .ok_or_else(|| EngineError::internal("field id overflow"))?;
        return Ok(Type::Struct(iceberg::spec::StructType::new(vec![
            NestedField::optional(
                id,
                "__lh_utc_us",
                Type::Primitive(PrimitiveType::Timestamptz),
            )
            .into(),
            NestedField::optional(
                id + 1,
                "__lh_offset_minutes",
                Type::Primitive(PrimitiveType::Int),
            )
            .into(),
        ])));
    }
    if vector_dimension(logical)?.is_some() {
        let id = *next_id;
        *next_id = next_id
            .checked_add(1)
            .ok_or_else(|| EngineError::internal("field id overflow"))?;
        return Ok(vector_iceberg_type(id));
    }
    iceberg_type(logical)
}

/// 論理型の名前（`BIGINT`、`NUMBER(10,2)`、`VARCHAR(20)` など）からIcebergの型を決める。
pub fn iceberg_type(logical: &str) -> Result<Type> {
    if vector_dimension(logical)?.is_some() {
        return Ok(vector_iceberg_type(1));
    }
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
        "NUMBER" | "DECIMAL" | "NUMERIC" | "DEC" => {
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
        "VARCHAR" | "STRING" | "TEXT" | "CHAR" | "CHARACTER" | "CHAR VARYING"
        | "CHARACTER VARYING" => {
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
