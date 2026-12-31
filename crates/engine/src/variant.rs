//! Semi-structured data stored as JSON text in Iceberg strings (spec §10.1.1).
//!
//! The control plane keeps VARIANT / OBJECT / ARRAY as distinct logical types;
//! the engine receives their column names in the table binding, validates every
//! write, and rewrites JSON paths, casts and FLATTEN into checked scalar UDFs.

use std::collections::{BTreeMap, BTreeSet, HashSet};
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
use datafusion::sql::sqlparser::ast::{Expr, VisitMut};

use crate::engine::Binding as EngineBinding;
use crate::error::{EngineError, ErrorCode, Result};

use flatten::FlattenRewriter;
use logical_type::{
    Analyzer, RelationSchema, ScopeCastPass, ScopeStack, rewrite_statement_analyzer,
};
use rewrite::ExprRewriter;

mod collections;
mod flatten;
mod logical_type;
mod rewrite;

pub(crate) use logical_type::{
    ColumnInfo, TypeCatalog, binding_columns, query_columns, query_columns_for_ai, variant_kind_of,
    view_column_types,
};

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
    parent: Option<String>,
    seq: i64,
    key: Option<String>,
    path: String,
    index: Option<i64>,
    value: String,
}

#[cfg(test)]
fn flatten_rows(text: &str, seq: i64, use_this: bool, recursive: bool) -> Result<Vec<FlatRow>> {
    expand_rows(text, seq, use_this, recursive, "", "BOTH")
}
fn expand_rows(
    text: &str,
    seq: i64,
    use_this: bool,
    recursive: bool,
    root: &str,
    mode: &str,
) -> Result<Vec<FlatRow>> {
    let value = parse(text)
        .map_err(|_| EngineError::new(ErrorCode::InvalidValueForType, "Invalid JSON value."))?;
    let mut rows = Vec::new();
    let mut bytes = 0usize;
    fn visit(
        value: &Json,
        prefix: &str,
        seq: i64,
        use_this: bool,
        options: (bool, &str),
        rows: &mut Vec<FlatRow>,
        bytes: &mut usize,
    ) -> Result<()> {
        let (recursive, mode) = options;
        let parent = use_this.then(|| value.to_text());
        let mut emit =
            |key: Option<String>, index: Option<i64>, path: String, item: &Json| -> Result<()> {
                let text = item.to_text();
                *bytes = bytes
                    .saturating_add(path.len())
                    .saturating_add(key.as_ref().map_or(0, String::len))
                    .saturating_add(text.len())
                    .saturating_add(64)
                    .saturating_add(parent.as_ref().map_or(0, String::len));
                if *bytes > FLATTEN_MAX_BYTES || rows.len() >= FLATTEN_MAX_ITEMS {
                    return Err(EngineError::new(
                        ErrorCode::ResourceLimitExceeded,
                        "FLATTEN result exceeds the safe memory limit.",
                    ));
                }
                rows.push(FlatRow {
                    seq,
                    key,
                    index,
                    path: path.clone(),
                    value: text,
                    parent: if recursive { parent.clone() } else { None },
                });
                if recursive && matches!(item, Json::Array(_) | Json::Object(_)) {
                    visit(item, &path, seq, use_this, options, rows, bytes)?
                }
                Ok(())
            };
        match value {
            Json::Array(items) if mode != "OBJECT" => {
                for (i, item) in items.iter().enumerate() {
                    emit(None, Some(i as i64), format!("{prefix}[{i}]"), item)?
                }
            }
            Json::Object(entries) if mode != "ARRAY" => {
                for (key, item) in entries {
                    let path = if !recursive && prefix.is_empty() {
                        format!("['{}']", key.replace(char::from(39), "''"))
                    } else if key.is_empty()
                        || key.contains(['.', '[', ']', char::from(39), '"'])
                        || key.chars().any(char::is_whitespace)
                    {
                        format!("{prefix}['{}']", key.replace(char::from(39), "''"))
                    } else if prefix.is_empty() {
                        key.clone()
                    } else {
                        format!("{prefix}.{key}")
                    };
                    emit(Some(key.clone()), None, path, item)?
                }
            }
            _ => {}
        }
        Ok(())
    }
    visit(
        &value,
        root,
        seq,
        use_this,
        (recursive, mode),
        &mut rows,
        &mut bytes,
    )?;
    Ok(rows)
}

fn encode_flat(row: &FlatRow) -> String {
    let mut value = serde_json::json!([row.seq, row.key, row.path, row.index, row.value]);
    if let (Some(parent), Some(items)) = (&row.parent, value.as_array_mut()) {
        items.push(serde_json::Value::String(parent.clone()));
    }
    value.to_string()
}

