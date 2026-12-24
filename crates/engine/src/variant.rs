//! Semi-structured data stored as JSON text in Iceberg strings (spec §10.1.1).
//!
//! The control plane keeps VARIANT / OBJECT / ARRAY as distinct logical types;
//! the engine receives their column names in the table binding, validates every
//! write, and rewrites JSON paths, casts and FLATTEN into checked scalar UDFs.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::ControlFlow;
use std::sync::Arc;

use datafusion::arrow::array::{
    Array, ArrayRef, BooleanArray, Int64Array, ListBuilder, StringArray, StringBuilder,
};
use datafusion::arrow::compute::cast;
use datafusion::arrow::datatypes::{DataType, Field};
use datafusion::common::{Result as DFResult, ScalarValue};
use datafusion::error::DataFusionError;
use datafusion::logical_expr::{
    ColumnarValue, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature, TypeSignature,
    Volatility,
};
use datafusion::prelude::SessionContext;
use datafusion::sql::parser::Statement as DFStatement;
use datafusion::sql::sqlparser::ast::{
    self, Expr, FunctionArg, FunctionArgExpr, FunctionArguments, Ident, JsonPathElem, ObjectName,
    ObjectNamePart, Query, Select, SelectItem, SelectItemQualifiedWildcardKind, SetExpr,
    TableAlias, TableFactor, TableWithJoins, Visit, VisitMut, Visitor, VisitorMut,
    WildcardAdditionalOptions,
};
use datafusion::sql::sqlparser::dialect::SnowflakeDialect;
use datafusion::sql::sqlparser::parser::Parser;

use crate::engine::{
    Binding as EngineBinding, StreamBinding as EngineStreamBinding,
    ViewBinding as EngineViewBinding,
};
use crate::error::{EngineError, ErrorCode, Result};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Json {
    Null,
    Bool(bool),
    Number(String),
    String(String),
    Array(Vec<Json>),
    Object(Vec<(String, Json)>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JsonError;

struct JsonParser<'a> {
    bytes: &'a [u8],
    text: &'a str,
    pos: usize,
    depth: usize,
}

impl<'a> JsonParser<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            bytes: text.as_bytes(),
            text,
            pos: 0,
            depth: 0,
        }
    }

    fn ws(&mut self) {
        while matches!(self.bytes.get(self.pos), Some(b' ' | b'\n' | b'\r' | b'\t')) {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn value(&mut self) -> std::result::Result<Json, JsonError> {
        self.ws();
        let Some(b) = self.peek() else {
            return Err(JsonError);
        };
        self.depth += 1;
        if self.depth > 128 {
            return Err(JsonError);
        }
        let out = match b {
            b'"' => self.string().map(Json::String),
            b'{' => self.object(),
            b'[' => self.array(),
            b't' => self.literal("true").map(|_| Json::Bool(true)),
            b'f' => self.literal("false").map(|_| Json::Bool(false)),
            b'n' => self.literal("null").map(|_| Json::Null),
            b'-' | b'0'..=b'9' => self.number().map(Json::Number),
            _ => Err(JsonError),
        }?;
        self.depth -= 1;
        Ok(out)
    }

    fn literal(&mut self, expected: &str) -> std::result::Result<(), JsonError> {
        if self.text[self.pos..].starts_with(expected) {
            self.pos += expected.len();
            Ok(())
        } else {
            Err(JsonError)
        }
    }

    fn number(&mut self) -> std::result::Result<String, JsonError> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => {
                self.pos += 1;
                if matches!(self.peek(), Some(b'0'..=b'9')) {
                    return Err(JsonError);
                }
            }
            Some(b'1'..=b'9') => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err(JsonError),
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(JsonError);
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(JsonError);
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        Ok(self.text[start..self.pos].to_string())
    }

    fn string(&mut self) -> std::result::Result<String, JsonError> {
        if self.peek() != Some(b'"') {
            return Err(JsonError);
        }
        self.pos += 1;
        let mut out = String::new();
        let mut plain_start = self.pos;
        loop {
            let Some(b) = self.peek() else {
                return Err(JsonError);
            };
            match b {
                b'"' => {
                    out.push_str(&self.text[plain_start..self.pos]);
                    self.pos += 1;
                    return Ok(out);
                }
                b'\\' => {
                    out.push_str(&self.text[plain_start..self.pos]);
                    self.pos += 1;
                    let Some(esc) = self.peek() else {
                        return Err(JsonError);
                    };
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let first = self.hex4()?;
                            let c = if (0xD800..=0xDBFF).contains(&first) {
                                if self.bytes.get(self.pos..self.pos + 2) != Some(b"\\u") {
                                    return Err(JsonError);
                                }
                                self.pos += 2;
                                let second = self.hex4()?;
                                if !(0xDC00..=0xDFFF).contains(&second) {
                                    return Err(JsonError);
                                }
                                let cp = 0x10000
                                    + (((first as u32) - 0xD800) << 10)
                                    + ((second as u32) - 0xDC00);
                                char::from_u32(cp).ok_or(JsonError)?
                            } else if (0xDC00..=0xDFFF).contains(&first) {
                                return Err(JsonError);
                            } else {
                                char::from_u32(first as u32).ok_or(JsonError)?
                            };
                            out.push(c);
                        }
                        _ => return Err(JsonError),
                    }
                    plain_start = self.pos;
                }
                0..=0x1f => return Err(JsonError),
                _ => self.pos += 1,
            }
        }
    }

    fn hex4(&mut self) -> std::result::Result<u16, JsonError> {
        let mut value = 0u16;
        for _ in 0..4 {
            let Some(b) = self.peek() else {
                return Err(JsonError);
            };
            let digit = match b {
                b'0'..=b'9' => b - b'0',
                b'a'..=b'f' => b - b'a' + 10,
                b'A'..=b'F' => b - b'A' + 10,
                _ => return Err(JsonError),
            };
            value = (value << 4) | u16::from(digit);
            self.pos += 1;
        }
        Ok(value)
    }

    fn array(&mut self) -> std::result::Result<Json, JsonError> {
        self.pos += 1;
        self.ws();
        let mut values = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(Json::Array(values));
        }
        loop {
            values.push(self.value()?);
            self.ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b']') => {
                    self.pos += 1;
                    return Ok(Json::Array(values));
                }
                _ => return Err(JsonError),
            }
        }
    }

    fn object(&mut self) -> std::result::Result<Json, JsonError> {
        self.pos += 1;
        self.ws();
        let mut entries: Vec<(String, Json)> = Vec::new();
        let mut seen = HashSet::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(Json::Object(entries));
        }
        loop {
            self.ws();
            let key = self.string()?;
            if !seen.insert(key.clone()) {
                return Err(JsonError);
            }
            self.ws();
            if self.peek() != Some(b':') {
                return Err(JsonError);
            }
            self.pos += 1;
            let value = self.value()?;
            entries.push((key, value));
            self.ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(Json::Object(entries));
                }
                _ => return Err(JsonError),
            }
        }
    }
}

pub fn parse(text: &str) -> std::result::Result<Json, JsonError> {
    let mut p = JsonParser::new(text);
    let value = p.value()?;
    p.ws();
    if p.pos != p.bytes.len() {
        return Err(JsonError);
    }
    Ok(value)
}

fn write_string(out: &mut String, s: &str) {
    if let Ok(v) = serde_json::to_string(s) {
        out.push_str(&v);
    } else {
        out.push_str("\"\"");
    }
}

impl Json {
    pub fn write(&self, out: &mut String) {
        match self {
            Json::Null => out.push_str("null"),
            Json::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Json::Number(n) => out.push_str(n),
            Json::String(s) => write_string(out, s),
            Json::Array(values) => {
                out.push('[');
                for (i, v) in values.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    v.write(out);
                }
                out.push(']');
            }
            Json::Object(entries) => {
                out.push('{');
                for (i, (k, v)) in entries.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write_string(out, k);
                    out.push(':');
                    v.write(out);
                }
                out.push('}');
            }
        }
    }

    pub fn to_text(&self) -> String {
        let mut out = String::new();
        self.write(&mut out);
        out
    }
}

pub fn kind(kind: &str) -> &'static str {
    variant_kind_of(kind).unwrap_or("")
}

pub fn is_variant_type(kind: &str) -> bool {
    !self::kind(kind).is_empty()
}

fn matches_kind(value: &Json, kind: &str) -> bool {
    match kind {
        "VARIANT" => true,
        "OBJECT" => matches!(value, Json::Object(_)),
        "ARRAY" => matches!(value, Json::Array(_)),
        _ => false,
    }
}

pub fn canonicalize(kind: &str, text: &str) -> std::result::Result<String, JsonError> {
    let value = parse(text)?;
    if !matches_kind(&value, kind) {
        return Err(JsonError);
    }
    Ok(value.to_text())
}

fn invalid_json() -> DataFusionError {
    DataFusionError::Execution("Invalid JSON value.".into())
}

fn canonicalize_cell(kind: &str, text: &str) -> DFResult<String> {
    canonicalize(kind, text).map_err(|_| invalid_json())
}

/// Canonicalize one Arrow string column for a semi-structured target.
pub fn canonicalize_array(kind: &str, column: &ArrayRef) -> Result<ArrayRef> {
    if matches!(column.data_type(), DataType::Null) {
        return Ok(Arc::new(StringArray::from(vec![
            None as Option<&str>;
            column.len()
        ])));
    }
    let text = cast(column, &DataType::Utf8)?;
    let strings = text
        .as_any()
        .downcast_ref::<StringArray>()
        .ok_or_else(|| EngineError::new(ErrorCode::InvalidValueForType, "Invalid JSON value."))?;
    let mut out: Vec<Option<String>> = Vec::with_capacity(strings.len());
    for i in 0..strings.len() {
        if strings.is_null(i) {
            out.push(None);
        } else {
            out.push(Some(canonicalize(kind, strings.value(i)).map_err(
                |_| EngineError::new(ErrorCode::InvalidValueForType, "Invalid JSON value."),
            )?));
        }
    }
    Ok(Arc::new(StringArray::from(out)))
}

