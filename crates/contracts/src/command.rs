//! 管理系の文のコマンド型（仕様書 §9「手書き」）。
//!
//! 手書きパーサ（crates/sql）が文から直接作る。識別子は正規化済み（引用符なしは大文字、
//! 引用符付きはそのまま。仕様書 §3.4）。式やSELECTの本体（ビューの定義、ポリシーの本体、列の既定値）は、
//! パーサが切り出した原文を持つ（sqlparserで検査済み）。

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

use serde::{Deserialize, Serialize};

use crate::capability::{Capabilities, Route};

/// 正規化済みの名前（1〜3個の部分）。
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct Name(pub Vec<String>);

impl Name {
    pub fn simple(s: impl Into<String>) -> Name {
        Name(alloc::vec![s.into()])
    }

    /// 最後の部分。
    pub fn last(&self) -> &str {
        self.0.last().map(String::as_str).unwrap_or("")
    }
}

/// オブジェクトの種類（SQLの `<種類>`）。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObjectType {
    User,
    Role,
    Warehouse,
    ResourceMonitor,
    Database,
    Schema,
    Table,
    View,
    Stage,
    FileFormat,
    Sequence,
    Function,
    MaskingPolicy,
    RowAccessPolicy,
    Tag,
    Stream,
    Task,
    StorageIntegration,
    Pipe,
    AiModel,
    MlModel,
}

/// 作成の方法。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CreateMode {
    #[default]
    Create,
    OrReplace,
    IfNotExists,
}

/// ポリシーの種類。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyType {
    Masking,
    RowAccess,
}

impl PolicyType {
    pub const fn object_type(self) -> ObjectType {
        match self {
            PolicyType::Masking => ObjectType::MaskingPolicy,
            PolicyType::RowAccess => ObjectType::RowAccessPolicy,
        }
    }
}

/// ロールの付与先。
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Grantee {
    Role(String),
    User(String),
}

/// 権限の並び。名前は大文字で、語の間を空白1つにしたもの（例: `CREATE SCHEMA`）。
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Privileges {
    /// `ALL [PRIVILEGES]`。
    All,
    List(Vec<String>),
}

/// `IN DATABASE d`・`IN SCHEMA s`。
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Container {
    Database(Name),
    Schema(Name),
}

/// 権限の対象。
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GrantOn {
    Account,
    Object {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<Vec<String>>,
        object_type: ObjectType,
        name: Name,
    },
    /// `ON ALL <種類>S IN ...`（段階1A）。
    All {
        object_type: ObjectType,
        container: Container,
    },
    /// `ON FUTURE <種類>S IN ...`。
    Future {
        object_type: ObjectType,
        container: Container,
    },
}

/// 所有権の移転で、既存の付与をどうするか。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CurrentGrants {
    Copy,
    Revoke,
}

/// `SHOW GRANTS` の形。
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShowGrants {
    /// `SHOW GRANTS`（現在のユーザーに付与されたロール）。
    Current,
    On(GrantOn),
    ToRole(String),
    ToUser(String),
    OfRole(String),
    /// `SHOW FUTURE GRANTS IN ...`（段階1A）。
    Future(Container),
    /// `SHOW FUTURE GRANTS TO ROLE r`（段階1A）。
    FutureToRole(String),
}

/// `SHOW ... STARTS WITH '...' LIMIT n FROM '...'`。どれも名前（`name` の列）に当てる。
#[derive(Clone, Default, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct ShowPage {
    #[serde(default)]
    pub terse: bool,
    /// 名前の先頭（大文字小文字を区別する）。
    pub starts_with: Option<String>,
    /// 返す行の上限（1〜10000）。
    pub limit: Option<u32>,
    /// この文字列より名前が辞書順で後ろの行から返す（`LIMIT` の中だけ）。
    pub from: Option<String>,
}

/// `ALTER TASK ... RESUME | SUSPEND`。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskAction {
    Resume,
    Suspend,
}