struct FlatParts {
    parent: Option<String>,
    seq: i64,
    key: Option<String>,
    path: String,
    index: Option<i64>,
    value: Option<String>,
}

fn flat_parts(text: &str) -> Option<FlatParts> {
    let Json::Array(items) = parse(text).ok()? else {
        return None;
    };
    if !matches!(items.len(), 5 | 6) {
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
        parent: items.get(5).and_then(string_of),
        seq,
        key,
        path,
        index,
        value: string_of(&items[4]),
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
            "__lh_is_array" | "__lh_is_object" => DataType::Boolean,
            "__lh_array_size" => DataType::Int64,
            "__lh_object_keys" | "__lh_array_reverse" | "__lh_array_compact" => DataType::Utf8,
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
            | "__lh_flat_parent"
            | "__lh_flat_value"
            | "__lh_flat_this" => DataType::Utf8,
            "__lh_variant_cast_bigint"
            | "__lh_variant_try_cast_bigint"
            | "__lh_flat_seq"
            | "__lh_flat_index" => DataType::Int64,
            "__lh_flatten_recursive_rows"
            | "__lh_flatten_recursive_outer_rows"
            | "__lh_flatten_outer_rows"
            | "__lh_flatten_rows" => {
                DataType::List(Arc::new(Field::new("item", DataType::Utf8, true)))
            }
            _ => DataType::Utf8,
        })
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> DFResult<ColumnarValue> {
        let scalar = all_scalar(&args.args);
        match self.name {
            "__lh_object_construct"
            | "__lh_object_construct_keep_null"
            | "__lh_array_construct_compact"
            | "__lh_object_delete"
            | "__lh_array_cat"
            | "__lh_strip_null_value" => collections::evaluate(self.name, &args),
            "__lh_array_size" | "__lh_array_reverse" | "__lh_array_compact" | "__lh_is_array"
            | "__lh_is_object" | "__lh_object_keys" => {
                let cols = utf8_column(&args)?;
                let strings = cols[0]
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .ok_or_else(|| udf_error("Expected a semi-structured value"))?;
                let values = strings
                    .iter()
                    .map(|text| text.map(parse).transpose().map_err(|_| invalid_json()));
                // Use the lossless JSON parser. Nested numbers must not pass through f64.
                let result: ArrayRef =
                    match self.name {
                        "__lh_is_array" | "__lh_is_object" => {
                            let array = self.name == "__lh_is_array";
                            let rows = values
                                .map(|v| {
                                    Ok(v?.map(|v| match v {
                                        Json::Array(_) => array,
                                        Json::Object(_) => !array,
                                        _ => false,
                                    }))
                                })
                                .collect::<DFResult<Vec<_>>>()?;
                            Arc::new(BooleanArray::from(rows))
                        }
                        "__lh_array_size" => {
                            let rows = values
                                .map(|v| {
                                    Ok(match v? {
                                        Some(Json::Array(items)) => Some(items.len() as i64),
                                        _ => None,
                                    })
                                })
                                .collect::<DFResult<Vec<_>>>()?;
                            Arc::new(Int64Array::from(rows))
                        }
                        name => {
                            let rows = values
                            .map(|v| {
                                Ok(match (name, v?) {
                                    (_, None) => None,
                                    ("__lh_object_keys", Some(Json::Object(entries))) => Some(
                                        Json::Array(
                                            entries
                                                .into_iter()
                                                .map(|(k, _)| Json::String(k))
                                                .collect(),
                                        )
                                        .to_text(),
                                    ),
                                    ("__lh_array_compact", Some(Json::Array(mut items))) => {
                                        items.retain(|item| !matches!(item, Json::Null));
                                        Some(Json::Array(items).to_text())
                                    }
                                    ("__lh_array_reverse", Some(Json::Array(mut items))) => {
                                        items.reverse();
                                        Some(Json::Array(items).to_text())
                                    }
                                    ("__lh_object_keys", _) => {
                                        return Err(udf_error("Expected an object for OBJECT_KEYS"));
                                    }
                                    _ => {
                                        return Err(udf_error(
                                            "Expected an array for ARRAY_REVERSE or ARRAY_COMPACT",
                                        ));
                                    }
                                })
                            })
                            .collect::<DFResult<Vec<_>>>()?;
                            Arc::new(StringArray::from(rows))
                        }
                    };
                finish(result, scalar)
            }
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
                        ScalarValue::Decimal32(Some(_), _, _)
                        | ScalarValue::Decimal64(Some(_), _, _)
                        | ScalarValue::Decimal128(Some(_), _, _)
                        | ScalarValue::Decimal256(Some(_), _, _) => {
                            let text = match v.cast_to(&DataType::Utf8)? {
                                ScalarValue::Utf8(Some(text)) => text,
                                _ => {
                                    return Err(udf_error(
                                        "Invalid JSON value. TO_JSON could not format a decimal value.",
                                    ));
                                }
                            };
                            Json::Number(text)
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
            "__lh_flatten_recursive_rows"
            | "__lh_flatten_recursive_outer_rows"
            | "__lh_flatten_outer_rows"
            | "__lh_flatten_rows" => {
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
                let strings = |n: usize| {
                    arrays[n]
                        .as_any()
                        .downcast_ref::<StringArray>()
                        .ok_or_else(|| udf_error("Expected FLATTEN string option"))
                };
                let prefixes = strings(3)?;
                let modes = strings(4)?;
                let mut builder = ListBuilder::new(StringBuilder::new());
                for i in 0..inputs.len() {
                    let seq = if seqs.is_null(i) {
                        0
                    } else {
                        seqs.value(i).saturating_sub(1)
                    };
                    let rows = if inputs.is_null(i) {
                        vec![]
                    } else {
                        let use_this = !flags.is_null(i) && flags.value(i);
                        expand_rows(
                            inputs.value(i),
                            seq,
                            use_this,
                            self.name.contains("_recursive_"),
                            prefixes.value(i),
                            modes.value(i),
                        )
                        .map_err(|e| udf_error(&e.message))?
                    };
                    if rows.is_empty() && self.name.contains("_outer_") {
                        if !inputs.is_null(i)
                            && flags.is_valid(i)
                            && flags.value(i)
                            && inputs.value(i).len().saturating_add(64) > FLATTEN_MAX_BYTES
                        {
                            return Err(udf_error("FLATTEN result exceeds the safe memory limit."));
                        }
                        // Encoded null denotes SQL NULL, unlike the string "null" for JSON null.
                        let parent = if self.name.contains("_recursive_")
                            && !inputs.is_null(i)
                            && flags.is_valid(i)
                            && flags.value(i)
                        {
                            let text = canonicalize_cell("VARIANT", inputs.value(i))?;
                            (text != "[]" && text != "{}").then_some(text)
                        } else {
                            None
                        };
                        builder.values().append_value(
                            serde_json::json!([seq, null, prefixes.value(i), null, null, parent])
                                .to_string(),
                        );
                    }
                    for row in rows {
                        builder.values().append_value(encode_flat(&row));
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
                        let text = canonicalize_cell("VARIANT", strings.value(i))?;
                        out.push((text != "[]" && text != "{}").then_some(text));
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
                                "value" => parsed.value,
                                "parent" => parsed.parent,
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
    for name in [
        "__lh_object_construct",
        "__lh_object_construct_keep_null",
        "__lh_array_construct_compact",
        "__lh_object_delete",
        "__lh_array_cat",
        "__lh_strip_null_value",
    ] {
        ctx.register_udf(udf(name, Signature::variadic_any(Volatility::Immutable)));
    }
    let any = || Signature::one_of(vec![TypeSignature::Any(1)], Volatility::Immutable);
    for name in [
        "parse_json",
        "try_parse_json",
        "to_json",
        "__lh_variant_to_json",
        "is_null_value",
        "__lh_value_is_null_value",
        "__lh_array_size",
        "__lh_array_reverse",
        "__lh_array_compact",
        "__lh_object_keys",
        "__lh_is_array",
        "__lh_is_object",
    ] {
        ctx.register_udf(udf(name, any()));
    }
    for name in [
        "__lh_variant_get",
        "__lh_flatten_recursive_rows",
        "__lh_flatten_recursive_outer_rows",
        "__lh_flatten_rows",
        "__lh_flatten_outer_rows",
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
        "__lh_flat_parent",
        "__lh_flat_value",
        "__lh_flat_this",
    ] {
        let types = match name {
            "__lh_variant_get" => vec![DataType::Utf8, DataType::Utf8],
            "__lh_flatten_recursive_rows"
            | "__lh_flatten_recursive_outer_rows"
            | "__lh_flatten_outer_rows"
            | "__lh_flatten_rows" => {
                vec![
                    DataType::Utf8,
                    DataType::Int64,
                    DataType::Boolean,
                    DataType::Utf8,
                    DataType::Utf8,
                ]
            }
            _ => vec![DataType::Utf8],
        };
        ctx.register_udf(udf(name, Signature::exact(types, Volatility::Immutable)));
    }
}

pub(crate) fn binding_column_types(binding: &EngineBinding) -> Vec<(String, String)> {
    binding_columns(binding)
        .into_iter()
        .map(|c| (c.name, c.logical_type))
        .collect()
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
    crate::functions::rewrite_expr(expr)?;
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
            crate::functions::rewrite_statement(s.as_mut())?;
            crate::sample::rewrite_statement(s.as_mut())?;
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

#[cfg(test)]
mod tests;