fn sql_string(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn path(value: &Json, segments: &[Json]) -> Option<Json> {
    let mut cur = value;
    for segment in segments {
        match (cur, segment) {
            (Json::Object(entries), Json::String(key)) => {
                cur = entries.iter().find(|(k, _)| k == key).map(|(_, v)| v)?;
            }
            (Json::Array(items), Json::Number(index)) => {
                let i: usize = index.parse().ok()?;
                cur = items.get(i)?;
            }
            _ => return None,
        }
    }
    Some(cur.clone())
}

fn parse_path(path_json: &str) -> Vec<Json> {
    match parse(path_json) {
        Ok(Json::Array(items)) => items,
        _ => Vec::new(),
    }
}

fn variant_get(text: &str, path_json: &str) -> Option<String> {
    let value = parse(text).ok()?;
    let segments = parse_path(path_json);
    path(&value, &segments).map(|v| v.to_text())
}

fn variant_as_varchar(text: &str) -> Option<String> {
    let Ok(value) = parse(text) else {
        return Some(text.to_string());
    };
    match value {
        Json::Null => None,
        Json::String(s) => Some(s),
        other => Some(other.to_text()),
    }
}

fn variant_as_bigint(text: &str) -> DFResult<Option<i64>> {
    let value = parse(text).map_err(|_| invalid_json())?;
    match value {
        Json::Null => Ok(None),
        Json::Number(raw) => {
            if raw.contains(['.', 'e', 'E']) {
                return Err(invalid_json());
            }
            raw.parse::<i64>().map(Some).map_err(|_| invalid_json())
        }
        _ => Err(invalid_json()),
    }
}

fn is_null_value(text: &str) -> Option<bool> {
    match parse(text) {
        Ok(Json::Null) => Some(true),
        Ok(_) => Some(false),
        Err(JsonError) => Some(false),
    }
}

const FLATTEN_MAX_ITEMS: usize = 1_000_000;
const FLATTEN_MAX_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
struct FlatRow {
    seq: i64,
    key: Option<String>,
    path: String,
    index: Option<i64>,
    value: String,
}

fn flatten_rows(text: &str, seq: i64, use_this: bool) -> Result<Vec<FlatRow>> {
    let value = parse(text)
        .map_err(|_| EngineError::new(ErrorCode::InvalidValueForType, "Invalid JSON value."))?;
    let count = match &value {
        Json::Array(items) => items.len(),
        Json::Object(entries) => entries.len(),
        _ => 0,
    };
    if count > FLATTEN_MAX_ITEMS {
        return Err(EngineError::new(
            ErrorCode::ResourceLimitExceeded,
            "FLATTEN result exceeds the safe memory limit.",
        ));
    }
    let mut rows = Vec::with_capacity(count);
    let mut bytes = 0usize;
    let this_bytes = if use_this { text.len() } else { 0 };
    let mut charge = |row: &FlatRow| -> Result<()> {
        bytes = bytes
            .saturating_add(row.path.len())
            .saturating_add(row.key.as_ref().map_or(0, String::len))
            .saturating_add(row.value.len())
            .saturating_add(64)
            .saturating_add(this_bytes);
        if bytes > FLATTEN_MAX_BYTES {
            return Err(EngineError::new(
                ErrorCode::ResourceLimitExceeded,
                "FLATTEN result exceeds the safe memory limit.",
            ));
        }
        Ok(())
    };
    match &value {
        Json::Array(items) => {
            for (i, item) in items.iter().enumerate() {
                let row = FlatRow {
                    seq,
                    key: None,
                    path: format!("[{i}]"),
                    index: Some(i as i64),
                    value: item.to_text(),
                };
                charge(&row)?;
                rows.push(row);
            }
        }
        Json::Object(entries) => {
            for (key, item) in entries {
                let row = FlatRow {
                    seq,
                    key: Some(key.clone()),
                    path: format!("['{key}']"),
                    index: None,
                    value: item.to_text(),
                };
                charge(&row)?;
                rows.push(row);
            }
        }
        _ => {}
    }
    Ok(rows)
}

fn encode_flat(row: &FlatRow) -> String {
    let value = serde_json::json!([row.seq, row.key, row.path, row.index, row.value]);
    value.to_string()
}

struct FlatParts {
    seq: i64,
    key: Option<String>,
    path: String,
    index: Option<i64>,
    value: String,
}

fn flat_parts(text: &str) -> Option<FlatParts> {
    let Json::Array(items) = parse(text).ok()? else {
        return None;
    };
    if items.len() != 5 {
        return None;
    }
    let i64_of = |v: &Json| -> Option<i64> {
        match v {
            Json::Number(s) => s.parse().ok(),
            _ => None,
        }
    };
    let string_of = |v: &Json| -> Option<String> {
        match v {
            Json::String(s) => Some(s.clone()),
            _ => None,
        }
    };
    let seq = i64_of(&items[0])?;
    let key = match &items[1] {
        Json::Null => None,
        other => string_of(other),
    };
    let path = string_of(&items[2])?;
    let index = match &items[3] {
        Json::Null => None,
        other => Some(i64_of(other)?),
    };
    Some(FlatParts {
        seq,
        key,
        path,
        index,
        value: string_of(&items[4])?,
    })
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct VariantFn {
    name: &'static str,
    aliases: Vec<String>,
    signature: Signature,
}

fn udf(name: &'static str, signature: Signature) -> ScalarUDF {
    ScalarUDF::new_from_impl(VariantFn {
        name,
        aliases: vec![name.to_ascii_uppercase()],
        signature,
    })
}

fn all_scalar(args: &[ColumnarValue]) -> bool {
    args.iter().all(|a| matches!(a, ColumnarValue::Scalar(_)))
}

fn finish(value: ArrayRef, scalar: bool) -> DFResult<ColumnarValue> {
    if scalar && value.len() == 1 {
        Ok(ColumnarValue::Scalar(ScalarValue::try_from_array(
            &value, 0,
        )?))
    } else {
        Ok(ColumnarValue::Array(value))
    }
}

fn utf8_column(args: &ScalarFunctionArgs) -> DFResult<Vec<ArrayRef>> {
    let arrays = ColumnarValue::values_to_arrays(&args.args)?;
    arrays
        .iter()
        .map(|a| cast(a, &DataType::Utf8).map_err(DataFusionError::from))
        .collect()
}

fn udf_error(message: &str) -> DataFusionError {
    DataFusionError::Execution(message.to_string())
}

impl ScalarUDFImpl for VariantFn {
    fn name(&self) -> &str {
        self.name
    }

    fn aliases(&self) -> &[String] {
        &self.aliases
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> DFResult<DataType> {
        Ok(match self.name {
            "parse_json" | "try_parse_json" | "to_json" | "__lh_variant_to_json" => DataType::Utf8,
            "is_null_value" | "__lh_value_is_null_value" => DataType::Boolean,
            "__lh_variant_get"
            | "__lh_variant_cast_varchar"
            | "__lh_variant_try_cast_varchar"
            | "__lh_variant_cast_variant"
            | "__lh_variant_try_cast_variant"
            | "__lh_variant_cast_object"
            | "__lh_variant_try_cast_object"
            | "__lh_variant_cast_array"
            | "__lh_variant_try_cast_array"
            | "__lh_text_from_hex"
            | "__lh_flat_key"
            | "__lh_flat_path"
            | "__lh_flat_value"
            | "__lh_flat_this" => DataType::Utf8,
            "__lh_variant_cast_bigint"
            | "__lh_variant_try_cast_bigint"
            | "__lh_flat_seq"
            | "__lh_flat_index" => DataType::Int64,
            "__lh_flatten_rows" => {
                DataType::List(Arc::new(Field::new("item", DataType::Utf8, true)))
            }
            _ => DataType::Utf8,
        })
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> DFResult<ColumnarValue> {
        let scalar = all_scalar(&args.args);
        match self.name {
            "parse_json" | "try_parse_json" => {
                let cols = utf8_column(&args)?;
                let strings = cols[0]
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .ok_or_else(|| udf_error("Expected a string"))?;
                let strict = self.name == "parse_json";
                let mut out: Vec<Option<String>> = Vec::with_capacity(strings.len());
                for i in 0..strings.len() {
                    if strings.is_null(i) {
                        out.push(None);
                        continue;
                    }
                    let text = strings.value(i);
                    if text.trim().is_empty() {
                        out.push(None);
                        continue;
                    }
                    match canonicalize("VARIANT", text) {
                        Ok(v) => out.push(Some(v)),
                        Err(JsonError) if strict => return Err(invalid_json()),
                        Err(JsonError) => out.push(None),
                    }
                }
                finish(Arc::new(StringArray::from(out)), scalar)
            }
            "to_json" => {
                let arrays = ColumnarValue::values_to_arrays(&args.args)?;
                let input = &arrays[0];
                let n = input.len();
                let mut out: Vec<Option<String>> = Vec::with_capacity(n);
                for i in 0..n {
                    if input.is_null(i) {
                        out.push(None);
                        continue;
                    }
                    let v = ScalarValue::try_from_array(input, i)?;
                    let json = match v {
                        ScalarValue::Null => {
                            out.push(None);
                            continue;
                        }
                        ScalarValue::Utf8(Some(s))
                        | ScalarValue::LargeUtf8(Some(s))
                        | ScalarValue::Utf8View(Some(s)) => Json::String(s),
                        ScalarValue::Boolean(Some(b)) => Json::Bool(b),
                        ScalarValue::Int8(Some(x)) => Json::Number(x.to_string()),
                        ScalarValue::Int16(Some(x)) => Json::Number(x.to_string()),
                        ScalarValue::Int32(Some(x)) => Json::Number(x.to_string()),
                        ScalarValue::Int64(Some(x)) => Json::Number(x.to_string()),
                        ScalarValue::UInt8(Some(x)) => Json::Number(x.to_string()),
                        ScalarValue::UInt16(Some(x)) => Json::Number(x.to_string()),
                        ScalarValue::UInt32(Some(x)) => Json::Number(x.to_string()),
                        ScalarValue::UInt64(Some(x)) => Json::Number(x.to_string()),
                        ScalarValue::Float32(Some(x)) if x.is_finite() => {
                            Json::Number(x.to_string())
                        }
                        ScalarValue::Float64(Some(x)) if x.is_finite() => {
                            Json::Number(x.to_string())
                        }
                        ScalarValue::Float32(Some(_)) | ScalarValue::Float64(Some(_)) => {
                            return Err(udf_error(
                                "Invalid JSON value. TO_JSON does not support non-finite floating-point values (NaN or infinity).",
                            ));
                        }
                        other => {
                            return Err(udf_error(&format!(
                                "TO_JSON does not support {}",
                                other.data_type()
                            )));
                        }
                    };
                    out.push(Some(json.to_text()));
                }
                finish(Arc::new(StringArray::from(out)), scalar)
            }
            "__lh_variant_to_json" => {
                let cols = utf8_column(&args)?;
                let strings = cols[0]
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .ok_or_else(|| udf_error("Expected a string"))?;
                let mut out: Vec<Option<String>> = Vec::with_capacity(strings.len());
                for i in 0..strings.len() {
                    if strings.is_null(i) {
                        out.push(None);
                    } else {
                        let text = strings.value(i);
                        let json = match parse(text) {
                            Ok(json) => json,
                            Err(JsonError) => Json::String(text.to_string()),
                        };
                        out.push(Some(json.to_text()));
                    }
                }
                finish(Arc::new(StringArray::from(out)), scalar)
            }
            "is_null_value" => {
                let cols = utf8_column(&args)?;
                let strings = cols[0]
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .ok_or_else(|| udf_error("Expected a string"))?;
                let out: Vec<Option<bool>> = (0..strings.len())
                    .map(|i| {
                        if strings.is_null(i) {
                            None
                        } else {
                            is_null_value(strings.value(i))
                        }
                    })
                    .collect();
                finish(Arc::new(BooleanArray::from(out)), scalar)
            }
            "__lh_value_is_null_value" => {
                if let [ColumnarValue::Scalar(value)] = args.args.as_slice() {
                    let result = if value.is_null() { None } else { Some(false) };
                    return Ok(ColumnarValue::Scalar(ScalarValue::Boolean(result)));
                }
                let arrays = ColumnarValue::values_to_arrays(&args.args)?;
                let input = &arrays[0];
                let out: Vec<Option<bool>> = if matches!(input.data_type(), DataType::Null) {
                    vec![None; input.len()]
                } else {
                    (0..input.len())
                        .map(|i| if input.is_null(i) { None } else { Some(false) })
                        .collect()
                };
                finish(Arc::new(BooleanArray::from(out)), scalar)
            }
            "__lh_variant_get" => {
                let cols = utf8_column(&args)?;
                let values = cols[0]
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .ok_or_else(|| udf_error("Expected a string"))?;
                let paths = cols[1]
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .ok_or_else(|| udf_error("Expected a string"))?;
                let mut out: Vec<Option<String>> = Vec::with_capacity(values.len());
                for i in 0..values.len() {
                    if values.is_null(i) || paths.is_null(i) {
                        out.push(None);
                    } else {
                        out.push(variant_get(values.value(i), paths.value(i)));
                    }
                }
                finish(Arc::new(StringArray::from(out)), scalar)
            }
            "__lh_variant_cast_varchar" | "__lh_variant_try_cast_varchar" => {
                let cols = utf8_column(&args)?;
                let strings = cols[0]
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .ok_or_else(|| udf_error("Expected a string"))?;
                let mut out: Vec<Option<String>> = Vec::with_capacity(strings.len());
                for i in 0..strings.len() {
                    if strings.is_null(i) {
                        out.push(None);
                    } else {
                        out.push(variant_as_varchar(strings.value(i)));
                    }
                }
                finish(Arc::new(StringArray::from(out)), scalar)
            }
            "__lh_text_from_hex" => {
                let cols = utf8_column(&args)?;
                let strings = cols[0]
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .ok_or_else(|| udf_error("Expected a string"))?;
                let mut out: Vec<Option<String>> = Vec::with_capacity(strings.len());
                for i in 0..strings.len() {
                    if strings.is_null(i) {
                        out.push(None);
                    } else {
                        let bytes = hex::decode(strings.value(i))
                            .map_err(|_| udf_error("Invalid variant text"))?;
                        let text = String::from_utf8(bytes)
                            .map_err(|_| udf_error("Invalid variant text"))?;
                        out.push(Some(text));
                    }
                }
                finish(Arc::new(StringArray::from(out)), scalar)
            }
            "__lh_variant_cast_bigint" | "__lh_variant_try_cast_bigint" => {
                let try_cast = self.name == "__lh_variant_try_cast_bigint";
                let cols = utf8_column(&args)?;
                let strings = cols[0]
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .ok_or_else(|| udf_error("Expected a string"))?;
                let mut out: Vec<Option<i64>> = Vec::with_capacity(strings.len());
                for i in 0..strings.len() {
                    if strings.is_null(i) {
                        out.push(None);
                    } else {
                        match variant_as_bigint(strings.value(i)) {
                            Ok(value) => out.push(value),
                            Err(_) if try_cast => out.push(None),
                            Err(err) => return Err(err),
                        }
                    }
                }
                finish(Arc::new(Int64Array::from(out)), scalar)
            }
            name if name.starts_with("__lh_variant_cast_")
                || name.starts_with("__lh_variant_try_cast_") =>
            {
                let (raw_kind, try_cast) =
                    if let Some(kind) = name.strip_prefix("__lh_variant_try_cast_") {
                        (kind, true)
                    } else {
                        (name.strip_prefix("__lh_variant_cast_").unwrap_or(""), false)
                    };
                let kind = raw_kind.to_ascii_uppercase();
                let cols = utf8_column(&args)?;
                let strings = cols[0]
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .ok_or_else(|| udf_error("Expected a string"))?;
                let mut out: Vec<Option<String>> = Vec::with_capacity(strings.len());
                for i in 0..strings.len() {
                    if strings.is_null(i) {
                        out.push(None);
                    } else {
                        match canonicalize_cell(&kind, strings.value(i)) {
                            Ok(value) => out.push(Some(value)),
                            Err(_) if try_cast => out.push(None),
                            Err(err) => return Err(err),
                        }
                    }
                }
                finish(Arc::new(StringArray::from(out)), scalar)
            }
            "__lh_flatten_rows" => {
                let arrays = ColumnarValue::values_to_arrays(&args.args)?;
                let inputs = cast(&arrays[0], &DataType::Utf8)?;
                let inputs = inputs
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .ok_or_else(|| udf_error("Expected a string"))?;
                let seqs = cast(&arrays[1], &DataType::Int64)?;
                let seqs = seqs
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .ok_or_else(|| udf_error("Expected an integer"))?;
                let flags = cast(&arrays[2], &DataType::Boolean)?;
                let flags = flags
                    .as_any()
                    .downcast_ref::<BooleanArray>()
                    .ok_or_else(|| udf_error("Expected a boolean"))?;
                let mut builder = ListBuilder::new(StringBuilder::new());
                for i in 0..inputs.len() {
                    if !inputs.is_null(i) {
                        let seq = if seqs.is_null(i) {
                            0
                        } else {
                            seqs.value(i).saturating_sub(1)
                        };
                        let use_this = !flags.is_null(i) && flags.value(i);
                        let rows = flatten_rows(inputs.value(i), seq, use_this)
                            .map_err(|e| udf_error(&e.message))?;
                        for row in rows {
                            builder.values().append_value(encode_flat(&row));
                        }
                    }
                    builder.append(true);
                }
                finish(Arc::new(builder.finish()), scalar)
            }
            "__lh_flat_this" => {
                let cols = utf8_column(&args)?;
                let strings = cols[0]
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .ok_or_else(|| udf_error("Expected a string"))?;
                let mut out: Vec<Option<String>> = Vec::with_capacity(strings.len());
                for i in 0..strings.len() {
                    if strings.is_null(i) {
                        out.push(None);
                    } else {
                        out.push(Some(canonicalize_cell("VARIANT", strings.value(i))?));
                    }
                }
                finish(Arc::new(StringArray::from(out)), scalar)
            }
            name if name.starts_with("__lh_flat_") => {
                let field = name.strip_prefix("__lh_flat_").unwrap_or("");
                let cols = utf8_column(&args)?;
                let strings = cols[0]
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .ok_or_else(|| udf_error("Expected a string"))?;
                if matches!(field, "seq" | "index") {
                    let mut out: Vec<Option<i64>> = Vec::with_capacity(strings.len());
                    for i in 0..strings.len() {
                        let parsed = if strings.is_null(i) {
                            None
                        } else {
                            flat_parts(strings.value(i))
                        };
                        if let Some(parsed) = parsed {
                            out.push(if field == "seq" {
                                Some(parsed.seq)
                            } else {
                                parsed.index
                            });
                        } else {
                            out.push(None);
                        }
                    }
                    finish(Arc::new(Int64Array::from(out)), scalar)
                } else {
                    let mut out: Vec<Option<String>> = Vec::with_capacity(strings.len());
                    for i in 0..strings.len() {
                        let parsed = if strings.is_null(i) {
                            None
                        } else {
                            flat_parts(strings.value(i))
                        };
                        if let Some(parsed) = parsed {
                            out.push(match field {
                                "key" => parsed.key,
                                "path" => Some(parsed.path),
                                "value" => Some(parsed.value),
                                _ => None,
                            });
                        } else {
                            out.push(None);
                        }
                    }
                    finish(Arc::new(StringArray::from(out)), scalar)
                }
            }
            other => Err(udf_error(&format!("Unknown variant function {other}"))),
        }
    }
}

pub fn register(ctx: &SessionContext) {
    let any = || Signature::one_of(vec![TypeSignature::Any(1)], Volatility::Immutable);
    for name in [
        "parse_json",
        "try_parse_json",
        "to_json",
        "__lh_variant_to_json",
        "is_null_value",
        "__lh_value_is_null_value",
    ] {
        ctx.register_udf(udf(name, any()));
    }
    for name in [
        "__lh_variant_get",
        "__lh_flatten_rows",
        "__lh_variant_cast_varchar",
        "__lh_variant_try_cast_varchar",
        "__lh_variant_cast_bigint",
        "__lh_variant_try_cast_bigint",
        "__lh_variant_cast_variant",
        "__lh_variant_try_cast_variant",
        "__lh_variant_cast_object",
        "__lh_variant_try_cast_object",
        "__lh_variant_cast_array",
        "__lh_variant_try_cast_array",
        "__lh_text_from_hex",
        "__lh_flat_seq",
        "__lh_flat_key",
        "__lh_flat_path",
        "__lh_flat_index",
        "__lh_flat_value",
        "__lh_flat_this",
    ] {
        let types = match name {
            "__lh_variant_get" => vec![DataType::Utf8, DataType::Utf8],
            "__lh_flatten_rows" => vec![DataType::Utf8, DataType::Int64, DataType::Boolean],
            _ => vec![DataType::Utf8],
        };
        ctx.register_udf(udf(name, Signature::exact(types, Volatility::Immutable)));
    }
}

// ---- Logical type resolution ----

#[derive(Clone, Debug)]
pub(crate) struct ColumnInfo {
    pub name: String,
    pub logical_type: String,
}

pub(crate) fn variant_kind_of(ty: &str) -> Option<&'static str> {
    let upper = ty.trim().to_ascii_uppercase();
    if upper.contains('(') {
        return None;
    }
    match upper.as_str() {
        "VARIANT" => Some("VARIANT"),
        "OBJECT" => Some("OBJECT"),
        "ARRAY" => Some("ARRAY"),
        _ => None,
    }
}

pub(crate) fn binding_columns(binding: &EngineBinding) -> Vec<ColumnInfo> {
    if !binding.column_types.is_empty() {
        return binding
            .column_types
            .iter()
            .map(|(name, ty)| ColumnInfo {
                name: name.clone(),
                logical_type: ty.clone(),
            })
            .collect();
    }
    binding
        .variant_columns
        .iter()
        .map(|(name, ty)| ColumnInfo {
            name: name.clone(),
            logical_type: ty.clone(),
        })
        .collect()
}

pub(crate) fn binding_column_types(binding: &EngineBinding) -> Vec<(String, String)> {
    binding_columns(binding)
        .into_iter()
        .map(|c| (c.name, c.logical_type))
        .collect()
}

const STREAM_METADATA_COLUMNS: [(&str, &str); 3] = [
    ("METADATA$ACTION", "VARCHAR"),
    ("METADATA$ISUPDATE", "BOOLEAN"),
    ("METADATA$ROW_ID", "VARCHAR"),
];

fn stream_columns(stream: &EngineStreamBinding) -> Vec<ColumnInfo> {
    let mut columns = binding_columns(&stream.source);
    for (name, logical_type) in STREAM_METADATA_COLUMNS {
        columns.push(ColumnInfo {
            name: name.to_string(),
            logical_type: logical_type.to_string(),
        });
    }
    columns
}

fn view_columns(view: &EngineViewBinding) -> Vec<ColumnInfo> {
    view.column_types
        .iter()
        .map(|(name, ty)| ColumnInfo {
            name: name.clone(),
            logical_type: ty.clone(),
        })
        .collect()
}

fn merge_view_columns(
    mut columns: Vec<ColumnInfo>,
    inferred: Option<Vec<ColumnInfo>>,
) -> Vec<ColumnInfo> {
    let Some(inferred) = inferred else {
        return columns;
    };
    if columns.is_empty() {
        return inferred;
    }
    if columns.len() == inferred.len() {
        for (stored, inferred) in columns.iter_mut().zip(inferred) {
            if stored.logical_type.is_empty() || stored.logical_type.eq_ignore_ascii_case("UNKNOWN")
            {
                stored.logical_type = inferred.logical_type;
            }
        }
    }
    columns
}

pub(crate) fn view_column_types(
    sql: &str,
    stored: &[(String, String)],
    catalog: &TypeCatalog,
) -> Vec<(String, String)> {
    let columns = stored
        .iter()
        .map(|(name, ty)| ColumnInfo {
            name: name.clone(),
            logical_type: ty.clone(),
        })
        .collect();
    let inferred = if sql.trim().is_empty() {
        None
    } else {
        infer_query_columns(sql, catalog)
    };
    merge_view_columns(columns, inferred)
        .into_iter()
        .map(|c| (c.name, c.logical_type))
        .collect()
}

#[derive(Clone, Debug, Default)]
pub(crate) struct TypeCatalog {
    tables: BTreeMap<String, Vec<ColumnInfo>>,
    views: BTreeMap<String, Vec<ColumnInfo>>,
    streams: BTreeMap<String, Vec<ColumnInfo>>,
    ai_semi: bool,
}

impl TypeCatalog {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn from_scope(bindings: &[EngineBinding], views: &[EngineViewBinding]) -> Self {
        Self::from_scope_with_streams(bindings, views, &[])
    }

    pub fn from_scope_with_streams(
        bindings: &[EngineBinding],
        views: &[EngineViewBinding],
        streams: &[EngineStreamBinding],
    ) -> Self {
        Self::from_scope_with_streams_mode(bindings, views, streams, false)
    }

    pub(crate) fn from_scope_with_streams_ai(
        bindings: &[EngineBinding],
        views: &[EngineViewBinding],
        streams: &[EngineStreamBinding],
    ) -> Self {
        Self::from_scope_with_streams_mode(bindings, views, streams, true)
    }

    fn from_scope_with_streams_mode(
        bindings: &[EngineBinding],
        views: &[EngineViewBinding],
        streams: &[EngineStreamBinding],
        ai_semi: bool,
    ) -> Self {
        let mut catalog = Self {
            ai_semi,
            ..Self::default()
        };
        catalog.collect(bindings, views);
        for stream in streams {
            catalog
                .streams
                .insert(stream.name.clone(), stream_columns(stream));
        }
        catalog
    }

    fn collect(&mut self, bindings: &[EngineBinding], views: &[EngineViewBinding]) {
        for binding in bindings {
            let columns = binding_columns(binding);
            if !columns.is_empty() {
                self.tables.insert(binding.name.clone(), columns);
            }
            if let Some(p) = &binding.policies {
                self.collect(&p.mapping, &[]);
            }
        }
        for view in views {
            self.collect(&view.bindings, &view.views);
            self.collect(&view.row_access_mapping, &[]);
            let columns = view_columns(view);
            let inferred = if view.sql.trim().is_empty() {
                None
            } else {
                infer_query_columns(&view.sql, self)
            };
            let columns = merge_view_columns(columns, inferred);
            if !columns.is_empty() {
                self.views.insert(view.name.clone(), columns);
            }
        }
    }

    fn lookup(&self, parts: &[String]) -> Option<Vec<ColumnInfo>> {
        if parts.is_empty() {
            return None;
        }
        let maps = [&self.tables, &self.views, &self.streams];
        let joined = parts.join(".");
        if let Some(cols) = maps.iter().find_map(|map| map.get(&joined)).or_else(|| {
            maps.iter().find_map(|map| {
                map.iter()
                    .find(|(name, _)| name.eq_ignore_ascii_case(&joined))
                    .map(|(_, cols)| cols)
            })
        }) {
            return Some(cols.clone());
        }
        if parts.len() == 1 {
            let mut hits = Vec::new();
            for map in maps {
                for (name, cols) in map {
                    if name
                        .rsplit('.')
                        .next()
                        .is_some_and(|last| last.eq_ignore_ascii_case(&parts[0]))
                    {
                        hits.push(cols.clone());
                    }
                }
            }
            if hits.len() == 1 {
                return hits.pop();
            }
        }
        None
    }
}

fn infer_query_columns(sql: &str, catalog: &TypeCatalog) -> Option<Vec<ColumnInfo>> {
    let statement = crate::engine::parse_one(sql).ok()?;
    let DFStatement::Statement(inner) = statement else {
        return None;
    };
    let ast::Statement::Query(mut query) = *inner else {
        return None;
    };
    query_columns(&mut query, catalog).ok()
}

#[derive(Clone)]
struct RelationSchema {
    qualifier: Vec<String>,
    columns: Vec<ColumnInfo>,
}

fn qualifier_matches(relation: &[String], wanted: &[String]) -> bool {
    if wanted.is_empty() {
        return true;
    }
    relation.len() >= wanted.len()
        && relation[relation.len() - wanted.len()..]
            .iter()
            .zip(wanted)
            .all(|(a, b)| a == b)
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct QualifiedColumnName {
    qualifier: Vec<String>,
    name: String,
}

impl QualifiedColumnName {
    fn cmp_wildcard(&self, other: &Self) -> std::cmp::Ordering {
        self.qualifier
            .len()
            .cmp(&other.qualifier.len())
            .then_with(|| self.qualifier.cmp(&other.qualifier))
            .then_with(|| self.name.cmp(&other.name))
    }
}

#[derive(Clone)]
struct QualifiedColumn {
    qualifier: Vec<String>,
    info: ColumnInfo,
}

#[derive(Default)]
struct FactorInfo {
    relations: Vec<RelationSchema>,
    schema: Vec<QualifiedColumn>,
    using_groups: Vec<Vec<QualifiedColumnName>>,
}

impl FactorInfo {
    fn from_relation(relation: RelationSchema) -> Self {
        let qualifier = relation.qualifier.clone();
        let schema = relation
            .columns
            .iter()
            .cloned()
            .map(|info| QualifiedColumn {
                qualifier: qualifier.clone(),
                info,
            })
            .collect();
        Self {
            relations: vec![relation],
            schema,
            using_groups: Vec::new(),
        }
    }
}

struct FromInfo {
    relations: Vec<RelationSchema>,
    star: Vec<ColumnInfo>,
}

fn wildcard_output(
    schema: &[QualifiedColumn],
    using_groups: &[Vec<QualifiedColumnName>],
) -> Vec<ColumnInfo> {
    let output_keys: HashSet<(Vec<String>, String)> = schema
        .iter()
        .map(|c| (c.qualifier.clone(), c.info.name.clone()))
        .collect();
    let mut excluded: HashSet<(Vec<String>, String)> = HashSet::new();
    for group in using_groups {
        let mut keys: Vec<QualifiedColumnName> = group
            .iter()
            .filter(|k| output_keys.contains(&(k.qualifier.clone(), k.name.clone())))
            .cloned()
            .collect();
        keys.sort_by(QualifiedColumnName::cmp_wildcard);
        keys.dedup();
        let mut seen_names = HashSet::new();
        for key in keys {
            if !seen_names.insert(key.name.clone()) {
                excluded.insert((key.qualifier, key.name));
            }
        }
    }
    schema
        .iter()
        .filter(|c| !excluded.contains(&(c.qualifier.clone(), c.info.name.clone())))
        .map(|c| c.info.clone())
        .collect()
}

#[derive(Clone, Default)]
struct ScopeStack<'a> {
    /// Relation scopes from innermost to outermost.
    levels: Vec<&'a [RelationSchema]>,
}

impl<'a> ScopeStack<'a> {
    fn from_relations(relations: &'a [RelationSchema], outer: &ScopeStack<'a>) -> Self {
        let mut levels = Vec::with_capacity(outer.levels.len() + 1);
        levels.push(relations);
        levels.extend_from_slice(&outer.levels);
        Self { levels }
    }

    fn find_column(&self, qualifier: Option<&[String]>, name: &str) -> Option<ColumnInfo> {
        for level in &self.levels {
            let mut hit: Option<ColumnInfo> = None;
            let mut count = 0usize;
            let mut matched_qualifier = qualifier.is_none();
            for relation in *level {
                if qualifier.is_some_and(|q| !qualifier_matches(&relation.qualifier, q)) {
                    continue;
                }
                if qualifier.is_some() {
                    matched_qualifier = true;
                }
                for column in &relation.columns {
                    if column.name == name {
                        hit = Some(column.clone());
                        count += 1;
                    }
                }
            }
            if qualifier.is_some() && !matched_qualifier {
                continue;
            }
            match count {
                0 if qualifier.is_none() => continue,
                1 => return hit,
                _ => return None,
            }
        }
        None
    }
}

fn object_name_parts(name: &ObjectName) -> Vec<String> {
    name.0
        .iter()
        .filter_map(|p| match p {
            ObjectNamePart::Identifier(i) => Some(i.value.clone()),
            ObjectNamePart::Function(_) => None,
        })
        .collect()
}

fn cast_type_name(text: &str) -> String {
    let upper = text.trim().to_ascii_uppercase();
    let base = upper.split('(').next().unwrap_or("").trim();
    match base {
        "VARIANT" | "OBJECT" | "ARRAY" => base.to_string(),
        "VARCHAR" | "STRING" | "TEXT" | "CHAR" | "CHARACTER" | "CHARACTER VARYING" => {
            "VARCHAR".into()
        }
        "BIGINT" | "INT" | "INTEGER" | "SMALLINT" | "TINYINT" | "BYTEINT" => "BIGINT".into(),
        _ => upper,
    }
}

fn is_semi_structured_type(ty: &str) -> bool {
    matches!(
        ty.trim().to_ascii_uppercase().as_str(),
        "VARIANT" | "OBJECT" | "ARRAY"
    )
}

/// The common logical type of result candidates (CASE) or COALESCE arguments.
/// SQL NULL is neutral; every other branch must agree, so mixed VARCHAR and
/// semi-structured branches stay UNKNOWN rather than being misclassified.
fn common_logical_type(types: impl IntoIterator<Item = String>) -> String {
    let mut common: Option<String> = None;
    let mut saw_null = false;
    for ty in types {
        if ty.is_empty() || ty.eq_ignore_ascii_case("NULL") {
            saw_null = true;
            continue;
        }
        if ty.eq_ignore_ascii_case("UNKNOWN") {
            return "UNKNOWN".into();
        }
        match &common {
            None => common = Some(ty),
            Some(existing) if existing.eq_ignore_ascii_case(&ty) => {}
            Some(_) => return "UNKNOWN".into(),
        }
    }
    common.unwrap_or_else(|| {
        if saw_null {
            "NULL".into()
        } else {
            "UNKNOWN".into()
        }
    })
}

fn common_logical_type_ai(types: impl IntoIterator<Item = String>) -> String {
    let all: Vec<String> = types.into_iter().collect();
    let mut semi: Option<&'static str> = None;
    for ty in &all {
        if let Some(kind) = variant_kind_of(ty) {
            semi = Some(match semi {
                None => kind,
                Some(existing) if existing == kind => existing,
                Some(_) => "VARIANT",
            });
        }
    }
    if let Some(kind) = semi {
        return kind.to_string();
    }
    common_logical_type(all)
}

fn merge_logical_types(types: impl IntoIterator<Item = String>, ai_semi: bool) -> String {
    if ai_semi {
        common_logical_type_ai(types)
    } else {
        common_logical_type(types)
    }
}

enum CastTarget {
    Variant(&'static str),
    Varchar,
    Bigint,
    Other,
}

fn parse_cast_target(data_type: &ast::DataType) -> Result<CastTarget> {
    let text = data_type.to_string().trim().to_ascii_uppercase();
    let (base, args) = match text.find('(') {
        Some(i) => (text[..i].trim(), Some(text[i + 1..].trim_end_matches(')'))),
        None => (text.as_str(), None),
    };
    if matches!(base, "VARIANT" | "OBJECT" | "ARRAY") {
        if args.is_some() {
            return Err(EngineError::syntax(format!("invalid type: {text}")));
        }
        return Ok(CastTarget::Variant(match base {
            "VARIANT" => "VARIANT",
            "OBJECT" => "OBJECT",
            _ => "ARRAY",
        }));
    }
    Ok(match base {
        "VARCHAR" | "STRING" | "TEXT" | "CHAR" | "CHARACTER" | "CHARACTER VARYING" => {
            CastTarget::Varchar
        }
        "BIGINT" | "INT" | "INTEGER" | "SMALLINT" | "TINYINT" | "BYTEINT" => CastTarget::Bigint,
        _ => CastTarget::Other,
    })
}

fn cast_is_try(kind: &ast::CastKind) -> bool {
    matches!(kind, ast::CastKind::TryCast | ast::CastKind::SafeCast)
}

fn cast_function_name(target: &CastTarget, try_cast: bool) -> Option<String> {
    let prefix = if try_cast {
        "__lh_variant_try_cast_"
    } else {
        "__lh_variant_cast_"
    };
    match target {
        CastTarget::Variant(kind) => Some(format!("{prefix}{}", kind.to_ascii_lowercase())),
        CastTarget::Varchar => Some(format!("{prefix}varchar")),
        CastTarget::Bigint => Some(format!("{prefix}bigint")),
        CastTarget::Other => None,
    }
}

struct ScopeCastPass<'a> {
    scopes: ScopeStack<'a>,
    ctes: &'a BTreeMap<String, Vec<ColumnInfo>>,
    catalog: &'a TypeCatalog,
    skip_query_depth: usize,
    subquery_types: HashMap<String, String>,
}

impl<'a> ScopeCastPass<'a> {
    fn new(
        scopes: ScopeStack<'a>,
        ctes: &'a BTreeMap<String, Vec<ColumnInfo>>,
        catalog: &'a TypeCatalog,
    ) -> Self {
        Self {
            scopes,
            ctes,
            catalog,
            skip_query_depth: 0,
            subquery_types: HashMap::new(),
        }
    }

    fn rewrite_expr(&mut self, expr: &mut Expr) -> Result<()> {
        match expr.visit(self) {
            ControlFlow::Continue(()) => Ok(()),
            ControlFlow::Break(e) => Err(e),
        }
    }

    fn rewrite_values(&mut self, values: &mut ast::Values) -> Result<Vec<ColumnInfo>> {
        let mut types: Vec<Option<String>> = Vec::new();
        for row in &mut values.rows {
            for (index, expr) in row.content.iter_mut().enumerate() {
                self.rewrite_expr(expr)?;
                let (ty, _) = self.expr_type(expr);
                if types.len() <= index {
                    types.resize_with(index + 1, || None);
                }
                types[index] = Some(match types[index].take() {
                    Some(existing) => merge_logical_types([existing, ty], self.catalog.ai_semi),
                    None => ty,
                });
            }
        }
        Ok(types
            .into_iter()
            .map(|ty| ColumnInfo {
                name: String::new(),
                logical_type: ty.unwrap_or_default(),
            })
            .collect())
    }

    fn rewrite(&self, expr: &mut Expr) -> Result<()> {
        match expr {
            Expr::Cast {
                kind,
                expr: inner,
                data_type,
                ..
            } => {
                let target = parse_cast_target(data_type)?;
                let try_cast = cast_is_try(kind);
                let replacement = match &target {
                    CastTarget::Variant(_) => cast_function_name(&target, try_cast),
                    CastTarget::Varchar | CastTarget::Bigint => matches!(
                        self.expr_type(inner).0.as_str(),
                        "VARIANT" | "OBJECT" | "ARRAY"
                    )
                    .then(|| cast_function_name(&target, try_cast))
                    .flatten(),
                    CastTarget::Other => None,
                };
                if let Some(name) = replacement {
                    let call = make_call(&name, std::slice::from_ref(inner))?;
                    *expr = call;
                }
                Ok(())
            }
            Expr::Function(f) => {
                if function_parts(&f.name).is_some_and(|parts| parts == ["IS_NULL_VALUE"])
                    && let Some(arg) = single_function_arg(f)
                {
                    if !is_semi_structured_type(&self.expr_type(arg).0) {
                        let arg = arg.clone();
                        let call = make_call("__lh_value_is_null_value", &[arg])?;
                        *expr = call;
                    }
                    return Ok(());
                }
                if function_parts(&f.name).is_some_and(|parts| parts == ["TO_JSON"])
                    && let Some(arg) = single_function_arg(f)
                    && is_semi_structured_type(&self.expr_type(arg).0)
                {
                    let call = make_call("__lh_variant_to_json", std::slice::from_ref(arg))?;
                    *expr = call;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn expr_type(&self, expr: &Expr) -> (String, bool) {
        match expr {
            Expr::Identifier(i) => self
                .scopes
                .find_column(None, &i.value)
                .map(|c| (c.logical_type, true))
                .unwrap_or_else(|| ("UNKNOWN".into(), true)),
            Expr::CompoundIdentifier(parts) => {
                let Some(last) = parts.last() else {
                    return ("UNKNOWN".into(), true);
                };
                if last.value.eq_ignore_ascii_case("NEXTVAL") {
                    return ("BIGINT".into(), false);
                }
                if parts.len() < 2 {
                    return self
                        .scopes
                        .find_column(None, &last.value)
                        .map(|c| (c.logical_type, true))
                        .unwrap_or_else(|| ("UNKNOWN".into(), true));
                }
                let qualifier: Vec<String> = parts[..parts.len() - 1]
                    .iter()
                    .map(|p| p.value.clone())
                    .collect();
                self.scopes
                    .find_column(Some(&qualifier), &last.value)
                    .map(|c| (c.logical_type, true))
                    .unwrap_or_else(|| ("UNKNOWN".into(), true))
            }
            Expr::JsonAccess { .. } => ("VARIANT".into(), true),
            Expr::Nested(e) => self.expr_type(e),
            Expr::Cast { data_type, .. } => (cast_type_name(&data_type.to_string()), true),
            Expr::Subquery(query) => {
                let ty = self
                    .subquery_types
                    .get(&query.to_string())
                    .cloned()
                    .unwrap_or_else(|| "UNKNOWN".into());
                (ty, true)
            }
            Expr::Exists { .. } | Expr::InSubquery { .. } => ("BOOLEAN".into(), true),
            Expr::Case {
                conditions,
                else_result,
                ..
            } => {
                let types = conditions
                    .iter()
                    .map(|c| self.expr_type(&c.result).0)
                    .chain(else_result.iter().map(|e| self.expr_type(e).0));
                (merge_logical_types(types, self.catalog.ai_semi), true)
            }
            Expr::Value(value) => {
                let ty = match &value.value {
                    ast::Value::Null => "NULL",
                    ast::Value::Boolean(_) => "BOOLEAN",
                    ast::Value::Number(..) => "BIGINT",
                    ast::Value::SingleQuotedString(_)
                    | ast::Value::DollarQuotedString(_)
                    | ast::Value::TripleSingleQuotedString(_)
                    | ast::Value::TripleDoubleQuotedString(_)
                    | ast::Value::EscapedStringLiteral(_)
                    | ast::Value::UnicodeStringLiteral(_)
                    | ast::Value::SingleQuotedByteStringLiteral(_)
                    | ast::Value::DoubleQuotedByteStringLiteral(_)
                    | ast::Value::TripleSingleQuotedByteStringLiteral(_)
                    | ast::Value::TripleDoubleQuotedByteStringLiteral(_)
                    | ast::Value::SingleQuotedRawStringLiteral(_)
                    | ast::Value::DoubleQuotedRawStringLiteral(_)
                    | ast::Value::TripleSingleQuotedRawStringLiteral(_)
                    | ast::Value::TripleDoubleQuotedRawStringLiteral(_)
                    | ast::Value::NationalStringLiteral(_)
                    | ast::Value::QuoteDelimitedStringLiteral(_)
                    | ast::Value::NationalQuoteDelimitedStringLiteral(_)
                    | ast::Value::HexStringLiteral(_)
                    | ast::Value::DoubleQuotedString(_) => "VARCHAR",
                    _ => "UNKNOWN",
                };
                (ty.into(), true)
            }
            Expr::Function(f) => {
                if let Some(parts) = function_parts(&f.name)
                    && let [name] = parts.as_slice()
                {
                    let ty = match name.as_str() {
                        "PARSE_JSON" | "TRY_PARSE_JSON" => Some("VARIANT"),
                        "TO_JSON" | "__LH_VARIANT_TO_JSON" => Some("VARCHAR"),
                        "IS_NULL_VALUE" | "__LH_VALUE_IS_NULL_VALUE" => Some("BOOLEAN"),
                        "__LH_VARIANT_GET" => Some("VARIANT"),
                        "__LH_VARIANT_CAST_VARIANT" | "__LH_VARIANT_TRY_CAST_VARIANT" => {
                            Some("VARIANT")
                        }
                        "__LH_VARIANT_CAST_OBJECT" | "__LH_VARIANT_TRY_CAST_OBJECT" => {
                            Some("OBJECT")
                        }
                        "__LH_VARIANT_CAST_ARRAY" | "__LH_VARIANT_TRY_CAST_ARRAY" => Some("ARRAY"),
                        "__LH_VARIANT_CAST_VARCHAR" | "__LH_VARIANT_TRY_CAST_VARCHAR" => {
                            Some("VARCHAR")
                        }
                        "__LH_VARIANT_CAST_BIGINT" | "__LH_VARIANT_TRY_CAST_BIGINT" => {
                            Some("BIGINT")
                        }
                        "__LH_TEXT_FROM_HEX" => Some("VARCHAR"),
                        "__LH_FLAT_VALUE" | "__LH_FLAT_THIS" => Some("VARIANT"),
                        "__LH_FLAT_KEY" | "__LH_FLAT_PATH" => Some("VARCHAR"),
                        "__LH_FLAT_SEQ" | "__LH_FLAT_INDEX" => Some("BIGINT"),
                        _ => None,
                    };
                    if let Some(ty) = ty {
                        return (ty.to_string(), true);
                    }
                    if name.as_str() == "NULLIF"
                        && let FunctionArguments::List(list) = &f.args
                        && let Some(first) = list.args.first().and_then(unnamed_function_arg)
                    {
                        return (self.expr_type(first).0, true);
                    }
                    if matches!(name.as_str(), "COALESCE" | "IFNULL" | "NVL")
                        && let FunctionArguments::List(list) = &f.args
                    {
                        let mut types = Vec::with_capacity(list.args.len());
                        for arg in &list.args {
                            match arg {
                                FunctionArg::Unnamed(FunctionArgExpr::Expr(expr)) => {
                                    types.push(self.expr_type(expr).0);
                                }
                                _ => return ("UNKNOWN".into(), true),
                            }
                        }
                        if !types.is_empty() {
                            return (merge_logical_types(types, self.catalog.ai_semi), true);
                        }
                    }
                    if let Some(arg) = type_preserving_function_arg(f, name) {
                        let (ty, _) = self.expr_type(arg);
                        if matches!(name.as_str(), "LAG" | "LEAD")
                            && let FunctionArguments::List(list) = &f.args
                        {
                            let default = list.args.get(2).and_then(unnamed_function_arg);
                            if self.catalog.ai_semi {
                                if let Some(default) = default {
                                    return (
                                        merge_logical_types([ty, self.expr_type(default).0], true),
                                        true,
                                    );
                                }
                            } else if ty.eq_ignore_ascii_case("NULL")
                                && let Some(default) = default
                            {
                                return (self.expr_type(default).0, true);
                            }
                        }
                        return (ty, true);
                    }
                }
                ("UNKNOWN".into(), true)
            }
            _ => ("UNKNOWN".into(), true),
        }
    }
}

impl VisitorMut for ScopeCastPass<'_> {
    type Break = EngineError;

    fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<EngineError> {
        if self.skip_query_depth > 0 {
            self.skip_query_depth += 1;
            return ControlFlow::Continue(());
        }
        let mut analyzer = Analyzer::new(self.catalog);
        match analyzer.rewrite_query_scoped(query, self.ctes, &self.scopes) {
            Ok(cols) => {
                let ty = if cols.len() == 1 {
                    cols[0].logical_type.clone()
                } else {
                    "UNKNOWN".into()
                };
                self.subquery_types.insert(query.to_string(), ty);
                self.skip_query_depth = 1;
                ControlFlow::Continue(())
            }
            Err(e) => ControlFlow::Break(e),
        }
    }

    fn post_visit_query(&mut self, _query: &mut Query) -> ControlFlow<EngineError> {
        if self.skip_query_depth > 0 {
            self.skip_query_depth -= 1;
        }
        ControlFlow::Continue(())
    }

    fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<EngineError> {
        if self.skip_query_depth > 0 {
            return ControlFlow::Continue(());
        }
        if let Err(e) = self.rewrite(expr) {
            return ControlFlow::Break(e);
        }
        ControlFlow::Continue(())
    }
}

struct Analyzer<'a> {
    catalog: &'a TypeCatalog,
}

fn apply_column_aliases(columns: &mut [ColumnInfo], alias: Option<&TableAlias>) {
    if let Some(alias) = alias
        && !alias.columns.is_empty()
        && alias.columns.len() == columns.len()
    {
        for (col, new_name) in columns.iter_mut().zip(&alias.columns) {
            col.name = new_name.name.value.clone();
        }
    }
}

impl<'a> Analyzer<'a> {
    fn new(catalog: &'a TypeCatalog) -> Self {
        Self { catalog }
    }

    fn rewrite_expr_casts(
        &self,
        expr: &mut Expr,
        relations: &[RelationSchema],
        ctes: &BTreeMap<String, Vec<ColumnInfo>>,
        outer_scopes: &ScopeStack<'_>,
    ) -> Result<()> {
        let mut pass = ScopeCastPass::new(
            ScopeStack::from_relations(relations, outer_scopes),
            ctes,
            self.catalog,
        );
        pass.rewrite_expr(expr)
    }

    fn table_factor_columns(
        &mut self,
        factor: &mut TableFactor,
        ctes: &BTreeMap<String, Vec<ColumnInfo>>,
        outer_scopes: &ScopeStack<'_>,
    ) -> Result<Vec<RelationSchema>> {
        Ok(self
            .table_factor_info(factor, ctes, outer_scopes)?
            .relations)
    }

    fn table_factor_info(
        &mut self,
        factor: &mut TableFactor,
        ctes: &BTreeMap<String, Vec<ColumnInfo>>,
        outer_scopes: &ScopeStack<'_>,
    ) -> Result<FactorInfo> {
        match factor {
            TableFactor::Table {
                name, alias, args, ..
            } => {
                if args.is_some() {
                    return Ok(FactorInfo::default());
                }
                let parts = object_name_parts(name);
                let from_cte = if parts.len() == 1 {
                    ctes.get(&parts[0]).cloned().or_else(|| {
                        ctes.iter()
                            .find(|(k, _)| k.eq_ignore_ascii_case(&parts[0]))
                            .map(|(_, v)| v.clone())
                    })
                } else {
                    None
                };
                let columns = from_cte.or_else(|| self.catalog.lookup(&parts));
                let Some(mut columns) = columns else {
                    return Ok(FactorInfo::default());
                };
                let qualifier = if let Some(alias) = alias {
                    apply_column_aliases(&mut columns, Some(alias));
                    vec![alias.name.value.clone()]
                } else {
                    parts
                };
                Ok(FactorInfo::from_relation(RelationSchema {
                    qualifier,
                    columns,
                }))
            }
            TableFactor::Derived {
                subquery, alias, ..
            } => {
                let mut columns = self.rewrite_query_scoped(subquery, ctes, outer_scopes)?;
                apply_column_aliases(&mut columns, alias.as_ref());
                let qualifier = alias
                    .as_ref()
                    .map(|a| vec![a.name.value.clone()])
                    .unwrap_or_default();
                Ok(FactorInfo::from_relation(RelationSchema {
                    qualifier,
                    columns,
                }))
            }
            TableFactor::NestedJoin {
                table_with_joins,
                alias,
            } => {
                let inner =
                    self.table_with_joins_info(table_with_joins, ctes, outer_scopes, true)?;
                if let Some(alias) = alias {
                    let mut columns: Vec<ColumnInfo> =
                        inner.schema.into_iter().map(|c| c.info).collect();
                    apply_column_aliases(&mut columns, Some(alias));
                    let qualifier = vec![alias.name.value.clone()];
                    Ok(FactorInfo::from_relation(RelationSchema {
                        qualifier,
                        columns,
                    }))
                } else {
                    Ok(inner)
                }
            }
            TableFactor::TableFunction { expr, alias } => {
                if let Expr::Function(f) = expr
                    && is_flatten(&f.name)
                {
                    let columns = flat_column_infos();
                    let qualifier = alias
                        .as_ref()
                        .map(|a| vec![a.name.value.clone()])
                        .unwrap_or_default();
                    Ok(FactorInfo::from_relation(RelationSchema {
                        qualifier,
                        columns,
                    }))
                } else {
                    Ok(FactorInfo::default())
                }
            }
            TableFactor::Function { name, alias, .. } if is_flatten(name) => {
                let columns = flat_column_infos();
                let qualifier = alias
                    .as_ref()
                    .map(|a| vec![a.name.value.clone()])
                    .unwrap_or_default();
                Ok(FactorInfo::from_relation(RelationSchema {
                    qualifier,
                    columns,
                }))
            }
            _ => Ok(FactorInfo::default()),
        }
    }

    fn table_with_joins_info(
        &mut self,
        item: &mut TableWithJoins,
        ctes: &BTreeMap<String, Vec<ColumnInfo>>,
        outer_scopes: &ScopeStack<'_>,
        rewrite_on: bool,
    ) -> Result<FactorInfo> {
        let mut info = self.table_factor_info(&mut item.relation, ctes, outer_scopes)?;
        for join in &mut item.joins {
            let right = self.table_factor_info(&mut join.relation, ctes, outer_scopes)?;
            let FactorInfo {
                relations: right_relations,
                schema: right_schema,
                using_groups: right_groups,
            } = right;
            info.relations.extend(right_relations);
            info.using_groups.extend(right_groups);
            let group = using_join_group(
                join_constraint_ref(&join.join_operator),
                &info.schema,
                &right_schema,
            );
            if !group.is_empty() {
                info.using_groups.push(group);
            }
            use ast::JoinOperator as J;
            match &join.join_operator {
                J::Semi(_) | J::LeftSemi(_) | J::Anti(_) | J::LeftAnti(_) => {}
                J::RightSemi(_) | J::RightAnti(_) => {
                    info.schema = right_schema;
                }
                _ => info.schema.extend(right_schema),
            }
        }
        if rewrite_on {
            let mut pass = ScopeCastPass::new(
                ScopeStack::from_relations(&info.relations, outer_scopes),
                ctes,
                self.catalog,
            );
            for join in &mut item.joins {
                if let Some(expr) = join_on_mut(&mut join.join_operator) {
                    pass.rewrite_expr(expr)?;
                }
            }
        }
        Ok(info)
    }

    fn relations_from(
        &mut self,
        from: &mut [TableWithJoins],
        ctes: &BTreeMap<String, Vec<ColumnInfo>>,
        outer_scopes: &ScopeStack<'_>,
    ) -> Result<FromInfo> {
        let mut relations = Vec::new();
        let mut schema = Vec::new();
        let mut using_groups = Vec::new();
        for item in from {
            let info = self.table_with_joins_info(item, ctes, outer_scopes, false)?;
            relations.extend(info.relations);
            schema.extend(info.schema);
            using_groups.extend(info.using_groups);
        }
        let star = wildcard_output(&schema, &using_groups);
        Ok(FromInfo { relations, star })
    }

    fn rewrite_order_by(
        &mut self,
        order_by: &mut Option<ast::OrderBy>,
        relations: &[RelationSchema],
        ctes: &BTreeMap<String, Vec<ColumnInfo>>,
        outer_scopes: &ScopeStack<'_>,
    ) -> Result<()> {
        if let Some(order_by) = order_by
            && let ast::OrderByKind::Expressions(exprs) = &mut order_by.kind
        {
            let mut pass = ScopeCastPass::new(
                ScopeStack::from_relations(relations, outer_scopes),
                ctes,
                self.catalog,
            );
            for item in exprs {
                pass.rewrite_expr(&mut item.expr)?;
            }
        }
        Ok(())
    }

    fn rewrite_query(
        &mut self,
        q: &mut Query,
        outer_ctes: &BTreeMap<String, Vec<ColumnInfo>>,
    ) -> Result<Vec<ColumnInfo>> {
        let outer_scopes = ScopeStack::default();
        self.rewrite_query_scoped(q, outer_ctes, &outer_scopes)
    }

    fn rewrite_query_scoped(
        &mut self,
        q: &mut Query,
        outer_ctes: &BTreeMap<String, Vec<ColumnInfo>>,
        outer_scopes: &ScopeStack<'_>,
    ) -> Result<Vec<ColumnInfo>> {
        let Query {
            with,
            body,
            order_by,
            ..
        } = q;
        let mut ctes = outer_ctes.clone();
        if let Some(with) = with {
            for cte in &mut with.cte_tables {
                let mut cols = self.rewrite_query_scoped(&mut cte.query, &ctes, outer_scopes)?;
                if !cte.alias.columns.is_empty() && cte.alias.columns.len() == cols.len() {
                    for (col, new_name) in cols.iter_mut().zip(&cte.alias.columns) {
                        col.name = new_name.name.value.clone();
                    }
                }
                ctes.insert(cte.alias.name.value.clone(), cols);
            }
        }
        match body.as_mut() {
            SetExpr::Select(select) => self.rewrite_select(select, &ctes, order_by, outer_scopes),
            SetExpr::Query(inner) => {
                let cols = self.rewrite_query_scoped(inner, &ctes, outer_scopes)?;
                let relations = vec![RelationSchema {
                    qualifier: Vec::new(),
                    columns: cols.clone(),
                }];
                self.rewrite_order_by(order_by, &relations, &ctes, outer_scopes)?;
                Ok(cols)
            }
            SetExpr::SetOperation { left, right, .. } => {
                let mut left_cols = self.rewrite_set_expr(left, &ctes, outer_scopes)?;
                let right_cols = self.rewrite_set_expr(right, &ctes, outer_scopes)?;
                for (l, r) in left_cols.iter_mut().zip(&right_cols) {
                    l.logical_type = merge_logical_types(
                        [l.logical_type.clone(), r.logical_type.clone()],
                        self.catalog.ai_semi,
                    );
                }
                let relations = vec![RelationSchema {
                    qualifier: Vec::new(),
                    columns: left_cols.clone(),
                }];
                self.rewrite_order_by(order_by, &relations, &ctes, outer_scopes)?;
                Ok(left_cols)
            }
            SetExpr::Values(values) => {
                let cols = {
                    let mut pass = ScopeCastPass::new(
                        ScopeStack::from_relations(&[], outer_scopes),
                        &ctes,
                        self.catalog,
                    );
                    pass.rewrite_values(values)?
                };
                let relations = vec![RelationSchema {
                    qualifier: Vec::new(),
                    columns: cols.clone(),
                }];
                self.rewrite_order_by(order_by, &relations, &ctes, outer_scopes)?;
                Ok(cols)
            }
            _ => Ok(Vec::new()),
        }
    }

    fn rewrite_set_expr(
        &mut self,
        body: &mut SetExpr,
        ctes: &BTreeMap<String, Vec<ColumnInfo>>,
        outer_scopes: &ScopeStack<'_>,
    ) -> Result<Vec<ColumnInfo>> {
        match body {
            SetExpr::Select(select) => {
                let mut no_order = None;
                self.rewrite_select(select, ctes, &mut no_order, outer_scopes)
            }
            SetExpr::Query(q) => self.rewrite_query_scoped(q, ctes, outer_scopes),
            SetExpr::SetOperation { left, right, .. } => {
                let mut left_cols = self.rewrite_set_expr(left, ctes, outer_scopes)?;
                let right_cols = self.rewrite_set_expr(right, ctes, outer_scopes)?;
                for (l, r) in left_cols.iter_mut().zip(&right_cols) {
                    l.logical_type = merge_logical_types(
                        [l.logical_type.clone(), r.logical_type.clone()],
                        self.catalog.ai_semi,
                    );
                }
                Ok(left_cols)
            }
            SetExpr::Values(values) => {
                let mut pass = ScopeCastPass::new(
                    ScopeStack::from_relations(&[], outer_scopes),
                    ctes,
                    self.catalog,
                );
                pass.rewrite_values(values)
            }
            _ => Ok(Vec::new()),
        }
    }

    fn rewrite_select(
        &mut self,
        s: &mut ast::Select,
        ctes: &BTreeMap<String, Vec<ColumnInfo>>,
        order_by: &mut Option<ast::OrderBy>,
        outer_scopes: &ScopeStack<'_>,
    ) -> Result<Vec<ColumnInfo>> {
        let FromInfo { relations, star } = self.relations_from(&mut s.from, ctes, outer_scopes)?;
        let out = {
            let mut pass = ScopeCastPass::new(
                ScopeStack::from_relations(&relations, outer_scopes),
                ctes,
                self.catalog,
            );
            for item in &mut s.from {
                for join in &mut item.joins {
                    if let Some(expr) = join_on_mut(&mut join.join_operator) {
                        pass.rewrite_expr(expr)?;
                    }
                }
            }
            if let Some(expr) = &mut s.selection {
                pass.rewrite_expr(expr)?;
            }
            if let ast::GroupByExpr::Expressions(exprs, _) = &mut s.group_by {
                for expr in exprs {
                    pass.rewrite_expr(expr)?;
                }
            }
            let originals: Vec<Option<(String, Ident)>> = s
                .projection
                .iter()
                .map(|item| match item {
                    SelectItem::UnnamedExpr(expr) => {
                        Some((expr.to_string(), unnamed_projection_alias(expr)))
                    }
                    _ => None,
                })
                .collect();
            let mut out = Vec::new();
            for (item, original) in s.projection.iter_mut().zip(originals) {
                match item {
                    SelectItem::ExprWithAlias { expr, alias } => {
                        pass.rewrite_expr(expr)?;
                        let (ty, _) = pass.expr_type(expr);
                        out.push(ColumnInfo {
                            name: alias.value.clone(),
                            logical_type: ty,
                        });
                    }
                    SelectItem::UnnamedExpr(expr) => {
                        pass.rewrite_expr(expr)?;
                        let (ty, _) = pass.expr_type(expr);
                        let changed = original
                            .filter(|(before, _)| expr.to_string() != *before)
                            .map(|(_, alias)| alias);
                        if let Some(alias) = changed {
                            *item = SelectItem::ExprWithAlias {
                                expr: expr.clone(),
                                alias: alias.clone(),
                            };
                            out.push(ColumnInfo {
                                name: alias.value,
                                logical_type: ty,
                            });
                        } else {
                            let name = match expr {
                                Expr::Identifier(i) => i.value.clone(),
                                Expr::CompoundIdentifier(parts) => {
                                    parts.last().map(|i| i.value.clone()).unwrap_or_default()
                                }
                                _ => expr.to_string(),
                            };
                            out.push(ColumnInfo {
                                name,
                                logical_type: ty,
                            });
                        }
                    }
                    SelectItem::Wildcard(opts) => {
                        out.extend(apply_wildcard_options(star.clone(), opts, &mut pass)?);
                    }
                    SelectItem::QualifiedWildcard(kind, opts) => {
                        if let SelectItemQualifiedWildcardKind::ObjectName(name) = kind {
                            let wanted = object_name_parts(name);
                            let cols: Vec<ColumnInfo> = relations
                                .iter()
                                .filter(|r| qualifier_matches(&r.qualifier, &wanted))
                                .flat_map(|r| r.columns.iter().cloned())
                                .collect();
                            out.extend(apply_wildcard_options(cols, opts, &mut pass)?);
                        }
                    }
                    SelectItem::ExprWithAliases { .. } => {}
                }
            }
            out
        };
        let mut order_relations = relations;
        let aliases: Vec<ColumnInfo> = out
            .iter()
            .filter(|column| {
                !order_relations
                    .iter()
                    .any(|relation| relation.columns.iter().any(|c| c.name == column.name))
            })
            .cloned()
            .collect();
        if !aliases.is_empty() {
            order_relations.push(RelationSchema {
                qualifier: Vec::new(),
                columns: aliases,
            });
        }
        {
            let mut pass = ScopeCastPass::new(
                ScopeStack::from_relations(&order_relations, outer_scopes),
                ctes,
                self.catalog,
            );
            if let Some(expr) = &mut s.having {
                pass.rewrite_expr(expr)?;
            }
            if let Some(expr) = &mut s.qualify {
                pass.rewrite_expr(expr)?;
            }
        }
        self.rewrite_order_by(order_by, &order_relations, ctes, outer_scopes)?;
        Ok(out)
    }
}

fn join_constraint_ref(op: &ast::JoinOperator) -> Option<&ast::JoinConstraint> {
    use ast::JoinOperator as J;
    match op {
        J::Join(c)
        | J::Inner(c)
        | J::Left(c)
        | J::LeftOuter(c)
        | J::Right(c)
        | J::RightOuter(c)
        | J::FullOuter(c)
        | J::CrossJoin(c)
        | J::Semi(c)
        | J::LeftSemi(c)
        | J::RightSemi(c)
        | J::Anti(c)
        | J::LeftAnti(c)
        | J::RightAnti(c)
        | J::StraightJoin(c)
        | J::AsOf { constraint: c, .. } => Some(c),
        _ => None,
    }
}

fn join_on_mut(op: &mut ast::JoinOperator) -> Option<&mut Expr> {
    use ast::JoinConstraint as C;
    use ast::JoinOperator as J;
    let constraint = match op {
        J::Join(c)
        | J::Inner(c)
        | J::Left(c)
        | J::LeftOuter(c)
        | J::Right(c)
        | J::RightOuter(c)
        | J::FullOuter(c)
        | J::CrossJoin(c)
        | J::Semi(c)
        | J::LeftSemi(c)
        | J::RightSemi(c)
        | J::Anti(c)
        | J::LeftAnti(c)
        | J::RightAnti(c)
        | J::StraightJoin(c)
        | J::AsOf { constraint: c, .. } => c,
        _ => return None,
    };
    match constraint {
        C::On(e) => Some(e),
        _ => None,
    }
}

fn using_join_group(
    constraint: Option<&ast::JoinConstraint>,
    left: &[QualifiedColumn],
    right: &[QualifiedColumn],
) -> Vec<QualifiedColumnName> {
    use ast::JoinConstraint as C;
    let keys: Vec<String> = match constraint {
        Some(C::Using(names)) => names
            .iter()
            .filter_map(|name| object_name_parts(name).pop())
            .collect(),
        Some(C::Natural) => {
            let left_names: HashSet<&str> = left.iter().map(|c| c.info.name.as_str()).collect();
            let mut seen = HashSet::new();
            let mut keys = Vec::new();
            for column in right {
                if left_names.contains(column.info.name.as_str())
                    && seen.insert(column.info.name.clone())
                {
                    keys.push(column.info.name.clone());
                }
            }
            keys
        }
        _ => return Vec::new(),
    };
    let mut group = Vec::new();
    for key in keys {
        let Some(l) = left.iter().find(|c| c.info.name == key) else {
            continue;
        };
        let Some(r) = right.iter().find(|c| c.info.name == key) else {
            continue;
        };
        group.push(QualifiedColumnName {
            qualifier: l.qualifier.clone(),
            name: l.info.name.clone(),
        });
        group.push(QualifiedColumnName {
            qualifier: r.qualifier.clone(),
            name: r.info.name.clone(),
        });
    }
    group
}

fn flat_column_infos() -> Vec<ColumnInfo> {
    [
        ("SEQ", "BIGINT"),
        ("KEY", "VARCHAR"),
        ("PATH", "VARCHAR"),
        ("INDEX", "BIGINT"),
        ("VALUE", "VARIANT"),
        ("THIS", "VARIANT"),
    ]
    .into_iter()
    .map(|(name, ty)| ColumnInfo {
        name: name.into(),
        logical_type: ty.into(),
    })
    .collect()
}

#[derive(Default)]
struct WildcardSelection {
    excluded: Vec<String>,
    renames: Vec<(String, String)>,
}

impl WildcardSelection {
    fn parse(opts: &WildcardAdditionalOptions, flatten: bool) -> Result<Self> {
        use ast::{ExcludeSelectItem, RenameSelectItem};

        if flatten {
            if opts.opt_ilike.is_some() {
                return Err(EngineError::unsupported("Wildcard ILIKE is not supported."));
            }
            if opts.opt_replace.is_some() {
                return Err(EngineError::unsupported(
                    "Wildcard REPLACE is not supported.",
                ));
            }
            if opts.opt_alias.is_some() {
                return Err(EngineError::unsupported(
                    "Wildcard AS alias is not supported.",
                ));
            }
        }

        let last = |n: &ObjectName| -> Result<String> {
            let mut parts = object_name_parts(n);
            if flatten && parts.len() != 1 {
                return Err(EngineError::unsupported(
                    "Qualified EXCLUDE targets are not supported.",
                ));
            }
            Ok(parts.pop().unwrap_or_default())
        };
        let mut excluded: Vec<String> = match &opts.opt_exclude {
            Some(ExcludeSelectItem::Single(n)) => vec![last(n)?],
            Some(ExcludeSelectItem::Multiple(ns)) => {
                ns.iter().map(last).collect::<Result<Vec<_>>>()?
            }
            None => Vec::new(),
        };
        if let Some(e) = &opts.opt_except {
            excluded.push(e.first_element.value.clone());
            excluded.extend(e.additional_elements.iter().map(|i| i.value.clone()));
        }
        let renames: Vec<(String, String)> = match &opts.opt_rename {
            Some(RenameSelectItem::Single(r)) => {
                vec![(r.ident.value.clone(), r.alias.value.clone())]
            }
            Some(RenameSelectItem::Multiple(rs)) => rs
                .iter()
                .map(|r| (r.ident.value.clone(), r.alias.value.clone()))
                .collect(),
            None => Vec::new(),
        };
        Ok(Self { excluded, renames })
    }

    fn keep(&self, name: &str) -> bool {
        !self.excluded.iter().any(|excluded| excluded == name)
    }

    fn rename(&self, name: &str) -> Option<&str> {
        self.renames
            .iter()
            .find(|(from, _)| from == name)
            .map(|(_, to)| to.as_str())
    }
}

fn apply_wildcard_options(
    mut cols: Vec<ColumnInfo>,
    opts: &mut WildcardAdditionalOptions,
    pass: &mut ScopeCastPass<'_>,
) -> Result<Vec<ColumnInfo>> {
    let mut replacements = Vec::new();
    if let Some(replace) = &mut opts.opt_replace {
        for item in &mut replace.items {
            pass.rewrite_expr(&mut item.expr)?;
            let (ty, _) = pass.expr_type(&item.expr);
            replacements.push((item.column_name.value.clone(), ty));
        }
    }
    let selection = WildcardSelection::parse(opts, false)?;
    if cols.is_empty() {
        return Ok(cols);
    }
    cols.retain(|c| selection.keep(&c.name));
    for (name, ty) in replacements {
        for c in &mut cols {
            if c.name == name {
                c.logical_type = ty.clone();
            }
        }
    }
    for c in &mut cols {
        if let Some(to) = selection.rename(&c.name) {
            c.name = to.to_string();
        }
    }
    Ok(cols)
}

fn rename_select_item(item: SelectItem, to: &str) -> SelectItem {
    let alias = Ident::with_quote('"', to.to_string());
    match item {
        SelectItem::ExprWithAlias { expr, .. } | SelectItem::UnnamedExpr(expr) => {
            SelectItem::ExprWithAlias { expr, alias }
        }
        other => other,
    }
}

fn apply_wildcard_selection(
    columns: Vec<(String, SelectItem)>,
    opts: &WildcardAdditionalOptions,
) -> Result<Vec<SelectItem>> {
    let selection = WildcardSelection::parse(opts, true)?;
    for target in &selection.excluded {
        if !columns.iter().any(|(name, _)| name == target) {
            return Err(EngineError::syntax(format!(
                "EXCLUDE target `{target}` was not found in the FLATTEN wildcard columns."
            )));
        }
    }
    let mut remaining = Vec::with_capacity(columns.len());
    for (name, item) in columns {
        if selection.keep(&name) {
            remaining.push((name, item));
        }
    }
    for (from, _) in &selection.renames {
        if !remaining.iter().any(|(name, _)| name == from) {
            return Err(EngineError::syntax(format!(
                "RENAME target `{from}` was not found in the FLATTEN wildcard columns."
            )));
        }
    }
    let mut out = Vec::with_capacity(remaining.len());
    for (name, item) in remaining {
        let item = match selection.rename(&name) {
            Some(to) => rename_select_item(item, to),
            None => item,
        };
        out.push(item);
    }
    Ok(out)
}

fn rewrite_statement_analyzer(
    stmt: &mut ast::Statement,
    analyzer: &mut Analyzer<'_>,
) -> Result<()> {
    let empty = BTreeMap::new();
    let no_scopes = ScopeStack::default();
    match stmt {
        ast::Statement::Query(q) => {
            analyzer.rewrite_query(q, &empty)?;
        }
        ast::Statement::Insert(insert) => {
            if let Some(source) = &mut insert.source {
                analyzer.rewrite_query(source, &empty)?;
            }
        }
        ast::Statement::Update(update) => {
            let mut relations =
                analyzer.table_factor_columns(&mut update.table.relation, &empty, &no_scopes)?;
            for join in &mut update.table.joins {
                relations.extend(analyzer.table_factor_columns(
                    &mut join.relation,
                    &empty,
                    &no_scopes,
                )?);
            }
            for assignment in &mut update.assignments {
                analyzer.rewrite_expr_casts(
                    &mut assignment.value,
                    &relations,
                    &empty,
                    &no_scopes,
                )?;
            }
            if let Some(selection) = &mut update.selection {
                analyzer.rewrite_expr_casts(selection, &relations, &empty, &no_scopes)?;
            }
        }
        ast::Statement::Delete(delete) => {
            let mut relations = Vec::new();
            match &mut delete.from {
                ast::FromTable::WithFromKeyword(tables)
                | ast::FromTable::WithoutKeyword(tables) => {
                    for item in tables {
                        relations.extend(analyzer.table_factor_columns(
                            &mut item.relation,
                            &empty,
                            &no_scopes,
                        )?);
                        for join in &mut item.joins {
                            relations.extend(analyzer.table_factor_columns(
                                &mut join.relation,
                                &empty,
                                &no_scopes,
                            )?);
                        }
                    }
                }
            }
            if let Some(using) = &mut delete.using {
                for item in using {
                    relations.extend(analyzer.table_factor_columns(
                        &mut item.relation,
                        &empty,
                        &no_scopes,
                    )?);
                    for join in &mut item.joins {
                        relations.extend(analyzer.table_factor_columns(
                            &mut join.relation,
                            &empty,
                            &no_scopes,
                        )?);
                    }
                }
            }
            if let Some(selection) = &mut delete.selection {
                analyzer.rewrite_expr_casts(selection, &relations, &empty, &no_scopes)?;
            }
        }
        ast::Statement::Merge(merge) => {
            let mut relations =
                analyzer.table_factor_columns(&mut merge.table, &empty, &no_scopes)?;
            relations.extend(analyzer.table_factor_columns(
                &mut merge.source,
                &empty,
                &no_scopes,
            )?);
            analyzer.rewrite_expr_casts(&mut merge.on, &relations, &empty, &no_scopes)?;
            for clause in &mut merge.clauses {
                if let Some(predicate) = &mut clause.predicate {
                    analyzer.rewrite_expr_casts(predicate, &relations, &empty, &no_scopes)?;
                }
                match &mut clause.action {
                    ast::MergeAction::Update(update) => {
                        for assignment in &mut update.assignments {
                            analyzer.rewrite_expr_casts(
                                &mut assignment.value,
                                &relations,
                                &empty,
                                &no_scopes,
                            )?;
                        }
                        if let Some(pred) = &mut update.update_predicate {
                            analyzer.rewrite_expr_casts(pred, &relations, &empty, &no_scopes)?;
                        }
                        if let Some(pred) = &mut update.delete_predicate {
                            analyzer.rewrite_expr_casts(pred, &relations, &empty, &no_scopes)?;
                        }
                    }
                    ast::MergeAction::Insert(insert) => {
                        if let ast::MergeInsertKind::Values(values) = &mut insert.kind {
                            for row in &mut values.rows {
                                for expr in &mut row.content {
                                    analyzer
                                        .rewrite_expr_casts(expr, &relations, &empty, &no_scopes)?;
                                }
                            }
                        }
                    }
                    ast::MergeAction::Delete { .. } => {}
                }
            }
        }
        _ => {}
    }
    Ok(())
}

pub(crate) fn query_columns(query: &mut Query, catalog: &TypeCatalog) -> Result<Vec<ColumnInfo>> {
    let mut analyzer = Analyzer::new(catalog);
    analyzer.rewrite_query(query, &BTreeMap::new())
}

/// Output logical types for AI SQL argument metadata. Mixed expressions that
/// retain a possible semi-structured branch keep that branch instead of being
/// widened to UNKNOWN; normal SQL inference still uses [`query_columns`].
pub(crate) fn query_columns_for_ai(
    query: &mut Query,
    catalog: &TypeCatalog,
) -> Result<Vec<ColumnInfo>> {
    let mut ai_catalog = catalog.clone();
    ai_catalog.ai_semi = true;
    let mut analyzer = Analyzer::new(&ai_catalog);
    analyzer.rewrite_query(query, &BTreeMap::new())
}

pub(crate) fn rewrite_statement(stmt: &mut DFStatement, catalog: &TypeCatalog) -> Result<()> {
    match stmt {
        DFStatement::Statement(s) => {
            let mut exprs = ExprRewriter {
                columns: &BTreeSet::new(),
                projections: Vec::new(),
            };
            if let ControlFlow::Break(e) = s.visit(&mut exprs) {
                return Err(e);
            }
            let mut flat = FlattenRewriter { catalog };
            if let ControlFlow::Break(e) = s.visit(&mut flat) {
                return Err(e);
            }
            let mut analyzer = Analyzer::new(catalog);
            rewrite_statement_analyzer(s.as_mut(), &mut analyzer)?;
            Ok(())
        }
        DFStatement::Explain(e) => rewrite_statement(&mut e.statement, catalog),
        _ => Ok(()),
    }
}

pub(crate) fn rewrite_sql_typed(sql: &str, catalog: &TypeCatalog) -> Result<String> {
    let mut stmt = crate::engine::parse_one(sql)?;
    rewrite_statement(&mut stmt, catalog)?;
    Ok(match stmt {
        DFStatement::Statement(s) => s.to_string(),
        other => other.to_string(),
    })
}

// ---- SQL rewrite ----

fn function_parts(name: &ObjectName) -> Option<Vec<String>> {
    name.0
        .iter()
        .map(|p| match p {
            ObjectNamePart::Identifier(i) => Some(i.value.to_ascii_uppercase()),
            ObjectNamePart::Function(_) => None,
        })
        .collect()
}

fn is_flatten(name: &ObjectName) -> bool {
    function_parts(name).is_some_and(|p| p == ["FLATTEN"])
}

fn single_function_arg(f: &ast::Function) -> Option<&Expr> {
    let FunctionArguments::List(list) = &f.args else {
        return None;
    };
    if list.duplicate_treatment.is_some() || !list.clauses.is_empty() {
        return None;
    }
    match list.args.as_slice() {
        [FunctionArg::Unnamed(FunctionArgExpr::Expr(expr))] => Some(expr),
        _ => None,
    }
}

fn unnamed_function_arg(arg: &FunctionArg) -> Option<&Expr> {
    match arg {
        FunctionArg::Unnamed(FunctionArgExpr::Expr(expr)) => Some(expr),
        _ => None,
    }
}

/// Returns the value argument of a supported type-preserving aggregate/window
/// function. Modifiers such as DISTINCT, FILTER, NULLS handling and OVER do not
/// change the result's logical type.
fn type_preserving_function_arg<'a>(f: &'a ast::Function, name: &str) -> Option<&'a Expr> {
    if !matches!(f.parameters, FunctionArguments::None) {
        return None;
    }
    let FunctionArguments::List(list) = &f.args else {
        return None;
    };
    let max_args = match name {
        "MIN" | "MAX" | "FIRST_VALUE" | "LAST_VALUE" => 1,
        "NTH_VALUE" => 2,
        "LAG" | "LEAD" => 3,
        _ => return None,
    };
    if list.args.is_empty() || list.args.len() > max_args {
        return None;
    }
    if list
        .args
        .iter()
        .any(|arg| unnamed_function_arg(arg).is_none())
    {
        return None;
    }
    unnamed_function_arg(&list.args[0])
}

fn is_variant_function(name: &ObjectName) -> bool {
    function_parts(name).is_some_and(|parts| {
        let [name] = parts.as_slice() else {
            return false;
        };
        matches!(
            name.as_str(),
            "PARSE_JSON"
                | "TRY_PARSE_JSON"
                | "__LH_VARIANT_GET"
                | "__LH_VARIANT_CAST_VARIANT"
                | "__LH_VARIANT_TRY_CAST_VARIANT"
                | "__LH_VARIANT_CAST_OBJECT"
                | "__LH_VARIANT_TRY_CAST_OBJECT"
                | "__LH_VARIANT_CAST_ARRAY"
                | "__LH_VARIANT_TRY_CAST_ARRAY"
                | "__LH_FLAT_VALUE"
                | "__LH_FLAT_THIS"
        )
    })
}

fn is_variant_expr(expr: &Expr, columns: &BTreeSet<String>) -> bool {
    match expr {
        Expr::JsonAccess { .. } => true,
        Expr::Function(f) => is_variant_function(&f.name),
        Expr::Identifier(i) => columns.contains(&i.value),
        Expr::CompoundIdentifier(parts) => parts.last().is_some_and(|i| columns.contains(&i.value)),
        _ => false,
    }
}

fn parse_expr_sql(sql: &str) -> Result<Expr> {
    let mut parser = Parser::new(&SnowflakeDialect {})
        .try_with_sql(sql)
        .map_err(|_| EngineError::syntax("Invalid variant expression"))?;
    let expr = parser
        .parse_expr()
        .map_err(|_| EngineError::syntax("Invalid variant expression"))?;
    Ok(expr)
}

fn make_call(name: &str, args: &[Expr]) -> Result<Expr> {
    let args: Vec<String> = args.iter().map(ToString::to_string).collect();
    parse_expr_sql(&format!("{name}({})", args.join(", ")))
}

fn parse_query_sql(sql: &str) -> Result<Query> {
    let mut stmts = Parser::parse_sql(&SnowflakeDialect {}, sql)
        .map_err(|_| EngineError::syntax("Invalid variant query"))?;
    if stmts.len() != 1 {
        return Err(EngineError::syntax("Invalid variant query"));
    }
    match stmts.remove(0) {
        ast::Statement::Query(q) => Ok(*q),
        _ => Err(EngineError::syntax("Invalid variant query")),
    }
}

fn path_literal(path: &[JsonPathElem]) -> Result<Expr> {
    let mut segments = Vec::with_capacity(path.len());
    for elem in path {
        match elem {
            JsonPathElem::Dot { key, .. } => segments.push(serde_json::Value::String(key.clone())),
            JsonPathElem::Bracket { key } => match key {
                Expr::Value(v) => match &v.value {
                    ast::Value::Number(n, _) => {
                        let index: u64 = n
                            .parse()
                            .map_err(|_| EngineError::syntax("Invalid JSON path index"))?;
                        segments.push(serde_json::Value::Number(index.into()));
                    }
                    ast::Value::SingleQuotedString(s) => {
                        segments.push(serde_json::Value::String(s.clone()))
                    }
                    _ => return Err(EngineError::syntax("Invalid JSON path")),
                },
                _ => return Err(EngineError::syntax("Invalid JSON path")),
            },
            _ => return Err(EngineError::unsupported("Unsupported JSON path")),
        }
    }
    let text =
        serde_json::to_string(&segments).map_err(|_| EngineError::syntax("Invalid JSON path"))?;
    parse_expr_sql(&sql_string(&text))
}

fn rewrite_cast_with(expr: &mut Expr, variant: &dyn Fn(&Expr) -> bool) -> Result<()> {
    let Expr::Cast {
        kind,
        expr: inner,
        data_type,
        ..
    } = expr
    else {
        return Ok(());
    };
    let target = parse_cast_target(data_type)?;
    let try_cast = cast_is_try(kind);
    let replacement = match &target {
        CastTarget::Variant(_) => cast_function_name(&target, try_cast),
        CastTarget::Varchar | CastTarget::Bigint => variant(inner)
            .then(|| cast_function_name(&target, try_cast))
            .flatten(),
        CastTarget::Other => None,
    };
    if let Some(name) = replacement {
        let call = make_call(&name, std::slice::from_ref(inner))?;
        *expr = call;
    }
    Ok(())
}

fn rewrite_cast(expr: &mut Expr, columns: &BTreeSet<String>) -> Result<()> {
    rewrite_cast_with(expr, &|inner| is_variant_expr(inner, columns))
}

fn unnamed_projection_alias(expr: &Expr) -> Ident {
    match expr {
        Expr::Identifier(i) => i.clone(),
        Expr::CompoundIdentifier(parts) => parts
            .last()
            .cloned()
            .unwrap_or_else(|| Ident::with_quote('"', expr.to_string())),
        _ => Ident::with_quote('"', expr.to_string()),
    }
}

struct ExprRewriter<'a> {
    columns: &'a BTreeSet<String>,
    projections: Vec<Vec<(String, Ident)>>,
}

impl VisitorMut for ExprRewriter<'_> {
    type Break = EngineError;

    fn pre_visit_select(&mut self, select: &mut Select) -> ControlFlow<EngineError> {
        let names = select
            .projection
            .iter()
            .map(|item| match item {
                SelectItem::UnnamedExpr(expr) => (expr.to_string(), unnamed_projection_alias(expr)),
                _ => (String::new(), Ident::with_quote('"', "")),
            })
            .collect();
        self.projections.push(names);
        ControlFlow::Continue(())
    }

    fn post_visit_select(&mut self, select: &mut Select) -> ControlFlow<EngineError> {
        let Some(names) = self.projections.pop() else {
            return ControlFlow::Continue(());
        };
        for (item, (original, alias)) in select.projection.iter_mut().zip(names) {
            if original.is_empty() {
                continue;
            }
            if let SelectItem::UnnamedExpr(expr) = item
                && expr.to_string() != original
            {
                *item = SelectItem::ExprWithAlias {
                    expr: expr.clone(),
                    alias,
                };
            }
        }
        ControlFlow::Continue(())
    }

    fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<EngineError> {
        if let Expr::JsonAccess { value, path } = expr {
            let path = match path_literal(&path.path) {
                Ok(p) => p,
                Err(e) => return ControlFlow::Break(e),
            };
            let value = (**value).clone();
            match make_call("__lh_variant_get", &[value, path]) {
                Ok(call) => {
                    *expr = call;
                    return ControlFlow::Continue(());
                }
                Err(e) => return ControlFlow::Break(e),
            }
        }
        if let Err(e) = rewrite_cast(expr, self.columns) {
            return ControlFlow::Break(e);
        }
        ControlFlow::Continue(())
    }
}

#[allow(dead_code)]
pub(crate) fn rewrite_expr(expr: &mut Expr) -> Result<()> {
    rewrite_expr_typed(expr, &[])
}

pub(crate) fn rewrite_expr_typed(expr: &mut Expr, columns: &[(String, String)]) -> Result<()> {
    let empty = BTreeSet::new();
    let mut v = ExprRewriter {
        columns: &empty,
        projections: Vec::new(),
    };
    match expr.visit(&mut v) {
        ControlFlow::Continue(()) => {}
        ControlFlow::Break(e) => return Err(e),
    }
    let relations = [RelationSchema {
        qualifier: Vec::new(),
        columns: columns
            .iter()
            .map(|(name, ty)| ColumnInfo {
                name: name.clone(),
                logical_type: ty.clone(),
            })
            .collect(),
    }];
    let empty_ctes = BTreeMap::new();
    let empty_scopes = ScopeStack::default();
    let empty_catalog = TypeCatalog::empty();
    let mut pass = ScopeCastPass::new(
        ScopeStack::from_relations(&relations, &empty_scopes),
        &empty_ctes,
        &empty_catalog,
    );
    match expr.visit(&mut pass) {
        ControlFlow::Continue(()) => Ok(()),
        ControlFlow::Break(e) => Err(e),
    }
}

fn flatten_arg_list(args: &[FunctionArg]) -> Result<Expr> {
    if args.len() != 1 {
        return Err(EngineError::unsupported(
            "FLATTEN supports only the INPUT argument",
        ));
    }
    match &args[0] {
        FunctionArg::Unnamed(FunctionArgExpr::Expr(expr)) => Ok(expr.clone()),
        FunctionArg::Named {
            name,
            arg: FunctionArgExpr::Expr(expr),
            ..
        } if name.value.eq_ignore_ascii_case("INPUT") => Ok(expr.clone()),
        _ => Err(EngineError::unsupported(
            "FLATTEN supports only INPUT => expression",
        )),
    }
}

fn flatten_input(args: &FunctionArguments) -> Result<Expr> {
    let FunctionArguments::List(list) = args else {
        return Err(EngineError::unsupported(
            "FLATTEN requires INPUT => expression",
        ));
    };
    if list.duplicate_treatment.is_some() || !list.clauses.is_empty() {
        return Err(EngineError::unsupported(
            "FLATTEN supports only the INPUT argument",
        ));
    }
    flatten_arg_list(&list.args)
}

fn flat_columns() -> [&'static str; 6] {
    ["SEQ", "KEY", "PATH", "INDEX", "VALUE", "THIS"]
}

fn flat_function(column: &str) -> Option<&'static str> {
    match column.to_ascii_uppercase().as_str() {
        "SEQ" => Some("__lh_flat_seq"),
        "KEY" => Some("__lh_flat_key"),
        "PATH" => Some("__lh_flat_path"),
        "INDEX" => Some("__lh_flat_index"),
        "VALUE" => Some("__lh_flat_value"),
        "THIS" => Some("__lh_flat_this"),
        _ => None,
    }
}

