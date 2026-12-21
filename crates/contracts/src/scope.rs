//! ウェアハウスに送る文と束縛。
//!
//! JSONの形は、エンジンサーバーの `POST /v1/statements` の本文（crates/engine の `StatementScope` と
//! 証跡）と同じにする。制御プレーンが名前を解決し、認可を確定してから作る（仕様書 §4.3の13）。

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

use serde::{Deserialize, Serialize};

/// ポリシーの引数と、束縛する列。
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct PolicyArgBinding {
    pub name: String,
    pub column: String,
}

/// 行アクセスポリシーの割り当て。
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct RowAccessBinding {
    pub policy: String,
    pub body: String,
    pub args: Vec<PolicyArgBinding>,
    pub visible: bool,
}

/// マスキングポリシーの割り当て。`args` の先頭がマスクする列。
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct MaskBinding {
    pub policy: String,
    pub column: String,
    pub body: String,
    pub args: Vec<PolicyArgBinding>,
    pub visible: bool,
}

/// 表に掛かるポリシー。
#[derive(Clone, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub struct PolicyBindings {
    pub row_access: Option<RowAccessBinding>,
    pub masks: Vec<MaskBinding>,
    /// 本体が参照するマッピングテーブル。
    pub mapping: Vec<TableBinding>,
}

/// One clock sample and the effective retention boundary for the authorized table.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct HistoricalRead {
    pub started_ms: i64,
    pub earliest_ms: i64,
    pub created_ms: i64,
    pub before: bool,
    pub point: HistoryPoint,
    /// Published (effective millisecond, schema ID), in publication order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub schema_timeline: Vec<(i64, i32)>,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HistoryPoint {
    Offset {
        seconds: i64,
    },
    Timestamp {
        text: String,
        timezone: String,
        format: String,
    },
    // Decimal strings preserve Iceberg IDs across the JavaScript boundary.
    Statement {
        table_uuid: String,
        snapshot_id: String,
        parent_snapshot_id: Option<String>,
        timestamp_ms: i64,
    },
}

/// テーブルの束縛。`name` は文の中の名前（`DB.SCHEMA.TABLE`）、`namespace`・`table` はIcebergの物理名。
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct TableBinding {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history: Option<HistoricalRead>,
    /// Logical character limits keyed by Iceberg field ID (not physical position).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub string_limits: Vec<(u32, u32)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub timestamp_zones: Vec<(u32, String)>,
    pub name: String,
    pub namespace: String,
    pub table: String,
    pub snapshot_id: Option<i64>,
    pub schema_id: Option<i32>,
    pub policies: Option<PolicyBindings>,
}

/// ビューの束縛。`bindings`・`views` はビューの所有者向けに解決したもの（definer）。
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct ViewBinding {
    /// システムビューの認可済みの行。SQLへの値の埋め込みを避ける。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<crate::result::ResultSet>,
    pub name: String,
    pub sql: String,
    pub secure: bool,
    pub visible: bool,
    pub bindings: Vec<TableBinding>,
    pub views: Vec<ViewBinding>,
    pub row_access: Option<RowAccessBinding>,
    pub row_access_mapping: Vec<TableBinding>,
}

/// A single authorized call site, with separate formal names and a bound scalar expression.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct SqlFunction {
    pub parameters: Vec<String>,
    pub expression: String,
}

/// 実行者の文脈。
#[derive(Clone, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub struct SecurityContext {
    #[serde(
        default,
        skip_serializing_if = "alloc::collections::BTreeMap::is_empty"
    )]
    pub functions: alloc::collections::BTreeMap<String, SqlFunction>,
    #[serde(
        default,
        skip_serializing_if = "alloc::collections::BTreeMap::is_empty"
    )]
    pub sequences: alloc::collections::BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "core::ops::Not::not")]
    pub protected_function: bool,
    #[serde(default)]
    pub formats: alloc::collections::BTreeMap<String, String>,
    pub user: String,
    pub role: String,
    pub roles: Vec<String>,
}

/// 保存したページを読み直すときに照合する制御プレーンの依存先（仕様書 §9.12）。
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct ResultAuthorization {
    pub user_id: String,
    pub primary_role_id: String,
    pub effective_role_ids: Vec<String>,
    pub grants_version: u64,
    pub object_versions: Vec<(String, u64)>,
    pub time_dependent_policy: bool,
}

/// ウェアハウスで実行する文。
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct WarehouseRequest {
    /// 表示用の境界ラベルからオブジェクトID・所有ロールIDの組への対応。エンジンとの内部通信だけで使う。
    #[serde(
        default,
        skip_serializing_if = "alloc::collections::BTreeMap::is_empty"
    )]
    pub profile_owners: alloc::collections::BTreeMap<String, Vec<String>>,
    /// 名前を正規化し、テーブルとビューを完全な名前に書き換えた文。
    pub sql: String,
    pub bindings: Vec<TableBinding>,
    pub views: Vec<ViewBinding>,
    pub security: Box<SecurityContext>,
    /// 書き込みの文の操作ID（UUIDの文字列）。
    pub operation_id: Option<String>,
    pub child_id: u32,
    /// 全バッチを通した結果行数の上限（0は無制限）。
    #[serde(default)]
    pub rows_per_resultset: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_authorization: Option<Box<ResultAuthorization>>,
}