/// `SHOW` の対象。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShowKind {
    Users,
    Roles,
    Warehouses,
    ResourceMonitors,
    Databases,
    Schemas,
    Tables,
    Views,
    Columns,
    MaskingPolicies,
    RowAccessPolicies,
    Tags,
    Stages,
    FileFormats,
    Sequences,
    Functions,
    Integrations,
    Pipes,
    Tasks,
    AiModels,
    MlModels,
}

/// `SHOW ... IN` の範囲。
#[derive(Clone, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShowIn {
    /// 省略（現在のデータベース・スキーマ。なければアカウント全体）。
    #[default]
    Current,
    Account,
    Database(Name),
    Schema(Name),
    Table(Name),
    View(Name),
}

/// ウェアハウスの属性（仕様書 §6.1）。省略は `None`。
#[derive(Clone, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub struct WarehouseOptions {
    pub size: Option<String>,
    /// `Some(None)` は `AUTO_SUSPEND = NULL`。
    pub auto_suspend: Option<Option<u32>>,
    pub auto_resume: Option<bool>,
    pub initially_suspended: Option<bool>,
    pub max_concurrency_level: Option<u32>,
    pub comment: Option<String>,
}

/// `ALTER WAREHOUSE w SET|UNSET RESOURCE_MONITOR = m` の指定（仕様書 §9.13.3）。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceMonitorAction {
    Notify,
    Suspend,
    SuspendImmediate,
}

/// Resource Monitor の閾値と動作。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct ResourceMonitorTrigger {
    pub percent: u32,
    pub action: ResourceMonitorAction,
}

/// `ALTER WAREHOUSE w SET ... | UNSET ... | SUSPEND | RESUME [IF SUSPENDED] | ABORT ALL QUERIES`。`Unset` の名前は大文字
/// （属性かパラメータ）。
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WarehouseChange {
    Set {
        options: WarehouseOptions,
        params: Vec<(String, ParamLiteral)>,
    },
    Unset(Vec<String>),
    /// `SET RESOURCE_MONITOR = monitor`（ACCOUNTADMINだけ）。
    SetResourceMonitor {
        name: String,
    },
    /// `UNSET RESOURCE_MONITOR`（ACCOUNTADMINだけ）。
    UnsetResourceMonitor,
    Suspend,
    Resume {
        if_suspended: bool,
    },
    /// 実行中とキューの文をすべて中断する（仕様書 §6.3）。カタログは変えない。
    AbortAllQueries,
}

/// `ALTER DATABASE | SCHEMA ... SET ... | UNSET ... | { ENABLE | DISABLE } MANAGED ACCESS`。
/// `Unset` の名前は大文字（`COMMENT` かパラメータ）。
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContainerChange {
    Set {
        comment: Option<String>,
        params: Vec<(String, ParamLiteral)>,
    },
    Unset(Vec<String>),
    /// スキーマだけ。
    ManagedAccess(bool),
}

/// `ALTER TABLE | VIEW` のカタログだけの変更。
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RelationChange {
    /// テーブルの保持日数。UNSET は上位の値を継承する。
    RetentionDays(Option<i64>),
    /// テーブルの Stream 用の最大延長日数。UNSET は上位の値を継承する。
    MaxDataExtensionDays(Option<i64>),
    /// `SET COMMENT = '...'`（`None` は `UNSET COMMENT`）。ビューだけ。
    Comment(Option<String>),
    /// `SET SECURE`・`UNSET SECURE`。ビューだけ。
    Secure(bool),
    /// `ALTER COLUMN c COMMENT '...'`・`UNSET COMMENT`。テーブルだけ。
    ColumnComment {
        column: String,
        comment: Option<String>,
    },
}

/// `ALTER TABLE` の列の構造の変更（Icebergのメタデータのコミットが要る）。
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColumnAlteration {
    Add {
        if_not_exists: bool,
        column: ColumnDef,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        keys: Vec<TableKey>,
    },
    Drop {
        if_exists: bool,
        columns: Vec<String>,
    },
    Rename {
        from: String,
        to: String,
    },
    /// `SET DATA TYPE t`（`TYPE t` も同じ）。拡大だけ。
    SetType {
        column: String,
        data_type: String,
    },
    DropNotNull(String),
    SetNotNull(String),
}