struct FlatRefs<'a> {
    alias: &'a str,
    base_alias: &'a Ident,
    hidden: &'a str,
    input_hidden: &'a str,
}

impl FlatRefs<'_> {
    fn replacement(&self, column: &str) -> Result<Option<Expr>> {
        let Some(func) = flat_function(column) else {
            return Ok(None);
        };
        if column.eq_ignore_ascii_case("THIS") {
            let input = Expr::CompoundIdentifier(vec![
                self.base_alias.clone(),
                Ident::with_quote('"', self.input_hidden.to_string()),
            ]);
            return Ok(Some(make_call(func, &[input])?));
        }
        let base = Expr::CompoundIdentifier(vec![
            self.base_alias.clone(),
            Ident::with_quote('"', self.hidden.to_string()),
        ]);
        Ok(Some(make_call(func, &[base])?))
    }
}

impl VisitorMut for FlatRefs<'_> {
    type Break = EngineError;

    fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<EngineError> {
        if let Expr::CompoundIdentifier(parts) = expr
            && parts.len() == 2
            && parts[0].value.eq_ignore_ascii_case(self.alias)
        {
            return match self.replacement(&parts[1].value) {
                Ok(Some(call)) => {
                    *expr = call;
                    ControlFlow::Continue(())
                }
                Ok(None) => ControlFlow::Continue(()),
                Err(e) => ControlFlow::Break(e),
            };
        }
        ControlFlow::Continue(())
    }

    fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<EngineError> {
        if let Err(e) = rewrite_cast(expr, &BTreeSet::new()) {
            return ControlFlow::Break(e);
        }
        ControlFlow::Continue(())
    }
}

fn rewrite_flat_refs<T: VisitMut>(
    node: &mut T,
    alias: &str,
    base_alias: &Ident,
    hidden: &str,
    input_hidden: &str,
) -> Result<()> {
    let mut v = FlatRefs {
        alias,
        base_alias,
        hidden,
        input_hidden,
    };
    match node.visit(&mut v) {
        ControlFlow::Continue(()) => Ok(()),
        ControlFlow::Break(e) => Err(e),
    }
}

fn table_alias(factor: &TableFactor) -> Option<&TableAlias> {
    match factor {
        TableFactor::Table { alias, .. }
        | TableFactor::Derived { alias, .. }
        | TableFactor::TableFunction { alias, .. }
        | TableFactor::Function { alias, .. }
        | TableFactor::UNNEST { alias, .. }
        | TableFactor::NestedJoin { alias, .. } => alias.as_ref(),
        _ => None,
    }
}

