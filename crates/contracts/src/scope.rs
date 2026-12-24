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
    /// Proven WAP publication boundaries: (snapshot ID, visible-at millisecond).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub snapshot_visibility: Vec<(String, i64)>,
    /// Prepared WAP publish snapshots whose Account proof is still pending.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_snapshots: Vec<String>,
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
    /// Logical semi-structured columns (column name, VARIANT | OBJECT | ARRAY).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub variant_columns: Vec<(String, String)>,
    /// All public columns (column name, logical type), in declaration order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub column_types: Vec<(String, String)>,
    pub name: String,
    pub namespace: String,
    pub table: String,
    pub snapshot_id: Option<i64>,
    pub schema_id: Option<i32>,
    pub policies: Option<PolicyBindings>,
}

fn default_from() -> bool {
    true
}

/// Snapshot IDs are 64-bit and must not pass through JavaScript numbers.
pub mod snapshot_id {
    use alloc::string::String;
    use serde::{Deserialize, Deserializer, Serializer};

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Value {
        String(String),
        Int(i64),
    }

    pub fn serialize<S: Serializer>(v: &Option<i64>, s: S) -> Result<S::Ok, S::Error> {
        match v {
            Some(id) => s.serialize_some(&alloc::format!("{id}")),
            None => s.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<i64>, D::Error> {
        let value = Option::<Value>::deserialize(d)?;
        match value {
            None => Ok(None),
            Some(Value::Int(id)) => Ok(Some(id)),
            Some(Value::String(id)) => id
                .parse::<i64>()
                .map(Some)
                .map_err(serde::de::Error::custom),
        }
    }
}

/// Streamの束縛（仕様書 §9.13.1）。`source` は元表の物理名・固定した公開スキーマ・現在のポリシーの束縛。
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct StreamBinding {
    /// SQL の中の Stream の完全な名前。
    pub name: String,
    /// Stream のオブジェクトID（32桁の16進）。
    pub stream_id: String,
    /// 元表の束縛。`frozen` が付くと、その版を終点として固定する。
    pub source: Box<TableBinding>,
    /// 作成時に固定した元表の Iceberg テーブルUUID。
    pub source_table_uuid: String,
    /// 消費済みの起点スナップショット。`None` は空集合。
    #[serde(with = "snapshot_id")]
    pub start_snapshot: Option<i64>,
    /// 終点を制御プレーンが固定したか（消費するDML・凍結した計画）。
    #[serde(default)]
    pub end_fixed: bool,
    /// 固定した終点。`None` は空集合（`end_fixed` が真のときだけ意味を持つ）。
    #[serde(default, with = "snapshot_id")]
    pub end_snapshot: Option<i64>,
    pub append_only: bool,
    /// FROM 句から参照されたか（`SYSTEM$STREAM_HAS_DATA` だけの参照では偽）。
    #[serde(default = "default_from")]
    pub from: bool,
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
    /// Output columns of this view (column name, logical type).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub column_types: Vec<(String, String)>,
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

/// 結果キャッシュが照合する参照テーブルの確定済みデータ版（仕様書 §9.12.1）。
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct ResultCacheTable {
    pub namespace: String,
    pub table: String,
    pub table_uuid: String,
    #[serde(with = "snapshot_id")]
    pub snapshot_id: Option<i64>,
    pub generation: u64,
}

/// 結果キャッシュの候補・登録可否と依存するデータの版。保存結果の再認可条件とは分ける。
#[derive(Clone, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub struct ResultCacheInfo {
    /// セッションの実効値 `USE_CACHED_RESULT`。
    #[serde(default)]
    pub enabled: bool,
    /// 決定的な通常 SELECT で、依存先の版をすべて制御プレーンで確定できた。
    #[serde(default)]
    pub eligible: bool,
    #[serde(default)]
    pub tables: Vec<ResultCacheTable>,
    /// 結果に影響するセッションの実効値（TIMEZONE など）。
    #[serde(default)]
    pub params: alloc::collections::BTreeMap<String, String>,
    /// セッションの現在のデータベースの不変ID。
    #[serde(default)]
    pub database_id: Option<String>,
    /// セッションの現在のスキーマの不変ID。
    #[serde(default)]
    pub schema_id: Option<String>,
}

/// A file selected from a stage for a direct stage query. Signed URLs are transient bind input only.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct StageSource {
    pub file: crate::command::CopyFile,
    pub url: String,
}

/// Bound stage input for `SELECT ... FROM @stage`. `name` is the rewritten table name in SQL.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct StageBinding {
    pub name: String,
    #[serde(default)]
    pub options: alloc::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub min_columns: u32,
    pub sources: Vec<StageSource>,
}

/// Ephemeral stage access prepared by the control plane and bound at execution.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct StageAccess {
    pub id: String,
    pub revision: String,
    pub root: String,
    pub sources: Vec<StageSource>,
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub streams: Vec<StreamBinding>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stages: Vec<StageBinding>,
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
    /// 結果キャッシュの判定材料（仕様書 §9.12.1）。保存結果の再認可の指紋には含めない。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_cache: Option<Box<ResultCacheInfo>>,
}