/// 情報として保持する列・表のキー制約（§9.6）。列の順序は宣言どおり。
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct TableKey {
    pub name: Option<String>,
    pub columns: Vec<String>,
    pub kind: KeyKind,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyKind {
    Primary,
    Unique,
    Foreign {
        table: Name,
        /// 参照列のリストを省略した場合は空。
        columns: Vec<String>,
    },
}

/// 列の定義。
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct ColumnDef {
    pub name: String,
    /// 宣言した型（大文字、引数を含む。例: `NUMBER(10,2)`）。
    pub data_type: String,
    pub nullable: bool,
    /// 既定値の式の原文（sqlparserで検査済み）。
    pub default: Option<String>,
    pub comment: Option<String>,
    /// `WITH MASKING POLICY p [USING (...)]`（`CREATE TABLE` の列だけ）。
    #[serde(default)]
    pub masking: Option<ColumnMasking>,
}

/// 列の定義のマスキングポリシー。`using` の先頭はマスクする列そのもの（Snowflakeと同じ）。
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct ColumnMasking {
    pub policy: Name,
    pub using: Vec<String>,
}

/// タグに設定する名前と文字列値。
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct TagValue {
    pub name: Name,
    pub value: String,
}

/// ポリシーの引数。
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct PolicyArg {
    pub name: String,
    pub data_type: String,
}

/// `ADD` か `DROP` か。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AddOrDrop {
    Add,
    Drop,
}

/// `USE SECONDARY ROLES` の指定。
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SecondaryRoles {
    All,
    None,
    Roles(Vec<String>),
}

/// パラメータの値のリテラル（文字列・整数・真偽値）。型と範囲はコアで検査する。
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParamLiteral {
    Str(String),
    Int(i64),
    Bool(bool),
}

/// `ALTER SESSION|ACCOUNT SET p = v ... | UNSET p, ...`。名前は大文字。
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParamChange {
    Set(Vec<(String, ParamLiteral)>),
    Unset(Vec<String>),
}

/// ユーザーの属性の1項目。`ALTER USER` は既定値とパラメータだけ（段階1Aの最初の範囲）。
/// `CREATE USER ... FROM REGISTRATION` は、ほかに名前・表示名・メールアドレス・コメント・無効化を受け付ける。
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserSetting {
    LoginName(String),
    DisplayName(String),
    Email(String),
    Comment(String),
    Disabled(bool),
    /// `EXTERNAL_ID = (ISSUER = '...', SUBJECT = '...')`（`ALTER USER ... SET` だけ）。
    ExternalId {
        issuer: String,
        subject: String,
    },
    DefaultRole(String),
    /// `('ALL')` なら `true`、`()` なら `false`。
    DefaultSecondaryRoles(bool),
    DefaultWarehouse(String),
    DefaultNamespace(Name),
    Param(String, ParamLiteral),
}

/// `ALTER USER u SET ... | UNSET ...`。`Unset` の名前は大文字（属性かパラメータ）。
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserChange {
    Set(Vec<UserSetting>),
    Unset(Vec<String>),
}

/// `SHOW PARAMETERS ... IN` の範囲。
#[derive(Clone, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParamScope {
    /// 省略または `IN SESSION`。
    #[default]
    Session,
    Account,
    /// `IN USER [u]`（省略は本人）。
    User(Option<String>),
    Warehouse(String),
    Database(String),
    Schema(Name),
    Table(Name),
}