fn table_name_alias(factor: &TableFactor) -> Result<Ident> {
    if let Some(alias) = table_alias(factor) {
        return Ok(alias.name.clone());
    }
    match factor {
        TableFactor::Table { name, .. } => name
            .0
            .last()
            .and_then(|p| match p {
                ObjectNamePart::Identifier(i) => Some(i.clone()),
                _ => None,
            })
            .ok_or_else(|| EngineError::syntax("Invalid FLATTEN base table")),
        _ => Err(EngineError::unsupported(
            "LATERAL FLATTEN requires a named base relation",
        )),
    }
}

fn set_alias(factor: &mut TableFactor, alias: Ident) {
    let alias = Some(TableAlias {
        explicit: false,
        name: alias,
        columns: Vec::new(),
        at: None,
    });
    match factor {
        TableFactor::Table { alias: a, .. }
        | TableFactor::Derived { alias: a, .. }
        | TableFactor::TableFunction { alias: a, .. }
        | TableFactor::Function { alias: a, .. }
        | TableFactor::UNNEST { alias: a, .. }
        | TableFactor::NestedJoin { alias: a, .. } => *a = alias,
        _ => {}
    }
}

fn bool_expr(value: bool) -> Result<Expr> {
    parse_expr_sql(if value { "TRUE" } else { "FALSE" })
}

fn expr_references_this(expr: &Expr, alias: &str, unqualified: bool) -> bool {
    struct Checker<'a> {
        alias: &'a str,
        unqualified: bool,
        found: bool,
    }
    impl Visitor for Checker<'_> {
        type Break = ();
        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
            match expr {
                Expr::CompoundIdentifier(parts) if parts.len() >= 2 => {
                    let column = &parts[parts.len() - 1].value;
                    let qualifier = &parts[parts.len() - 2].value;
                    if column.eq_ignore_ascii_case("THIS")
                        && qualifier.eq_ignore_ascii_case(self.alias)
                    {
                        self.found = true;
                        return ControlFlow::Break(());
                    }
                }
                Expr::Identifier(i) if self.unqualified && i.value.eq_ignore_ascii_case("THIS") => {
                    self.found = true;
                    return ControlFlow::Break(());
                }
                _ => {}
            }
            ControlFlow::Continue(())
        }
    }
    let mut checker = Checker {
        alias,
        unqualified,
        found: false,
    };
    let _ = Visit::visit(expr, &mut checker);
    checker.found
}

fn wildcard_keeps_this(opts: &WildcardAdditionalOptions) -> bool {
    WildcardSelection::parse(opts, false)
        .map(|selection| selection.keep("THIS"))
        .unwrap_or(true)
}

#[derive(Default)]
struct JoinThisRefs {
    on_exprs: Vec<Expr>,
    using_this_relations: HashSet<String>,
    natural_this_relations: HashSet<String>,
}

impl JoinThisRefs {
    fn collect(
        from: &[TableWithJoins],
        catalog: &TypeCatalog,
        ctes: &BTreeMap<String, Vec<ColumnInfo>>,
    ) -> Self {
        let mut refs = Self::default();
        for item in from {
            refs.collect_table_with_joins(item, catalog, ctes);
        }
        refs
    }

    fn collect_table_with_joins(
        &mut self,
        item: &TableWithJoins,
        catalog: &TypeCatalog,
        ctes: &BTreeMap<String, Vec<ColumnInfo>>,
    ) {
        self.collect_nested_factor(&item.relation, catalog, ctes);
        let mut left = factor_this_info(&item.relation, catalog, ctes);
        for join in &item.joins {
            self.collect_nested_factor(&join.relation, catalog, ctes);
            let right = factor_this_info(&join.relation, catalog, ctes);
            match join_constraint_ref(&join.join_operator) {
                Some(ast::JoinConstraint::On(expr)) => self.on_exprs.push(expr.clone()),
                Some(ast::JoinConstraint::Using(names)) => {
                    if names.iter().any(|name| {
                        object_name_parts(name)
                            .last()
                            .is_some_and(|part| part.eq_ignore_ascii_case("THIS"))
                    }) {
                        for (name, _) in left.iter().chain(&right) {
                            self.using_this_relations.insert(name.to_ascii_uppercase());
                        }
                    }
                }
                Some(ast::JoinConstraint::Natural) => {
                    let left_has = left.iter().any(|(_, has)| *has);
                    let right_has = right.iter().any(|(_, has)| *has);
                    if left_has && right_has {
                        for (name, has) in left.iter().chain(&right) {
                            if *has {
                                self.natural_this_relations
                                    .insert(name.to_ascii_uppercase());
                            }
                        }
                    }
                }
                _ => {}
            }
            left.extend(right);
        }
    }

    fn collect_nested_factor(
        &mut self,
        factor: &TableFactor,
        catalog: &TypeCatalog,
        ctes: &BTreeMap<String, Vec<ColumnInfo>>,
    ) {
        if let TableFactor::NestedJoin {
            table_with_joins, ..
        } = factor
        {
            self.collect_table_with_joins(table_with_joins, catalog, ctes);
        }
    }

    fn references_this(&self, alias: &str, unqualified: bool) -> bool {
        let key = alias.to_ascii_uppercase();
        self.on_exprs
            .iter()
            .any(|expr| expr_references_this(expr, alias, unqualified))
            || self.using_this_relations.contains(&key)
            || self.natural_this_relations.contains(&key)
    }
}

fn factor_this_info(
    factor: &TableFactor,
    catalog: &TypeCatalog,
    ctes: &BTreeMap<String, Vec<ColumnInfo>>,
) -> Vec<(String, bool)> {
    match factor {
        TableFactor::TableFunction {
            expr: Expr::Function(func),
            alias,
        } if is_flatten(&func.name) => {
            let name = alias
                .as_ref()
                .map(|a| a.name.value.clone())
                .unwrap_or_else(|| "__SHIROKUMA_FLATTEN".to_string());
            vec![(name, true)]
        }
        TableFactor::Function { name, alias, .. } if is_flatten(name) => {
            let name = alias
                .as_ref()
                .map(|a| a.name.value.clone())
                .unwrap_or_default();
            vec![(name, true)]
        }
        TableFactor::Derived {
            subquery, alias, ..
        } => {
            let name = alias
                .as_ref()
                .map(|a| a.name.value.clone())
                .unwrap_or_default();
            let exposed = match alias {
                Some(alias) if !alias.columns.is_empty() => alias_has_this_column(alias),
                _ => query_exposes_this(subquery),
            };
            vec![(name, exposed)]
        }
        TableFactor::Table { name, alias, .. } => {
            let relation = alias
                .as_ref()
                .map(|a| a.name.value.clone())
                .or_else(|| {
                    name.0.last().and_then(|part| match part {
                        ObjectNamePart::Identifier(ident) => Some(ident.value.clone()),
                        ObjectNamePart::Function(_) => None,
                    })
                })
                .unwrap_or_default();
            vec![(
                relation,
                table_exposes_this(name, alias.as_ref(), catalog, ctes),
            )]
        }
        TableFactor::NestedJoin {
            table_with_joins,
            alias,
        } => {
            if let Some(alias) = alias {
                let exposed = if !alias.columns.is_empty() {
                    alias_has_this_column(alias)
                } else {
                    factor_this_info(&table_with_joins.relation, catalog, ctes)
                        .iter()
                        .any(|(_, has)| *has)
                        || table_with_joins.joins.iter().any(|join| {
                            factor_this_info(&join.relation, catalog, ctes)
                                .iter()
                                .any(|(_, has)| *has)
                        })
                };
                vec![(alias.name.value.clone(), exposed)]
            } else {
                let mut infos = factor_this_info(&table_with_joins.relation, catalog, ctes);
                for join in &table_with_joins.joins {
                    infos.extend(factor_this_info(&join.relation, catalog, ctes));
                }
                infos
            }
        }
        _ => {
            let name = table_alias(factor)
                .map(|a| a.name.value.clone())
                .unwrap_or_default();
            if name.is_empty() {
                Vec::new()
            } else {
                vec![(name, false)]
            }
        }
    }
}

fn table_exposes_this(
    name: &ObjectName,
    alias: Option<&TableAlias>,
    catalog: &TypeCatalog,
    ctes: &BTreeMap<String, Vec<ColumnInfo>>,
) -> bool {
    let parts = object_name_parts(name);
    let from_cte = if parts.len() == 1 {
        ctes.get(&parts[0]).cloned().or_else(|| {
            ctes.iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(&parts[0]))
                .map(|(_, columns)| columns.clone())
        })
    } else {
        None
    };
    let Some(columns) = from_cte.or_else(|| catalog.lookup(&parts)) else {
        return true;
    };
    match alias {
        Some(alias) if !alias.columns.is_empty() => {
            if alias.columns.len() == columns.len() {
                alias_has_this_column(alias)
            } else {
                true
            }
        }
        _ => columns
            .iter()
            .any(|column| column.name.eq_ignore_ascii_case("THIS")),
    }
}

fn alias_has_this_column(alias: &TableAlias) -> bool {
    alias
        .columns
        .iter()
        .any(|column| column.name.value.eq_ignore_ascii_case("THIS"))
}

fn query_exposes_this(query: &Query) -> bool {
    set_expr_exposes_this(&query.body)
}

fn set_expr_exposes_this(body: &SetExpr) -> bool {
    match body {
        SetExpr::Select(select) => select.projection.iter().any(|item| match item {
            SelectItem::UnnamedExpr(Expr::Identifier(i)) => i.value.eq_ignore_ascii_case("THIS"),
            SelectItem::UnnamedExpr(Expr::CompoundIdentifier(parts)) => parts
                .last()
                .is_some_and(|i| i.value.eq_ignore_ascii_case("THIS")),
            SelectItem::ExprWithAlias { alias, .. } => alias.value.eq_ignore_ascii_case("THIS"),
            SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(..) => true,
            _ => false,
        }),
        SetExpr::Query(query) => query_exposes_this(query),
        SetExpr::SetOperation { left, .. } => set_expr_exposes_this(left),
        _ => false,
    }
}

struct ThisRefs<'a> {
    projection: &'a [SelectItem],
    selection: &'a Option<Expr>,
    group_by: &'a ast::GroupByExpr,
    having: &'a Option<Expr>,
    qualify: &'a Option<Expr>,
    order_by: &'a Option<ast::OrderBy>,
    joins: &'a JoinThisRefs,
}

impl ThisRefs<'_> {
    fn references_this(&self, alias: &str, unqualified: bool) -> bool {
        for item in self.projection {
            let hit = match item {
                SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } => {
                    expr_references_this(expr, alias, unqualified)
                }
                SelectItem::Wildcard(opts) => wildcard_keeps_this(opts),
                SelectItem::QualifiedWildcard(
                    SelectItemQualifiedWildcardKind::ObjectName(name),
                    opts,
                ) => {
                    let parts = object_name_parts(name);
                    parts
                        .last()
                        .is_some_and(|part| part.eq_ignore_ascii_case(alias))
                        && wildcard_keeps_this(opts)
                }
                _ => false,
            };
            if hit {
                return true;
            }
        }
        if self
            .selection
            .as_ref()
            .is_some_and(|expr| expr_references_this(expr, alias, unqualified))
        {
            return true;
        }
        if let ast::GroupByExpr::Expressions(exprs, _) = self.group_by
            && exprs
                .iter()
                .any(|expr| expr_references_this(expr, alias, unqualified))
        {
            return true;
        }
        if let Some(expr) = self.having
            && expr_references_this(expr, alias, unqualified)
        {
            return true;
        }
        if let Some(expr) = self.qualify
            && expr_references_this(expr, alias, unqualified)
        {
            return true;
        }
        if let Some(order_by) = self.order_by
            && let ast::OrderByKind::Expressions(exprs) = &order_by.kind
            && exprs
                .iter()
                .any(|item| expr_references_this(&item.expr, alias, unqualified))
        {
            return true;
        }
        self.joins.references_this(alias, unqualified)
    }
}

fn table_function_derived(
    func: &ast::Function,
    alias: Option<TableAlias>,
    this_used: bool,
) -> Result<TableFactor> {
    let input = flatten_input(&func.args)?;
    let alias_name = alias
        .as_ref()
        .map(|a| a.name.value.clone())
        .unwrap_or_else(|| "__SHIROKUMA_FLATTEN".to_string());
    let input = input.to_string();
    let use_this = if this_used { "true" } else { "false" };
    let cols = flat_columns()
        .iter()
        .map(|name| {
            if *name == "THIS" {
                "__lh_flat_this(\"__SHIROKUMA_FLAT_INPUT\") AS \"THIS\"".to_string()
            } else {
                format!(
                    "__lh_flat_{}(\"__SHIROKUMA_FLAT\") AS \"{}\"",
                    name.to_ascii_lowercase(),
                    name
                )
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "SELECT {cols} FROM (SELECT UNNEST(__lh_flatten_rows(\"__SHIROKUMA_FLAT_INPUT\", 1, {use_this})) AS \"__SHIROKUMA_FLAT\", \"__SHIROKUMA_FLAT_INPUT\" FROM (SELECT ({input}) AS \"__SHIROKUMA_FLAT_INPUT\") AS \"__SHIROKUMA_FLAT_SRC\") AS \"__SHIROKUMA_FLAT_ROWS\""
    );
    let mut query = parse_query_sql(&sql)?;
    query.order_by = None;
    let alias = Some(TableAlias {
        explicit: true,
        name: Ident::with_quote('"', alias_name),
        columns: Vec::new(),
        at: None,
    });
    Ok(TableFactor::Derived {
        lateral: false,
        subquery: Box::new(query),
        alias,
        sample: None,
    })
}

#[derive(Default)]
struct FlattenTables {
    aliases: Vec<String>,
    unaliased: bool,
}

fn rewrite_relation_flatten(
    factor: &mut TableFactor,
    tables: &mut FlattenTables,
    this_refs: &ThisRefs<'_>,
) -> Result<()> {
    if let TableFactor::TableFunction {
        expr: Expr::Function(func),
        alias,
    } = factor
        && is_flatten(&func.name)
    {
        let this_used = match alias.as_ref() {
            Some(alias) => this_refs.references_this(&alias.name.value, true),
            None => this_refs.references_this("__SHIROKUMA_FLATTEN", true),
        };
        match alias.as_ref() {
            Some(alias) => tables.aliases.push(alias.name.value.clone()),
            None => tables.unaliased = true,
        }
        let replacement = table_function_derived(func, alias.clone(), this_used)?;
        *factor = replacement;
    }
    Ok(())
}

fn rewrite_from_table_functions(
    from: &mut [TableWithJoins],
    tables: &mut FlattenTables,
    this_refs: &ThisRefs<'_>,
) -> Result<()> {
    for item in from {
        rewrite_relation_flatten(&mut item.relation, tables, this_refs)?;
        for join in &mut item.joins {
            rewrite_relation_flatten(&mut join.relation, tables, this_refs)?;
        }
    }
    Ok(())
}

struct FlattenCasts<'a> {
    tables: &'a FlattenTables,
}

fn is_flat_variant_ref(expr: &Expr, tables: &FlattenTables) -> bool {
    match expr {
        Expr::CompoundIdentifier(parts) if parts.len() == 2 => {
            let alias = parts[0].value.as_str();
            (parts[1].value.eq_ignore_ascii_case("VALUE")
                || parts[1].value.eq_ignore_ascii_case("THIS"))
                && tables.aliases.iter().any(|a| a.eq_ignore_ascii_case(alias))
        }
        Expr::Identifier(i) if tables.unaliased => {
            i.value.eq_ignore_ascii_case("VALUE") || i.value.eq_ignore_ascii_case("THIS")
        }
        _ => false,
    }
}

impl VisitorMut for FlattenCasts<'_> {
    type Break = EngineError;

    fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<EngineError> {
        if let Err(e) = rewrite_cast_with(expr, &|inner| is_flat_variant_ref(inner, self.tables)) {
            return ControlFlow::Break(e);
        }
        ControlFlow::Continue(())
    }
}

fn rewrite_flat_variant_casts<T: VisitMut>(node: &mut T, tables: &FlattenTables) -> Result<()> {
    let mut v = FlattenCasts { tables };
    match node.visit(&mut v) {
        ControlFlow::Continue(()) => Ok(()),
        ControlFlow::Break(e) => Err(e),
    }
}

fn flat_extract_items(
    base_ident: &Ident,
    alias_hidden: &str,
    input_hidden: &str,
) -> Result<Vec<(String, SelectItem)>> {
    let base = Expr::CompoundIdentifier(vec![
        base_ident.clone(),
        Ident::with_quote('"', alias_hidden.to_string()),
    ]);
    let input = Expr::CompoundIdentifier(vec![
        base_ident.clone(),
        Ident::with_quote('"', input_hidden.to_string()),
    ]);
    let mut items = Vec::with_capacity(6);
    for column in flat_columns() {
        let func = flat_function(column).unwrap_or("__lh_flat_value");
        let expr = if column == "THIS" {
            make_call(func, std::slice::from_ref(&input))?
        } else {
            make_call(func, std::slice::from_ref(&base))?
        };
        items.push((
            column.to_string(),
            SelectItem::ExprWithAlias {
                expr,
                alias: Ident::with_quote('"', column.to_string()),
            },
        ));
    }
    Ok(items)
}

fn base_column_items(base_ident: &Ident, columns: &[ColumnInfo]) -> Vec<(String, SelectItem)> {
    columns
        .iter()
        .map(|column| {
            (
                column.name.clone(),
                SelectItem::UnnamedExpr(Expr::CompoundIdentifier(vec![
                    base_ident.clone(),
                    Ident::with_quote('"', column.name.clone()),
                ])),
            )
        })
        .collect()
}

fn correlated_flatten_query(
    select: &mut Select,
    order_by: &mut Option<ast::OrderBy>,
    catalog: &TypeCatalog,
    ctes: &BTreeMap<String, Vec<ColumnInfo>>,
) -> Result<()> {
    let join_this = JoinThisRefs::collect(&select.from, catalog, ctes);
    let mut flat_tables = FlattenTables::default();
    {
        let this_refs = ThisRefs {
            projection: &select.projection,
            selection: &select.selection,
            group_by: &select.group_by,
            having: &select.having,
            qualify: &select.qualify,
            order_by,
            joins: &join_this,
        };
        rewrite_from_table_functions(&mut select.from, &mut flat_tables, &this_refs)?;
    }
    if !flat_tables.aliases.is_empty() || flat_tables.unaliased {
        rewrite_flat_variant_casts(&mut select.projection, &flat_tables)?;
        rewrite_flat_variant_casts(&mut select.selection, &flat_tables)?;
        rewrite_flat_variant_casts(&mut select.having, &flat_tables)?;
        rewrite_flat_variant_casts(&mut select.qualify, &flat_tables)?;
        rewrite_flat_variant_casts(&mut select.group_by, &flat_tables)?;
        rewrite_flat_variant_casts(order_by, &flat_tables)?;
    }
    // Identify comma-separated LATERAL FLATTEN factors after the base relation.
    let mut flatten_indices = Vec::new();
    for (i, item) in select.from.iter().enumerate() {
        if let TableFactor::Function {
            lateral: true,
            name,
            ..
        } = &item.relation
            && is_flatten(name)
        {
            flatten_indices.push(i);
        } else if let TableFactor::Function { lateral: true, .. } = &item.relation {
            return Err(EngineError::unsupported(
                "Only FLATTEN is supported as a LATERAL table function",
            ));
        }
    }
    if flatten_indices.is_empty() {
        return Ok(());
    }
    if flatten_indices[0] == 0 {
        return Err(EngineError::unsupported(
            "LATERAL FLATTEN requires a preceding relation",
        ));
    }
    for (i, item) in select.from.iter().enumerate() {
        if i > 0 && !flatten_indices.contains(&i) {
            return Err(EngineError::unsupported(
                "LATERAL FLATTEN must follow the base relation with a comma",
            ));
        }
        if !item.joins.is_empty() || matches!(item.relation, TableFactor::NestedJoin { .. }) {
            return Err(EngineError::unsupported(
                "Joined LATERAL FLATTEN is not supported",
            ));
        }
    }
    let base_alias = table_name_alias(&select.from[0].relation)?;
    let base_ident = base_alias.clone();
    let base_wildcard_names: Vec<String> = table_alias(&select.from[0].relation)
        .map(|a| vec![a.name.value.clone()])
        .unwrap_or_else(|| match &select.from[0].relation {
            TableFactor::Table { name, .. } => object_name_parts(name),
            _ => Vec::new(),
        });
    let base_schema = Analyzer::new(catalog).table_factor_columns(
        &mut select.from[0].relation,
        ctes,
        &ScopeStack::default(),
    )?;
    let base_columns: Vec<ColumnInfo> = base_schema
        .into_iter()
        .flat_map(|relation| relation.columns)
        .collect();
    let matches_base = |parts: &[String]| -> bool {
        let last = parts.last().map(String::as_str).unwrap_or("");
        if parts.len() == 1 && last.eq_ignore_ascii_case(&base_ident.value) {
            return true;
        }
        let wanted = parts;
        base_wildcard_names.len() >= wanted.len()
            && base_wildcard_names[base_wildcard_names.len() - wanted.len()..]
                .iter()
                .zip(wanted)
                .all(|(a, b)| a.eq_ignore_ascii_case(b))
    };
    let mut current = TableWithJoins {
        relation: select.from[0].relation.clone(),
        joins: select.from[0].joins.clone(),
    };
    set_alias(&mut current.relation, base_ident.clone());
    let mut aliases: Vec<(String, String, String)> = Vec::new();
    let flatten_specs: Vec<_> = flatten_indices
        .iter()
        .map(|idx| match &select.from[*idx].relation {
            TableFactor::Function {
                name, args, alias, ..
            } if is_flatten(name) => {
                let input = flatten_arg_list(args)?;
                let alias = alias
                    .as_ref()
                    .map(|a| a.name.value.clone())
                    .ok_or_else(|| EngineError::unsupported("LATERAL FLATTEN requires an alias"))?;
                Ok((input, alias))
            }
            _ => Err(EngineError::unsupported(
                "Only FLATTEN is supported as a LATERAL table function",
            )),
        })
        .collect::<Result<Vec<_>>>()?;
    let this_used = {
        let this_refs = ThisRefs {
            projection: &select.projection,
            selection: &select.selection,
            group_by: &select.group_by,
            having: &select.having,
            qualify: &select.qualify,
            order_by,
            joins: &join_this,
        };
        flatten_specs
            .iter()
            .enumerate()
            .map(|(i, (_, alias))| {
                this_refs.references_this(alias, false)
                    || flatten_specs
                        .iter()
                        .enumerate()
                        .any(|(j, (input, _))| j != i && expr_references_this(input, alias, false))
            })
            .collect::<Vec<_>>()
    };
    for (n, (input, alias)) in flatten_specs.into_iter().enumerate() {
        let mut input = input;
        for (prior_alias, prior_hidden, prior_input_hidden) in &aliases {
            rewrite_flat_refs(
                &mut input,
                prior_alias,
                &base_ident,
                prior_hidden,
                prior_input_hidden,
            )?;
        }
        let hidden = format!("__shirokuma_flatten_{n}");
        let hidden_ident = Ident::with_quote('"', hidden.clone());
        let seq_hidden = format!("__shirokuma_seq_{n}");
        let seq_ident = Ident::with_quote('"', seq_hidden.clone());
        let input_hidden = format!("__shirokuma_input_{n}");
        let input_hidden_ident = Ident::with_quote('"', input_hidden.clone());
        let base_wildcard = SelectItem::QualifiedWildcard(
            SelectItemQualifiedWildcardKind::ObjectName(ObjectName(vec![
                ObjectNamePart::Identifier(base_ident.clone()),
            ])),
            WildcardAdditionalOptions::default(),
        );
        let seq_expr = parse_expr_sql("CAST(ROW_NUMBER() OVER () AS BIGINT)")?;
        let mut seq_query = parse_query_sql("SELECT 1")?;
        let SetExpr::Select(seq_select) = seq_query.body.as_mut() else {
            unreachable!()
        };
        seq_select.projection = vec![
            base_wildcard.clone(),
            SelectItem::ExprWithAlias {
                expr: input.clone(),
                alias: input_hidden_ident.clone(),
            },
            SelectItem::ExprWithAlias {
                expr: seq_expr,
                alias: seq_ident.clone(),
            },
        ];
        seq_select.from = vec![current.clone()];
        let seq_alias = TableAlias {
            explicit: false,
            name: base_ident.clone(),
            columns: Vec::new(),
            at: None,
        };
        let seq_source = TableWithJoins {
            relation: TableFactor::Derived {
                lateral: false,
                subquery: Box::new(seq_query),
                alias: Some(seq_alias),
                sample: None,
            },
            joins: Vec::new(),
        };
        let input_ref = Expr::CompoundIdentifier(vec![base_ident.clone(), input_hidden_ident]);
        let seq_ref = Expr::CompoundIdentifier(vec![base_ident.clone(), seq_ident]);
        let use_this = bool_expr(this_used[n])?;
        let rows = make_call("__lh_flatten_rows", &[input_ref, seq_ref, use_this])?;
        let unnested = make_call("UNNEST", &[rows])?;
        let mut inner = parse_query_sql("SELECT 1")?;
        let SetExpr::Select(inner_select) = inner.body.as_mut() else {
            unreachable!()
        };
        inner_select.projection = vec![
            base_wildcard,
            SelectItem::ExprWithAlias {
                expr: unnested,
                alias: hidden_ident.clone(),
            },
        ];
        inner_select.from = vec![seq_source];
        let derived_alias = TableAlias {
            explicit: false,
            name: base_ident.clone(),
            columns: Vec::new(),
            at: None,
        };
        current = TableWithJoins {
            relation: TableFactor::Derived {
                lateral: false,
                subquery: Box::new(inner),
                alias: Some(derived_alias),
                sample: None,
            },
            joins: Vec::new(),
        };
        aliases.push((alias, hidden, input_hidden));
    }
    select.from = vec![current];
    // Expand wildcards before replacing alias references: bare `*` is the
    // source columns plus the six FLATTEN columns, never internal helpers.
    let mut projection = Vec::new();
    for item in select.projection.drain(..) {
        match item {
            SelectItem::Wildcard(opts) => {
                if base_columns.is_empty() {
                    return Err(EngineError::unsupported(
                        "Cannot determine the columns of the FLATTEN input relation.",
                    ));
                }
                let mut expanded = base_column_items(&base_ident, &base_columns);
                for (_, hidden, input_hidden) in &aliases {
                    expanded.extend(flat_extract_items(&base_ident, hidden, input_hidden)?);
                }
                projection.extend(apply_wildcard_selection(expanded, &opts)?);
            }
            SelectItem::QualifiedWildcard(
                SelectItemQualifiedWildcardKind::ObjectName(name),
                opts,
            ) => {
                let parts = object_name_parts(&name);
                if let Some((_, hidden, input_hidden)) = aliases.iter().find(|(alias, _, _)| {
                    parts
                        .last()
                        .is_some_and(|part| part.eq_ignore_ascii_case(alias))
                }) {
                    let expanded = flat_extract_items(&base_ident, hidden, input_hidden)?;
                    projection.extend(apply_wildcard_selection(expanded, &opts)?);
                } else if matches_base(&parts) {
                    if base_columns.is_empty() {
                        return Err(EngineError::unsupported(
                            "Cannot determine the columns of the FLATTEN input relation.",
                        ));
                    }
                    let expanded = base_column_items(&base_ident, &base_columns);
                    projection.extend(apply_wildcard_selection(expanded, &opts)?);
                } else {
                    projection.push(SelectItem::QualifiedWildcard(
                        SelectItemQualifiedWildcardKind::ObjectName(name),
                        opts,
                    ));
                }
            }
            other => projection.push(other),
        }
    }
    if projection.is_empty() {
        return Err(EngineError::syntax(
            "SELECT list cannot be empty after FLATTEN wildcard expansion.",
        ));
    }
    select.projection = projection;
    let original: Vec<Option<(String, Ident)>> = select
        .projection
        .iter()
        .map(|item| match item {
            SelectItem::UnnamedExpr(expr) => {
                Some((expr.to_string(), unnamed_projection_alias(expr)))
            }
            _ => None,
        })
        .collect();
    // Rewrite references to each FLATTEN alias in the outer query.
    for (alias, hidden, input_hidden) in &aliases {
        rewrite_flat_refs(
            &mut select.projection,
            alias,
            &base_ident,
            hidden,
            input_hidden,
        )?;
        rewrite_flat_refs(
            &mut select.selection,
            alias,
            &base_ident,
            hidden,
            input_hidden,
        )?;
        rewrite_flat_refs(&mut select.having, alias, &base_ident, hidden, input_hidden)?;
        rewrite_flat_refs(
            &mut select.qualify,
            alias,
            &base_ident,
            hidden,
            input_hidden,
        )?;
        rewrite_flat_refs(
            &mut select.group_by,
            alias,
            &base_ident,
            hidden,
            input_hidden,
        )?;
        rewrite_flat_refs(order_by, alias, &base_ident, hidden, input_hidden)?;
    }
    for (item, original) in select.projection.iter_mut().zip(original) {
        if let Some((before, alias_name)) = original
            && let SelectItem::UnnamedExpr(expr) = item
            && expr.to_string() != before
        {
            *item = SelectItem::ExprWithAlias {
                expr: expr.clone(),
                alias: alias_name,
            };
        }
    }
    Ok(())
}

struct FlattenRewriter<'a> {
    catalog: &'a TypeCatalog,
}

impl FlattenRewriter<'_> {
    fn cte_columns(&self, query: &Query) -> Result<BTreeMap<String, Vec<ColumnInfo>>> {
        let mut ctes = BTreeMap::new();
        if let Some(with) = &query.with {
            for cte in &with.cte_tables {
                let mut nested = (*cte.query).clone();
                let mut cols = Analyzer::new(self.catalog).rewrite_query(&mut nested, &ctes)?;
                if !cte.alias.columns.is_empty() && cte.alias.columns.len() == cols.len() {
                    for (col, new_name) in cols.iter_mut().zip(&cte.alias.columns) {
                        col.name = new_name.name.value.clone();
                    }
                }
                ctes.insert(cte.alias.name.value.clone(), cols);
            }
        }
        Ok(ctes)
    }
}

