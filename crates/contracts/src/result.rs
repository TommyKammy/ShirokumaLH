//! 制御プレーンの文の結果（仕様書 §9.12「`SHOW` はSQLの結果セットとして返す」）。
//!
//! 列の型は少数に限る。サーバーとエッジがArrowの型に写す（[`ColumnType`] の説明を参照）。

use alloc::string::String;
use alloc::vec::Vec;

use serde::{Deserialize, Serialize};

/// 列の型。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColumnType {
    /// Arrowの `Utf8`。
    Text,
    /// Arrowの `Int64`。
    Int,
    /// Arrowの `Boolean`。
    Bool,
    /// Arrowの `Timestamp(Microsecond, "UTC")`（`TIMESTAMP_LTZ`）。
    Timestamp,
}

/// 列。
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct ResultColumn {
    pub name: String,
    #[serde(rename = "type")]
    pub column_type: ColumnType,
}

/// 値。
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Text(String),
}

impl From<&str> for Value {
    fn from(s: &str) -> Value {
        Value::Text(s.into())
    }
}

impl From<String> for Value {
    fn from(s: String) -> Value {
        Value::Text(s)
    }
}

impl From<Option<String>> for Value {
    fn from(s: Option<String>) -> Value {
        s.map_or(Value::Null, Value::Text)
    }
}

impl From<bool> for Value {
    fn from(b: bool) -> Value {
        Value::Bool(b)
    }
}

impl From<i64> for Value {
    fn from(n: i64) -> Value {
        Value::Int(n)
    }
}

/// 結果セット。`Timestamp` の列の値はUNIX時刻のマイクロ秒（`Value::Int`）。
#[derive(Clone, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub struct ResultSet {
    pub columns: Vec<ResultColumn>,
    pub rows: Vec<Vec<Value>>,
}

impl ResultSet {
    pub fn new(columns: &[(&str, ColumnType)]) -> ResultSet {
        ResultSet {
            columns: columns
                .iter()
                .map(|(n, t)| ResultColumn {
                    name: (*n).into(),
                    column_type: *t,
                })
                .collect(),
            rows: Vec::new(),
        }
    }

    /// `status` 列だけの1行（DDL・DCLの結果。Snowflakeと同じ）。
    pub fn status(message: impl Into<String>) -> ResultSet {
        let mut r = ResultSet::new(&[("status", ColumnType::Text)]);
        r.rows.push(alloc::vec![Value::Text(message.into())]);
        r
    }

    pub fn push(&mut self, row: Vec<Value>) {
        debug_assert_eq!(row.len(), self.columns.len());
        self.rows.push(row);
    }

    /// 列名で値を引く（テスト用）。
    pub fn column(&self, name: &str) -> Option<Vec<&Value>> {
        let i = self.columns.iter().position(|c| c.name == name)?;
        Some(self.rows.iter().map(|r| &r[i]).collect())
    }
}