/// 管理系の文。
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub enum Command {
    Sequence {
        mode: Option<CreateMode>,
        if_exists: bool,
        name: Name,
        start: Option<i64>,
        increment: Option<i64>,
        comment: Option<String>,
    },
    CreateFunction {
        mode: CreateMode,
        name: Name,
        args: Vec<(String, String)>,
        return_type: String,
        body: String,
        secure: bool,
        comment: Option<String>,
    },
    CopyInto {
        spec: Box<CopySpec>,
    },
    /// `COPY INTO @stage/path FROM table | (SELECT ...)` (internal stage export).
    CopyExport {
        spec: Box<CopyExportSpec>,
    },
    CreateStorageIntegration {
        mode: CreateMode,
        name: String,
        provider: String,
        enabled: bool,
        allowed_locations: Vec<String>,
        comment: Option<String>,
    },
    CreateAiModel {
        name: Name,
        model_name: String,
        purposes: Vec<String>,
        dimension: Option<u32>,
    },
    CreateMlModel {
        name: Name,
        kind: String,
        season_length: Option<u16>,
        definition: String,
    },
    AlterMlModel {
        name: Name,
    },
    AlterStorageIntegration {
        if_exists: bool,
        name: String,
        enabled: Option<bool>,
        comment: Option<Option<String>>,
        #[serde(default)]
        allowed_locations: Option<Vec<String>>,
    },
    CreatePipe {
        mode: CreateMode,
        name: Name,
        auto_ingest: bool,
        body: String,
        comment: Option<String>,
    },
    AlterPipe {
        if_exists: bool,
        name: Name,
        paused: bool,
    },
    Storage {
        object_type: ObjectType,
        name: Name,
        mode: Option<CreateMode>,
        if_exists: bool,
        settings: Box<StorageOptions>,
    },
    StageFiles {
        action: StageAction,
        name: Name,
        #[serde(default)]
        stage_kind: StageKind,
        path: String,
        pattern: Option<String>,
        local: Option<String>,
        overwrite: bool,
    },
    UseRole {
        name: String,
    },
    UseWarehouse {
        name: String,
    },
    UseDatabase {
        name: String,
    },
    UseSchema {
        name: Name,
    },
    UseSecondaryRoles {
        roles: SecondaryRoles,
    },
    AlterSession {
        change: ParamChange,
    },
    AlterAccount {
        change: ParamChange,
    },
    AlterUser {
        if_exists: bool,
        name: String,
        change: UserChange,
    },
    ShowParameters {
        like: Option<String>,
        scope: ParamScope,
    },
    /// `CREATE USER u [属性] FROM REGISTRATION 'reg_id'`（外部IDは登録待ちの記録から取る。仕様書 §4.1）。
    CreateUserFromRegistration {
        name: String,
        settings: Vec<UserSetting>,
        registration: String,
    },
    /// `CREATE [OR REPLACE] USER [IF NOT EXISTS] u [属性]`（`EXTERNAL_ID` は必須）。
    CreateUser {
        mode: CreateMode,
        name: String,
        settings: Vec<UserSetting>,
    },
    /// `ALTER WAREHOUSE [IF EXISTS] w SET ... | UNSET ... | SUSPEND | RESUME [IF SUSPENDED]`。
    AlterWarehouse {
        if_exists: bool,
        name: String,
        change: WarehouseChange,
    },
    /// `ALTER { DATABASE | SCHEMA } [IF EXISTS] name { SET | UNSET | ... MANAGED ACCESS }`。
    AlterContainer {
        object_type: ObjectType,
        if_exists: bool,
        name: Name,
        change: ContainerChange,
    },
    /// `ALTER { TABLE | VIEW } [IF EXISTS] name ...` のカタログだけの変更。
    AlterRelation {
        object_type: ObjectType,
        if_exists: bool,
        name: Name,
        change: RelationChange,
    },
    /// `ALTER TABLE t { ADD | DROP | RENAME } COLUMN ...`、`ALTER COLUMN c { SET DATA TYPE | DROP NOT NULL }`。
    AlterColumns {
        table: Name,
        change: ColumnAlteration,
    },
    /// `ALTER <種類> [IF EXISTS] name RENAME TO new_name`。
    Rename {
        object_type: ObjectType,
        if_exists: bool,
        name: Name,
        new_name: Name,
    },
    ShowRegistrations,
    /// `SHOW LIMITS`（費用の上限と使用量。ACCOUNTADMINだけ。仕様書 §6.4）。
    ShowLimits,
    ReconcileOperation {
        id: String,
    },
    /// `SHOW OPERATIONS [LIKE '...'] [ID = 'op_id']`（本人の操作の状態。仕様書 §3.6.7）。
    ShowOperations {
        like: Option<String>,
        id: Option<String>,
    },
    CreateRole {
        mode: CreateMode,
        name: String,
        comment: Option<String>,
    },
    CreateWarehouse {
        mode: CreateMode,
        name: String,
        options: WarehouseOptions,
    },
    /// `CREATE [OR REPLACE] RESOURCE MONITOR [IF NOT EXISTS] m WITH CREDIT_QUOTA = n
    /// TRIGGERS ON p PERCENT DO NOTIFY|SUSPEND|SUSPEND_IMMEDIATE ...`（仕様書 §9.13.3）。
    CreateResourceMonitor {
        mode: CreateMode,
        name: String,
        credit_quota: u64,
        triggers: Vec<ResourceMonitorTrigger>,
    },
    CreateDatabase {
        mode: CreateMode,
        name: String,
        data_retention_time_in_days: Option<i64>,
        comment: Option<String>,
    },
    CreateSchema {
        mode: CreateMode,
        name: Name,
        managed_access: bool,
        data_retention_time_in_days: Option<i64>,
        comment: Option<String>,
    },
    CreateTable {
        mode: CreateMode,
        name: Name,
        columns: Vec<ColumnDef>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        keys: Vec<TableKey>,
        comment: Option<String>,
    },
    /// `CREATE TABLE t LIKE src`。列の定義だけを写す。
    CreateTableLike {
        mode: CreateMode,
        name: Name,
        source: Name,
    },
    CreateView {
        mode: CreateMode,
        secure: bool,
        name: Name,
        columns: Vec<String>,
        /// `columns` と同じ並びの列のコメント（列の並びがなければ空）。
        column_comments: Vec<Option<String>>,
        /// `AS` の後のSELECTの原文（sqlparserで検査済み）。
        query: String,
        comment: Option<String>,
    },
    /// `CREATE STREAM s ON TABLE t [APPEND_ONLY = TRUE | FALSE]`（仕様書 §9.13.1）。
    CreateStream {
        mode: CreateMode,
        name: Name,
        source: Name,
        append_only: bool,
        comment: Option<String>,
    },
    /// `WRITE WAP <candidate> AS INSERT INTO <table> ... VALUES (...)`（仕様書 §9.13.4）。
    WapWrite {
        name: String,
        table: Name,
        sql: String,
    },
    /// `SHOW WAPS ON <table>`。
    ShowWaps {
        table: Name,
    },
    /// `AUDIT WAP <candidate> ON <table> EXPECT ROWS = <n>`。
    WapAudit {
        name: String,
        table: Name,
        expected_rows: u64,
    },
    /// `PUBLISH WAP <candidate> ON <table>`。
    WapPublish {
        name: String,
        table: Name,
    },
    /// `DISCARD WAP <candidate> ON <table>`。
    WapDiscard {
        name: String,
        table: Name,
    },
    /// `CREATE [OR REPLACE] TASK t WAREHOUSE = w [SCHEDULE = 'n MINUTE[S]' | AFTER p] [WHEN SYSTEM$STREAM_HAS_DATA('s')] AS <DML>`
    /// （仕様書 §9.13.2）。
    CreateTask {
        mode: CreateMode,
        name: Name,
        warehouse: Name,
        schedule_minutes: Option<u32>,
        after: Option<Name>,
        when_stream: Option<Name>,
        body: String,
        comment: Option<String>,
    },
    /// `ALTER TASK [IF EXISTS] t RESUME | SUSPEND`。
    AlterTask {
        if_exists: bool,
        name: Name,
        action: TaskAction,
    },
    /// `EXECUTE TASK t`（根の手動実行）。
    ExecuteTask {
        name: Name,
    },
    CreatePolicy {
        policy_type: PolicyType,
        mode: CreateMode,
        name: Name,
        args: Vec<PolicyArg>,
        return_type: String,
        /// `->` の後の式の原文（sqlparserで検査済み）。
        body: String,
        comment: Option<String>,
    },
    /// `ALTER MASKING|ROW ACCESS POLICY [IF EXISTS] p SET BODY -> expr`。
    AlterPolicyBody {
        policy_type: PolicyType,
        #[serde(default)]
        if_exists: bool,
        name: Name,
        body: String,
    },
    /// `ALTER MASKING|ROW ACCESS POLICY [IF EXISTS] p SET COMMENT = '...' | UNSET COMMENT`（`None` は `UNSET`）。
    AlterPolicyComment {
        policy_type: PolicyType,
        if_exists: bool,
        name: Name,
        comment: Option<String>,
    },
    /// `ALTER TABLE t MODIFY COLUMN c SET MASKING POLICY p [USING (...)] [FORCE]`（`policy` が `None` なら `UNSET`）。
    /// `force` は、列に割り当て済みのポリシーを同じ文の中で置き換える。
    AlterColumnMasking {
        table: Name,
        column: String,
        policy: Option<Name>,
        using: Vec<String>,
        #[serde(default)]
        force: bool,
    },
    /// `ALTER TABLE|VIEW t ADD|DROP ROW ACCESS POLICY p [ON (cols)]`。
    AlterRowAccess {
        action: AddOrDrop,
        object_type: ObjectType,
        target: Name,
        policy: Name,
        columns: Vec<String>,
    },
    /// `CREATE [OR REPLACE] TAG [IF NOT EXISTS] t [COMMENT = '...']`。
    CreateTag {
        mode: CreateMode,
        name: Name,
        comment: Option<String>,
    },
    /// `ALTER TAG [IF EXISTS] t SET|UNSET MASKING POLICY [p]`（仕様書 §9.10.1）。
    AlterTagMasking {
        if_exists: bool,
        name: Name,
        set: bool,
        policy: Option<Name>,
    },
    /// `ALTER TABLE t [MODIFY COLUMN c] SET TAG tag = 'value' [, ...]`。
    SetTag {
        table: Name,
        column: Option<String>,
        tags: Vec<TagValue>,
    },
    /// `ALTER TABLE t [MODIFY COLUMN c] UNSET TAG tag [, ...]`。
    UnsetTag {
        table: Name,
        column: Option<String>,
        tags: Vec<Name>,
    },
    Drop {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<Vec<String>>,
        object_type: ObjectType,
        if_exists: bool,
        name: Name,
    },
    GrantRole {
        role: String,
        to: Grantee,
    },
    RevokeRole {
        role: String,
        from: Grantee,
    },
    Grant {
        privileges: Privileges,
        on: GrantOn,
        to: String,
        with_grant_option: bool,
    },
    Revoke {
        grant_option_for: bool,
        privileges: Privileges,
        on: GrantOn,
        from: String,
        cascade: bool,
    },
    GrantOwnership {
        on: GrantOn,
        to: String,
        current_grants: Option<CurrentGrants>,
    },
    ShowGrants {
        target: ShowGrants,
    },
    Clone {
        object_type: ObjectType,
        mode: CreateMode,
        name: Name,
        source: Name,
        selector: Option<String>,
        copy_grants: bool,
    },
    Undrop {
        object_type: ObjectType,
        name: Name,
    },
    Swap {
        object_type: ObjectType,
        name: Name,
        other: Name,
    },
    Show {
        kind: ShowKind,
        #[serde(default)]
        history: bool,
        like: Option<String>,
        scope: ShowIn,
        /// `STARTS WITH '...'`・`LIMIT n [FROM '...']`（段階1A）。
        #[serde(default)]
        page: ShowPage,
    },
    /// `SHOW POLICY REFERENCES FOR POLICY p`（仕様書 §9.10。段階1A）。
    ShowPolicyReferences {
        policy: Name,
    },
    Describe {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<Vec<String>>,
        object_type: ObjectType,
        name: Name,
    },
    /// `TRUNCATE [TABLE] [IF EXISTS] t`（ウェアハウスで実行する）。
    Truncate {
        if_exists: bool,
        name: Name,
    },
    /// `ALTER TABLE t CLUSTER BY (col [, ...])`（ウェアハウスで実行する手動の保守）。
    ClusterBy {
        table: Name,
        columns: Vec<String>,
    },
    /// `ALTER TABLE t DROP CLUSTERING KEY`（ウェアハウスで実行する手動の保守）。
    DropClusteringKey {
        table: Name,
    },
    /// `ALTER TABLE t COMPACT`（ウェアハウスで実行する手動の保守）。
    Compact {
        table: Name,
    },
    /// `BEGIN`・`START TRANSACTION`（`FEATURE_NOT_SUPPORTED`。仕様書 §9.11）。
    Begin,
    Commit,
    Rollback,
}