impl VisitorMut for FlattenRewriter<'_> {
    type Break = EngineError;

    fn post_visit_query(&mut self, query: &mut Query) -> ControlFlow<EngineError> {
        let ctes = match self.cte_columns(query) {
            Ok(ctes) => ctes,
            Err(e) => return ControlFlow::Break(e),
        };
        let Query { body, order_by, .. } = query;
        if let SetExpr::Select(select) = body.as_mut()
            && let Err(e) = correlated_flatten_query(select, order_by, self.catalog, &ctes)
        {
            return ControlFlow::Break(e);
        }
        ControlFlow::Continue(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variant_json_preserves_numbers_and_rejects_duplicates() {
        let text = r#"{"n":9007199254740993,"d":12345678901234567890.123456789012345678901234567890,"s":"a\n\u0041"}"#;
        let out = canonicalize("VARIANT", text).unwrap();
        assert!(out.contains("9007199254740993"));
        assert!(out.contains("12345678901234567890.123456789012345678901234567890"));
        assert!(out.contains(r#""s":"a\nA""#));
        assert!(canonicalize("VARIANT", r#"{"a":1,"a":2}"#).is_err());
        assert!(canonicalize("VARIANT", r#"{"a":{"b":1,"b":2}}"#).is_err());
        assert!(canonicalize("OBJECT", "null").is_err());
        assert!(canonicalize("ARRAY", "[1,2]").is_ok());
        assert_eq!(canonicalize("VARIANT", "null").unwrap(), "null");
        assert!(canonicalize("VARIANT", "1e3").is_ok());
        assert!(canonicalize("VARIANT", ".5").is_err());
    }

    #[test]
    fn paths_are_case_sensitive_and_flatten_handles_both_shapes() {
        let text = r#"{"user":{"name":"Ada"},"items":[10,20],"Mixed":1,"mixed":2}"#;
        let get = |p: &str| variant_get(text, p);
        assert_eq!(get(r#"["user","name"]"#), Some(r#""Ada""#.into()));
        assert_eq!(get(r#"["Mixed"]"#), Some("1".into()));
        assert_eq!(get(r#"["mixed"]"#), Some("2".into()));
        assert_eq!(get(r#"["MIXED"]"#), None);
        assert_eq!(get(r#"["items",5]"#), None);
        assert_eq!(get(r#"["user","name",0]"#), None);
        let rows = flatten_rows(r#"[10,20]"#, 0, false).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].index, Some(1));
        assert_eq!(rows[1].key, None);
        assert_eq!(rows[1].value, "20");
        let rows = flatten_rows(r#"{"a":1}"#, 3, false).unwrap();
        assert_eq!(rows[0].key.as_deref(), Some("a"));
        assert_eq!(rows[0].path, "['a']");
        assert_eq!(rows[0].index, None);
        assert_eq!(rows[0].seq, 3);
        for scalar in ["1", "\"x\"", "null", "[]", "{}"] {
            assert!(flatten_rows(scalar, 0, false).unwrap().is_empty());
        }
    }

    #[test]
    fn casts_distinguish_json_null_from_sql_null() {
        assert_eq!(variant_as_varchar(r#""Ada""#), Some("Ada".into()));
        assert_eq!(variant_as_varchar("null"), None);
        assert_eq!(variant_as_bigint("10").unwrap(), Some(10));
        assert_eq!(variant_as_bigint("null").unwrap(), None);
        assert!(variant_as_bigint("\"10\"").is_err());
        assert_eq!(is_null_value("null"), Some(true));
        assert_eq!(is_null_value("0"), Some(false));
    }

    #[tokio::test]
    async fn variant_sql_spec_examples_execute() {
        use datafusion::arrow::array::{Int64Array, RecordBatch, StringArray};
        use datafusion::arrow::datatypes::{DataType, Field, Schema};
        use datafusion::datasource::MemTable;

        let ctx = SessionContext::new();
        crate::variant::register(&ctx);
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("payload", DataType::Utf8, true),
        ]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(vec![1])),
                Arc::new(StringArray::from(vec![
                    r#"{"user":{"name":"Ada"},"items":[10,20]}"#,
                ])),
            ],
        )
        .unwrap();
        ctx.register_table(
            "events",
            Arc::new(MemTable::try_new(schema, vec![vec![batch]]).unwrap()),
        )
        .unwrap();

        let run = |sql: &str| {
            let ctx = ctx.clone();
            let sql = sql.to_string();
            async move {
                let mut stmts = datafusion::sql::parser::DFParser::parse_sql_with_dialect(
                    &sql,
                    &SnowflakeDialect {},
                )
                .unwrap();
                let mut stmt = stmts.pop_front().unwrap();
                rewrite_statement(&mut stmt, &TypeCatalog::empty()).unwrap();
                let rewritten = match stmt {
                    DFStatement::Statement(s) => s.to_string(),
                    other => other.to_string(),
                };
                let batches = ctx.sql(&rewritten).await.unwrap().collect().await.unwrap();
                let out: Vec<Vec<Option<String>>> = batches
                    .iter()
                    .flat_map(|b| {
                        (0..b.num_rows()).map(|i| {
                            (0..b.num_columns())
                                .map(|c| {
                                    if b.column(c).is_null(i) {
                                        None
                                    } else if let Some(a) =
                                        b.column(c).as_any().downcast_ref::<StringArray>()
                                    {
                                        Some(a.value(i).to_string())
                                    } else if let Some(a) =
                                        b.column(c).as_any().downcast_ref::<Int64Array>()
                                    {
                                        Some(a.value(i).to_string())
                                    } else {
                                        Some("?".into())
                                    }
                                })
                                .collect()
                        })
                    })
                    .collect();
                (rewritten, out)
            }
        };

        let (sql, rows) = run(
            "SELECT payload:user.name::VARCHAR AS name, payload:items[0]::BIGINT AS first FROM events",
        )
        .await;
        assert!(sql.contains("__lh_variant_get"), "{sql}");
        assert_eq!(rows, vec![vec![Some("Ada".into()), Some("10".into())]]);

        let (sql, rows) = run(
            "SELECT e.id, f.index, f.value FROM events e, LATERAL FLATTEN(INPUT => e.payload:items) f ORDER BY f.index",
        )
        .await;
        assert!(sql.contains("__lh_flatten_rows"), "{sql}");
        assert_eq!(
            rows,
            vec![
                vec![Some("1".into()), Some("0".into()), Some("10".into())],
                vec![Some("1".into()), Some("1".into()), Some("20".into())],
            ]
        );

        let (sql, rows) = run(
            "SELECT \"F\".\"SEQ\", \"F\".\"KEY\", \"F\".\"PATH\", \"F\".\"INDEX\", \"F\".\"VALUE\", \"F\".\"THIS\" FROM TABLE(FLATTEN(INPUT => PARSE_JSON('{\"a\":1}'))) AS \"F\"",
        )
        .await;
        assert!(sql.contains("UNNEST"), "{sql}");
        assert_eq!(
            rows,
            vec![vec![
                Some("0".into()),
                Some("a".into()),
                Some("['a']".into()),
                None,
                Some("1".into()),
                Some("{\"a\":1}".into()),
            ]]
        );
        for empty in ["[]", "{}", "1", "\"x\"", "null"] {
            let sql = format!(
                "SELECT \"F\".\"VALUE\" FROM TABLE(FLATTEN(INPUT => PARSE_JSON('{empty}'))) AS \"F\""
            );
            let (_, rows) = run(&sql).await;
            assert!(rows.is_empty(), "{empty}: {rows:?}");
        }
    }

    async fn run_rewritten(ctx: &SessionContext, sql: &str) -> Vec<Vec<Option<String>>> {
        use datafusion::arrow::array::{Int64Array, StringArray};
        let mut stmts =
            datafusion::sql::parser::DFParser::parse_sql_with_dialect(sql, &SnowflakeDialect {})
                .unwrap();
        let mut stmt = stmts.pop_front().unwrap();
        rewrite_statement(&mut stmt, &TypeCatalog::empty()).unwrap();
        let rewritten = match stmt {
            DFStatement::Statement(s) => s.to_string(),
            other => other.to_string(),
        };
        let batches = ctx.sql(&rewritten).await.unwrap().collect().await.unwrap();
        batches
            .iter()
            .flat_map(|b| {
                (0..b.num_rows()).map(|i| {
                    (0..b.num_columns())
                        .map(|c| {
                            if b.column(c).is_null(i) {
                                None
                            } else if let Some(a) =
                                b.column(c).as_any().downcast_ref::<StringArray>()
                            {
                                Some(a.value(i).to_string())
                            } else if let Some(a) =
                                b.column(c).as_any().downcast_ref::<Int64Array>()
                            {
                                Some(a.value(i).to_string())
                            } else {
                                Some("?".into())
                            }
                        })
                        .collect()
                })
            })
            .collect()
    }

    #[tokio::test]
    async fn variant_parse_json_and_casts_handle_null_precision_and_errors() {
        let ctx = SessionContext::new();
        register(&ctx);
        let q = |sql: &str| {
            let ctx = ctx.clone();
            let sql = sql.to_string();
            async move {
                let mut stmts = datafusion::sql::parser::DFParser::parse_sql_with_dialect(
                    &sql,
                    &SnowflakeDialect {},
                )
                .unwrap();
                let mut stmt = stmts.pop_front().unwrap();
                rewrite_statement(&mut stmt, &TypeCatalog::empty()).map_err(|e| e.to_string())?;
                let rewritten = match stmt {
                    DFStatement::Statement(s) => s.to_string(),
                    other => other.to_string(),
                };
                ctx.sql(&rewritten)
                    .await
                    .map_err(|e| e.to_string())?
                    .collect()
                    .await
                    .map_err(|e| e.to_string())
            }
        };
        let text_hex = q("SELECT __lh_text_from_hex('6162') AS x").await.unwrap();
        let value = datafusion::arrow::compute::cast(text_hex[0].column(0), &DataType::Utf8)
            .unwrap()
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap()
            .value(0)
            .to_string();
        assert_eq!(value, "ab");
        for sql in [
            "SELECT PARSE_JSON(NULL) AS x",
            "SELECT PARSE_JSON('') AS x",
            "SELECT PARSE_JSON('   ') AS x",
            "SELECT PARSE_JSON('null') AS x",
            "SELECT PARSE_JSON('\"x\"') AS x",
            "SELECT PARSE_JSON('9007199254740993') AS x",
            "SELECT PARSE_JSON('12345678901234567890.123456789012345678901234567890') AS x",
            "SELECT PARSE_JSON('{\"big\":9007199254740993,\"dec\":12345678901234567890.123456789012345678901234567890}') AS x",
            "SELECT PARSE_JSON('{\"nil\":null,\"arr\":[10,20],\"Mixed\":1,\"mixed\":2,\"a b\":{\"c\":3},\"str\":\"a\\\\nb\"}') AS x",
        ] {
            q(sql).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
        let combined = r#"VALUES (2, PARSE_JSON(NULL)), (3, PARSE_JSON('')), (4, PARSE_JSON('   ')), (5, PARSE_JSON('null')), (6, PARSE_JSON('"x"')), (7, PARSE_JSON('9007199254740993')), (8, PARSE_JSON('12345678901234567890.123456789012345678901234567890')), (9, PARSE_JSON('{"big":9007199254740993,"dec":12345678901234567890.123456789012345678901234567890}')), (10, PARSE_JSON('{"nil":null,"arr":[10,20],"Mixed":1,"mixed":2,"a b":{"c":3},"str":"a\\nb"}'))"#;
        q(combined)
            .await
            .unwrap_or_else(|e| panic!("combined values failed: {e}"));
        let cast = q("SELECT '{\"a\":1}'::VARIANT AS v")
            .await
            .unwrap_or_else(|e| panic!("variant cast: {e}"));
        let value = datafusion::arrow::compute::cast(cast[0].column(0), &DataType::Utf8)
            .unwrap()
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap()
            .value(0)
            .to_string();
        assert_eq!(value, r#"{"a":1}"#);
        assert!(q("SELECT 'null'::OBJECT AS v").await.is_err());
        assert!(q("SELECT PARSE_JSON('[1]'):[-1] AS v").await.is_err());
        assert!(q("SELECT PARSE_JSON('{bad') AS x").await.is_err());
        assert!(
            q("SELECT PARSE_JSON('{\"a\":1,\"a\":2}') AS x")
                .await
                .is_err()
        );
        let b = q("SELECT TRY_PARSE_JSON('{bad') AS x").await.unwrap();
        assert_eq!(b[0].column(0).null_count(), 1);
    }

    #[tokio::test]
    async fn variant_masking_applies_to_paths_flatten_rows_and_this() {
        use crate::context::SecurityContext;
        use crate::policy::{
            MaskSpec, PolicyArg, ResolvedPolicies, ResolvedTable, RowAccessSpec, Scope,
            build_session,
        };
        use datafusion::arrow::array::{Int64Array, RecordBatch, StringArray};
        use datafusion::arrow::datatypes::{DataType, Field, Schema};
        use datafusion::datasource::MemTable;

        let schema = Arc::new(Schema::new(vec![
            Field::new("ID", DataType::Int64, false),
            Field::new("REGION", DataType::Utf8, false),
            Field::new("PAYLOAD", DataType::Utf8, true),
        ]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(vec![1, 2])),
                Arc::new(StringArray::from(vec!["JAPAN", "APAC"])),
                Arc::new(StringArray::from(vec![
                    r#"{"user":{"name":"Ada"},"items":[10,20]}"#,
                    r#"{"user":{"name":"Other"},"items":[30]}"#,
                ])),
            ],
        )
        .unwrap();
        let table = ResolvedTable {
            name: "DB.S.T".into(),
            provider: Arc::new(MemTable::try_new(schema, vec![vec![batch]]).unwrap()),
            policies: ResolvedPolicies {
                row_access: Some(RowAccessSpec {
                    policy: "RAP".into(),
                    body: "row_region = 'JAPAN'".into(),
                    args: vec![PolicyArg {
                        name: "row_region".into(),
                        column: "REGION".into(),
                    }],
                    visible: false,
                }),
                masks: vec![MaskSpec {
                    policy: "VM".into(),
                    column: "PAYLOAD".into(),
                    body: "CASE WHEN IS_ROLE_IN_SESSION('PII_READER') THEN val ELSE PARSE_JSON('{\"masked\":true,\"items\":[9]}') END".into(),
                    args: vec![PolicyArg {
                        name: "val".into(),
                        column: "PAYLOAD".into(),
                    }],
                    visible: false,
                }],
                mapping: vec![],
                column_types: vec![
                    ("ID".into(), "BIGINT".into()),
                    ("REGION".into(), "VARCHAR".into()),
                    ("PAYLOAD".into(), "VARIANT".into()),
                ],
            },
            origin: crate::policy::Origin::Managed,
        };
        let session = |role: &str, roles: Vec<&str>| SecurityContext {
            role: role.into(),
            roles: roles.into_iter().map(str::to_string).collect(),
            ..Default::default()
        };
        let restricted = build_session(
            session("ANALYST", vec!["ANALYST", "PUBLIC"]),
            Scope {
                tables: vec![table.clone()],
                views: vec![],
            },
        )
        .await
        .unwrap();
        let privileged = build_session(
            session("PII_READER", vec!["PII_READER", "PUBLIC"]),
            Scope {
                tables: vec![table],
                views: vec![],
            },
        )
        .await
        .unwrap();

        let rows = run_rewritten(
            &restricted,
            "SELECT \"P\".\"INDEX\", \"P\".\"VALUE\", \"P\".\"THIS\" FROM \"DB\".\"S\".\"T\" AS \"E\", LATERAL FLATTEN(INPUT => \"E\".\"PAYLOAD\":items) AS \"P\" ORDER BY \"P\".\"INDEX\"",
        )
        .await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][0].as_deref(), Some("0"));
        assert_eq!(rows[0][1].as_deref(), Some("9"));
        assert_eq!(rows[0][2].as_deref(), Some("[9]"));
        assert!(
            run_rewritten(
                &restricted,
                "SELECT \"E\".\"PAYLOAD\":user.name::VARCHAR AS \"N\" FROM \"DB\".\"S\".\"T\" AS \"E\"",
            )
            .await[0][0]
                .is_none()
        );
        let rows = run_rewritten(
            &privileged,
            "SELECT \"E\".\"PAYLOAD\":user.name::VARCHAR AS \"N\", \"E\".\"PAYLOAD\":items[0]::BIGINT AS \"I\" FROM \"DB\".\"S\".\"T\" AS \"E\"",
        )
        .await;
        assert_eq!(rows, vec![vec![Some("Ada".into()), Some("10".into())]]);
        let rows = run_rewritten(
            &privileged,
            "SELECT \"P\".\"INDEX\", \"P\".\"VALUE\" FROM \"DB\".\"S\".\"T\" AS \"E\", LATERAL FLATTEN(INPUT => \"E\".\"PAYLOAD\":items) AS \"P\" ORDER BY \"P\".\"INDEX\"",
        )
        .await;
        assert_eq!(
            rows,
            vec![
                vec![Some("0".into()), Some("10".into())],
                vec![Some("1".into()), Some("20".into())],
            ]
        );
    }

    fn column(name: &str, ty: &str) -> ColumnInfo {
        ColumnInfo {
            name: name.into(),
            logical_type: ty.into(),
        }
    }

    fn typed_catalog() -> TypeCatalog {
        let mut catalog = TypeCatalog::empty();
        catalog.tables.insert(
            "D.S.A".into(),
            vec![
                column("ID", "BIGINT"),
                column("N", "BIGINT"),
                column("V", "VARIANT"),
            ],
        );
        catalog.tables.insert(
            "D.S.B".into(),
            vec![
                column("N", "BIGINT"),
                column("V", "VARCHAR"),
                column("TXT", "VARCHAR"),
            ],
        );
        catalog
            .views
            .insert("D.S.VV".into(), vec![column("TXT", "VARCHAR")]);
        catalog
            .views
            .insert("D.S.VV2".into(), vec![column("V", "VARIANT")]);
        catalog
    }

    #[test]
    fn casts_resolve_relations_derived_tables_ctes_views_and_to_json() {
        let catalog = typed_catalog();
        let rewrite =
            |sql: &str| rewrite_sql_typed(sql, &catalog).unwrap_or_else(|e| panic!("{sql}: {e}"));

        let sql = rewrite(
            "SELECT a.\"V\"::VARCHAR AS av, b.\"V\"::VARCHAR AS bv FROM \"D\".\"S\".\"A\" AS a JOIN \"D\".\"S\".\"B\" AS b ON a.\"N\" = b.\"N\"",
        );
        assert_eq!(sql.matches("__lh_variant_cast_varchar").count(), 1, "{sql}");

        let sql = rewrite(
            "SELECT k::VARCHAR AS t FROM (SELECT \"V\":key AS k FROM \"D\".\"S\".\"A\") AS x",
        );
        assert!(sql.contains("__lh_variant_cast_varchar"), "{sql}");
        let sql =
            rewrite("SELECT k::VARCHAR AS t FROM (SELECT \"V\" AS k FROM \"D\".\"S\".\"B\") AS x");
        assert!(!sql.contains("__lh_variant_cast_varchar"), "{sql}");
        let sql =
            rewrite("SELECT s::VARCHAR AS t FROM (SELECT 'null' AS s FROM \"D\".\"S\".\"A\") AS x");
        assert!(!sql.contains("__lh_variant_cast_varchar"), "{sql}");

        let sql = rewrite(
            "WITH c AS (SELECT \"V\":key AS k FROM \"D\".\"S\".\"A\") SELECT k::VARCHAR AS t FROM c",
        );
        assert!(sql.contains("__lh_variant_cast_varchar"), "{sql}");

        let sql = rewrite("SELECT TO_JSON(\"V\")::VARCHAR AS t FROM \"D\".\"S\".\"A\"");
        assert!(!sql.contains("__lh_variant_cast_varchar"), "{sql}");
        let sql = rewrite("SELECT \"TXT\"::VARCHAR AS t FROM \"D\".\"S\".\"VV\"");
        assert!(!sql.contains("__lh_variant_cast_varchar"), "{sql}");
        let sql = rewrite("SELECT \"V\"::VARCHAR AS t FROM \"D\".\"S\".\"VV2\"");
        assert!(sql.contains("__lh_variant_cast_varchar"), "{sql}");
        let sql = rewrite("SELECT \"V\"::VARCHAR AS t FROM \"D\".\"S\".\"A\"");
        assert!(sql.contains("__lh_variant_cast_varchar"), "{sql}");
        let sql = rewrite("SELECT CAST('[1,2]' AS ARRAY) AS a");
        assert!(sql.contains("__lh_variant_cast_array"), "{sql}");

        for sql in [
            "SELECT CAST(1 AS VARIANT(1))",
            "SELECT CAST(1 AS OBJECT(1))",
        ] {
            let error = rewrite_sql_typed(sql, &catalog).unwrap_err();
            assert!(
                error.message.contains("invalid type"),
                "{sql}: {}",
                error.message
            );
        }
        assert!(rewrite_sql_typed("SELECT CAST(1 AS ARRAY(3))", &catalog).is_err());
    }

    #[test]
    fn query_columns_propagates_variant_types_through_derived_tables_and_ctes() {
        let catalog = typed_catalog();
        let columns = |sql: &str| {
            let mut stmt = crate::engine::parse_one(sql).unwrap();
            let DFStatement::Statement(s) = &mut stmt else {
                panic!("expected statement");
            };
            let ast::Statement::Query(q) = s.as_mut() else {
                panic!("expected query");
            };
            query_columns(q, &catalog).unwrap()
        };
        let cols = columns(
            "WITH c AS (SELECT \"V\" AS k, TO_JSON(\"V\") AS t FROM \"D\".\"S\".\"A\") \
             SELECT k, k AS k2, t FROM c",
        );
        assert_eq!(
            cols.iter()
                .map(|c| (c.name.as_str(), c.logical_type.as_str()))
                .collect::<Vec<_>>(),
            [("k", "VARIANT"), ("k2", "VARIANT"), ("t", "VARCHAR")]
        );
        let cols =
            columns("SELECT k FROM (SELECT \"V\"::VARCHAR AS k FROM \"D\".\"S\".\"A\") AS x");
        assert_eq!(cols.len(), 1);
        assert_eq!(cols[0].logical_type, "VARCHAR");
    }

    async fn run_catalog(
        ctx: &SessionContext,
        catalog: &TypeCatalog,
        sql: &str,
    ) -> (String, Vec<String>, Vec<Vec<Option<String>>>) {
        run_catalog_result(ctx, catalog, sql).await.unwrap()
    }

    #[tokio::test]
    async fn flatten_hides_internal_columns_and_computes_this_only_when_referenced() {
        use crate::context::SecurityContext;
        use datafusion::arrow::array::{Int64Array, RecordBatch, StringArray};
        use datafusion::arrow::datatypes::{DataType, Field, Schema as ArrowSchema};
        use datafusion::datasource::MemTable;

        let schema = Arc::new(ArrowSchema::new(vec![
            Field::new("ID", DataType::Int64, false),
            Field::new("PAYLOAD", DataType::Utf8, true),
        ]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(vec![1])),
                Arc::new(StringArray::from(vec![
                    r#"{"user":{"name":"Ada"},"items":[10,20]}"#,
                ])),
            ],
        )
        .unwrap();
        let ctx = crate::engine::base_session(&SecurityContext::default());
        crate::engine::register_provider(
            &ctx,
            "D.S.A",
            Arc::new(MemTable::try_new(schema, vec![vec![batch]]).unwrap()),
        )
        .unwrap();
        let catalog = TypeCatalog::empty();
        let catalog = {
            let mut c = catalog;
            c.tables.insert(
                "D.S.A".into(),
                vec![column("ID", "BIGINT"), column("PAYLOAD", "VARIANT")],
            );
            c
        };
        let payload = r#"{"user":{"name":"Ada"},"items":[10,20]}"#;
        let expected_star = vec![
            vec![
                Some("1".into()),
                Some(payload.into()),
                Some("0".into()),
                None,
                Some("[0]".into()),
                Some("0".into()),
                Some("10".into()),
                Some("[10,20]".into()),
            ],
            vec![
                Some("1".into()),
                Some(payload.into()),
                Some("0".into()),
                None,
                Some("[1]".into()),
                Some("1".into()),
                Some("20".into()),
                Some("[10,20]".into()),
            ],
        ];
        let query = "SELECT * FROM \"D\".\"S\".\"A\" AS \"E\", LATERAL FLATTEN(INPUT => \"E\".\"PAYLOAD\":items) AS \"F\" ORDER BY \"F\".\"INDEX\"";
        let (_, fields, rows) = run_catalog(&ctx, &catalog, query).await;
        assert_eq!(
            fields,
            [
                "ID", "PAYLOAD", "SEQ", "KEY", "PATH", "INDEX", "VALUE", "THIS"
            ]
        );
        assert_eq!(rows, expected_star);

        let (_, fields, rows) = run_catalog(
            &ctx,
            &catalog,
            "SELECT \"E\".* FROM \"D\".\"S\".\"A\" AS \"E\", LATERAL FLATTEN(INPUT => \"E\".\"PAYLOAD\":items) AS \"F\" ORDER BY \"F\".\"INDEX\"",
        )
        .await;
        assert_eq!(fields, ["ID", "PAYLOAD"]);
        assert_eq!(
            rows,
            vec![
                vec![Some("1".into()), Some(payload.into())],
                vec![Some("1".into()), Some(payload.into())],
            ]
        );
        let (_, fields, rows) = run_catalog(
            &ctx,
            &catalog,
            "SELECT \"F\".* FROM \"D\".\"S\".\"A\" AS \"E\", LATERAL FLATTEN(INPUT => \"E\".\"PAYLOAD\":items) AS \"F\" ORDER BY \"F\".\"INDEX\"",
        )
        .await;
        assert_eq!(fields, ["SEQ", "KEY", "PATH", "INDEX", "VALUE", "THIS"]);
        assert_eq!(
            rows,
            vec![
                vec![
                    Some("0".into()),
                    None,
                    Some("[0]".into()),
                    Some("0".into()),
                    Some("10".into()),
                    Some("[10,20]".into()),
                ],
                vec![
                    Some("0".into()),
                    None,
                    Some("[1]".into()),
                    Some("1".into()),
                    Some("20".into()),
                    Some("[10,20]".into()),
                ],
            ]
        );

        let (_, fields, rows) = run_catalog(
            &ctx,
            &catalog,
            "WITH c AS (SELECT \"ID\", \"PAYLOAD\" FROM \"D\".\"S\".\"A\") \
             SELECT * FROM c, LATERAL FLATTEN(INPUT => c.\"PAYLOAD\":items) AS \"F\" ORDER BY \"F\".\"INDEX\"",
        )
        .await;
        assert_eq!(
            fields,
            [
                "ID", "PAYLOAD", "SEQ", "KEY", "PATH", "INDEX", "VALUE", "THIS"
            ]
        );
        assert_eq!(rows, expected_star);
        let (_, fields, rows) = run_catalog(
            &ctx,
            &catalog,
            "SELECT * FROM (SELECT \"ID\", \"PAYLOAD\" FROM \"D\".\"S\".\"A\") AS d, \
             LATERAL FLATTEN(INPUT => d.\"PAYLOAD\":items) AS \"F\" ORDER BY \"F\".\"INDEX\"",
        )
        .await;
        assert_eq!(
            fields,
            [
                "ID", "PAYLOAD", "SEQ", "KEY", "PATH", "INDEX", "VALUE", "THIS"
            ]
        );
        assert_eq!(rows, expected_star);

        let (sql, _, _) = run_catalog(
            &ctx,
            &catalog,
            "SELECT \"F\".\"KEY\", \"F\".\"VALUE\" FROM \"D\".\"S\".\"A\" AS \"E\", LATERAL FLATTEN(INPUT => \"E\".\"PAYLOAD\":items) AS \"F\"",
        )
        .await;
        assert!(!sql.contains("__lh_flat_this"), "{sql}");
        let (sql, _, _) = run_catalog(
            &ctx,
            &catalog,
            "SELECT \"F\".\"THIS\" FROM \"D\".\"S\".\"A\" AS \"E\", LATERAL FLATTEN(INPUT => \"E\".\"PAYLOAD\":items) AS \"F\"",
        )
        .await;
        assert!(sql.contains("__lh_flat_this"), "{sql}");
    }

    #[tokio::test]
    async fn flatten_rejects_joined_base_and_preserves_normal_and_derived_joins() {
        let rows = vec![
            (1, Some(r#"{"items":[10,20]}"#)),
            (2, Some(r#"{"items":[30]}"#)),
        ];
        let (ctx, catalog) = session_with_payload_rows(rows);
        for sql in [
            r#"SELECT *
               FROM "D"."S"."T" AS "E"
               JOIN "D"."S"."T" AS "G" ON "E"."ID" = "G"."ID",
                    LATERAL FLATTEN(INPUT => "E"."PAYLOAD":items) AS "F""#,
            r#"SELECT "E"."ID", "G"."ID" AS "GID"
               FROM "D"."S"."T" AS "E"
               JOIN "D"."S"."T" AS "G" ON "E"."ID" = "G"."ID",
                    LATERAL FLATTEN(INPUT => "E"."PAYLOAD":items) AS "F""#,
            r#"SELECT *
               FROM ("D"."S"."T" AS "E"
                     JOIN "D"."S"."T" AS "G" ON "E"."ID" = "G"."ID") AS "J",
                    LATERAL FLATTEN(INPUT => "J"."PAYLOAD":items) AS "F""#,
        ] {
            let err = catalog_error(&ctx, &catalog, sql).await;
            assert!(
                err.contains("Joined LATERAL FLATTEN is not supported")
                    && err.contains("FEATURE_NOT_SUPPORTED"),
                "{sql}: {err}"
            );
        }

        let (_, fields, actual) = run_catalog_result(
            &ctx,
            &catalog,
            r#"SELECT "E"."ID", "G"."PAYLOAD"
               FROM "D"."S"."T" AS "E"
               JOIN "D"."S"."T" AS "G" ON "E"."ID" = "G"."ID"
               ORDER BY "E"."ID""#,
        )
        .await
        .unwrap();
        assert_eq!(fields, ["ID", "PAYLOAD"]);
        assert_eq!(
            actual,
            vec![
                expected_row(&[Some("1"), Some(r#"{"items":[10,20]}"#)]),
                expected_row(&[Some("2"), Some(r#"{"items":[30]}"#)]),
            ]
        );

        let (_, fields, actual) = run_catalog_result(
            &ctx,
            &catalog,
            r#"SELECT "D"."ID", "F"."INDEX" AS "INDEX", "F"."VALUE" AS "VALUE"
               FROM (SELECT "E"."ID", "E"."PAYLOAD"
                     FROM "D"."S"."T" AS "E"
                     JOIN "D"."S"."T" AS "G" ON "E"."ID" = "G"."ID") AS "D",
                    LATERAL FLATTEN(INPUT => "D"."PAYLOAD":items) AS "F"
               ORDER BY "D"."ID", "F"."INDEX""#,
        )
        .await
        .unwrap();
        assert_eq!(fields, ["ID", "INDEX", "VALUE"]);
        assert_eq!(
            actual,
            vec![
                expected_row(&[Some("1"), Some("0"), Some("10")]),
                expected_row(&[Some("1"), Some("1"), Some("20")]),
                expected_row(&[Some("2"), Some("0"), Some("30")]),
            ]
        );
    }

    fn test_binding(name: &str, columns: &[(&str, &str)]) -> EngineBinding {
        let mut binding = EngineBinding::table(name, "NS", "T");
        binding.column_types = columns
            .iter()
            .map(|(name, ty)| (name.to_string(), ty.to_string()))
            .collect();
        binding
    }

    fn test_view(name: &str, sql: &str, columns: &[(&str, &str)]) -> EngineViewBinding {
        EngineViewBinding {
            saved: None,
            metadata: None,
            name: name.into(),
            sql: sql.into(),
            secure: false,
            visible: true,
            bindings: Vec::new(),
            views: Vec::new(),
            column_types: columns
                .iter()
                .map(|(name, ty)| (name.to_string(), ty.to_string()))
                .collect(),
            row_access: None,
            row_access_mapping: Vec::new(),
        }
    }

    fn test_stream(name: &str, source: EngineBinding) -> EngineStreamBinding {
        EngineStreamBinding {
            name: name.into(),
            stream_id: "00000000000000000000000000000001".into(),
            source: Box::new(source),
            source_table_uuid: "00000000-0000-0000-0000-000000000001".into(),
            start_snapshot: None,
            end_fixed: false,
            end_snapshot: None,
            append_only: false,
            from: true,
        }
    }

    #[tokio::test]
    async fn stream_type_catalog_casts_source_columns_and_reads_metadata_types() {
        use crate::context::SecurityContext;
        use datafusion::arrow::array::{Int64Array, RecordBatch, StringArray};
        use datafusion::arrow::datatypes::{DataType, Field, Schema};
        use datafusion::datasource::MemTable;

        let source = test_binding(
            "D.S.SRC",
            &[("ID", "BIGINT"), ("P", "VARIANT"), ("TXT", "VARCHAR")],
        );
        let catalog =
            TypeCatalog::from_scope_with_streams(&[], &[], &[test_stream("D.S.S", source)]);
        let columns = catalog
            .lookup(&["D".into(), "S".into(), "S".into()])
            .unwrap();
        assert_eq!(
            columns
                .iter()
                .map(|c| (c.name.as_str(), c.logical_type.as_str()))
                .collect::<Vec<_>>(),
            [
                ("ID", "BIGINT"),
                ("P", "VARIANT"),
                ("TXT", "VARCHAR"),
                ("METADATA$ACTION", "VARCHAR"),
                ("METADATA$ISUPDATE", "BOOLEAN"),
                ("METADATA$ROW_ID", "VARCHAR"),
            ]
        );
        let sql = rewrite_sql_typed(
            "INSERT INTO \"D\".\"S\".\"DST\" SELECT \"P\"::VARCHAR FROM \"D\".\"S\".\"S\"",
            &catalog,
        )
        .unwrap();
        assert!(
            sql.contains("__lh_variant_cast_varchar"),
            "stream source cast was not typed: {sql}"
        );

        let schema = Arc::new(Schema::new(vec![
            Field::new("ID", DataType::Int64, false),
            Field::new("P", DataType::Utf8, true),
        ]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(vec![1, 2, 3])),
                Arc::new(StringArray::from(vec![
                    Some("\"abc\""),
                    Some("null"),
                    Some("123"),
                ])),
            ],
        )
        .unwrap();
        let ctx = crate::engine::base_session(&SecurityContext::default());
        crate::engine::register_provider(
            &ctx,
            "D.S.S",
            Arc::new(MemTable::try_new(schema, vec![vec![batch]]).unwrap()),
        )
        .unwrap();
        let (rewritten, _, rows) = run_catalog(
            &ctx,
            &catalog,
            "SELECT \"ID\", \"P\"::VARCHAR FROM \"D\".\"S\".\"S\" ORDER BY \"ID\"",
        )
        .await;
        assert!(
            rewritten.contains("__lh_variant_cast_varchar"),
            "{rewritten}"
        );
        assert_eq!(
            rows,
            vec![
                vec![Some("1".into()), Some("abc".into())],
                vec![Some("2".into()), None],
                vec![Some("3".into()), Some("123".into())],
            ]
        );
    }

    #[test]
    fn case_and_coalesce_common_semistructured_type_drives_casts() {
        let catalog = typed_catalog();
        let rewrite =
            |sql: &str| rewrite_sql_typed(sql, &catalog).unwrap_or_else(|e| panic!("{sql}: {e}"));

        for sql in [
            "SELECT CASE WHEN \"ID\" = 1 THEN \"V\" ELSE \"V\" END::VARCHAR FROM \"D\".\"S\".\"A\"",
            "SELECT COALESCE(\"V\", \"V\")::VARCHAR FROM \"D\".\"S\".\"A\"",
            "SELECT CASE WHEN \"ID\" = 1 THEN \"V\" ELSE NULL END::VARCHAR FROM \"D\".\"S\".\"A\"",
            "SELECT COALESCE(\"V\", NULL)::VARCHAR FROM \"D\".\"S\".\"A\"",
            "SELECT COALESCE(CASE WHEN \"ID\" = 1 THEN \"V\" ELSE NULL END, NULL)::VARCHAR FROM \"D\".\"S\".\"A\"",
        ] {
            let out = rewrite(sql);
            assert!(out.contains("__lh_variant_cast_varchar"), "{sql}: {out}");
        }
        for sql in [
            "SELECT CASE WHEN \"ID\" = 1 THEN \"V\" ELSE \"V\" END::BIGINT FROM \"D\".\"S\".\"A\"",
            "SELECT COALESCE(\"V\", NULL)::BIGINT FROM \"D\".\"S\".\"A\"",
            "SELECT CASE WHEN \"ID\" = 1 THEN COALESCE(\"V\", NULL) ELSE NULL END::BIGINT FROM \"D\".\"S\".\"A\"",
            "SELECT k::BIGINT FROM (SELECT COALESCE(\"V\", \"V\") AS k FROM \"D\".\"S\".\"A\") x",
        ] {
            let out = rewrite(sql);
            assert!(out.contains("__lh_variant_cast_bigint"), "{sql}: {out}");
        }

        // Ordinary VARCHAR and mixed VARCHAR/VARIANT branches keep ordinary casts.
        let ordinary = rewrite(
            "SELECT CASE WHEN \"N\" = 1 THEN \"V\" ELSE \"V\" END::VARCHAR, COALESCE(\"V\", \"TXT\")::VARCHAR FROM \"D\".\"S\".\"B\"",
        );
        assert!(
            !ordinary.contains("__lh_variant_cast_varchar"),
            "{ordinary}"
        );
        for sql in [
            "SELECT CASE WHEN a.\"ID\" = 1 THEN a.\"V\" ELSE b.\"V\" END::VARCHAR FROM \"D\".\"S\".\"A\" a JOIN \"D\".\"S\".\"B\" b ON a.\"N\" = b.\"N\"",
            "SELECT COALESCE(a.\"V\", b.\"V\")::VARCHAR FROM \"D\".\"S\".\"A\" a JOIN \"D\".\"S\".\"B\" b ON a.\"N\" = b.\"N\"",
        ] {
            let out = rewrite(sql);
            assert!(!out.contains("__lh_variant_cast_varchar"), "{sql}: {out}");
        }

        let mut expr = parse_expr_sql("\"VAL\"::VARCHAR <> 'abc'").unwrap();
        rewrite_expr_typed(&mut expr, &[("VAL".into(), "VARIANT".into())]).unwrap();
        assert!(expr.to_string().contains("__lh_variant_cast_varchar"));
        let mut ordinary = parse_expr_sql("\"VAL\"::VARCHAR <> 'abc'").unwrap();
        rewrite_expr_typed(&mut ordinary, &[("VAL".into(), "VARCHAR".into())]).unwrap();
        assert!(!ordinary.to_string().contains("__lh_variant_cast_varchar"));
    }

    #[tokio::test]
    async fn case_and_coalesce_variant_casts_execute_with_sql_null_branches() {
        use crate::context::SecurityContext;
        use datafusion::arrow::array::{Int64Array, RecordBatch, StringArray};
        use datafusion::arrow::datatypes::{DataType, Field, Schema};
        use datafusion::datasource::MemTable;

        let mut catalog = TypeCatalog::empty();
        catalog.tables.insert(
            "D.S.A".into(),
            vec![column("ID", "BIGINT"), column("V", "VARIANT")],
        );
        let schema = Arc::new(Schema::new(vec![
            Field::new("ID", DataType::Int64, false),
            Field::new("V", DataType::Utf8, true),
        ]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(vec![1, 2, 3, 4, 5])),
                Arc::new(StringArray::from(vec![
                    Some("\"abc\""),
                    Some("null"),
                    None,
                    Some("10"),
                    Some("\"keep\""),
                ])),
            ],
        )
        .unwrap();
        let ctx = crate::engine::base_session(&SecurityContext::default());
        crate::engine::register_provider(
            &ctx,
            "D.S.A",
            Arc::new(MemTable::try_new(schema, vec![vec![batch]]).unwrap()),
        )
        .unwrap();
        let rows = |batches: Vec<RecordBatch>| {
            batches
                .iter()
                .flat_map(|b| {
                    (0..b.num_rows()).map(|i| {
                        (0..b.num_columns())
                            .map(|c| {
                                if b.column(c).is_null(i) {
                                    None
                                } else {
                                    Some(
                                        datafusion::arrow::util::display::array_value_to_string(
                                            b.column(c),
                                            i,
                                        )
                                        .unwrap(),
                                    )
                                }
                            })
                            .collect::<Vec<_>>()
                    })
                })
                .collect::<Vec<_>>()
        };
        for expr in [
            "CASE WHEN \"ID\" = 1 THEN \"V\" ELSE \"V\" END",
            "COALESCE(\"V\", \"V\")",
            "COALESCE(CASE WHEN \"ID\" = 1 THEN \"V\" ELSE NULL END, \"V\")",
        ] {
            let mut stmt = crate::engine::parse_one(&format!(
                "SELECT \"ID\", {expr}::VARCHAR AS X FROM \"D\".\"S\".\"A\" ORDER BY \"ID\""
            ))
            .unwrap();
            rewrite_statement(&mut stmt, &catalog).unwrap();
            let DFStatement::Statement(s) = stmt else {
                panic!("expected statement");
            };
            let batches = ctx
                .sql(&s.to_string())
                .await
                .unwrap()
                .collect()
                .await
                .unwrap();
            assert_eq!(
                rows(batches),
                vec![
                    vec![Some("1".into()), Some("abc".into())],
                    vec![Some("2".into()), None],
                    vec![Some("3".into()), None],
                    vec![Some("4".into()), Some("10".into())],
                    vec![Some("5".into()), Some("keep".into())],
                ],
                "{expr}"
            );
        }
        let mut stmt = crate::engine::parse_one(
            "SELECT \"ID\", CASE WHEN \"ID\" = 4 THEN \"V\" ELSE \"V\" END::BIGINT AS X \
             FROM \"D\".\"S\".\"A\" WHERE \"ID\" IN (2, 3, 4) ORDER BY \"ID\"",
        )
        .unwrap();
        rewrite_statement(&mut stmt, &catalog).unwrap();
        let DFStatement::Statement(s) = stmt else {
            panic!("expected statement");
        };
        let batches = ctx
            .sql(&s.to_string())
            .await
            .unwrap()
            .collect()
            .await
            .unwrap();
        assert_eq!(
            rows(batches),
            vec![
                vec![Some("2".into()), None],
                vec![Some("3".into()), None],
                vec![Some("4".into()), Some("10".into())],
            ]
        );
    }

    #[test]
    fn query_columns_and_view_outputs_keep_common_semistructured_type() {
        let catalog = typed_catalog();
        let columns = |sql: &str| {
            let mut stmt = crate::engine::parse_one(sql).unwrap();
            let DFStatement::Statement(s) = &mut stmt else {
                panic!("expected statement");
            };
            let ast::Statement::Query(q) = s.as_mut() else {
                panic!("expected query");
            };
            query_columns(q, &catalog).unwrap()
        };
        let cols = columns(
            "SELECT CASE WHEN \"V\" IS NULL THEN \"V\" ELSE NULL END AS c, \
             COALESCE(\"V\", \"V\") AS k FROM \"D\".\"S\".\"A\"",
        );
        assert_eq!(
            cols.iter()
                .map(|c| (c.name.as_str(), c.logical_type.as_str()))
                .collect::<Vec<_>>(),
            [("c", "VARIANT"), ("k", "VARIANT")]
        );
        let cols = columns(
            "SELECT CASE WHEN a.\"ID\" = 1 THEN a.\"V\" ELSE b.\"V\" END AS mixed \
             FROM \"D\".\"S\".\"A\" a JOIN \"D\".\"S\".\"B\" b ON a.\"N\" = b.\"N\"",
        );
        assert_eq!(
            cols.iter()
                .map(|c| (c.name.as_str(), c.logical_type.as_str()))
                .collect::<Vec<_>>(),
            [("mixed", "UNKNOWN")]
        );

        let base = test_binding(
            "D.S.A",
            &[("ID", "BIGINT"), ("N", "BIGINT"), ("V", "VARIANT")],
        );
        let view = test_view(
            "D.S.VC",
            "SELECT \"ID\", CASE WHEN \"ID\" = 1 THEN \"V\" ELSE NULL END AS \"C\", \
             COALESCE(\"V\", \"V\") AS \"K\" FROM \"D\".\"S\".\"A\"",
            &[("ID", "BIGINT"), ("C", "UNKNOWN"), ("K", "UNKNOWN")],
        );
        let view_catalog = TypeCatalog::from_scope(&[base], &[view]);
        let view_cols = view_catalog
            .lookup(&["D".into(), "S".into(), "VC".into()])
            .unwrap();
        assert_eq!(
            view_cols
                .iter()
                .map(|c| (c.name.as_str(), c.logical_type.as_str()))
                .collect::<Vec<_>>(),
            [("ID", "BIGINT"), ("C", "VARIANT"), ("K", "VARIANT")]
        );
        let sql = rewrite_sql_typed(
            "SELECT \"C\"::VARCHAR, \"K\"::VARCHAR FROM \"D\".\"S\".\"VC\"",
            &view_catalog,
        )
        .unwrap();
        assert_eq!(sql.matches("__lh_variant_cast_varchar").count(), 2, "{sql}");
    }

    fn expected_row(cells: &[Option<&str>]) -> Vec<Option<String>> {
        cells.iter().map(|c| c.map(str::to_string)).collect()
    }

    fn session_with_payload_rows(rows: Vec<(i64, Option<&str>)>) -> (SessionContext, TypeCatalog) {
        use crate::context::SecurityContext;
        use datafusion::arrow::array::RecordBatch;
        use datafusion::arrow::datatypes::{DataType, Field, Schema as ArrowSchema};
        use datafusion::datasource::MemTable;

        let schema = Arc::new(ArrowSchema::new(vec![
            Field::new("ID", DataType::Int64, false),
            Field::new("PAYLOAD", DataType::Utf8, true),
        ]));
        let ids: Vec<i64> = rows.iter().map(|(id, _)| *id).collect();
        let payloads: Vec<Option<&str>> = rows.iter().map(|(_, payload)| *payload).collect();
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(ids)),
                Arc::new(StringArray::from(payloads)),
            ],
        )
        .unwrap();
        let ctx = crate::engine::base_session(&SecurityContext::default());
        crate::engine::register_provider(
            &ctx,
            "D.S.T",
            Arc::new(MemTable::try_new(schema, vec![vec![batch]]).unwrap()),
        )
        .unwrap();
        let mut catalog = TypeCatalog::empty();
        catalog.tables.insert(
            "D.S.T".into(),
            vec![column("ID", "BIGINT"), column("PAYLOAD", "VARIANT")],
        );
        (ctx, catalog)
    }

    fn session_with_to_json_fixture() -> (SessionContext, TypeCatalog) {
        use crate::context::SecurityContext;
        use datafusion::arrow::array::RecordBatch;
        use datafusion::arrow::datatypes::{DataType, Field, Schema as ArrowSchema};
        use datafusion::datasource::MemTable;

        let schema = Arc::new(ArrowSchema::new(vec![
            Field::new("ID", DataType::Int64, false),
            Field::new("V", DataType::Utf8, true),
            Field::new("TXT", DataType::Utf8, true),
            Field::new("N", DataType::Int64, true),
            Field::new("B", DataType::Boolean, true),
        ]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(vec![1, 2])),
                Arc::new(StringArray::from(vec![Some("null"), Some(r#"{"a":1}"#)])),
                Arc::new(StringArray::from(vec![Some("null"), Some(r#"{"a":1}"#)])),
                Arc::new(Int64Array::from(vec![Some(7), None])),
                Arc::new(BooleanArray::from(vec![Some(true), None])),
            ],
        )
        .unwrap();
        let ctx = crate::engine::base_session(&SecurityContext::default());
        crate::engine::register_provider(
            &ctx,
            "D.S.J",
            Arc::new(MemTable::try_new(schema, vec![vec![batch]]).unwrap()),
        )
        .unwrap();
        let mut catalog = TypeCatalog::empty();
        catalog.tables.insert(
            "D.S.J".into(),
            vec![
                column("ID", "BIGINT"),
                column("V", "VARIANT"),
                column("TXT", "VARCHAR"),
                column("N", "BIGINT"),
                column("B", "BOOLEAN"),
            ],
        );
        (ctx, catalog)
    }

    async fn run_catalog_result(
        ctx: &SessionContext,
        catalog: &TypeCatalog,
        sql: &str,
    ) -> std::result::Result<(String, Vec<String>, Vec<Vec<Option<String>>>), String> {
        use datafusion::arrow::array::{Int64Array, StringArray};

        let mut stmts =
            datafusion::sql::parser::DFParser::parse_sql_with_dialect(sql, &SnowflakeDialect {})
                .map_err(|e| e.to_string())?;
        let mut stmt = stmts.pop_front().ok_or_else(|| "empty SQL".to_string())?;
        rewrite_statement(&mut stmt, catalog).map_err(|e| e.to_string())?;
        let rewritten = match stmt {
            DFStatement::Statement(s) => s.to_string(),
            other => other.to_string(),
        };
        let batches = ctx
            .sql(&rewritten)
            .await
            .map_err(|e| e.to_string())?
            .collect()
            .await
            .map_err(|e| e.to_string())?;
        let fields = batches
            .first()
            .map(|batch| {
                batch
                    .schema()
                    .fields()
                    .iter()
                    .map(|field| field.name().clone())
                    .collect()
            })
            .unwrap_or_default();
        let rows = batches
            .iter()
            .flat_map(|batch| {
                (0..batch.num_rows()).map(|i| {
                    (0..batch.num_columns())
                        .map(|c| {
                            if batch.column(c).is_null(i) {
                                None
                            } else if let Some(a) =
                                batch.column(c).as_any().downcast_ref::<StringArray>()
                            {
                                Some(a.value(i).to_string())
                            } else if let Some(a) =
                                batch.column(c).as_any().downcast_ref::<Int64Array>()
                            {
                                Some(a.value(i).to_string())
                            } else {
                                Some(
                                    datafusion::arrow::util::display::array_value_to_string(
                                        batch.column(c),
                                        i,
                                    )
                                    .unwrap(),
                                )
                            }
                        })
                        .collect()
                })
            })
            .collect();
        Ok((rewritten, fields, rows))
    }

    async fn catalog_error(ctx: &SessionContext, catalog: &TypeCatalog, sql: &str) -> String {
        match run_catalog_result(ctx, catalog, sql).await {
            Ok((_, _, rows)) => panic!("query should fail: {sql} -> {rows:?}"),
            Err(err) => err,
        }
    }

    #[tokio::test]
    async fn try_cast_semi_structured_conversions_are_per_row_and_strict_casts_fail() {
        let rows = vec![
            (1, Some("10")),
            (2, Some("9223372036854775808")),
            (3, Some(r#""abc""#)),
            (4, Some("null")),
            (5, Some("[1,2]")),
            (6, Some(r#"{"a":1}"#)),
            (7, None),
        ];
        let (ctx, catalog) = session_with_payload_rows(rows);
        let (_, fields, actual) = run_catalog_result(
            &ctx,
            &catalog,
            r#"SELECT "ID",
                      TRY_CAST("PAYLOAD" AS BIGINT) AS "N",
                      TRY_CAST("PAYLOAD" AS OBJECT) AS "O",
                      TRY_CAST("PAYLOAD" AS ARRAY) AS "A"
               FROM "D"."S"."T" ORDER BY "ID""#,
        )
        .await
        .unwrap();
        assert_eq!(fields, ["ID", "N", "O", "A"]);
        assert_eq!(
            actual,
            vec![
                expected_row(&[Some("1"), Some("10"), None, None]),
                expected_row(&[Some("2"), None, None, None]),
                expected_row(&[Some("3"), None, None, None]),
                expected_row(&[Some("4"), None, None, None]),
                expected_row(&[Some("5"), None, None, Some("[1,2]")]),
                expected_row(&[Some("6"), None, Some(r#"{"a":1}"#), None]),
                expected_row(&[Some("7"), None, None, None]),
            ]
        );

        let (_, fields, actual) = run_catalog_result(
            &ctx,
            &catalog,
            r#"SELECT TRY_CAST(PARSE_JSON('9223372036854775808') AS BIGINT) AS "N",
                      TRY_CAST(PARSE_JSON('[1,2]') AS OBJECT) AS "O",
                      TRY_CAST(PARSE_JSON('[1,2]') AS ARRAY) AS "A",
                      TRY_CAST('{bad' AS VARIANT) AS "V""#,
        )
        .await
        .unwrap();
        assert_eq!(fields, ["N", "O", "A", "V"]);
        assert_eq!(
            actual,
            vec![expected_row(&[None, None, Some("[1,2]"), None])]
        );

        for sql in [
            r#"SELECT CAST("PAYLOAD" AS BIGINT) AS "N" FROM "D"."S"."T""#,
            r#"SELECT "PAYLOAD"::BIGINT AS "N" FROM "D"."S"."T""#,
            r#"SELECT CAST(PARSE_JSON('9223372036854775808') AS BIGINT) AS "N""#,
            r#"SELECT PARSE_JSON('9223372036854775808')::BIGINT AS "N""#,
            r#"SELECT CAST(PARSE_JSON('[1,2]') AS OBJECT) AS "O""#,
            r#"SELECT CAST('{bad' AS VARIANT) AS "V""#,
        ] {
            let err = catalog_error(&ctx, &catalog, sql).await;
            assert!(err.contains("Invalid JSON value"), "{sql}: {err}");
        }

        // Errors raised while evaluating the input expression are not swallowed.
        for sql in [
            r#"SELECT TRY_CAST(PARSE_JSON('{bad') AS BIGINT) AS "N""#,
            r#"SELECT TRY_CAST(PARSE_JSON('{bad') AS OBJECT) AS "O""#,
            r#"SELECT TRY_CAST(PARSE_JSON('{"a":1}') AS OBJECT(1)) AS "O""#,
        ] {
            let err = catalog_error(&ctx, &catalog, sql).await;
            assert!(
                err.contains("Invalid JSON value") || err.contains("invalid type"),
                "{sql}: {err}"
            );
        }
    }

    #[tokio::test]
    async fn try_cast_preserves_paths_and_flatten_casts() {
        let rows = vec![
            (
                1,
                Some(r#"{"big":10,"items":[10,9223372036854775808,"x"],"obj":{"a":1}}"#),
            ),
            (
                2,
                Some(r#"{"big":9223372036854775808,"items":[20],"obj":[1]}"#),
            ),
            (3, Some(r#"{"big":"nope","items":[],"obj":null}"#)),
            (4, Some(r#"{"big":null,"items":[30],"obj":{}}"#)),
        ];
        let (ctx, catalog) = session_with_payload_rows(rows);
        let (_, fields, actual) = run_catalog_result(
            &ctx,
            &catalog,
            r#"SELECT "ID",
                      TRY_CAST("PAYLOAD":big AS BIGINT) AS "B",
                      TRY_CAST("PAYLOAD":obj AS OBJECT) AS "O",
                      TRY_CAST("PAYLOAD":items AS ARRAY) AS "A"
               FROM "D"."S"."T" ORDER BY "ID""#,
        )
        .await
        .unwrap();
        assert_eq!(fields, ["ID", "B", "O", "A"]);
        assert_eq!(
            actual,
            vec![
                expected_row(&[
                    Some("1"),
                    Some("10"),
                    Some(r#"{"a":1}"#),
                    Some(r#"[10,9223372036854775808,"x"]"#)
                ]),
                expected_row(&[Some("2"), None, None, Some("[20]")]),
                expected_row(&[Some("3"), None, None, Some("[]")]),
                expected_row(&[Some("4"), None, Some("{}"), Some("[30]")]),
            ]
        );

        let (_, fields, actual) = run_catalog_result(
            &ctx,
            &catalog,
            r#"SELECT "E"."ID" AS "ID",
                      "F"."INDEX" AS "INDEX",
                      TRY_CAST("F"."VALUE" AS BIGINT) AS "N"
               FROM "D"."S"."T" AS "E",
                    LATERAL FLATTEN(INPUT => "E"."PAYLOAD":items) AS "F"
               ORDER BY "E"."ID", "F"."INDEX""#,
        )
        .await
        .unwrap();
        assert_eq!(fields, ["ID", "INDEX", "N"]);
        assert_eq!(
            actual,
            vec![
                expected_row(&[Some("1"), Some("0"), Some("10")]),
                expected_row(&[Some("1"), Some("1"), None]),
                expected_row(&[Some("1"), Some("2"), None]),
                expected_row(&[Some("2"), Some("0"), Some("20")]),
                expected_row(&[Some("4"), Some("0"), Some("30")]),
            ]
        );

        for sql in [
            r#"SELECT CAST("PAYLOAD":big AS BIGINT) AS "B" FROM "D"."S"."T""#,
            r#"SELECT "F"."VALUE"::BIGINT AS "N"
               FROM "D"."S"."T" AS "E",
                    LATERAL FLATTEN(INPUT => "E"."PAYLOAD":items) AS "F""#,
        ] {
            let err = catalog_error(&ctx, &catalog, sql).await;
            assert!(err.contains("Invalid JSON value"), "{sql}: {err}");
        }
    }

    #[tokio::test]
    async fn flatten_wildcards_apply_exclude_and_rename_and_reject_other_modifiers() {
        let (ctx, catalog) = session_with_payload_rows(vec![(1, Some(r#"{"items":[10,20]}"#))]);
        let (_, fields, actual) = run_catalog_result(
            &ctx,
            &catalog,
            r#"SELECT * FROM "D"."S"."T" AS "E",
                      LATERAL FLATTEN(INPUT => "E"."PAYLOAD":items) AS "F"
               ORDER BY "F"."INDEX""#,
        )
        .await
        .unwrap();
        assert_eq!(
            fields,
            [
                "ID", "PAYLOAD", "SEQ", "KEY", "PATH", "INDEX", "VALUE", "THIS"
            ]
        );
        assert_eq!(
            actual,
            vec![
                expected_row(&[
                    Some("1"),
                    Some(r#"{"items":[10,20]}"#),
                    Some("0"),
                    None,
                    Some("[0]"),
                    Some("0"),
                    Some("10"),
                    Some("[10,20]"),
                ]),
                expected_row(&[
                    Some("1"),
                    Some(r#"{"items":[10,20]}"#),
                    Some("0"),
                    None,
                    Some("[1]"),
                    Some("1"),
                    Some("20"),
                    Some("[10,20]"),
                ]),
            ]
        );

        let (_, fields, actual) = run_catalog_result(
            &ctx,
            &catalog,
            r#"SELECT * EXCLUDE ("KEY", "PATH", "THIS")
               FROM "D"."S"."T" AS "E",
                    LATERAL FLATTEN(INPUT => "E"."PAYLOAD":items) AS "F"
               ORDER BY "F"."INDEX""#,
        )
        .await
        .unwrap();
        assert_eq!(fields, ["ID", "PAYLOAD", "SEQ", "INDEX", "VALUE"]);
        assert_eq!(
            actual,
            vec![
                expected_row(&[
                    Some("1"),
                    Some(r#"{"items":[10,20]}"#),
                    Some("0"),
                    Some("0"),
                    Some("10")
                ]),
                expected_row(&[
                    Some("1"),
                    Some(r#"{"items":[10,20]}"#),
                    Some("0"),
                    Some("1"),
                    Some("20")
                ]),
            ]
        );

        let (_, fields, actual) = run_catalog_result(
            &ctx,
            &catalog,
            r#"SELECT "E".* EXCLUDE "PAYLOAD"
               FROM "D"."S"."T" AS "E",
                    LATERAL FLATTEN(INPUT => "E"."PAYLOAD":items) AS "F"
               ORDER BY "F"."INDEX""#,
        )
        .await
        .unwrap();
        assert_eq!(fields, ["ID"]);
        assert_eq!(
            actual,
            vec![expected_row(&[Some("1")]), expected_row(&[Some("1")])]
        );

        let (_, fields, actual) = run_catalog_result(
            &ctx,
            &catalog,
            r#"SELECT "F".* EXCLUDE ("SEQ", "KEY", "PATH", "THIS")
               FROM "D"."S"."T" AS "E",
                    LATERAL FLATTEN(INPUT => "E"."PAYLOAD":items) AS "F"
               ORDER BY "F"."INDEX""#,
        )
        .await
        .unwrap();
        assert_eq!(fields, ["INDEX", "VALUE"]);
        assert_eq!(
            actual,
            vec![
                expected_row(&[Some("0"), Some("10")]),
                expected_row(&[Some("1"), Some("20")]),
            ]
        );

        let (_, fields, actual) = run_catalog_result(
            &ctx,
            &catalog,
            r#"SELECT "F".* EXCLUDE ("SEQ", "KEY", "PATH", "INDEX", "THIS")
                              RENAME ("VALUE" AS "V")
               FROM "D"."S"."T" AS "E",
                    LATERAL FLATTEN(INPUT => "E"."PAYLOAD":items) AS "F"
               ORDER BY "F"."INDEX""#,
        )
        .await
        .unwrap();
        assert_eq!(fields, ["V"]);
        assert_eq!(
            actual,
            vec![expected_row(&[Some("10")]), expected_row(&[Some("20")]),]
        );

        let (_, fields, actual) = run_catalog_result(
            &ctx,
            &catalog,
            r#"SELECT "E".* RENAME ("ID" AS "IDENT")
               FROM "D"."S"."T" AS "E",
                    LATERAL FLATTEN(INPUT => "E"."PAYLOAD":items) AS "F"
               ORDER BY "F"."INDEX""#,
        )
        .await
        .unwrap();
        assert_eq!(fields, ["IDENT", "PAYLOAD"]);
        assert_eq!(
            actual,
            vec![
                expected_row(&[Some("1"), Some(r#"{"items":[10,20]}"#)]),
                expected_row(&[Some("1"), Some(r#"{"items":[10,20]}"#)]),
            ]
        );

        for sql in [
            r#"SELECT * REPLACE (99 AS "ID")
               FROM "D"."S"."T" AS "E",
                    LATERAL FLATTEN(INPUT => "E"."PAYLOAD":items) AS "F""#,
            r#"SELECT "E".* REPLACE (99 AS "ID")
               FROM "D"."S"."T" AS "E",
                    LATERAL FLATTEN(INPUT => "E"."PAYLOAD":items) AS "F""#,
            r#"SELECT "F".* REPLACE (99 AS "VALUE")
               FROM "D"."S"."T" AS "E",
                    LATERAL FLATTEN(INPUT => "E"."PAYLOAD":items) AS "F""#,
            r#"SELECT * ILIKE 'ID%'
               FROM "D"."S"."T" AS "E",
                    LATERAL FLATTEN(INPUT => "E"."PAYLOAD":items) AS "F""#,
        ] {
            let err = catalog_error(&ctx, &catalog, sql).await;
            assert!(
                err.contains("not supported") || err.contains("FEATURE_NOT_SUPPORTED"),
                "{sql}: {err}"
            );
        }

        let (_, fields, actual) = run_catalog_result(
            &ctx,
            &catalog,
            r#"SELECT * REPLACE (99 AS "ID") FROM "D"."S"."T""#,
        )
        .await
        .unwrap();
        assert_eq!(fields, ["ID", "PAYLOAD"]);
        assert_eq!(
            actual,
            vec![expected_row(&[Some("99"), Some(r#"{"items":[10,20]}"#)])]
        );

        for (sql, target) in [
            (
                r#"SELECT "F".* EXCLUDE "MISSING"
                   FROM "D"."S"."T" AS "E",
                        LATERAL FLATTEN(INPUT => "E"."PAYLOAD":items) AS "F""#,
                "MISSING",
            ),
            (
                r#"SELECT "E".* EXCLUDE "KEY"
                   FROM "D"."S"."T" AS "E",
                        LATERAL FLATTEN(INPUT => "E"."PAYLOAD":items) AS "F""#,
                "KEY",
            ),
            (
                r#"SELECT "F".* RENAME ("MISSING" AS "X")
                   FROM "D"."S"."T" AS "E",
                        LATERAL FLATTEN(INPUT => "E"."PAYLOAD":items) AS "F""#,
                "MISSING",
            ),
        ] {
            let err = catalog_error(&ctx, &catalog, sql).await;
            assert!(
                err.contains("not found") && err.contains(target),
                "{sql}: {err}"
            );
        }

        let err = catalog_error(
            &ctx,
            &catalog,
            r#"SELECT * EXCLUDE ("E"."ID")
               FROM "D"."S"."T" AS "E",
                    LATERAL FLATTEN(INPUT => "E"."PAYLOAD":items) AS "F""#,
        )
        .await;
        assert!(err.contains("Qualified EXCLUDE"), "{err}");

        let err = catalog_error(
            &ctx,
            &catalog,
            r#"SELECT "F".* EXCLUDE ("SEQ", "KEY", "PATH", "INDEX", "VALUE", "THIS")
               FROM "D"."S"."T" AS "E",
                    LATERAL FLATTEN(INPUT => "E"."PAYLOAD":items) AS "F""#,
        )
        .await;
        assert!(err.contains("empty"), "{err}");

        let sql = rewrite_sql_typed(
            r#"SELECT "X".* EXCLUDE ("ID") REPLACE (1 AS "ID")
               FROM "D"."S"."A" AS "E",
                    LATERAL FLATTEN(INPUT => "E"."V":items) AS "F""#,
            &typed_catalog(),
        )
        .unwrap();
        assert!(sql.contains("EXCLUDE"), "{sql}");
        assert!(sql.contains("REPLACE"), "{sql}");
        assert!(sql.contains(r#""X".*"#), "{sql}");
    }

    #[tokio::test]
    async fn to_json_uses_logical_types_and_keeps_nested_layers() {
        let (ctx, catalog) = session_with_to_json_fixture();
        let js = |s: &str| Some(serde_json::to_string(s).unwrap());

        let (_, fields, actual) = run_catalog_result(
            &ctx,
            &catalog,
            r#"SELECT TO_JSON('null') AS "A",
                      TO_JSON('123') AS "B",
                      TO_JSON('true') AS "C",
                      TO_JSON('[1]') AS "D",
                      TO_JSON('"abc"') AS "E",
                      TO_JSON(123) AS "F",
                      TO_JSON(1.5) AS "I",
                      TO_JSON(TRUE) AS "G",
                      TO_JSON(NULL) AS "H"
               FROM "D"."S"."J" WHERE "ID" = 1"#,
        )
        .await
        .unwrap();
        assert_eq!(fields, ["A", "B", "C", "D", "E", "F", "I", "G", "H"]);
        assert_eq!(
            actual,
            vec![vec![
                js("null"),
                js("123"),
                js("true"),
                js("[1]"),
                js("\"abc\""),
                Some("123".into()),
                Some("1.5".into()),
                Some("true".into()),
                None,
            ]]
        );

        let (_, fields, actual) = run_catalog_result(
            &ctx,
            &catalog,
            r#"SELECT "ID", TO_JSON("V") AS "JV", TO_JSON("TXT") AS "JT",
                      TO_JSON("N") AS "JN", TO_JSON("B") AS "JB"
               FROM "D"."S"."J" ORDER BY "ID""#,
        )
        .await
        .unwrap();
        assert_eq!(fields, ["ID", "JV", "JT", "JN", "JB"]);
        assert_eq!(
            actual,
            vec![
                vec![
                    Some("1".into()),
                    Some("null".into()),
                    js("null"),
                    Some("7".into()),
                    Some("true".into()),
                ],
                vec![
                    Some("2".into()),
                    Some(r#"{"a":1}"#.into()),
                    js(r#"{"a":1}"#),
                    None,
                    None,
                ],
            ]
        );

        let (_, fields, actual) = run_catalog_result(
            &ctx,
            &catalog,
            r#"SELECT TO_JSON(PARSE_JSON('null')) AS "P1",
                      TO_JSON(PARSE_JSON('{"a":1}')) AS "P2",
                      TO_JSON(PARSE_JSON('"abc"')) AS "P3",
                      TO_JSON(CAST(NULL AS VARIANT)) AS "P4",
                      TO_JSON(PARSE_JSON('{"a":"x"}'):a) AS "PATH",
                      TO_JSON(TO_JSON(PARSE_JSON('null'))) AS "NEST1",
                      TO_JSON(TO_JSON(PARSE_JSON('{"a":1}'))) AS "NEST2",
                      TO_JSON(TO_JSON('null')) AS "NEST3"
               FROM "D"."S"."J" WHERE "ID" = 1"#,
        )
        .await
        .unwrap();
        assert_eq!(
            fields,
            ["P1", "P2", "P3", "P4", "PATH", "NEST1", "NEST2", "NEST3"]
        );
        assert_eq!(
            actual,
            vec![vec![
                Some("null".into()),
                Some(r#"{"a":1}"#.into()),
                js("abc"),
                None,
                js("x"),
                js("null"),
                js(r#"{"a":1}"#),
                js("\"null\""),
            ]]
        );

        let (_, fields, actual) = run_catalog_result(
            &ctx,
            &catalog,
            r#"SELECT "F"."INDEX" AS "I", TO_JSON("F"."VALUE") AS "J"
               FROM TABLE(FLATTEN(INPUT => PARSE_JSON('["x",1,null]'))) AS "F"
               ORDER BY "F"."INDEX""#,
        )
        .await
        .unwrap();
        assert_eq!(fields, ["I", "J"]);
        assert_eq!(
            actual,
            vec![
                vec![Some("0".into()), js("x")],
                vec![Some("1".into()), Some("1".into())],
                vec![Some("2".into()), Some("null".into())],
            ]
        );

        let mut variant_expr = parse_expr_sql("TO_JSON(\"VAL\")").unwrap();
        rewrite_expr_typed(&mut variant_expr, &[("VAL".into(), "VARIANT".into())]).unwrap();
        assert!(
            variant_expr.to_string().contains("__lh_variant_to_json"),
            "{variant_expr}"
        );
        let mut varchar_expr = parse_expr_sql("TO_JSON(\"VAL\")").unwrap();
        rewrite_expr_typed(&mut varchar_expr, &[("VAL".into(), "VARCHAR".into())]).unwrap();
        assert!(
            !varchar_expr.to_string().contains("__lh_variant_to_json"),
            "{varchar_expr}"
        );
    }

    #[tokio::test]
    async fn type_preserving_aggregates_and_windows_keep_variant_logical_type() {
        let (ctx, catalog) =
            session_with_payload_rows(vec![(1, Some(r#""abc""#)), (2, Some(r#""xyz""#))]);
        let (_, fields, actual) = run_catalog_result(
            &ctx,
            &catalog,
            r#"SELECT MIN(PARSE_JSON('"abc"'))::VARCHAR AS "MIN_TEXT""#,
        )
        .await
        .unwrap();
        assert_eq!(fields, ["MIN_TEXT"]);
        assert_eq!(actual, vec![expected_row(&[Some("abc")])]);

        let (_, fields, actual) = run_catalog_result(
            &ctx,
            &catalog,
            r#"SELECT MIN(PARSE_JSON('"abc"'))::VARCHAR AS "MIN_TEXT",
                      TO_JSON(MAX("PAYLOAD")) AS "MAX_JSON",
                      MIN("PAYLOAD")::VARCHAR AS "COL_MIN",
                      MIN('"abc"')::VARCHAR AS "PLAIN_MIN",
                      TO_JSON(MAX('"abc"')) AS "PLAIN_JSON"
               FROM "D"."S"."T""#,
        )
        .await
        .unwrap();
        assert_eq!(
            fields,
            ["MIN_TEXT", "MAX_JSON", "COL_MIN", "PLAIN_MIN", "PLAIN_JSON"]
        );
        assert_eq!(
            actual,
            vec![vec![
                Some("abc".into()),
                Some(r#""xyz""#.into()),
                Some("abc".into()),
                Some(r#""abc""#.into()),
                Some(serde_json::to_string(r#""abc""#).unwrap()),
            ]]
        );

        let (_, fields, actual) = run_catalog_result(
            &ctx,
            &catalog,
            r#"SELECT "ID",
                      TO_JSON(FIRST_VALUE("PAYLOAD") OVER (ORDER BY "ID")) AS "FIRST_JSON",
                      CAST(FIRST_VALUE("PAYLOAD") OVER (ORDER BY "ID") AS VARCHAR) AS "FIRST_TEXT",
                      TO_JSON(LAST_VALUE("PAYLOAD") OVER (
                          ORDER BY "ID"
                          ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING
                      )) AS "LAST_JSON"
               FROM "D"."S"."T" ORDER BY "ID""#,
        )
        .await
        .unwrap();
        assert_eq!(fields, ["ID", "FIRST_JSON", "FIRST_TEXT", "LAST_JSON"]);
        assert_eq!(
            actual,
            vec![
                vec![
                    Some("1".into()),
                    Some(r#""abc""#.into()),
                    Some("abc".into()),
                    Some(r#""xyz""#.into()),
                ],
                vec![
                    Some("2".into()),
                    Some(r#""abc""#.into()),
                    Some("abc".into()),
                    Some(r#""xyz""#.into()),
                ],
            ]
        );

        let sql = rewrite_sql_typed(
            r#"SELECT CAST(FIRST_VALUE("PAYLOAD") IGNORE NULLS OVER (ORDER BY "ID") AS VARCHAR) AS "A",
                      TO_JSON(LAST_VALUE("PAYLOAD") OVER (ORDER BY "ID")) AS "B",
                      CAST(NTH_VALUE("PAYLOAD", 1) OVER (ORDER BY "ID") AS VARCHAR) AS "C",
                      CAST(LAG("PAYLOAD") OVER (ORDER BY "ID") AS VARCHAR) AS "D",
                      CAST(LEAD("PAYLOAD", 1, NULL) OVER (ORDER BY "ID") AS VARCHAR) AS "E",
                      CAST(FIRST_VALUE('"abc"') IGNORE NULLS OVER () AS VARCHAR) AS "PLAIN"
               FROM "D"."S"."T""#,
            &catalog,
        )
        .unwrap();
        assert_eq!(sql.matches("__lh_variant_cast_varchar").count(), 4, "{sql}");
        assert_eq!(sql.matches("__lh_variant_to_json").count(), 1, "{sql}");
    }

    #[test]
    fn lag_lead_default_types_merge_only_for_ai_inference() {
        let catalog = typed_catalog();
        let column_types = |sql: &str, ai: bool| {
            let mut stmt = crate::engine::parse_one(sql).unwrap();
            let DFStatement::Statement(s) = &mut stmt else {
                panic!("expected statement");
            };
            let ast::Statement::Query(query) = s.as_mut() else {
                panic!("expected query");
            };
            let cols = if ai {
                query_columns_for_ai(query, &catalog).unwrap()
            } else {
                query_columns(query, &catalog).unwrap()
            };
            cols.into_iter().map(|c| c.logical_type).collect::<Vec<_>>()
        };

        for func in ["LAG", "LEAD"] {
            let default_semi = format!(
                r#"SELECT {func}('safe', 1, PARSE_JSON('{{"x":1}}')) OVER (ORDER BY "ID") AS "T"
                   FROM "D"."S"."A""#
            );
            assert_eq!(column_types(&default_semi, true), ["VARIANT"], "{func}");
            assert_eq!(column_types(&default_semi, false), ["VARCHAR"], "{func}");

            let value_semi = format!(
                r#"SELECT {func}(PARSE_JSON('"safe"'), 1, 'fallback') OVER (ORDER BY "ID") AS "T"
                   FROM "D"."S"."A""#
            );
            assert_eq!(column_types(&value_semi, true), ["VARIANT"], "{func}");
            assert_eq!(column_types(&value_semi, false), ["VARIANT"], "{func}");

            let null_value = format!(
                r#"SELECT {func}(NULL, 1, PARSE_JSON('{{"x":1}}')) OVER (ORDER BY "ID") AS "T"
                   FROM "D"."S"."A""#
            );
            assert_eq!(column_types(&null_value, true), ["VARIANT"], "{func}");
            assert_eq!(column_types(&null_value, false), ["VARIANT"], "{func}");

            let null_default = format!(
                r#"SELECT {func}('safe', 1, NULL) OVER (ORDER BY "ID") AS "T"
                   FROM "D"."S"."A""#
            );
            assert_eq!(column_types(&null_default, true), ["VARCHAR"], "{func}");
            assert_eq!(column_types(&null_default, false), ["VARCHAR"], "{func}");

            let all_null = format!(
                r#"SELECT {func}(NULL, 1, NULL) OVER (ORDER BY "ID") AS "T"
                   FROM "D"."S"."A""#
            );
            assert_eq!(column_types(&all_null, true), ["NULL"], "{func}");
            assert_eq!(column_types(&all_null, false), ["NULL"], "{func}");

            let explicit_default = format!(
                r#"SELECT {func}('safe', 1, PARSE_JSON('{{"x":1}}')::VARCHAR) OVER (ORDER BY "ID") AS "T"
                   FROM "D"."S"."A""#
            );
            assert_eq!(column_types(&explicit_default, true), ["VARCHAR"], "{func}");
            assert_eq!(
                column_types(&explicit_default, false),
                ["VARCHAR"],
                "{func}"
            );

            let explicit_value = format!(
                r#"SELECT {func}(PARSE_JSON('"safe"')::VARCHAR, 1, 'fallback') OVER (ORDER BY "ID") AS "T"
                   FROM "D"."S"."A""#
            );
            assert_eq!(column_types(&explicit_value, true), ["VARCHAR"], "{func}");
            assert_eq!(column_types(&explicit_value, false), ["VARCHAR"], "{func}");

            let explicit_outer = format!(
                r#"SELECT CAST({func}('safe', 1, PARSE_JSON('{{"x":1}}')) OVER (ORDER BY "ID") AS VARCHAR) AS "T"
                   FROM "D"."S"."A""#
            );
            assert_eq!(column_types(&explicit_outer, true), ["VARCHAR"], "{func}");
            assert_eq!(column_types(&explicit_outer, false), ["VARCHAR"], "{func}");
        }
    }

    #[tokio::test]
    async fn having_and_qualify_aliases_use_post_projection_types() {
        let (ctx, catalog) =
            session_with_payload_rows(vec![(1, Some(r#""abc""#)), (2, Some(r#""xyz""#))]);
        let (rewritten, fields, actual) = run_catalog_result(
            &ctx,
            &catalog,
            r#"SELECT MIN("PAYLOAD") AS "M"
               FROM "D"."S"."T"
               HAVING "M"::VARCHAR = 'abc'"#,
        )
        .await
        .unwrap();
        assert_eq!(fields, ["M"]);
        assert!(
            rewritten.contains("__lh_variant_cast_varchar"),
            "{rewritten}"
        );
        assert_eq!(actual, vec![expected_row(&[Some(r#""abc""#)])]);

        let (rewritten, fields, actual) = run_catalog_result(
            &ctx,
            &catalog,
            r#"SELECT "ID", FIRST_VALUE("PAYLOAD") OVER (ORDER BY "ID") AS "FV"
               FROM "D"."S"."T"
               QUALIFY "FV"::VARCHAR = 'abc'
               ORDER BY "ID""#,
        )
        .await
        .unwrap();
        assert_eq!(fields, ["ID", "FV"]);
        assert!(
            rewritten.contains("__lh_variant_cast_varchar"),
            "{rewritten}"
        );
        assert_eq!(
            actual,
            vec![
                expected_row(&[Some("1"), Some(r#""abc""#)]),
                expected_row(&[Some("2"), Some(r#""abc""#)]),
            ]
        );

        let (ctx, catalog) = session_with_typed_tables();
        let (rewritten, fields, actual) = run_catalog_result(
            &ctx,
            &catalog,
            r#"SELECT MIN("TXT") AS "M"
               FROM "D"."S"."B"
               HAVING "M"::VARCHAR = 'x'"#,
        )
        .await
        .unwrap();
        assert_eq!(fields, ["M"]);
        assert!(
            !rewritten.contains("__lh_variant_cast_varchar"),
            "{rewritten}"
        );
        assert_eq!(actual, vec![expected_row(&[Some("x")])]);

        let (rewritten, fields, actual) = run_catalog_result(
            &ctx,
            &catalog,
            r#"SELECT "N", FIRST_VALUE("TXT") OVER (ORDER BY "N") AS "FV"
               FROM "D"."S"."B"
               QUALIFY "FV"::VARCHAR = 'x'"#,
        )
        .await
        .unwrap();
        assert_eq!(fields, ["N", "FV"]);
        assert!(
            !rewritten.contains("__lh_variant_cast_varchar"),
            "{rewritten}"
        );
        assert_eq!(actual, vec![expected_row(&[Some("1"), Some("x")])]);
    }

    #[test]
    fn projection_alias_scope_precedence_and_isolation() {
        let catalog = typed_catalog();
        let rewrite =
            |sql: &str| rewrite_sql_typed(sql, &catalog).unwrap_or_else(|e| panic!("{sql}: {e}"));

        let sql = rewrite(
            r#"SELECT TO_JSON("V") AS "V"
               FROM "D"."S"."A"
               HAVING "V"::VARCHAR = 'abc'"#,
        );
        assert!(sql.contains("__lh_variant_cast_varchar"), "{sql}");

        for sql in [
            r#"SELECT MIN("V") AS "M" FROM "D"."S"."A" WHERE "M"::VARCHAR = 'abc'"#,
            r#"SELECT MIN("A"."V") AS "M"
               FROM "D"."S"."A" AS "A"
               JOIN "D"."S"."B" AS "B" ON "A"."N" = "B"."N" AND "M"::VARCHAR = 'abc'"#,
            r#"SELECT "V" AS "M", "M"::VARCHAR AS "X" FROM "D"."S"."A""#,
        ] {
            let out = rewrite(sql);
            assert!(!out.contains("__lh_variant_cast_varchar"), "{sql}: {out}");
        }
    }

    #[tokio::test]
    async fn to_json_rejects_non_finite_floats_and_keeps_finite_and_null() {
        use crate::context::SecurityContext;
        use datafusion::arrow::array::{Float32Array, Float64Array, Int64Array, RecordBatch};
        use datafusion::arrow::datatypes::{DataType, Field, Schema as ArrowSchema};
        use datafusion::datasource::MemTable;

        let schema = Arc::new(ArrowSchema::new(vec![
            Field::new("ID", DataType::Int64, false),
            Field::new("F32", DataType::Float32, true),
            Field::new("F64", DataType::Float64, true),
        ]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(vec![1, 2, 3, 4, 5])),
                Arc::new(Float32Array::from(vec![
                    Some(f32::NAN),
                    Some(f32::INFINITY),
                    Some(f32::NEG_INFINITY),
                    Some(1.5),
                    None,
                ])),
                Arc::new(Float64Array::from(vec![
                    Some(f64::NAN),
                    Some(f64::INFINITY),
                    Some(f64::NEG_INFINITY),
                    Some(-2.5),
                    None,
                ])),
            ],
        )
        .unwrap();
        let ctx = crate::engine::base_session(&SecurityContext::default());
        crate::engine::register_provider(
            &ctx,
            "D.S.F",
            Arc::new(MemTable::try_new(schema, vec![vec![batch]]).unwrap()),
        )
        .unwrap();
        let mut catalog = TypeCatalog::empty();
        catalog.tables.insert(
            "D.S.F".into(),
            vec![
                column("ID", "BIGINT"),
                column("F32", "FLOAT"),
                column("F64", "DOUBLE"),
            ],
        );

        let (_, fields, actual) = run_catalog_result(
            &ctx,
            &catalog,
            r#"SELECT "ID", TO_JSON("F32") AS "J32", TO_JSON("F64") AS "J64"
               FROM "D"."S"."F" WHERE "ID" = 4"#,
        )
        .await
        .unwrap();
        assert_eq!(fields, ["ID", "J32", "J64"]);
        assert_eq!(
            actual,
            vec![expected_row(&[Some("4"), Some("1.5"), Some("-2.5")])]
        );

        let (_, fields, actual) = run_catalog_result(
            &ctx,
            &catalog,
            r#"SELECT "ID", TO_JSON("F32") AS "J32", TO_JSON("F64") AS "J64"
               FROM "D"."S"."F" WHERE "ID" = 5"#,
        )
        .await
        .unwrap();
        assert_eq!(fields, ["ID", "J32", "J64"]);
        assert_eq!(actual, vec![expected_row(&[Some("5"), None, None])]);

        for (id, column) in [
            (1, "F32"),
            (1, "F64"),
            (2, "F32"),
            (2, "F64"),
            (3, "F32"),
            (3, "F64"),
        ] {
            let sql = format!(r#"SELECT TO_JSON("{column}") FROM "D"."S"."F" WHERE "ID" = {id}"#);
            let err = catalog_error(&ctx, &catalog, &sql).await;
            assert!(
                err.contains("Invalid JSON value")
                    && err.contains("TO_JSON")
                    && err.contains("non-finite"),
                "{sql}: {err}"
            );
        }
    }

    #[tokio::test]
    async fn wildcard_replace_rewrites_expressions_and_updates_logical_types() {
        let (ctx, catalog) = session_with_typed_tables();

        let (rewritten, fields, actual) = run_catalog_result(
            &ctx,
            &catalog,
            r#"SELECT TO_JSON("V") AS "J"
               FROM (SELECT * REPLACE ('123' AS "V")
                     FROM "D"."S"."A" WHERE "ID" = 1) AS "X""#,
        )
        .await
        .unwrap();
        assert_eq!(fields, ["J"]);
        assert_eq!(actual, vec![expected_row(&[Some(r#""123""#)])]);
        assert!(!rewritten.contains("__lh_variant_to_json"), "{rewritten}");

        let (rewritten, fields, actual) = run_catalog_result(
            &ctx,
            &catalog,
            r#"SELECT "V"::VARCHAR AS "T"
               FROM (SELECT "B".* REPLACE (PARSE_JSON('"abc"') AS "V")
                     FROM "D"."S"."B" AS "B" WHERE "N" = 1) AS "Y""#,
        )
        .await
        .unwrap();
        assert_eq!(fields, ["T"]);
        assert_eq!(actual, vec![expected_row(&[Some("abc")])]);
        assert!(
            rewritten.contains("__lh_variant_cast_varchar"),
            "{rewritten}"
        );

        let (rewritten, fields, actual) = run_catalog_result(
            &ctx,
            &catalog,
            r#"SELECT "ID", "V"
               FROM (SELECT * EXCLUDE "N"
                            REPLACE (TO_JSON("V") AS "V")
                     FROM "D"."S"."A" WHERE "ID" = 1) AS "Z""#,
        )
        .await
        .unwrap();
        assert_eq!(fields, ["ID", "V"]);
        assert_eq!(actual, vec![expected_row(&[Some("1"), Some(r#""abc""#)])]);
        assert!(rewritten.contains("__lh_variant_to_json"), "{rewritten}");

        let (rewritten, fields, actual) = run_catalog_result(
            &ctx,
            &catalog,
            r#"SELECT "V"
               FROM (SELECT * REPLACE ("V"::VARCHAR AS "V")
                     FROM "D"."S"."A" WHERE "ID" = 1) AS "C""#,
        )
        .await
        .unwrap();
        assert_eq!(fields, ["V"]);
        assert_eq!(actual, vec![expected_row(&[Some("abc")])]);
        assert!(
            rewritten.contains("__lh_variant_cast_varchar"),
            "{rewritten}"
        );

        let columns = |sql: &str| {
            let mut stmt = crate::engine::parse_one(sql).unwrap();
            let DFStatement::Statement(s) = &mut stmt else {
                panic!("expected statement");
            };
            let ast::Statement::Query(q) = s.as_mut() else {
                panic!("expected query");
            };
            query_columns(q, &catalog).unwrap()
        };
        let cols = columns(r#"SELECT * REPLACE ('123' AS "V") FROM "D"."S"."A""#);
        assert_eq!(
            cols.iter()
                .map(|c| (c.name.as_str(), c.logical_type.as_str()))
                .collect::<Vec<_>>(),
            [("ID", "BIGINT"), ("N", "BIGINT"), ("V", "VARCHAR")]
        );
        let cols = columns(
            r#"SELECT "B".* EXCLUDE "TXT" REPLACE (PARSE_JSON('"abc"') AS "V")
               FROM "D"."S"."B" AS "B""#,
        );
        assert_eq!(
            cols.iter()
                .map(|c| (c.name.as_str(), c.logical_type.as_str()))
                .collect::<Vec<_>>(),
            [("N", "BIGINT"), ("V", "VARIANT")]
        );
        let cols = columns(
            r#"SELECT "A".* EXCLUDE "N" REPLACE (TO_JSON("A"."V") AS "V")
                      RENAME ("ID" AS "KEY")
               FROM "D"."S"."A" AS "A""#,
        );
        assert_eq!(
            cols.iter()
                .map(|c| (c.name.as_str(), c.logical_type.as_str()))
                .collect::<Vec<_>>(),
            [("KEY", "BIGINT"), ("V", "VARCHAR")]
        );
    }

    #[tokio::test]
    async fn nested_join_resolves_qualifiers_rewrites_onn_and_combines_alias() {
        let (ctx, catalog) = session_with_typed_tables();

        let (rewritten, fields, actual) = run_catalog_result(
            &ctx,
            &catalog,
            r#"SELECT "A"."V"::VARCHAR AS "AV",
                      "B"."V"::VARCHAR AS "BV",
                      TO_JSON("A"."V") AS "AJ"
               FROM ("D"."S"."A" AS "A"
                     JOIN "D"."S"."B" AS "B" ON "A"."N" > "B"."N")
               WHERE "A"."ID" = 1"#,
        )
        .await
        .unwrap();
        assert_eq!(fields, ["AV", "BV", "AJ"]);
        assert_eq!(
            actual,
            vec![expected_row(
                &[Some("abc"), Some("null"), Some(r#""abc""#),]
            )]
        );
        assert_eq!(
            rewritten.matches("__lh_variant_cast_varchar").count(),
            1,
            "{rewritten}"
        );
        assert_eq!(
            rewritten.matches("__lh_variant_to_json").count(),
            1,
            "{rewritten}"
        );

        let (rewritten, fields, actual) = run_catalog_result(
            &ctx,
            &catalog,
            r#"WITH "C" AS (SELECT "ID", "N", "V" FROM "D"."S"."A")
               SELECT "A"."ID"
               FROM ("C" AS "A" JOIN "D"."S"."B" AS "B"
                     ON "A"."V"::VARCHAR = 'abc'
                        AND TO_JSON("A"."V") = '"abc"'
                        AND "A"."N" > "B"."N")"#,
        )
        .await
        .unwrap();
        assert_eq!(fields, ["ID"]);
        assert_eq!(actual, vec![expected_row(&[Some("1")])]);
        assert_eq!(
            rewritten.matches("__lh_variant_cast_varchar").count(),
            1,
            "{rewritten}"
        );
        assert_eq!(
            rewritten.matches("__lh_variant_to_json").count(),
            1,
            "{rewritten}"
        );

        let (rewritten, fields, actual) = run_catalog_result(
            &ctx,
            &catalog,
            r#"WITH "B2" AS (
                   SELECT "N" AS "BN", "V" AS "BV", "TXT" AS "BT"
                   FROM "D"."S"."B"
               )
               SELECT "J"."V"::VARCHAR AS "JV_TEXT",
                      "J"."BV"::VARCHAR AS "BV_TEXT",
                      TO_JSON("J"."V") AS "J_JSON"
               FROM ("D"."S"."A" AS "A"
                     JOIN "B2" AS "B" ON "A"."N" > "B"."BN")
                    AS "J"
               WHERE "J"."ID" = 1"#,
        )
        .await
        .unwrap();
        assert_eq!(fields, ["JV_TEXT", "BV_TEXT", "J_JSON"]);
        assert_eq!(
            actual,
            vec![expected_row(
                &[Some("abc"), Some("null"), Some(r#""abc""#),]
            )]
        );
        assert_eq!(
            rewritten.matches("__lh_variant_cast_varchar").count(),
            1,
            "{rewritten}"
        );
        assert_eq!(
            rewritten.matches("__lh_variant_to_json").count(),
            1,
            "{rewritten}"
        );

        let columns = |sql: &str| {
            let mut stmt = crate::engine::parse_one(sql).unwrap();
            let DFStatement::Statement(s) = &mut stmt else {
                panic!("expected statement");
            };
            let ast::Statement::Query(q) = s.as_mut() else {
                panic!("expected query");
            };
            query_columns(q, &catalog).unwrap()
        };
        let cols = columns(
            r#"SELECT "A"."V" AS "AV", "B"."V" AS "BV", "B"."TXT" AS "BT"
               FROM ("D"."S"."A" AS "A"
                     JOIN "D"."S"."B" AS "B" ON "A"."N" > "B"."N")"#,
        );
        assert_eq!(
            cols.iter()
                .map(|c| (c.name.as_str(), c.logical_type.as_str()))
                .collect::<Vec<_>>(),
            [("AV", "VARIANT"), ("BV", "VARCHAR"), ("BT", "VARCHAR")]
        );
        let cols = columns(
            r#"SELECT * FROM ("D"."S"."A" AS "A"
                              JOIN "D"."S"."B" AS "B" ON "A"."N" > "B"."N")
                             AS "J" ("JID", "JN", "JV", "BN", "BV", "BTXT")"#,
        );
        assert_eq!(
            cols.iter()
                .map(|c| (c.name.as_str(), c.logical_type.as_str()))
                .collect::<Vec<_>>(),
            [
                ("JID", "BIGINT"),
                ("JN", "BIGINT"),
                ("JV", "VARIANT"),
                ("BN", "BIGINT"),
                ("BV", "VARCHAR"),
                ("BTXT", "VARCHAR"),
            ]
        );
        let cols = columns(
            r#"SELECT "J"."JV"::VARCHAR AS "JV_TEXT", TO_JSON("J"."JV") AS "J_JSON"
               FROM ("D"."S"."A" AS "A"
                     JOIN "D"."S"."B" AS "B" ON "A"."N" > "B"."N")
                    AS "J" ("JID", "JN", "JV", "BN", "BV", "BTXT")"#,
        );
        assert_eq!(
            cols.iter()
                .map(|c| (c.name.as_str(), c.logical_type.as_str()))
                .collect::<Vec<_>>(),
            [("JV_TEXT", "VARCHAR"), ("J_JSON", "VARCHAR")]
        );
    }

    #[tokio::test]
    async fn join_wildcard_merges_using_and_natural_and_matches_datafusion_order() {
        use crate::context::SecurityContext;
        use datafusion::arrow::array::{Int64Array, RecordBatch, StringArray};
        use datafusion::arrow::datatypes::{DataType, Field, Schema as ArrowSchema};
        use datafusion::datasource::MemTable;

        let ctx = crate::engine::base_session(&SecurityContext::default());
        let left_schema = Arc::new(ArrowSchema::new(vec![
            Field::new("TXT", DataType::Utf8, true),
            Field::new("ID", DataType::Int64, false),
            Field::new("PAYLOAD", DataType::Utf8, true),
            Field::new("K", DataType::Utf8, true),
        ]));
        let left_batch = RecordBatch::try_new(
            Arc::clone(&left_schema),
            vec![
                Arc::new(StringArray::from(vec![Some("left")])),
                Arc::new(Int64Array::from(vec![1])),
                Arc::new(StringArray::from(vec![Some(r#""abc""#)])),
                Arc::new(StringArray::from(vec![Some(r#""xyz""#)])),
            ],
        )
        .unwrap();
        crate::engine::register_provider(
            &ctx,
            "D.S.L",
            Arc::new(MemTable::try_new(left_schema, vec![vec![left_batch]]).unwrap()),
        )
        .unwrap();
        let right_schema = Arc::new(ArrowSchema::new(vec![
            Field::new("NOTE", DataType::Utf8, true),
            Field::new("ID", DataType::Int64, false),
        ]));
        let right_batch = RecordBatch::try_new(
            Arc::clone(&right_schema),
            vec![
                Arc::new(StringArray::from(vec![Some("right")])),
                Arc::new(Int64Array::from(vec![1])),
            ],
        )
        .unwrap();
        crate::engine::register_provider(
            &ctx,
            "D.S.R",
            Arc::new(MemTable::try_new(right_schema, vec![vec![right_batch]]).unwrap()),
        )
        .unwrap();
        let mut catalog = TypeCatalog::empty();
        catalog.tables.insert(
            "D.S.L".into(),
            vec![
                column("TXT", "VARCHAR"),
                column("ID", "BIGINT"),
                column("PAYLOAD", "VARIANT"),
                column("K", "VARIANT"),
            ],
        );
        catalog.tables.insert(
            "D.S.R".into(),
            vec![column("NOTE", "VARCHAR"), column("ID", "BIGINT")],
        );

        let columns = |sql: &str| {
            let mut stmt = crate::engine::parse_one(sql).unwrap();
            let DFStatement::Statement(s) = &mut stmt else {
                panic!("expected statement");
            };
            let ast::Statement::Query(q) = s.as_mut() else {
                panic!("expected query");
            };
            query_columns(q, &catalog).unwrap()
        };
        let names_types = |sql: &str| {
            columns(sql)
                .into_iter()
                .map(|c| (c.name, c.logical_type))
                .collect::<Vec<_>>()
        };
        let pair = |items: &[(&str, &str)]| {
            items
                .iter()
                .map(|(name, ty)| (name.to_string(), ty.to_string()))
                .collect::<Vec<_>>()
        };

        let using_sql = r#"SELECT * FROM "D"."S"."L" AS "Z"
                           JOIN "D"."S"."R" AS "A" USING ("ID")"#;
        let using_expected = pair(&[
            ("TXT", "VARCHAR"),
            ("PAYLOAD", "VARIANT"),
            ("K", "VARIANT"),
            ("NOTE", "VARCHAR"),
            ("ID", "BIGINT"),
        ]);
        assert_eq!(names_types(using_sql), using_expected);

        let (_, fields, rows) = run_catalog_result(
            &ctx,
            &catalog,
            r#"SELECT TO_JSON("PAYLOAD") AS "PJ", TO_JSON("K") AS "KJ"
               FROM (SELECT * FROM "D"."S"."L" AS "Z"
                     JOIN "D"."S"."R" AS "A" USING ("ID")) AS "D""#,
        )
        .await
        .unwrap();
        assert_eq!(fields, ["PJ", "KJ"]);
        assert_eq!(
            rows,
            vec![expected_row(&[Some(r#""abc""#), Some(r#""xyz""#)])]
        );
        let (_, actual_fields, _) = run_catalog_result(
            &ctx,
            &catalog,
            r#"SELECT * FROM "D"."S"."L" AS "Z"
               JOIN "D"."S"."R" AS "A" USING ("ID")"#,
        )
        .await
        .unwrap();
        assert_eq!(
            actual_fields,
            columns(using_sql)
                .into_iter()
                .map(|c| c.name)
                .collect::<Vec<_>>()
        );

        let natural_sql = r#"SELECT * FROM "D"."S"."L" AS "Z"
                             NATURAL JOIN "D"."S"."R" AS "A""#;
        assert_eq!(names_types(natural_sql), using_expected);
        let (rewritten, fields, rows) = run_catalog_result(
            &ctx,
            &catalog,
            r#"SELECT TO_JSON("PAYLOAD") AS "PJ"
               FROM (SELECT * FROM "D"."S"."L" AS "Z"
                     NATURAL JOIN "D"."S"."R" AS "A") AS "D""#,
        )
        .await
        .unwrap();
        assert_eq!(fields, ["PJ"]);
        assert_eq!(rows, vec![expected_row(&[Some(r#""abc""#)])]);
        assert!(rewritten.contains("__lh_variant_to_json"), "{rewritten}");
        let natural_reverse = r#"SELECT * FROM "D"."S"."L" AS "A"
                                NATURAL JOIN "D"."S"."R" AS "Z""#;
        assert_eq!(
            names_types(natural_reverse),
            pair(&[
                ("TXT", "VARCHAR"),
                ("ID", "BIGINT"),
                ("PAYLOAD", "VARIANT"),
                ("K", "VARIANT"),
                ("NOTE", "VARCHAR"),
            ])
        );

        let right_sql = r#"SELECT * FROM "D"."S"."L" AS "Z"
                           RIGHT JOIN "D"."S"."R" AS "A" USING ("ID")"#;
        assert_eq!(names_types(right_sql), using_expected);
        let (_, right_fields, _) = run_catalog_result(&ctx, &catalog, right_sql).await.unwrap();
        assert_eq!(
            right_fields,
            columns(right_sql)
                .into_iter()
                .map(|c| c.name)
                .collect::<Vec<_>>()
        );

        assert_eq!(
            names_types(
                r#"SELECT "Z".* FROM "D"."S"."L" AS "Z"
                   JOIN "D"."S"."R" AS "A" USING ("ID")"#,
            ),
            pair(&[
                ("TXT", "VARCHAR"),
                ("ID", "BIGINT"),
                ("PAYLOAD", "VARIANT"),
                ("K", "VARIANT"),
            ])
        );
        assert_eq!(
            names_types(
                r#"SELECT "A".* FROM "D"."S"."L" AS "Z"
                   JOIN "D"."S"."R" AS "A" USING ("ID")"#,
            ),
            pair(&[("NOTE", "VARCHAR"), ("ID", "BIGINT")])
        );

        assert_eq!(
            names_types(
                r#"SELECT * FROM "D"."S"."L" AS "Z"
                   JOIN "D"."S"."R" AS "A" ON "Z"."ID" = "A"."ID""#,
            ),
            pair(&[
                ("TXT", "VARCHAR"),
                ("ID", "BIGINT"),
                ("PAYLOAD", "VARIANT"),
                ("K", "VARIANT"),
                ("NOTE", "VARCHAR"),
                ("ID", "BIGINT"),
            ])
        );
        let comma_sql = r#"SELECT * FROM "D"."S"."L" AS "Z", "D"."S"."R" AS "A""#;
        assert_eq!(
            names_types(comma_sql),
            pair(&[
                ("TXT", "VARCHAR"),
                ("ID", "BIGINT"),
                ("PAYLOAD", "VARIANT"),
                ("K", "VARIANT"),
                ("NOTE", "VARCHAR"),
                ("ID", "BIGINT"),
            ])
        );
        assert_eq!(
            names_types(
                r#"SELECT * FROM ("D"."S"."L" AS "Z"
                                  JOIN "D"."S"."R" AS "A" USING ("ID"))"#,
            ),
            using_expected
        );
        let nested_alias_sql =
            r#"SELECT * FROM ("D"."S"."L" AS "Z" JOIN "D"."S"."R" AS "A" USING ("ID")) AS "J""#;
        assert_eq!(
            names_types(nested_alias_sql),
            pair(&[
                ("TXT", "VARCHAR"),
                ("ID", "BIGINT"),
                ("PAYLOAD", "VARIANT"),
                ("K", "VARIANT"),
                ("NOTE", "VARCHAR"),
                ("ID", "BIGINT"),
            ])
        );
        let (_, nested_fields, _) = run_catalog_result(&ctx, &catalog, nested_alias_sql)
            .await
            .unwrap();
        assert_eq!(nested_fields.len(), 6);
        assert_eq!(&nested_fields[..5], ["TXT", "ID", "PAYLOAD", "K", "NOTE"]);
        assert!(nested_fields[5].starts_with("ID"));
        assert_eq!(
            names_types(
                r#"SELECT * FROM ("D"."S"."L" AS "Z"
                                  JOIN "D"."S"."R" AS "A" ON "Z"."ID" = "A"."ID") AS "J""#,
            ),
            pair(&[
                ("TXT", "VARCHAR"),
                ("ID", "BIGINT"),
                ("PAYLOAD", "VARIANT"),
                ("K", "VARIANT"),
                ("NOTE", "VARCHAR"),
                ("ID", "BIGINT"),
            ])
        );
        assert_eq!(
            names_types(
                r#"SELECT * FROM "D"."S"."L" AS "Z"
                   LEFT SEMI JOIN "D"."S"."R" AS "A" USING ("ID")"#,
            ),
            pair(&[
                ("TXT", "VARCHAR"),
                ("ID", "BIGINT"),
                ("PAYLOAD", "VARIANT"),
                ("K", "VARIANT"),
            ])
        );
        assert_eq!(
            names_types(
                r#"SELECT * FROM "D"."S"."L" AS "Z"
                   RIGHT ANTI JOIN "D"."S"."R" AS "A" USING ("ID")"#,
            ),
            pair(&[("NOTE", "VARCHAR"), ("ID", "BIGINT")])
        );
    }

    fn session_with_typed_tables() -> (SessionContext, TypeCatalog) {
        use crate::context::SecurityContext;
        use datafusion::arrow::array::RecordBatch;
        use datafusion::arrow::datatypes::{DataType, Field, Schema as ArrowSchema};
        use datafusion::datasource::MemTable;

        let a_schema = Arc::new(ArrowSchema::new(vec![
            Field::new("ID", DataType::Int64, false),
            Field::new("N", DataType::Int64, true),
            Field::new("V", DataType::Utf8, true),
        ]));
        let a_batch = RecordBatch::try_new(
            Arc::clone(&a_schema),
            vec![
                Arc::new(Int64Array::from(vec![1, 2])),
                Arc::new(Int64Array::from(vec![Some(10), Some(20)])),
                Arc::new(StringArray::from(vec![Some("\"abc\""), Some("null")])),
            ],
        )
        .unwrap();
        let b_schema = Arc::new(ArrowSchema::new(vec![
            Field::new("N", DataType::Int64, false),
            Field::new("V", DataType::Utf8, true),
            Field::new("TXT", DataType::Utf8, true),
        ]));
        let b_batch = RecordBatch::try_new(
            Arc::clone(&b_schema),
            vec![
                Arc::new(Int64Array::from(vec![1])),
                Arc::new(StringArray::from(vec![Some("null")])),
                Arc::new(StringArray::from(vec![Some("x")])),
            ],
        )
        .unwrap();
        let ctx = crate::engine::base_session(&SecurityContext::default());
        crate::engine::register_provider(
            &ctx,
            "D.S.A",
            Arc::new(MemTable::try_new(a_schema, vec![vec![a_batch]]).unwrap()),
        )
        .unwrap();
        crate::engine::register_provider(
            &ctx,
            "D.S.B",
            Arc::new(MemTable::try_new(b_schema, vec![vec![b_batch]]).unwrap()),
        )
        .unwrap();
        (ctx, typed_catalog())
    }

    #[tokio::test]
    async fn subqueries_analyze_with_inner_scopes_and_correlated_fallbacks() {
        let (ctx, catalog) = session_with_typed_tables();
        let (_, _, rows) = run_catalog(
            &ctx,
            &catalog,
            r#"SELECT (SELECT "V"::VARCHAR FROM "D"."S"."A" WHERE "ID" = 1) AS "J",
                      (SELECT "V" FROM "D"."S"."A" WHERE "ID" = 1)::VARCHAR AS "SCALAR_CAST",
                      (SELECT "V"::BIGINT FROM "D"."S"."A" WHERE "ID" = 2) AS "N",
                      (SELECT "TXT"::VARCHAR FROM "D"."S"."B" WHERE "N" = 1) AS "PLAIN",
                      (SELECT "V"::VARCHAR FROM "D"."S"."B" WHERE "N" = 1) AS "SHADOW_U",
                      (SELECT "E"."V"::VARCHAR FROM "D"."S"."B" AS "E" WHERE "E"."N" = 1) AS "SHADOW_Q",
                      (WITH c AS (SELECT "V" FROM "D"."S"."A" WHERE "ID" = 1)
                       SELECT "V"::VARCHAR FROM c) AS "CTE"
               FROM "D"."S"."A" AS "E" WHERE "E"."ID" = 1"#,
        )
        .await;
        assert_eq!(
            rows,
            vec![expected_row(&[
                Some("abc"),
                Some("abc"),
                None,
                Some("x"),
                Some("null"),
                Some("null"),
                Some("abc"),
            ])]
        );
        let (_, _, rows) = run_catalog(
            &ctx,
            &catalog,
            r#"SELECT "E"."ID"
               FROM "D"."S"."A" AS "E"
               WHERE EXISTS (
                   SELECT 1 FROM "D"."S"."B"
                   WHERE "N" = 1 AND "E"."V"::VARCHAR = 'abc'
               )"#,
        )
        .await;
        assert_eq!(rows, vec![expected_row(&[Some("1")])]);
        let (_, _, rows) = run_catalog(
            &ctx,
            &catalog,
            r#"SELECT (SELECT (SELECT "V" FROM "D"."S"."A" WHERE "ID" = 1)::VARCHAR) AS "NESTED""#,
        )
        .await;
        assert_eq!(rows, vec![expected_row(&[Some("abc")])]);
        let (_, _, rows) = run_catalog(
            &ctx,
            &catalog,
            r#"WITH "TXT_C" AS (SELECT "TXT" FROM "D"."S"."B" WHERE "N" = 1),
                      "V_C" AS (SELECT "V" FROM "D"."S"."A" WHERE "ID" = 1)
               SELECT (SELECT * FROM "TXT_C") AS "STAR",
                      (SELECT "V"::VARCHAR FROM "V_C") AS "CTE_OUT"
               FROM "D"."S"."A" WHERE "ID" = 1"#,
        )
        .await;
        assert_eq!(rows, vec![expected_row(&[Some("x"), Some("abc")])]);
    }

    #[tokio::test]
    async fn values_rewrites_every_row_for_to_json_and_try_cast() {
        let (ctx, catalog) = session_with_payload_rows(vec![(1, Some(r#"{"items":[10]}"#))]);
        let (_, _, rows) = run_catalog(
            &ctx,
            &catalog,
            r#"VALUES (TO_JSON(PARSE_JSON('1'))), (TO_JSON(PARSE_JSON('2')))"#,
        )
        .await;
        assert_eq!(rows, vec![vec![Some("1".into())], vec![Some("2".into())]]);
        let (_, _, rows) = run_catalog(
            &ctx,
            &catalog,
            r#"VALUES (TO_JSON(PARSE_JSON('1'))), (TO_JSON(PARSE_JSON('2')))
               UNION ALL
               VALUES (TO_JSON(PARSE_JSON('3'))), (TO_JSON(PARSE_JSON('4')))"#,
        )
        .await;
        let mut got: Vec<_> = rows
            .iter()
            .map(|row| row[0].clone().expect("non-null JSON text"))
            .collect();
        got.sort();
        assert_eq!(got, ["1", "2", "3", "4"]);
        let (_, _, rows) = run_catalog(
            &ctx,
            &catalog,
            r#"VALUES (TRY_CAST(PARSE_JSON('[1]') AS ARRAY)),
                      (TRY_CAST(PARSE_JSON('{"a":1}') AS OBJECT))"#,
        )
        .await;
        assert_eq!(
            rows,
            vec![vec![Some("[1]".into())], vec![Some(r#"{"a":1}"#.into())]]
        );
        let sql = rewrite_sql_typed(
            r#"INSERT INTO "D"."S"."A"
               VALUES (1, 2, TO_JSON(PARSE_JSON('1'))), (3, 4, TO_JSON(PARSE_JSON('2')))"#,
            &typed_catalog(),
        )
        .unwrap();
        assert_eq!(sql.matches("__lh_variant_to_json").count(), 2, "{sql}");
    }

    #[tokio::test]
    async fn values_logical_types_consider_all_rows_and_sql_null() {
        let (ctx, catalog) = session_with_typed_tables();
        for (sql, value) in [
            (
                r#"WITH v(p) AS (VALUES (NULL), (PARSE_JSON('"abc"')))
                   SELECT p::VARCHAR AS "T" FROM v"#,
                "abc",
            ),
            (
                r#"WITH v(p) AS (VALUES (PARSE_JSON('"xyz"')), (NULL))
                   SELECT p::VARCHAR AS "T" FROM v"#,
                "xyz",
            ),
        ] {
            let (rewritten, fields, mut rows) =
                run_catalog_result(&ctx, &catalog, sql).await.unwrap();
            assert_eq!(fields, ["T"]);
            rows.sort();
            assert_eq!(
                rows,
                vec![expected_row(&[None]), expected_row(&[Some(value)])],
                "{sql}"
            );
            assert!(
                rewritten.contains("__lh_variant_cast_varchar"),
                "{sql}: {rewritten}"
            );
        }

        let (rewritten, fields, mut rows) = run_catalog_result(
            &ctx,
            &catalog,
            r#"WITH v(a, b, c) AS (
                   VALUES (NULL, PARSE_JSON('"abc"'), 1),
                          (PARSE_JSON('"xyz"'), NULL, NULL)
               )
               SELECT a::VARCHAR AS "A", b::VARCHAR AS "B", c AS "C" FROM v"#,
        )
        .await
        .unwrap();
        assert_eq!(fields, ["A", "B", "C"]);
        rows.sort();
        assert_eq!(
            rows,
            vec![
                expected_row(&[None, Some("abc"), Some("1")]),
                expected_row(&[Some("xyz"), None, None]),
            ]
        );
        assert_eq!(
            rewritten.matches("__lh_variant_cast_varchar").count(),
            2,
            "{rewritten}"
        );

        let columns = |sql: &str| {
            let mut stmt = crate::engine::parse_one(sql).unwrap();
            let DFStatement::Statement(s) = &mut stmt else {
                panic!("expected statement");
            };
            let ast::Statement::Query(q) = s.as_mut() else {
                panic!("expected query");
            };
            query_columns(q, &catalog).unwrap()
        };
        let cols = columns(
            r#"WITH v(a, b) AS (VALUES (NULL, 1), (PARSE_JSON('"abc"'), NULL))
               SELECT a AS "A", b AS "B", a::VARCHAR AS "T" FROM v"#,
        );
        assert_eq!(
            cols.iter()
                .map(|c| (c.name.as_str(), c.logical_type.as_str()))
                .collect::<Vec<_>>(),
            [("A", "VARIANT"), ("B", "BIGINT"), ("T", "VARCHAR")]
        );
        let cols = columns(
            r#"WITH v(p, q) AS (
                   VALUES (PARSE_JSON('1'), NULL),
                          ('plain', PARSE_JSON('"abc"'))
               )
               SELECT p AS "P", q AS "Q" FROM v"#,
        );
        assert_eq!(
            cols.iter()
                .map(|c| (c.name.as_str(), c.logical_type.as_str()))
                .collect::<Vec<_>>(),
            [("P", "UNKNOWN"), ("Q", "VARIANT")]
        );
        let cols = columns(
            r#"WITH v(p) AS (VALUES (NULL), (PARSE_JSON('"abc"')))
               SELECT * FROM v"#,
        );
        assert_eq!(cols.len(), 1);
        assert_eq!(cols[0].logical_type, "VARIANT");

        let mut stmt = crate::engine::parse_one("VALUES (1, 2), (3)").unwrap();
        let DFStatement::Statement(s) = &mut stmt else {
            panic!("expected statement");
        };
        let ast::Statement::Query(q) = s.as_mut() else {
            panic!("expected query");
        };
        let cols = query_columns(q, &catalog).unwrap();
        assert_eq!(
            cols.iter()
                .map(|c| c.logical_type.as_str())
                .collect::<Vec<_>>(),
            ["BIGINT", "BIGINT"]
        );
    }

    #[tokio::test]
    async fn nested_lateral_flatten_resolves_prior_alias_inputs() {
        let (ctx, catalog) = session_with_payload_rows(vec![(
            1,
            Some(r#"{"items":[{"children":[1,2]},{"children":[3]}]}"#),
        )]);
        let (_, _, rows) = run_catalog(
            &ctx,
            &catalog,
            r#"SELECT "E"."ID", "F"."INDEX" AS "F_INDEX", "G"."INDEX" AS "G_INDEX",
                      "G"."VALUE"::VARCHAR, "G"."THIS"
               FROM "D"."S"."T" AS "E",
                    LATERAL FLATTEN(INPUT => "E"."PAYLOAD":items) AS "F",
                    LATERAL FLATTEN(INPUT => "F"."VALUE":children) AS "G"
               ORDER BY "F"."INDEX", "G"."INDEX""#,
        )
        .await;
        assert_eq!(
            rows,
            vec![
                expected_row(&[Some("1"), Some("0"), Some("0"), Some("1"), Some("[1,2]")]),
                expected_row(&[Some("1"), Some("0"), Some("1"), Some("2"), Some("[1,2]")]),
                expected_row(&[Some("1"), Some("1"), Some("0"), Some("3"), Some("[3]")]),
            ]
        );
    }

    #[tokio::test]
    async fn flatten_table_and_lateral_evaluate_input_once_per_row_and_match_this() {
        let ctx = SessionContext::new();
        register(&ctx);
        let table_sql = r#"SELECT "F"."VALUE", "F"."THIS" FROM TABLE(FLATTEN(INPUT => PARSE_JSON(CONCAT('[', random()::VARCHAR, ',1]')))) AS "F""#;
        let rewritten = rewrite_sql_typed(table_sql, &TypeCatalog::empty()).unwrap();
        assert_eq!(rewritten.matches("random()").count(), 1, "{rewritten}");
        let rows = run_rewritten(&ctx, table_sql).await;
        assert_eq!(rows.len(), 2, "{rewritten}");
        let this = rows[0][1].clone().expect("THIS");
        assert_eq!(rows[1][1].as_deref(), Some(this.as_str()), "{rewritten}");
        let Json::Array(items) = parse(&this).unwrap() else {
            panic!("THIS is not an array: {this}");
        };
        assert_eq!(items.len(), 2);
        assert_eq!(items[1].to_text(), "1");
        let mut values: Vec<String> = rows.iter().map(|row| row[0].clone().unwrap()).collect();
        values.sort();
        let mut expected: Vec<String> = items.iter().map(Json::to_text).collect();
        expected.sort();
        assert_eq!(values, expected);

        let (ctx, catalog) = session_with_payload_rows(vec![(1, Some("[0]")), (2, Some("[0]"))]);
        let lateral_sql = r#"SELECT "E"."ID", "F"."INDEX", "F"."VALUE", "F"."THIS"
                   FROM "D"."S"."T" AS "E",
                        LATERAL FLATTEN(INPUT => PARSE_JSON(CONCAT('[', "E"."ID"::VARCHAR, ',', random()::VARCHAR, ',1]'))) AS "F"
                   ORDER BY "E"."ID", "F"."INDEX""#;
        let (rewritten, _, rows) = run_catalog(&ctx, &catalog, lateral_sql).await;
        assert_eq!(rewritten.matches("random()").count(), 1, "{rewritten}");
        assert_eq!(rows.len(), 6);
        for chunk in rows.chunks(3) {
            let id = chunk[0][0].clone().expect("ID");
            let this = chunk[0][3].clone().expect("THIS");
            assert_eq!(chunk[1][3].as_deref(), Some(this.as_str()));
            assert_eq!(chunk[2][3].as_deref(), Some(this.as_str()));
            let Json::Array(items) = parse(&this).unwrap() else {
                panic!("THIS is not an array: {this}");
            };
            assert_eq!(items.len(), 3);
            assert_eq!(items[0].to_text(), id);
            assert_eq!(items[2].to_text(), "1");
            for (index, row) in chunk.iter().enumerate() {
                assert_eq!(row[1].as_deref(), Some(index.to_string().as_str()));
                assert_eq!(row[2].as_deref(), Some(items[index].to_text().as_str()));
            }
        }

        let (ctx, catalog) = session_with_payload_rows(vec![(1, Some(r#"{"items":[10,20]}"#))]);
        let (_, _, rows) = run_catalog(
            &ctx,
            &catalog,
            r#"SELECT "E"."ID", "F"."INDEX" AS "F_INDEX", "F"."THIS",
                      "G"."INDEX" AS "G_INDEX", "G"."VALUE"
               FROM "D"."S"."T" AS "E",
                    LATERAL FLATTEN(INPUT => "E"."PAYLOAD":items) AS "F",
                    LATERAL FLATTEN(INPUT => "F"."THIS") AS "G"
               ORDER BY "F"."INDEX", "G"."INDEX""#,
        )
        .await;
        assert_eq!(rows.len(), 4);
        for row in rows {
            assert_eq!(row[0].as_deref(), Some("1"));
            assert_eq!(row[2].as_deref(), Some("[10,20]"));
        }
    }

    #[tokio::test]
    async fn is_null_value_uses_logical_type_for_rows_paths_views_and_flatten() {
        let rows = vec![
            (1, Some("null")),
            (2, Some("\"null\"")),
            (3, Some(r#"{"a":null,"b":"null","c":1}"#)),
            (4, None),
            (5, Some(r#"[null,"null",1]"#)),
        ];
        let (ctx, catalog) = session_with_payload_rows(rows);
        let (_, fields, actual) = run_catalog_result(
            &ctx,
            &catalog,
            r#"SELECT
                   IS_NULL_VALUE('null') AS "VARCHAR_NULL",
                   IS_NULL_VALUE(PARSE_JSON('"null"')::VARCHAR) AS "CAST_STRING_NULL",
                   IS_NULL_VALUE(PARSE_JSON('null')) AS "JSON_NULL",
                   IS_NULL_VALUE(PARSE_JSON('"null"')) AS "JSON_STRING",
                   IS_NULL_VALUE(TO_JSON(PARSE_JSON('null'))) AS "TO_JSON_NULL",
                   IS_NULL_VALUE(TO_JSON(PARSE_JSON('"null"'))) AS "TO_JSON_STRING",
                   IS_NULL_VALUE(NULL) AS "SQL_NULL",
                   IS_NULL_VALUE(NULLIF(PARSE_JSON('null'),'x')) AS "NULLIF_JSON_NULL",
                   IS_NULL_VALUE(NULLIF(PARSE_JSON('"null"'),'x')) AS "NULLIF_JSON_STRING",
                   IS_NULL_VALUE(NULLIF('null','x')) AS "NULLIF_VARCHAR",
                   IS_NULL_VALUE(CASE WHEN TRUE THEN PARSE_JSON('null') ELSE NULL END) AS "CASE_JSON_NULL",
                   IS_NULL_VALUE(CASE WHEN TRUE THEN 'null' ELSE NULL END) AS "CASE_VARCHAR_NULL"
               FROM "D"."S"."T" WHERE "ID" = 1"#,
        )
        .await
        .unwrap();
        assert_eq!(
            fields,
            [
                "VARCHAR_NULL",
                "CAST_STRING_NULL",
                "JSON_NULL",
                "JSON_STRING",
                "TO_JSON_NULL",
                "TO_JSON_STRING",
                "SQL_NULL",
                "NULLIF_JSON_NULL",
                "NULLIF_JSON_STRING",
                "NULLIF_VARCHAR",
                "CASE_JSON_NULL",
                "CASE_VARCHAR_NULL",
            ]
        );
        assert_eq!(
            actual,
            vec![expected_row(&[
                Some("false"),
                Some("false"),
                Some("true"),
                Some("false"),
                Some("false"),
                Some("false"),
                None,
                Some("true"),
                Some("false"),
                Some("false"),
                Some("true"),
                Some("false"),
            ])]
        );

        let (_, fields, actual) = run_catalog_result(
            &ctx,
            &catalog,
            r#"SELECT IS_NULL_VALUE("V") AS "N"
               FROM (VALUES (NULL), (NULL)) AS "A"("V")"#,
        )
        .await
        .unwrap();
        assert_eq!(fields, ["N"]);
        assert_eq!(actual, vec![expected_row(&[None]), expected_row(&[None])]);

        let (_, _, actual) = run_catalog_result(
            &ctx,
            &catalog,
            r#"SELECT "ID",
                      IS_NULL_VALUE("PAYLOAD") AS "COL",
                      IS_NULL_VALUE("PAYLOAD":a) AS "PATH_A",
                      IS_NULL_VALUE("PAYLOAD":b) AS "PATH_B",
                      IS_NULL_VALUE("PAYLOAD":c) AS "PATH_C"
               FROM "D"."S"."T" ORDER BY "ID""#,
        )
        .await
        .unwrap();
        assert_eq!(
            actual,
            vec![
                expected_row(&[Some("1"), Some("true"), None, None, None]),
                expected_row(&[Some("2"), Some("false"), None, None, None]),
                expected_row(&[
                    Some("3"),
                    Some("false"),
                    Some("true"),
                    Some("false"),
                    Some("false")
                ]),
                expected_row(&[Some("4"), None, None, None, None]),
                expected_row(&[Some("5"), Some("false"), None, None, None]),
            ]
        );

        let (_, _, actual) = run_catalog_result(
            &ctx,
            &catalog,
            r#"SELECT "F"."INDEX",
                      IS_NULL_VALUE("F"."VALUE") AS "VAL",
                      IS_NULL_VALUE("F"."THIS") AS "THIS"
               FROM TABLE(FLATTEN(INPUT => PARSE_JSON('["null",null,1]'))) AS "F"
               ORDER BY "F"."INDEX""#,
        )
        .await
        .unwrap();
        assert_eq!(
            actual,
            vec![
                expected_row(&[Some("0"), Some("false"), Some("false")]),
                expected_row(&[Some("1"), Some("true"), Some("false")]),
                expected_row(&[Some("2"), Some("false"), Some("false")]),
            ]
        );
        let (_, _, actual) = run_catalog_result(
            &ctx,
            &catalog,
            r#"SELECT "F"."INDEX",
                      IS_NULL_VALUE("F"."VALUE") AS "VAL",
                      IS_NULL_VALUE("F"."THIS") AS "THIS"
               FROM "D"."S"."T" AS "E",
                    LATERAL FLATTEN(INPUT => "E"."PAYLOAD") AS "F"
               WHERE "E"."ID" = 5 ORDER BY "F"."INDEX""#,
        )
        .await
        .unwrap();
        assert_eq!(
            actual,
            vec![
                expected_row(&[Some("0"), Some("true"), Some("false")]),
                expected_row(&[Some("1"), Some("false"), Some("false")]),
                expected_row(&[Some("2"), Some("false"), Some("false")]),
            ]
        );

        let (ctx, catalog) = session_with_to_json_fixture();
        let (_, _, actual) = run_catalog_result(
            &ctx,
            &catalog,
            r#"SELECT "ID", IS_NULL_VALUE("V") AS "V", IS_NULL_VALUE("TXT") AS "TXT"
               FROM "D"."S"."J" ORDER BY "ID""#,
        )
        .await
        .unwrap();
        assert_eq!(
            actual,
            vec![
                expected_row(&[Some("1"), Some("true"), Some("false")]),
                expected_row(&[Some("2"), Some("false"), Some("false")]),
            ]
        );

        let base = test_binding(
            "D.S.T",
            &[("ID", "BIGINT"), ("PAYLOAD", "VARIANT"), ("TXT", "VARCHAR")],
        );
        let view = test_view(
            "D.S.VW",
            r#"SELECT "PAYLOAD" AS "P", "TXT" AS "T" FROM "D"."S"."T""#,
            &[("P", "UNKNOWN"), ("T", "UNKNOWN")],
        );
        let view_catalog = TypeCatalog::from_scope(&[base], &[view]);
        let sql = rewrite_sql_typed(
            r#"SELECT IS_NULL_VALUE("P") AS "P", IS_NULL_VALUE("T") AS "T" FROM "D"."S"."VW""#,
            &view_catalog,
        )
        .unwrap();
        assert!(sql.contains(r#"IS_NULL_VALUE("P")"#), "{sql}");
        assert!(sql.contains(r#"__lh_value_is_null_value("T")"#), "{sql}");
    }

    #[tokio::test]
    async fn flatten_this_reference_counts_repeated_input_size_against_limit() {
        let input = format!("[{}]", vec!["0"; 5800].join(","));
        assert_eq!(input.len(), 11601);
        assert!(flatten_rows(&input, 0, false).is_ok());
        let error = flatten_rows(&input, 0, true).unwrap_err();
        assert_eq!(error.code, ErrorCode::ResourceLimitExceeded);
        assert!(error.message.contains("FLATTEN result exceeds"));

        let (ctx, catalog) = session_with_payload_rows(vec![(1, Some(input.as_str()))]);
        let lateral = |projection: &str| {
            format!(
                r#"SELECT {projection}
                   FROM "D"."S"."T" AS "E",
                        LATERAL FLATTEN(INPUT => "E"."PAYLOAD") AS "F""#
            )
        };
        for sql in [
            lateral(r#"COUNT(*)"#),
            lateral(r#"COUNT("F"."VALUE")"#),
            lateral(r#"COUNT("E"."ID")"#),
        ] {
            let (_, _, rows) = run_catalog(&ctx, &catalog, &sql).await;
            assert_eq!(rows, vec![vec![Some("5800".into())]], "{sql}");
        }
        for sql in [
            lateral(r#"COUNT("F"."THIS")"#),
            lateral("*"),
            lateral(r#""F".*"#),
        ] {
            let err = catalog_error(&ctx, &catalog, &sql).await;
            assert!(err.contains("FLATTEN result exceeds"), "{sql}: {err}");
        }
        for sql in [
            r#"SELECT COUNT(*) FROM (
                   SELECT "E".* FROM "D"."S"."T" AS "E",
                   LATERAL FLATTEN(INPUT => "E"."PAYLOAD") AS "F"
               ) AS "X""#,
            r#"SELECT COUNT(*) FROM (
                   SELECT "F".* EXCLUDE ("THIS") FROM "D"."S"."T" AS "E",
                   LATERAL FLATTEN(INPUT => "E"."PAYLOAD") AS "F"
               ) AS "X""#,
        ] {
            let (_, _, rows) = run_catalog(&ctx, &catalog, sql).await;
            assert_eq!(rows, vec![vec![Some("5800".into())]], "{sql}");
        }

        let table = |projection: &str| {
            format!(
                r#"SELECT {projection}
                   FROM TABLE(FLATTEN(INPUT => PARSE_JSON('{input}'))) AS "F""#
            )
        };
        for sql in [table(r#"COUNT(*)"#), table(r#"COUNT("F"."VALUE")"#)] {
            let (_, _, rows) = run_catalog(&ctx, &catalog, &sql).await;
            assert_eq!(rows, vec![vec![Some("5800".into())]], "{sql}");
        }
        for sql in [table(r#"COUNT("F"."THIS")"#), table("*"), table(r#""F".*"#)] {
            let err = catalog_error(&ctx, &catalog, &sql).await;
            assert!(err.contains("FLATTEN result exceeds"), "{sql}: {err}");
        }
        let sql = format!(
            r#"SELECT COUNT(*) FROM (
                   SELECT "F".* EXCLUDE ("THIS")
                   FROM TABLE(FLATTEN(INPUT => PARSE_JSON('{input}'))) AS "F"
               ) AS "X""#
        );
        let (_, _, rows) = run_catalog(&ctx, &catalog, &sql).await;
        assert_eq!(rows, vec![vec![Some("5800".into())]], "{sql}");

        let join_on_this = format!(
            r#"SELECT COUNT(*) FROM TABLE(FLATTEN(INPUT => PARSE_JSON('{input}'))) AS "F"
               JOIN (SELECT 1 AS "K") AS "X" ON LENGTH("F"."THIS") > "X"."K""#
        );
        let err = catalog_error(&ctx, &catalog, &join_on_this).await;
        assert!(
            err.contains("FLATTEN result exceeds"),
            "{join_on_this}: {err}"
        );
        let join_on_value = format!(
            r#"SELECT COUNT(*) FROM TABLE(FLATTEN(INPUT => PARSE_JSON('{input}'))) AS "F"
               JOIN (SELECT 1 AS "K") AS "X" ON LENGTH("F"."VALUE") >= "X"."K""#
        );
        let (_, _, rows) = run_catalog(&ctx, &catalog, &join_on_value).await;
        assert_eq!(rows, vec![vec![Some("5800".into())]], "{join_on_value}");
        let using_this = format!(
            r#"SELECT COUNT(*) FROM TABLE(FLATTEN(INPUT => PARSE_JSON('{input}'))) AS "F"
               JOIN (SELECT 'x' AS "THIS") AS "X" USING ("THIS")"#
        );
        let err = catalog_error(&ctx, &catalog, &using_this).await;
        assert!(
            err.contains("FLATTEN result exceeds"),
            "{using_this}: {err}"
        );
        let using_seq = format!(
            r#"SELECT COUNT(*) FROM TABLE(FLATTEN(INPUT => PARSE_JSON('{input}'))) AS "F"
               JOIN (SELECT CAST(0 AS BIGINT) AS "SEQ") AS "X" USING ("SEQ")"#
        );
        let (_, _, rows) = run_catalog(&ctx, &catalog, &using_seq).await;
        assert_eq!(rows, vec![vec![Some("5800".into())]], "{using_seq}");
        let natural_this = format!(
            r#"SELECT COUNT(*) FROM TABLE(FLATTEN(INPUT => PARSE_JSON('{input}'))) AS "F"
               NATURAL JOIN (SELECT 'x' AS "THIS") AS "X""#
        );
        let err = catalog_error(&ctx, &catalog, &natural_this).await;
        assert!(
            err.contains("FLATTEN result exceeds"),
            "{natural_this}: {err}"
        );
        let natural_seq = format!(
            r#"SELECT COUNT(*) FROM TABLE(FLATTEN(INPUT => PARSE_JSON('{input}'))) AS "F"
               NATURAL JOIN (SELECT CAST(0 AS BIGINT) AS "SEQ") AS "X""#
        );
        let (_, _, rows) = run_catalog(&ctx, &catalog, &natural_seq).await;
        assert_eq!(rows, vec![vec![Some("5800".into())]], "{natural_seq}");
    }

    #[tokio::test]
    async fn flatten_natural_join_uses_known_table_schema_for_this() {
        use datafusion::arrow::array::{Int64Array, RecordBatch, StringArray};
        use datafusion::arrow::datatypes::{DataType, Field, Schema as ArrowSchema};
        use datafusion::datasource::MemTable;

        let input = format!("[{}]", vec!["0"; 5800].join(","));
        let (ctx, mut catalog) = session_with_payload_rows(vec![(1, Some(input.as_str()))]);

        let seq_schema = Arc::new(ArrowSchema::new(vec![Field::new(
            "SEQ",
            DataType::Int64,
            false,
        )]));
        let seq_batch = RecordBatch::try_new(
            Arc::clone(&seq_schema),
            vec![Arc::new(Int64Array::from(vec![0]))],
        )
        .unwrap();
        crate::engine::register_provider(
            &ctx,
            "D.S.JOIN_SEQ",
            Arc::new(MemTable::try_new(seq_schema, vec![vec![seq_batch]]).unwrap()),
        )
        .unwrap();
        catalog
            .tables
            .insert("D.S.JOIN_SEQ".into(), vec![column("SEQ", "BIGINT")]);

        let this_schema = Arc::new(ArrowSchema::new(vec![Field::new(
            "THIS",
            DataType::Utf8,
            true,
        )]));
        let this_batch = RecordBatch::try_new(
            Arc::clone(&this_schema),
            vec![Arc::new(StringArray::from(vec![Some("0")]))],
        )
        .unwrap();
        crate::engine::register_provider(
            &ctx,
            "D.S.JOIN_THIS",
            Arc::new(MemTable::try_new(this_schema, vec![vec![this_batch]]).unwrap()),
        )
        .unwrap();
        catalog
            .tables
            .insert("D.S.JOIN_THIS".into(), vec![column("THIS", "VARCHAR")]);

        let alias_schema = Arc::new(ArrowSchema::new(vec![Field::new(
            "K",
            DataType::Utf8,
            false,
        )]));
        let alias_batch = RecordBatch::try_new(
            Arc::clone(&alias_schema),
            vec![Arc::new(StringArray::from(vec![Some("x")]))],
        )
        .unwrap();
        crate::engine::register_provider(
            &ctx,
            "D.S.JOIN_ALIAS",
            Arc::new(MemTable::try_new(alias_schema, vec![vec![alias_batch]]).unwrap()),
        )
        .unwrap();
        catalog
            .tables
            .insert("D.S.JOIN_ALIAS".into(), vec![column("K", "VARCHAR")]);

        let flatten = |join: &str| {
            format!(
                r#"SELECT COUNT(*) FROM TABLE(FLATTEN(INPUT => PARSE_JSON('{input}'))) AS "F" {join}"#
            )
        };

        let sql = flatten(r#"NATURAL JOIN "D"."S"."JOIN_SEQ" AS "J""#);
        let (_, _, rows) = run_catalog_result(&ctx, &catalog, &sql)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
        assert_eq!(rows, vec![vec![Some("5800".into())]], "{sql}");

        let sql = flatten(r#"JOIN "D"."S"."JOIN_SEQ" AS "J" USING ("SEQ")"#);
        let (_, _, rows) = run_catalog_result(&ctx, &catalog, &sql)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
        assert_eq!(rows, vec![vec![Some("5800".into())]], "{sql}");

        let sql = flatten(r#"NATURAL JOIN "D"."S"."JOIN_THIS" AS "J""#);
        let err = catalog_error(&ctx, &catalog, &sql).await;
        assert!(err.contains("FLATTEN result exceeds"), "{sql}: {err}");

        let sql = flatten(r#"NATURAL JOIN "D"."S"."JOIN_THIS" AS "J" ("VALUE")"#);
        let rewritten = rewrite_sql_typed(&sql, &catalog).unwrap();
        assert!(
            rewritten.contains("__lh_flatten_rows(\"__SHIROKUMA_FLAT_INPUT\", 1, false)"),
            "{sql}: {rewritten}"
        );

        let sql = flatten(r#"NATURAL JOIN "D"."S"."JOIN_ALIAS" AS "J" ("THIS")"#);
        let rewritten = rewrite_sql_typed(&sql, &catalog).unwrap();
        assert!(
            rewritten.contains("__lh_flatten_rows(\"__SHIROKUMA_FLAT_INPUT\", 1, true)"),
            "{sql}: {rewritten}"
        );

        let cte_seq = format!(
            r#"WITH "J" AS (SELECT CAST(0 AS BIGINT) AS "SEQ")
               SELECT COUNT(*) FROM TABLE(FLATTEN(INPUT => PARSE_JSON('{input}'))) AS "F"
               NATURAL JOIN "J""#
        );
        let (_, _, rows) = run_catalog_result(&ctx, &catalog, &cte_seq)
            .await
            .unwrap_or_else(|e| panic!("{cte_seq}: {e}"));
        assert_eq!(rows, vec![vec![Some("5800".into())]], "{cte_seq}");

        let cte_this = format!(
            r#"WITH "J" AS (SELECT 'x' AS "THIS")
               SELECT COUNT(*) FROM TABLE(FLATTEN(INPUT => PARSE_JSON('{input}'))) AS "F"
               NATURAL JOIN "J""#
        );
        let err = catalog_error(&ctx, &catalog, &cte_this).await;
        assert!(err.contains("FLATTEN result exceeds"), "{cte_this}: {err}");
    }
}
