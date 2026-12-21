//! Parse the Snowflake table version as data. Never evaluate user SQL during binding.
use crate::classify::{normalize_ident, normalize_name};
use crate::query::arguments;
use shirokuma_core::error::{Error, ErrorCode, Result};
use sqlparser::ast::{
    BinaryOperator, Expr, FunctionArg, FunctionArgExpr, FunctionArgOperator, TableVersion,
    UnaryOperator, Value,
};

#[derive(Debug, PartialEq, Eq)]
pub struct Selector {
    pub before: bool,
    pub point: Point,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Point {
    Timestamp(String),
    Offset(i64),
    Statement(u128),
}

fn invalid() -> Error {
    Error::new(
        ErrorCode::InvalidParameterValue,
        "Expected a constant TIMESTAMP, non-positive OFFSET in seconds, or STATEMENT query ID.",
    )
}

fn seconds(expr: &Expr) -> Option<i64> {
    match expr {
        Expr::Value(v) => match &v.value {
            Value::Number(n, false) => n.parse().ok(),
            _ => None,
        },
        Expr::Nested(e) => seconds(e),
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => seconds(expr)?.checked_neg(),
        Expr::BinaryOp { left, op, right } => {
            let (a, b) = (seconds(left)?, seconds(right)?);
            match op {
                BinaryOperator::Multiply => a.checked_mul(b),
                BinaryOperator::Plus => a.checked_add(b),
                BinaryOperator::Minus => a.checked_sub(b),
                BinaryOperator::Divide if a.checked_rem(b)? == 0 => a.checked_div(b),
                _ => None,
            }
        }
        _ => None,
    }
}

fn literal(v: &Value) -> Option<&str> {
    match v {
        Value::SingleQuotedString(text) => Some(text),
        _ => None,
    }
}

fn timestamp(expr: &Expr) -> Option<&str> {
    let timestamp_type = |ty: &sqlparser::ast::DataType| {
        matches!(
            ty.to_string().to_ascii_uppercase().as_str(),
            "TIMESTAMP" | "TIMESTAMP_TZ" | "TIMESTAMP_LTZ" | "TIMESTAMP_NTZ"
        )
    };
    match expr {
        Expr::Value(v) => literal(&v.value),
        Expr::TypedString(s) if timestamp_type(&s.data_type) => literal(&s.value.value),
        Expr::Cast {
            expr,
            data_type,
            format: None,
            ..
        } if timestamp_type(data_type) => timestamp(expr),
        Expr::Function(f) => {
            let parts = normalize_name(&f.name)?;
            let [name] = parts.as_slice() else {
                return None;
            };
            if !matches!(
                name.as_str(),
                "TO_TIMESTAMP" | "TO_TIMESTAMP_TZ" | "TO_TIMESTAMP_LTZ" | "TO_TIMESTAMP_NTZ"
            ) {
                return None;
            }
            let [FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::Value(v)))] = arguments(f)?
            else {
                return None;
            };
            literal(&v.value)
        }
        _ => None,
    }
}

pub fn parse_selector(sql: &str) -> Result<Selector> {
    parse(&TableVersion::Function(crate::query::parse_expr(sql)?))
}

pub(crate) fn parse(version: &TableVersion) -> Result<Selector> {
    let TableVersion::Function(Expr::Function(f)) = version else {
        return Err(Error::new(
            ErrorCode::FeatureNotSupported,
            "Expected AT or BEFORE.",
        ));
    };
    let before = match normalize_name(&f.name).as_deref() {
        Some([n]) if n == "AT" => false,
        Some([n]) if n == "BEFORE" => true,
        _ => return Err(invalid()),
    };
    let [
        FunctionArg::Named {
            name,
            arg: FunctionArgExpr::Expr(expr),
            operator: FunctionArgOperator::RightArrow,
        },
    ] = arguments(f).ok_or_else(invalid)?
    else {
        return Err(invalid());
    };
    let point = match normalize_ident(name).as_str() {
        "OFFSET" => Point::Offset(seconds(expr).filter(|v| *v <= 0).ok_or_else(invalid)?),
        "TIMESTAMP" => Point::Timestamp(timestamp(expr).ok_or_else(invalid)?.to_owned()),
        "STATEMENT" => {
            let Expr::Value(v) = expr else {
                return Err(invalid());
            };
            let id = literal(&v.value).ok_or_else(invalid)?;
            if id.len() != 36
                || !id.bytes().enumerate().all(|(i, b)| match i {
                    8 | 13 | 18 | 23 => b == b'-',
                    _ => b.is_ascii_hexdigit(),
                })
            {
                return Err(invalid());
            }
            Point::Statement(u128::from_str_radix(&id.replace('-', ""), 16).map_err(|_| invalid())?)
        }
        _ => return Err(invalid()),
    };
    Ok(Selector { before, point })
}