impl Command {
    /// 振り分け先。
    pub const fn route(&self) -> Route {
        match self {
            Command::CopyInto { .. }
            | Command::CopyExport { .. }
            | Command::Truncate { .. }
            | Command::ClusterBy { .. }
            | Command::DropClusteringKey { .. }
            | Command::Compact { .. } => Route::Warehouse,
            _ => Route::Control,
        }
    }

    /// 必要な能力（仕様書 §9）。
    pub const fn capabilities(&self) -> Capabilities {
        match self {
            Command::UseRole { .. }
            | Command::UseWarehouse { .. }
            | Command::UseDatabase { .. }
            | Command::UseSchema { .. }
            | Command::UseSecondaryRoles { .. }
            | Command::AlterSession { .. }
            | Command::ShowParameters { .. }
            | Command::ShowRegistrations
            | Command::ShowLimits
            | Command::ShowOperations { .. }
            | Command::ShowGrants { .. }
            | Command::Show { .. }
            | Command::ShowWaps { .. }
            | Command::ShowPolicyReferences { .. }
            | Command::Describe { .. } => Capabilities::READ,
            Command::WapWrite { .. } | Command::WapPublish { .. } | Command::WapDiscard { .. } => {
                Capabilities::WRITE
            }
            Command::WapAudit { .. } => Capabilities::READ.union(Capabilities::WRITE),
            Command::CreateMlModel { .. } | Command::AlterMlModel { .. } => {
                Capabilities::ADMIN.union(Capabilities::READ)
            }
            Command::StageFiles {
                action: StageAction::Get | StageAction::List,
                ..
            } => Capabilities::READ,
            Command::CopyInto { .. } | Command::StageFiles { .. } | Command::Truncate { .. } => {
                Capabilities::WRITE
            }
            Command::CopyExport { .. } => Capabilities::READ.union(Capabilities::WRITE),
            Command::ClusterBy { .. }
            | Command::DropClusteringKey { .. }
            | Command::Compact { .. } => Capabilities::ADMIN,
            Command::Begin | Command::Commit | Command::Rollback => Capabilities::NONE,
            _ => Capabilities::ADMIN,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum StageAction {
    List,
    Remove,
    Put,
    Get,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StageKind {
    #[default]
    Named,
    User,
    Table,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize, Default)]
pub struct StorageOptions {
    pub options: alloc::collections::BTreeMap<String, String>,
    pub format: Option<Name>,
    pub comment: Option<String>,
    pub url: Option<String>,
    pub credentials: Option<StageCredentials>,
    #[serde(default)]
    pub integration: Option<Name>,
}

/// Source span is used to replace the entire credential clause before journaling.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct StageCredentials {
    pub start: usize,
    pub end: usize,
    pub values: alloc::collections::BTreeMap<String, String>,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct CopySpec {
    pub target: Name,
    pub columns: Vec<String>,
    pub stage: Name,
    #[serde(default)]
    pub stage_kind: StageKind,
    pub path: String,
    pub files: Vec<String>,
    pub pattern: Option<String>,
    pub format: Option<Name>,
    pub options: alloc::collections::BTreeMap<String, String>,
    pub on_error: String,
    pub match_by: String,
    pub force: bool,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct CopyExportSpec {
    pub stage: Name,
    #[serde(default)]
    pub stage_kind: StageKind,
    pub path: String,
    pub from_table: Option<Name>,
    pub query: Option<String>,
    pub format: Option<Name>,
    pub options: alloc::collections::BTreeMap<String, String>,
}

/// An immutable selection. Credentials and signed URLs never enter the journal.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct CopyFile {
    pub name: String,
    pub location: String,
    pub etag: String,
    pub size: u64,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct CopyBatch {
    pub stamp: String,
    pub files: Vec<CopyFile>,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct CopyResult {
    pub file: CopyFile,
    pub parsed: u64,
    pub loaded: u64,
    pub errors: u64,
    pub status: String,
}
