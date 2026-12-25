//! アカウントの状態（カタログ・セッション・公開前のテーブル）と、それを変える記録（[`Entry`]）。
//!
//! Account DO（権限の正本）は、状態を変えた記録だけを順に永続化する。記録の数が**権限の版**になる。
//! ウェアハウスのDOは同じ記録を同じ順に適用して写しを作り、文ごとに版を照合して追いつく（段階0の計画07、
//! ADR-0001 §3）。記録の適用は決定的にする: 時刻とIDの種は記録に含め、wasmの中で時刻・乱数を使わない。
//!
//! 記録はコマンドの再実行なので、正本と写しは同じ版のコアで動かす（版の違うコアでは結果が変わり得る）。

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{Value as Json, json};
use shirokuma_contracts::capability::{Capabilities, Route};
use shirokuma_contracts::command::Command;
use shirokuma_contracts::result::ResultSet;
use shirokuma_core::catalog::{
    BootstrapConfig, Catalog, DefaultSecondaryRoles, FirstAdmin, LoginOutcome, SystemRoles,
    UserDetail, UserExtras,
};
use shirokuma_core::error::{Error, ErrorCode, Result};
use shirokuma_core::id::{
    ExternalId, IdAllocator, ObjectId, OperationId, RegistrationId, Timestamp,
};
use shirokuma_core::ident::Ident;
use shirokuma_core::kind::ObjectKind;
use shirokuma_core::operation::{
    Begun, Ledger, OperationKind, OperationRequest, OperationState, request_hash,
};
use shirokuma_core::param::Param;
use shirokuma_core::session::Session;
use shirokuma_core::usage::{Grant, Limit, Limits, Usage};
use shirokuma_core::warehouse::WarehouseEvent;
use shirokuma_sql::bind::{Bound, bind_with_history_stage};
use shirokuma_sql::classify::NameScope;
use shirokuma_sql::control::{
    Control, Outcome, PendingColumns, PendingTable, PhysicalColumnChange,
};
use shirokuma_sql::definitions::CatalogDefinitions;
use shirokuma_sql::operations::{
    format_operation_id, principal_key, show_operations, statement_label,
};
use shirokuma_sql::{Statement, parse, parse_ddl_version};

/// 128ビットの値（JSONでは32桁の16進の文字列。JSの数値では表せないため）。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct U128(pub u128);

impl Serialize for U128 {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_str(&format!("{:032x}", self.0))
    }
}

impl<'de> Deserialize<'de> for U128 {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        let hex: String = s.chars().filter(|c| *c != '-').collect();
        if hex.len() != 32 {
            return Err(serde::de::Error::custom("expected 32 hex digits"));
        }
        u128::from_str_radix(&hex, 16)
            .map(U128)
            .map_err(serde::de::Error::custom)
    }
}

/// 状態を変える記録。正本はこの形のまま永続化し、写しに渡す。
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Entry {
    ReserveSequences {
        ids: BTreeMap<U128, u64>,
    },
    /// オフライン復元時に正本の末尾に加える。未確定の操作に固定した実行情報は残す。
    InvalidateSessions,
    ExecuteColumns {
        #[serde(default)]
        ddl_v2: bool,
        session: String,
        sql: String,
        operation: U128,
        seed: U128,
        now: i64,
        client_operation: bool,
    },
    ClaimColumns {
        operation: U128,
        plan: Option<ColumnPlan>,
        failure: Option<Json>,
        now: i64,
    },
    RejectColumns {
        operation: U128,
        now: i64,
    },
    ColumnProof {
        #[serde(default)]
        actor: Option<U128>,
        session: String,
        operation: U128,
        proof: Option<ColumnPlan>,
        now: i64,
    },
    StepCtas {
        #[serde(default)]
        actor: Option<U128>,
        session: String,
        operation: U128,
        step: CtasStep,
        now: i64,
    },
    AdmitCtas {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        query_id: Option<U128>,
        session: String,
        operation: U128,
        sql: String,
        seed: U128,
        now: i64,
        input: Option<CtasInput>,
    },
    PrepareClone {
        session: String,
        operation: U128,
        sql: String,
        seed: U128,
        now: i64,
    },
    StepClone {
        session: String,
        operation: U128,
        action: CloneAction,
        actor: Option<U128>,
        now: i64,
    },
    PrepareCreate {
        #[serde(default)]
        ddl_v2: bool,
        session: String,
        operation: U128,
        sql: String,
        seed: U128,
        now: i64,
    },
    PrepareStream {
        session: String,
        operation: U128,
        sql: String,
        seed: U128,
        now: i64,
    },
    PublishStream {
        session: String,
        operation: U128,
        source: StreamSource,
        now: i64,
    },
    /// 学習済み ML モデルの成果物と可視範囲を、原子的に公開・再学習する。
    PublishMl {
        session: String,
        sql: String,
        proof: String,
        artifact: String,
        operation: U128,
        seed: U128,
        now: i64,
    },
    AbandonStream {
        session: String,
        operation: U128,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        failure: Option<Json>,
        now: i64,
    },
    /// Task の予定を確かめ、期限の来た根を起動する。
    TaskTick {
        now: i64,
    },
    /// Resource Monitor の閾値を確かめ、通知・停止を記録する（仕様書 §9.13.3）。
    ResourceTick {
        now: i64,
    },
    /// Task 実行の条件判定・認可の失敗・スキップを記録する。
    TaskStep {
        run: U128,
        action: TaskStepAction,
        now: i64,
    },
    /// Pipe の予定確認。
    PipeTick {
        now: i64,
    },
    /// Pipe 実行の失敗を記録する。
    PipeStep {
        run: U128,
        action: TaskStepAction,
        now: i64,
    },
    /// Stage 書き出しの予約（認可と出力計画を保存）。
    PrepareExport {
        session: String,
        operation: U128,
        sql: String,
        now: i64,
    },
    /// Stage 書き出しの内容を確定（ファイル送信前）。
    ExportReady {
        operation: U128,
        result: ExportResult,
        now: i64,
    },
    /// Stage 書き出しの完了。
    FinishExport {
        session: String,
        operation: U128,
        now: i64,
    },
    /// Stage 書き出しの失敗。
    FailExport {
        session: String,
        operation: U128,
        error: Json,
        now: i64,
    },
    /// Task の予定の1分の長さ（開発・試験用。既定 60 秒）。
    SetTaskTiming {
        minute_millis: i64,
    },
    AdminCreateProof {
        session: String,
        actor: U128,
        operation: U128,
        proof: Option<CreateProof>,
        now: i64,
    },
    FinishCreate {
        session: String,
        operation: U128,
        proof: Option<CreateProof>,
        now: i64,
    },
    InsertStep {
        session: String,
        operation: U128,
        epoch: u32,
        action: InsertAction,
        now: i64,
    },
    AdmitInsert {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        query_id: Option<U128>,
        session: String,
        operation: U128,
        sql: String,
        pin: Option<InsertPin>,
        now: i64,
    },
    // A distinct variant keeps the existing admission journal byte-compatible and prevents
    // an older binary silently discarding the expected object ID on a new upload.
    AdmitUpload {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        query_id: Option<U128>,
        session: String,
        operation: U128,
        object_id: U128,
        sql: String,
        pin: Option<InsertPin>,
        now: i64,
    },
    LeaseInsert {
        session: String,
        operation: U128,
        epoch: u32,
        now: i64,
    },
    /// Internal durable boundary preceding the first catalog send (step 5 supplies the writer).
    ClaimDataIntent {
        session: String,
        intent: DataIntent,
        now: i64,
    },
    /// Persist the catalog evidence and the administrator who requested the inspection.
    DataProof {
        session: String,
        actor: U128,
        operation: U128,
        proof: String,
        now: i64,
    },
    /// WAP（仕様書 §9.13.4）の受付・ピン・準備・結果・照合。
    WapWriteAdmit {
        session: String,
        operation: U128,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        query_id: Option<U128>,
        sql: String,
        now: i64,
    },
    WapWritePin {
        session: String,
        operation: U128,
        pin: WapEnginePin,
        now: i64,
    },
    WapWritePrepared {
        session: String,
        operation: U128,
        body: String,
        snapshot_id: String,
        rows: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        columns: Vec<String>,
        now: i64,
    },
    WapAuditAdmit {
        session: String,
        operation: U128,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        query_id: Option<U128>,
        sql: String,
        now: i64,
    },
    WapAuditResult {
        session: String,
        operation: U128,
        epoch: u32,
        rows: String,
        now: i64,
    },
    WapPublishAdmit {
        session: String,
        operation: U128,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        query_id: Option<U128>,
        sql: String,
        now: i64,
    },
    WapPublishPin {
        session: String,
        operation: U128,
        pin: WapEnginePin,
        now: i64,
    },
    WapPublishPrepared {
        session: String,
        operation: U128,
        body: String,
        snapshot_id: String,
        timestamp_ms: i64,
        now: i64,
    },
    WapDiscardAdmit {
        session: String,
        operation: U128,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        query_id: Option<U128>,
        sql: String,
        now: i64,
    },
    WapDiscardPrepared {
        session: String,
        operation: U128,
        body: String,
        now: i64,
    },
    WapProof {
        session: String,
        operation: U128,
        epoch: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        actor: Option<U128>,
        proof: String,
        now: i64,
    },
    WapFail {
        session: String,
        operation: U128,
        epoch: u32,
        error: Json,
        now: i64,
    },
    /// アカウントを作る（最初の記録）。
    Bootstrap {
        account: String,
        admin_user: String,
        /// 最初の管理者の外部IDの発行元。
        issuer: String,
        seed: U128,
        now: i64,
        /// 真なら、最初の管理者を決めずに、一度だけ使えるセットアップ用の資格情報で作る（仕様書 §4.1）。
        /// 資格情報の検証はコアの外（エッジ）で行い、通った人を [`Entry::CompleteSetup`] で管理者にする。
        #[serde(default)]
        setup_credential: bool,
        /// 記録の形式（[`LOG_FORMAT`]）。省いた記録（形式0）は、段階1Aの1A-01の前に作ったアカウント。
        #[serde(default)]
        format: u32,
        /// デプロイ時に設定した最初の管理者の外部IDの `sub`（発行者は `issuer`）。省くと `admin_user` を `sub` に
        /// する（開発用）。`setup_credential` が真なら使わない。
        #[serde(default)]
        admin_subject: Option<String>,
    },
    /// セットアップ用の資格情報を示した人を、最初の管理者（ACCOUNTADMIN）にする。
    ///
    /// `credential` は資格情報の要約（SHA-256の16進）。一度使った資格情報は二度と使えない。セットアップが済んだ
    /// 後に、まだ使っていない資格情報（デプロイの所有者が再発行した）が示されたら、管理者の復旧として扱う
    /// （再発行と管理者の作成を1つの記録で行う。この記録が復旧の監査の記録になる。仕様書 §4.1）。
    /// 省いた記録（1A-01のステップ4の前）は、資格情報を数えない。
    CompleteSetup {
        name: String,
        issuer: String,
        subject: String,
        seed: U128,
        now: i64,
        #[serde(default)]
        credential: Option<String>,
    },
    /// 認証済みの外部ID `(issuer, subject)` でセッションを開く（仕様書 §4.1）。利用者がいなければ登録待ちにする
    /// （SQLの権限は何も持たない）。`key` は呼び出し側が作る推測できない値。
    OpenSessionFor {
        key: String,
        issuer: String,
        subject: String,
        display_name: Option<String>,
        seed: U128,
        now: i64,
    },
    /// 利用者を作る（開発用。計画08のログインと `CREATE USER ... FROM REGISTRATION` が入るまでの代わり）。
    /// 外部IDを登録待ちにしてから、`session` の主体で利用者にする（コアの判定を通る）。
    DevCreateUser {
        session: String,
        name: String,
        issuer: String,
        subject: String,
        default_role: Option<String>,
        /// `DEFAULT_SECONDARY_ROLES` を空にする。
        no_secondary_roles: bool,
        seed: U128,
        now: i64,
    },
    /// セッションを開く。`key` は呼び出し側が作る推測できない値。
    OpenSession {
        key: String,
        user: String,
    },
    /// 制御プレーンの文。
    ///
    /// `operation` は操作ID（UUIDv7）。状態を変える文（能力が ADMIN の文）は、操作の台帳に子要求のない操作
    /// として、変更と同じ記録で確定する（仕様書 §3.6.2）。同じ操作IDの再送は、文を実行し直さずに最初の結果を返す。
    /// `client_operation` が真なら、操作IDはクライアントが作ったもの（再送に使う）で、失敗も「不成立」として
    /// 記録する（再送には同じエラーを返す）。偽ならエッジが作ったもので、失敗は記録しない。
    Execute {
        #[serde(default)]
        ddl_v2: bool,
        session: String,
        sql: String,
        operation: U128,
        seed: U128,
        now: i64,
        #[serde(default)]
        client_operation: bool,
    },
    /// Iceberg側のテーブルを作った後の公開。`schema_id` は作成の応答のIceberg側のschema ID。
    PublishTable {
        session: String,
        operation: U128,
        now: i64,
        #[serde(default)]
        schema_id: Option<i32>,
    },
    /// 旧い公開経路（操作IDなしの CREATE TABLE）で作った空表の物理UUIDを記録する。
    RegisterTableData {
        table: U128,
        table_uuid: String,
    },
    /// 公開しない（Iceberg側のテーブルは回収に回す）。
    AbandonTable {
        session: String,
        operation: U128,
        now: i64,
    },
    /// Icebergに列の変更をコミットした後の公開。`schema_id` はコミット後のschema ID、`added_field` は追加した列のfield ID。
    PublishColumns {
        session: String,
        operation: U128,
        now: i64,
        schema_id: i32,
        #[serde(default)]
        added_field: Option<u32>,
        /// 変更を当てる前のIceberg側のschema ID。公開できなかったときに、公開済みのschema IDを
        /// 持たないテーブルの読み取りをこれで固定する。
        #[serde(default)]
        base_schema_id: Option<i32>,
    },
    /// 列の変更を公開しない（Iceberg側にコミットしていても、公開済みのschema IDで読むので見えない）。
    AbandonColumns {
        session: String,
        operation: U128,
        now: i64,
    },
    /// ウェアハウスの実体（ウェアハウスのDO）が知らせる出来事（仕様書 §6.3）。`warehouse` はオブジェクトID、
    /// `event` は [`WarehouseEvent::from_report`] の名前。状態が変わったときだけ記録する。停止中のクエリの到着で
    /// `AUTO_RESUME = FALSE` なら `WAREHOUSE_SUSPENDED`（記録しない）。
    WarehouseEvent {
        warehouse: U128,
        event: String,
        now: i64,
        /// 知らせた門の名前。停止中になったら、この門の稼働だけを閉じる（費用の上限。仕様書 §6.4）。
        #[serde(default)]
        gate: Option<String>,
    },
    /// 費用の上限（デプロイの設定。仕様書 §6.4）。ホストが起動のたびに設定と比べ、違えば記録する。
    SetLimits {
        #[serde(default)]
        max_instances: Option<u32>,
        #[serde(default)]
        daily_run_seconds: Option<u64>,
        #[serde(default)]
        storage_bytes: Option<u64>,
        #[serde(default)]
        warm_pool: u32,
    },
    /// インスタンスの起動の許可を求め、許されたら稼働を記録する（費用の上限。仕様書 §6.4）。`instance` は
    /// インスタンスの名前（ウェアハウスのDOが決める）。許されなければ記録しない（応答の `granted` が偽）。
    ///
    /// `replaces` があれば、その名前で動いている稼働を `instance` に付け替える（`CREATE OR REPLACE` で動いている実体を
    /// 使い続ける。枠を空けないので断らない）。`replaces` が動いていなければ、ふつうの起動として許可を求める。
    InstanceStart {
        instance: String,
        size: String,
        now: i64,
        #[serde(default)]
        replaces: Option<String>,
    },
    /// インスタンスの停止。動いていなければ記録しない。
    InstanceStop {
        instance: String,
        now: i64,
    },
    /// 門 `gate` のサイズ `size` の実体を止めた（どのオブジェクトIDで記録したか門が分からない）。その門とサイズの
    /// 稼働を、オブジェクトIDによらず閉じる。
    GateInstanceStop {
        gate: String,
        size: String,
        now: i64,
    },
    /// コミットが書いたファイルのバイト数（保存量。仕様書 §6.4）。
    StorageAdded {
        bytes: u64,
    },
    GcCheckpoint {
        generation: u64,
        now: i64,
        roots: BTreeSet<String>,
        finish: bool,
        #[serde(default)]
        storage_bytes: Option<String>,
    },
}

/// 記録の適用の結果。
#[derive(Clone, PartialEq, Debug)]
pub struct Applied {
    /// 状態が変わったか。変わらなかった記録は永続化しない（版も上げない）。
    pub changed: bool,
    pub reply: Json,
}

/// 記録ごとに渡す種からIDを作る（再適用で同じIDになる）。
struct SeededIds {
    seed: u128,
    next: u128,
}

impl IdAllocator for SeededIds {
    fn allocate(&mut self) -> ObjectId {
        let id = self.seed.wrapping_add(self.next);
        self.next += 1;
        ObjectId(id)
    }
}

fn time_in(format: u32, now: i64) -> Timestamp {
    if format >= 1 {
        Timestamp(now.saturating_mul(1000))
    } else {
        Timestamp(now)
    }
}

fn internal(msg: impl Into<String>) -> Error {
    Error::new(ErrorCode::InternalError, msg)
}

fn request_context(catalog: &Catalog, session: &Session) -> String {
    let id = |id: Option<ObjectId>| id.map(|id| format!("{:032x}", id.0)).unwrap_or_default();
    let params = [
        Param::Timezone,
        Param::QuotedIdentifiersIgnoreCase,
        Param::DateInputFormat,
        Param::DateOutputFormat,
        Param::TimestampInputFormat,
        Param::TimestampOutputFormat,
        Param::BinaryInputFormat,
        Param::BinaryOutputFormat,
        Param::RowsPerResultset,
    ]
    .into_iter()
    .map(|p| {
        format!(
            "{}={}",
            p.name(),
            catalog.session_param(session, p).display()
        )
    })
    .collect::<Vec<_>>()
    .join("\u{0}");
    format!(
        "db={}\u{0}schema={}\u{0}warehouse={}\u{0}{params}",
        id(session.database),
        id(session.schema),
        id(session.warehouse)
    )
}

/// 新しく作るアカウントの記録の形式。形式はアカウントを作る記録（[`Entry::Bootstrap`]）に残し、
/// 記録をすべて適用し直したときに、受け付けたときと同じ判定になるようにする。
///
/// - 形式0: 段階1Aの1A-01の前。`now` はエッジの時計のミリ秒のまま（コアはマイクロ秒として扱っていた）。
///   登録待ちの受付の頻度の上限はない。
/// - 形式1: `now` はミリ秒で、コアにはマイクロ秒に直して渡す。登録待ちの受付の頻度の上限（1時間）がある。
///
/// 形式0のアカウントは、受け付けた記録を後から拒否しないよう、そのままの判定を続ける（移行は1A-10の
/// バージョンアップの手順で扱う）。
pub const LOG_FORMAT: u32 = 1;

mod gc;
mod recovery;
pub use recovery::DataIntent;
mod ctas;
pub use ctas::{CtasInput, CtasStep};
mod stream;
pub use stream::StreamSource;
mod ml;
mod resource;
mod task;
pub use task::TaskStepAction;
mod clone;
mod metering;
pub use clone::CloneAction;
mod create;
pub use create::CreateProof;
mod columns;
pub use columns::ColumnPlan;
mod snapshots;
pub use snapshots::StatementSnapshot;
use snapshots::WriteIdentity;
mod copy;
mod export;
mod insert;
mod pipe;
mod wap;
pub use export::{ExportOptions, ExportPlan, ExportResult, PendingExport};
use insert::AdmittedInsert;
pub use insert::{InsertAction, InsertPin};
pub use wap::WapEnginePin;

/// アカウントの状態。
#[derive(Default)]
pub struct Account {
    clones: BTreeMap<OperationId, clone::Reservation>,
    gc_owned: BTreeMap<ObjectId, (String, String)>,
    gc_at: Option<i64>,
    gc_roots: BTreeSet<String>,
    catalog: Option<Catalog>,
    sessions: BTreeMap<String, Session>,
    /// Task 実行のロールだけのセッション（記録の適用でカタログから作り直す）。
    task_sessions: BTreeMap<String, Session>,
    pending: BTreeMap<u128, PendingTable>,
    pending_streams: BTreeMap<u128, shirokuma_sql::control::PendingStream>,
    ctas: BTreeMap<OperationId, ctas::CtasIntent>,
    create_sessions: BTreeMap<OperationId, (Session, ExternalId)>,
    column_plans: BTreeMap<OperationId, ColumnPlan>,
    pending_columns: BTreeMap<u128, PendingColumns>,
    version: u64,
    format: u32,
    /// 使ったセットアップ用の資格情報の要約。
    used_credentials: BTreeSet<String>,
    /// 制御プレーンの操作の台帳（仕様書 §3.6.2、§3.6.7）。
    ledger: Ledger,
    inserts: BTreeMap<OperationId, AdmittedInsert>,
    statement_snapshots: BTreeMap<U128, StatementSnapshot>,
    /// WAP publish snapshots proven by the Account, keyed by table and snapshot ID.
    /// The visibility boundary is the journal millisecond of the successful proof.
    snapshot_visibility: BTreeMap<ObjectId, BTreeMap<i64, i64>>,
    data_intents: BTreeMap<OperationId, DataIntent>,
    /// WAP 候補の処理中の意図（仕様書 §9.13.4）。未決着の間は書き込み・回収を止める。
    wap: BTreeMap<OperationId, wap::WapPending>,
    /// 実行中の Stage 書き出しの計画と結果。
    exports: BTreeMap<OperationId, PendingExport>,
    /// 費用の上限と使用量（仕様書 §6.4）。
    usage: Usage,
    metering: metering::Metering,
    /// ML 学習の公開操作の再送を冪等にする（記録から再生できる）。
    ml_publish: BTreeMap<u128, ml::MlPublishRecord>,
}

/// 許可の応答（`renew_at` はミリ秒）。
fn grant_json(g: Grant) -> Json {
    json!({ "granted": true, "renew_at": g.renew_at.map(|t| t.0.div_euclid(1000)) })
}

/// 拒否の応答。
fn denial_json(l: Limit) -> Json {
    json!({ "granted": false, "limit": l.as_str(), "message": l.message() })
}

/// 費用の上限の拒否（エラー）。
pub fn limit_error(l: Limit) -> Error {
    Error::new(ErrorCode::ResourceLimitExceeded, l.message())
}

impl Account {
    pub fn new() -> Account {
        Account::default()
    }

    /// 権限の版（状態を変えた記録の数）。
    pub fn version(&self) -> u64 {
        self.version
    }

    fn catalog(&self) -> Result<&Catalog> {
        self.catalog
            .as_ref()
            .ok_or_else(|| internal("the account is not bootstrapped"))
    }

    /// 記録の `now`（エッジの時計のミリ秒）をコアの時刻にする（[`LOG_FORMAT`]）。
    fn time(&self, now: i64) -> Timestamp {
        time_in(self.format, now)
    }

    fn session(&self, key: &str) -> Result<&Session> {
        self.sessions
            .get(key)
            .or_else(|| self.task_sessions.get(key))
            .ok_or_else(|| Error::new(ErrorCode::ObjectNotFound, "Session does not exist."))
    }

    fn refresh_task_sessions(&mut self) {
        self.task_sessions.clear();
        if let Some(catalog) = &self.catalog {
            for run in catalog
                .task_runs()
                .filter(|r| r.state == shirokuma_core::catalog::TaskRunState::Running)
            {
                self.task_sessions.insert(
                    format!("task:{:032x}", run.run_id.0),
                    catalog.task_session(run),
                );
            }
            for run in catalog
                .pipe_runs()
                .filter(|r| r.state == shirokuma_core::catalog::PipeRunState::Running)
            {
                self.task_sessions.insert(
                    format!("pipe:{:032x}", run.run_id.0),
                    catalog.pipe_session(run),
                );
            }
        }
    }

    /// 記録を適用する。エラーのときは状態を変えない。
    pub fn apply(&mut self, entry: &Entry) -> Result<Applied> {
        if self.gc_at.is_some() && !matches!(entry, Entry::GcCheckpoint { finish: true, .. }) {
            return Err(Error::new(
                ErrorCode::CatalogVersionChanged,
                "GC publication fence active",
            ));
        }
        let before = metering::Snapshot::before(self, entry);
        // 起動の直前にも期限を確かめ、閾値に達していれば起動を拒否する。
        let mut effects = if let Entry::InstanceStart { now, .. } = entry {
            let at = self.time(*now);
            self.reconcile_resource_monitors(at)?
        } else {
            resource::MonitorEffects::default()
        };
        let mut applied = self.apply_inner(entry)?;
        if let Some(now) = resource::entry_time_ms(entry) {
            let at = self.time(now);
            let post = self.reconcile_resource_monitors(at)?;
            effects.changed |= post.changed;
            effects.reconcile.extend(post.reconcile);
            effects.abort.extend(post.abort);
            if effects.changed {
                applied.changed = true;
            }
            Self::merge_monitor_effects(&mut applied.reply, &effects);
            if let Entry::WarehouseEvent { warehouse, .. } = entry
                && let Ok(state) = self.warehouse_state(ObjectId(warehouse.0))
            {
                applied.reply["warehouse"] = state;
            }
        }
        self.refresh_task_sessions();
        if applied.changed {
            if let Some(before) = before {
                before.record(self);
            }
            if let Entry::FinishCreate { operation, .. } | Entry::StepCtas { operation, .. } = entry
                && let Some(op) = self.ledger.operation(OperationId(operation.0))
            {
                for child in &op.children {
                    if let shirokuma_core::operation::ChildTarget::NewTable {
                        object,
                        namespace,
                        ..
                    } = &child.target
                        && let Some(proof) = &child.committed
                    {
                        self.gc_owned
                            .insert(*object, (namespace.clone(), proof.table_uuid.clone()));
                    }
                }
            }
            self.version += 1;
        }
        Ok(applied)
    }

    fn apply_inner(&mut self, entry: &Entry) -> Result<Applied> {
        match entry {
            Entry::ReserveSequences { ids } => {
                let keys: Vec<_> = ids.iter().map(|(id, v)| (ObjectId(id.0), *v)).collect();
                let blocks = self
                    .catalog
                    .as_mut()
                    .ok_or_else(|| Error::internal("missing catalog"))?
                    .reserve_sequences(&keys)?;
                let ranges: BTreeMap<_, _> = ids
                    .keys()
                    .zip(blocks)
                    .map(|(id, (first, step, count))| {
                        (id, (first.to_string(), step.to_string(), count))
                    })
                    .collect();
                Ok(Applied {
                    changed: true,
                    reply: json!({"kind":"sequences","ranges":ranges}),
                })
            }
            Entry::StepCtas {
                actor,
                session,
                operation,
                step,
                now,
            } => self.apply_ctas_step(session, *operation, step, *now, *actor),
            Entry::AdmitCtas {
                query_id,
                session,
                operation,
                sql,
                seed,
                now,
                input,
            } => self.admit_ctas(
                session,
                WriteIdentity::new(*operation, *query_id),
                sql,
                *seed,
                *now,
                input.as_ref(),
            ),
            Entry::PrepareClone {
                session,
                operation,
                sql,
                seed,
                now,
            } => self.prepare_clone(session, *operation, sql, *seed, *now),
            Entry::StepClone {
                session,
                operation,
                action,
                actor,
                now,
            } => self.step_clone(session, *operation, action, *actor, *now),
            Entry::PrepareCreate {
                ddl_v2,
                session,
                operation,
                sql,
                seed,
                now,
            } => self.prepare_create(session, *operation, sql, *seed, *now, *ddl_v2),
            Entry::PrepareStream {
                session,
                operation,
                sql,
                seed,
                now,
            } => self.prepare_stream(session, *operation, sql, *seed, *now),
            Entry::PublishStream {
                session,
                operation,
                source,
                now,
            } => self.publish_stream(session, *operation, source, *now),
            Entry::PublishMl {
                session,
                sql,
                proof,
                artifact,
                operation,
                seed,
                now,
            } => self.publish_ml(session, sql, proof, artifact, operation.0, seed.0, *now),
            Entry::AbandonStream {
                session,
                operation,
                failure,
                now,
            } => self.abandon_stream(session, *operation, failure.as_ref(), *now),
            Entry::TaskTick { now } => self.task_tick(*now),
            Entry::PipeTick { now } => self.pipe_tick(*now),
            Entry::ResourceTick { now } => self.resource_tick(*now),
            Entry::TaskStep { run, action, now } => self.task_step(*run, action, *now),
            Entry::PipeStep { run, action, now } => self.pipe_step(*run, action, *now),
            Entry::PrepareExport {
                session,
                operation,
                sql,
                now,
            } => self.prepare_export(session, *operation, sql, *now),
            Entry::ExportReady {
                operation,
                result,
                now: _,
            } => self.export_ready(*operation, result),
            Entry::FinishExport {
                session,
                operation,
                now,
            } => self.finish_export(session, *operation, *now),
            Entry::FailExport {
                session,
                operation,
                error,
                now,
            } => self.fail_export(session, *operation, error, *now),
            Entry::SetTaskTiming { minute_millis } => {
                let changed = self
                    .catalog
                    .as_mut()
                    .ok_or_else(|| internal("the account is not bootstrapped"))?
                    .set_task_minute_millis(*minute_millis)?;
                Ok(Applied {
                    changed,
                    reply: json!({"kind": "done"}),
                })
            }
            Entry::AdminCreateProof {
                session,
                actor,
                operation,
                proof,
                now,
            } => self.apply_admin_create_proof(session, *actor, *operation, proof.as_ref(), *now),
            Entry::FinishCreate {
                session,
                operation,
                proof,
                now,
            } => self.finish_create(session, *operation, proof.as_ref(), *now),
            Entry::InsertStep {
                session,
                operation,
                epoch,
                action,
                now,
            } => self.insert_step(session, *operation, *epoch, action, *now),
            Entry::AdmitInsert {
                query_id,
                session,
                operation,
                sql,
                pin,
                now,
            } => self.admit_insert(
                session,
                WriteIdentity::new(*operation, *query_id),
                sql,
                pin.as_ref(),
                *now,
                None,
            ),
            Entry::AdmitUpload {
                query_id,
                session,
                operation,
                object_id,
                sql,
                pin,
                now,
            } => self.admit_insert(
                session,
                WriteIdentity::new(*operation, *query_id),
                sql,
                pin.as_ref(),
                *now,
                Some(*object_id),
            ),
            Entry::LeaseInsert {
                session,
                operation,
                epoch,
                now,
            } => self.lease_insert(session, *operation, *epoch, *now),
            Entry::ClaimDataIntent {
                session,
                intent,
                now,
            } => self.claim_data(session, intent, *now),
            Entry::DataProof {
                session,
                actor,
                operation,
                proof,
                now,
            } => self.apply_data_proof(session, *actor, OperationId(operation.0), proof, *now),
            Entry::WapWriteAdmit {
                session,
                operation,
                query_id,
                sql,
                now,
            } => self.wap_write_admit(session, *operation, *query_id, sql, *now),
            Entry::WapWritePin {
                session,
                operation,
                pin,
                now,
            } => self.wap_write_pin(session, *operation, pin, *now),
            Entry::WapWritePrepared {
                session,
                operation,
                body,
                snapshot_id,
                rows,
                columns,
                now,
            } => {
                self.wap_write_prepared(session, *operation, body, snapshot_id, rows, columns, *now)
            }
            Entry::WapAuditAdmit {
                session,
                operation,
                query_id,
                sql,
                now,
            } => self.wap_audit_admit(session, *operation, *query_id, sql, *now),
            Entry::WapAuditResult {
                session,
                operation,
                epoch,
                rows,
                now,
            } => self.wap_audit_result(session, *operation, *epoch, rows, *now),
            Entry::WapPublishAdmit {
                session,
                operation,
                query_id,
                sql,
                now,
            } => self.wap_publish_admit(session, *operation, *query_id, sql, *now),
            Entry::WapPublishPin {
                session,
                operation,
                pin,
                now,
            } => self.wap_publish_pin(session, *operation, pin, *now),
            Entry::WapPublishPrepared {
                session,
                operation,
                body,
                snapshot_id,
                timestamp_ms,
                now,
            } => self.wap_publish_prepared(
                session,
                *operation,
                body,
                snapshot_id,
                *timestamp_ms,
                *now,
            ),
            Entry::WapDiscardAdmit {
                session,
                operation,
                query_id,
                sql,
                now,
            } => self.wap_discard_admit(session, *operation, *query_id, sql, *now),
            Entry::WapDiscardPrepared {
                session,
                operation,
                body,
                now,
            } => self.wap_discard_prepared(session, *operation, body, *now),
            Entry::WapProof {
                session,
                operation,
                epoch,
                actor,
                proof,
                now,
            } => self.wap_proof(session, *operation, *epoch, *actor, proof, *now),
            Entry::WapFail {
                session,
                operation,
                epoch,
                error,
                now,
            } => self.wap_fail(session, *operation, *epoch, error, *now),
            Entry::Bootstrap {
                account,
                admin_user,
                issuer,
                seed,
                now,
                setup_credential,
                format,
                admin_subject,
            } => {
                if self.catalog.is_some() {
                    return Err(Error::new(
                        ErrorCode::InvalidState,
                        "the account is already bootstrapped",
                    ));
                }
                let mut ids = SeededIds {
                    seed: seed.0,
                    next: 0,
                };
                let system = SystemRoles {
                    accountadmin: ids.allocate(),
                    securityadmin: ids.allocate(),
                    useradmin: ids.allocate(),
                    sysadmin: ids.allocate(),
                    public: ids.allocate(),
                };
                let first_admin = if *setup_credential {
                    FirstAdmin::SetupCredential
                } else {
                    let admin = Ident::parse(admin_user, false)?;
                    FirstAdmin::ExternalId {
                        user_id: ids.allocate(),
                        external_id: ExternalId::new(
                            issuer,
                            admin_subject.as_deref().unwrap_or(admin.as_str()),
                        ),
                        name: admin,
                    }
                };
                let catalog = Catalog::bootstrap(BootstrapConfig {
                    account_name: Ident::parse(account, false)?,
                    system_roles: system,
                    first_admin,
                    registration_limit: 100,
                    now: time_in(*format, *now),
                })?;
                let mut catalog = catalog;
                if *format < 1 {
                    catalog.set_registration_rate(u32::MAX);
                }
                self.format = *format;
                self.catalog = Some(catalog);
                Ok(Applied {
                    changed: true,
                    reply: json!({ "kind": "bootstrapped" }),
                })
            }
            Entry::CompleteSetup {
                name,
                issuer,
                subject,
                seed,
                now,
                credential,
            } => {
                let mut working = self.catalog()?.clone();
                let mut recovered = false;
                if let Some(c) = credential {
                    if self.used_credentials.contains(c) {
                        return Err(Error::new(
                            ErrorCode::InvalidState,
                            "This setup credential was already used. Issue a new one to recover an administrator.",
                        ));
                    }
                    if !working.setup_pending() {
                        working.reissue_setup();
                        recovered = true;
                    }
                }
                working.complete_setup(
                    ObjectId(seed.0),
                    Ident::parse(name, false)?,
                    ExternalId::new(issuer, subject),
                    self.time(*now),
                )?;
                self.catalog = Some(working);
                if let Some(c) = credential {
                    self.used_credentials.insert(c.clone());
                }
                Ok(Applied {
                    changed: true,
                    reply: json!({ "kind": "done", "recovered": recovered }),
                })
            }
            Entry::OpenSessionFor {
                key,
                issuer,
                subject,
                display_name,
                seed,
                now,
            } => {
                // 同じ鍵のセッションがあれば置き換える（外部IDの付け替えなどで、鍵の持ち主が別の利用者に
                // なった場合。呼び出し側は session_owner で持ち主が変わっていないかを先に確かめる）。
                let replaced = self.sessions.remove(key).is_some();
                let mut working = self.catalog()?.clone();
                let before = working.version();
                let outcome = working.resolve_login(
                    &ExternalId::new(issuer, subject),
                    display_name.as_deref(),
                    RegistrationId(seed.0),
                    self.time(*now),
                );
                let changed = working.version() != before || replaced;
                match outcome {
                    LoginOutcome::User(user) => {
                        let session = working.open_session(user)?;
                        self.catalog = Some(working);
                        self.sessions.insert(key.clone(), session);
                        Ok(Applied {
                            changed: true,
                            reply: json!({ "kind": "session", "session": self.session_info(key)? }),
                        })
                    }
                    LoginOutcome::Registration(r) => {
                        self.catalog = Some(working);
                        Ok(Applied {
                            changed,
                            reply: json!({ "kind": "registration", "registration": format!("{:032x}", r.0) }),
                        })
                    }
                    LoginOutcome::Rejected(r) => Ok(Applied {
                        changed: replaced,
                        reply: json!({ "kind": "rejected", "reason": format!("{r:?}") }),
                    }),
                }
            }
            Entry::DevCreateUser {
                session,
                name,
                issuer,
                subject,
                default_role,
                no_secondary_roles,
                seed,
                now,
            } => {
                let principal = {
                    let catalog = self.catalog()?;
                    catalog.principal(self.session(session)?)
                };
                // 登録待ちの記録と利用者の作成を1つの単位にする。作業用の複製に適用し、全体が成功したときだけ
                // 置き換える（途中で失敗した登録待ちを、記録されない状態として残さない）。
                let mut working = self.catalog()?.clone();
                let catalog = &mut working;
                let external = ExternalId::new(issuer, subject);
                let now = self.time(*now);
                let registration =
                    match catalog.resolve_login(&external, Some(name), RegistrationId(seed.0), now)
                    {
                        LoginOutcome::Registration(r) => r,
                        LoginOutcome::User(_) => {
                            return Err(Error::new(
                                ErrorCode::ObjectAlreadyExists,
                                "The external ID already belongs to a user.",
                            ));
                        }
                        LoginOutcome::Rejected(r) => {
                            return Err(Error::new(ErrorCode::InvalidState, format!("{r:?}")));
                        }
                    };
                let mut detail = UserDetail::new(name.clone(), external);
                detail.default_role = default_role
                    .as_deref()
                    .map(|r| Ident::parse(r, false))
                    .transpose()?;
                if *no_secondary_roles {
                    detail.default_secondary_roles = DefaultSecondaryRoles::None;
                }
                catalog.create_user_from_registration(
                    &principal,
                    ObjectId(seed.0.wrapping_add(1)),
                    registration,
                    Ident::parse(name, false)?,
                    detail,
                    UserExtras::default(),
                    now,
                )?;
                self.catalog = Some(working);
                Ok(Applied {
                    changed: true,
                    reply: json!({ "kind": "done" }),
                })
            }
            Entry::InvalidateSessions => {
                self.catalog()?;
                self.sessions.clear();
                Ok(Applied {
                    changed: true,
                    reply: json!({ "kind": "done" }),
                })
            }
            Entry::OpenSession { key, user } => {
                if self.sessions.contains_key(key) {
                    return Err(Error::new(ErrorCode::InvalidState, "duplicate session key"));
                }
                let catalog = self.catalog()?;
                let user = Ident::parse(user, false)?;
                let id = catalog
                    .lookup(ObjectKind::User, None, &user)
                    .ok_or_else(|| Error::new(ErrorCode::ObjectNotFound, "User does not exist."))?;
                let session = catalog.open_session(id)?;
                self.sessions.insert(key.clone(), session);
                Ok(Applied {
                    changed: true,
                    reply: json!({ "kind": "session", "session": self.session_info(key)? }),
                })
            }
            Entry::ClaimColumns {
                operation,
                plan,
                failure,
                now,
            } => self.claim_columns(
                OperationId(operation.0),
                plan.as_ref(),
                failure.as_ref(),
                Timestamp(now.saturating_mul(1000)),
            ),
            Entry::RejectColumns { operation, now } => self.reject_columns(
                OperationId(operation.0),
                Timestamp(now.saturating_mul(1000)),
            ),
            Entry::ColumnProof {
                actor: Some(actor),
                session,
                operation,
                proof,
                now,
            } => self.admin_column_proof(
                session,
                *actor,
                OperationId(operation.0),
                proof.as_ref(),
                Timestamp(now.saturating_mul(1000)),
            ),
            Entry::ColumnProof {
                actor: None,
                session,
                operation,
                proof,
                now,
            } => self.column_proof(
                session,
                OperationId(operation.0),
                proof.as_ref(),
                Timestamp(now.saturating_mul(1000)),
            ),
            Entry::ExecuteColumns {
                ddl_v2,
                session,
                sql,
                operation,
                seed,
                now,
                client_operation,
            }
            | Entry::Execute {
                ddl_v2,
                session,
                sql,
                operation,
                seed,
                now,
                client_operation,
            } => {
                let analysis = parse_ddl_version(sql, *ddl_v2)?;
                if analysis.route != Route::Control && *client_operation {
                    return Err(Error::new(
                        ErrorCode::FeatureNotSupported,
                        "Operation IDs for warehouse statements are not supported yet (planned for plan 1A-04).",
                    ));
                }
                if analysis.route != Route::Control {
                    let info = self.session_info(session)?;
                    return Ok(Applied {
                        changed: false,
                        reply: json!({
                            "kind": "warehouse",
                            "warehouse": info["warehouse"].clone(),
                            "warehouse_id": info["warehouse_id"].clone(),
                        }),
                    });
                }
                let Statement::Command(cmd) = &analysis.statement else {
                    return Err(internal("invalid route"));
                };
                if matches!(
                    cmd,
                    Command::CreateMlModel { .. } | Command::AlterMlModel { .. }
                ) {
                    return Err(Error::new(
                        ErrorCode::FeatureNotSupported,
                        "ML model training requires the ML execution path.",
                    ));
                }
                if matches!(cmd, Command::CreateStream { .. }) {
                    return self.prepare_stream(session, *operation, sql, *seed, *now);
                }
                // 台帳の時刻は、記録の形式によらず本当のマイクロ秒（エッジの `now` はミリ秒。操作IDの時刻と比べる）。
                let ledger_now = Timestamp(now.saturating_mul(1000));
                if let Command::ReconcileOperation { id } = cmd {
                    return self.reconcile_operation(session, id, *now);
                }
                if let Command::ShowLimits = cmd {
                    let rows = self.show_limits(session, ledger_now)?;
                    return Ok(Applied {
                        changed: false,
                        reply: json!({ "kind": "done", "rows": rows }),
                    });
                }
                if let Command::ShowOperations { like, id } = cmd {
                    let catalog = self.catalog()?;
                    let p = catalog.principal(self.session(session)?);
                    let rows = show_operations(
                        catalog,
                        &p,
                        &self.ledger,
                        like.as_deref(),
                        id.as_deref(),
                        ledger_now,
                    )?;
                    return Ok(Applied {
                        changed: false,
                        reply: json!({ "kind": "done", "rows": rows }),
                    });
                }
                let durable_columns = matches!(entry, Entry::ExecuteColumns { .. });
                if durable_columns && !matches!(cmd, Command::AlterColumns { .. }) {
                    return Err(internal("Expected ALTER COLUMN"));
                }
                if !durable_columns
                    && !self.data_intents.is_empty()
                    && let Command::AlterColumns { table: name, .. } = cmd
                {
                    let c = self.catalog()?;
                    let s = self.session(session)?;
                    let principal = c.principal(s);
                    let table = c.resolve(
                        &principal,
                        shirokuma_core::kind::ObjectKind::Table,
                        s.name_context(),
                        &shirokuma_sql::names::object_name(name)?,
                    )?;
                    c.check_privilege(
                        &principal,
                        table,
                        shirokuma_core::privilege::Privilege::Ownership,
                    )?;
                    self.check_physical_write(&shirokuma_sql::control::physical_table(table))?;
                }
                let creates_table = matches!(
                    cmd,
                    Command::CreateTable { .. }
                        | Command::CreateTableLike { .. }
                        | Command::AlterColumns { .. } if !durable_columns
                );
                if creates_table && *client_operation {
                    return Err(Error::new(
                        ErrorCode::FeatureNotSupported,
                        "Operation IDs for CREATE TABLE and column changes are not supported yet (planned for plan 1A-04).",
                    ));
                }
                // RESUME とサイズの変更の結果は実体の起動で決まる（起動できなければ文はエラーで、サイズは元に戻る）。
                // ここで成功を台帳に確定すると、再送が起動の失敗を成功として返してしまうので、外の子要求を持つ操作として
                // 1A-04で台帳に入れる。
                let resumes = warehouse_gates(cmd).1;
                if resumes && *client_operation {
                    return Err(Error::new(
                        ErrorCode::FeatureNotSupported,
                        "Operation IDs for ALTER WAREHOUSE ... RESUME and WAREHOUSE_SIZE changes are not supported yet (planned for plan 1A-04).",
                    ));
                }
                // ABORT ALL QUERIES はカタログを変えず、中断はウェアハウスのDOが行う。結果を台帳に確定しない。
                let aborts = matches!(
                    cmd,
                    Command::AlterWarehouse {
                        change: shirokuma_contracts::command::WarehouseChange::AbortAllQueries,
                        ..
                    }
                );
                if aborts && *client_operation {
                    return Err(Error::new(
                        ErrorCode::FeatureNotSupported,
                        "Operation IDs for ALTER WAREHOUSE ... ABORT ALL QUERIES are not supported.",
                    ));
                }
                // 状態を変える文は、操作の台帳に記録する（CREATE TABLE はIceberg側の子要求を持つので、1A-04で）。
                let mut ledger = None;
                if cmd.capabilities() == Capabilities::ADMIN
                    && !creates_table
                    && !resumes
                    && !aborts
                {
                    let s = self.session(session)?;
                    // 再送の同一性は、文とロールの文脈で決める。現在のデータベース・スキーマは含めない
                    // （CREATE DATABASE・CREATE SCHEMA・現在のデータベースの DROP は、文そのものがセッションの
                    // 文脈を変えるので、同じセッションからの再送が別の要求に見えてしまう）。
                    let request = OperationRequest {
                        id: OperationId(operation.0),
                        principal: principal_key(s.user),
                        request_hash: {
                            // A newly sealed copy has a fresh nonce. Compare the keyed
                            // fingerprint of the original SQL on a client retry.
                            let sql = match cmd {
                                Command::Storage { settings, .. }
                                    if let Some(creds) = &settings.credentials =>
                                {
                                    &creds.values["AWS_KEY_ID"]
                                }
                                _ => sql,
                            };
                            let mut key = format!(
                                "{sql}\u{0}{:?}\u{0}{:?}",
                                s.primary_role, s.secondary_roles
                            );
                            if let Command::AlterColumns { table, .. } = cmd {
                                let context = (
                                    if table.0.len() < 3 { s.database } else { None },
                                    if table.0.len() == 1 { s.schema } else { None },
                                );
                                key.push_str(&format!("\0{context:?}"));
                            }
                            request_hash(key.as_bytes())
                        },
                        kind: if durable_columns {
                            OperationKind::SchemaChange
                        } else {
                            OperationKind::Control
                        },
                        statement: Some(statement_label(cmd)),
                        target_table: None,
                        expected_version: 0,
                    };
                    let mut working = self.ledger.clone();
                    match working.begin(request, ledger_now) {
                        Ok(Begun::Existing(op)) => {
                            if durable_columns && !op.state.is_decided() {
                                return self.pending_column_reply(session, op.id);
                            }
                            // 再送: 文を実行し直さずに、最初の結果を返す。
                            let reply = op
                                .result
                                .as_deref()
                                .and_then(|r| serde_json::from_str::<Json>(r).ok())
                                .ok_or_else(|| internal("the operation has no recorded result"))?;
                            return Ok(Applied {
                                changed: false,
                                reply,
                            });
                        }
                        Ok(Begun::New { epoch }) => ledger = Some((working, epoch)),
                        // クライアントの操作IDの誤り（形・期限・時計・別の内容）は、文を実行せずに返す。
                        Err(e) if *client_operation || durable_columns => return Err(e),
                        // エッジが作った操作IDで受け付けられなければ、記録せずに実行する（古い記録の再生を壊さない）。
                        Err(_) => {}
                    }
                }
                // ALTER USER で外部IDを付け替えたら、その利用者のSQLのセッションを終える（前の外部IDの人が、
                // 開いていたセッションで使い続けないため。ログインし直せば、新しい外部IDの人がセッションを開く）。
                let identities: Vec<(ObjectId, Option<ExternalId>)> =
                    if matches!(cmd, Command::AlterUser { .. }) {
                        let c = self.catalog()?;
                        let mut users: Vec<ObjectId> =
                            self.sessions.values().map(|s| s.user).collect();
                        users.sort_unstable();
                        users.dedup();
                        users
                            .into_iter()
                            .map(|u| (u, c.user_detail(u).map(|d| d.external_id.clone())))
                            .collect()
                    } else {
                        Vec::new()
                    };
                let column_warehouse = if durable_columns {
                    let wh = self.usable_warehouse(session)?;
                    self.check_column_target(session, cmd)?;
                    Some(wh)
                } else {
                    None
                };
                let gates_before = self.warehouse_ids(&warehouse_gates(cmd).0)?;
                let catalog = self
                    .catalog
                    .as_mut()
                    .ok_or_else(|| internal("the account is not bootstrapped"))?;
                let state = self.sessions.get_mut(session).ok_or_else(|| {
                    Error::new(ErrorCode::ObjectNotFound, "Session does not exist.")
                })?;
                let before_version = catalog.version();
                let before_session = state.clone();
                let mut ids = SeededIds {
                    seed: seed.0,
                    next: 0,
                };
                let outcome = Control {
                    catalog,
                    session: state,
                    now: time_in(self.format, *now),
                    ids: &mut ids,
                }
                .execute(cmd, OperationId(operation.0));
                let outcome = match outcome {
                    Ok(o) => o,
                    Err(e) => {
                        // コアのカタログの変更は作業用の複製に対して行う（失敗したら何も変えない）。
                        // セッションも元に戻す。
                        *state = before_session;
                        if let (Some((mut working, epoch)), true) = (ledger, *client_operation) {
                            // クライアントの操作IDの失敗は「不成立」として記録し、再送には同じエラーを返す。
                            let reply = error_json(&e);
                            working.fail_before_send(
                                OperationId(operation.0),
                                epoch,
                                Some(reply.to_string()),
                                ledger_now,
                            )?;
                            working.purge(ledger_now);
                            self.ledger = working;
                            return Ok(Applied {
                                changed: true,
                                reply,
                            });
                        }
                        return Err(e);
                    }
                };
                let changed = catalog.version() != before_version || *state != before_session;
                match outcome {
                    Outcome::Done(mut rows) => {
                        if matches!(
                            cmd,
                            Command::Show {
                                kind: shirokuma_contracts::command::ShowKind::ResourceMonitors,
                                ..
                            }
                        ) {
                            Self::fill_resource_monitor_rows(
                                catalog,
                                &self.usage,
                                &mut rows,
                                time_in(self.format, *now),
                            )?;
                        }
                        let mut reply = json!({ "kind": "done", "rows": rows });
                        if matches!(cmd, Command::Show { .. }) {
                            reply["show"] = json!(show_access(catalog, state, &rows)?);
                        }
                        // Resolve the ID in the same synchronous catalog read as the visible
                        // column list. It is sent as response metadata, not a DESCRIBE column.
                        if let Command::Describe {
                            object_type: shirokuma_contracts::command::ObjectType::Table,
                            name,
                            ..
                        } = cmd
                        {
                            let table = catalog.resolve(
                                &catalog.principal(state),
                                ObjectKind::Table,
                                state.name_context(),
                                &shirokuma_sql::names::object_name(name)?,
                            )?;
                            reply["rows"]["object_id"] = json!(U128(table.0));
                        }
                        if let Some(name) = aborted_warehouse(cmd) {
                            // 中断するウェアハウスのDO（名前で引く）。`IF EXISTS` で見えない・ないウェアハウスの
                            // 文は何もしないで成功するので、OPERATE を確かめ直し、通ったときだけ中断する（見えない
                            // ウェアハウスの文を、名前を知るだけで中断させない）。
                            let p = catalog.principal(state);
                            let authorized =
                                shirokuma_sql::names::ident(&name).ok().and_then(|n| {
                                    catalog
                                        .authorize_warehouse(
                                            &p,
                                            &n,
                                            shirokuma_core::privilege::Privilege::Operate,
                                        )
                                        .ok()
                                        .map(|id| (n, id))
                                });
                            if let Some((_, id)) = authorized {
                                // ウェアハウスのDOはオブジェクトIDで引く（改名の後も同じDO）。
                                let id = format!("{:032x}", id.0);
                                reply["abort"] = json!([id.clone()]);
                                reply["abort_id"] = json!(id);
                            }
                        }
                        let resume = warehouse_gates(cmd).1;
                        // 文の前と後に、その名前だったウェアハウス（削除・置き換えで前のIDの実体を止め、作成で新しいIDの
                        // 実体を起動する）。
                        let mut gates = gates_before;
                        for id in self.warehouse_ids(&warehouse_gates(cmd).0)? {
                            if !gates.contains(&id) {
                                gates.push(id);
                            }
                        }
                        if !gates.is_empty() {
                            // 実体の起動・停止を合わせるウェアハウスのDO（オブジェクトIDで引く）。
                            reply["reconcile"] = json!(gates);
                            if resume {
                                reply["resume"] = json!(true);
                            }
                        }
                        let mut changed = changed;
                        if !identities.is_empty() {
                            let c = self.catalog()?;
                            let moved: Vec<ObjectId> = identities
                                .iter()
                                .filter(|(u, before)| {
                                    c.user_detail(*u).map(|d| &d.external_id) != before.as_ref()
                                })
                                .map(|(u, _)| *u)
                                .collect();
                            if !moved.is_empty() {
                                // 文を実行したセッションは残す（付け替えたのはその持ち主で、応答もこのセッションで作る）。
                                self.sessions
                                    .retain(|k, s| k == session || !moved.contains(&s.user));
                                changed = true;
                            }
                        }
                        if let Some((mut working, epoch)) = ledger {
                            let id = OperationId(operation.0);
                            reply["operation"] = json!(format_operation_id(id));
                            working.finish_without_changes(
                                id,
                                epoch,
                                Some(reply.to_string()),
                                ledger_now,
                            )?;
                            working.purge(ledger_now);
                            self.ledger = working;
                            changed = true;
                        }
                        Ok(Applied { changed, reply })
                    }
                    Outcome::ExecuteTask { rows, runs } => {
                        let mut reply = json!({ "kind": "done", "rows": rows });
                        if !runs.is_empty() {
                            reply["task_runs"] = json!(
                                runs.iter()
                                    .map(|id| format_operation_id(*id))
                                    .collect::<Vec<_>>()
                            );
                        }
                        let mut changed = changed || !runs.is_empty();
                        if let Some((mut working, epoch)) = ledger {
                            let id = OperationId(operation.0);
                            reply["operation"] = json!(format_operation_id(id));
                            working.finish_without_changes(
                                id,
                                epoch,
                                Some(reply.to_string()),
                                ledger_now,
                            )?;
                            working.purge(ledger_now);
                            self.ledger = working;
                            changed = true;
                        }
                        Ok(Applied { changed, reply })
                    }
                    Outcome::CreateTable(pending) => {
                        let reply = json!({
                            "kind": "create_table",
                            "pending": pending_json(&pending),
                        });
                        self.gc_owned.insert(
                            pending.table,
                            (
                                pending.namespace.clone(),
                                format!("shirokuma.op.{:032x}.0", pending.operation.0),
                            ),
                        );
                        self.pending.insert(pending.operation.0, pending);
                        Ok(Applied {
                            changed: true,
                            reply,
                        })
                    }
                    Outcome::CreateStream(pending) => {
                        let reply = json!({
                            "kind": "create_stream",
                            "send": false,
                            "pending": stream_pending_json(&pending),
                            "warehouse": self.usable_warehouse(session)?,
                        });
                        self.pending_streams.insert(pending.operation.0, pending);
                        Ok(Applied {
                            changed: true,
                            reply,
                        })
                    }
                    Outcome::AlterColumns(pending) => {
                        if let (Some(wh), Some((working, _))) = (column_warehouse, ledger) {
                            let reply = json!({"kind":"column_step","warehouse":wh,"pending":pending_columns_json(&pending)});
                            self.ledger = working;
                            self.pending_columns.insert(pending.operation.0, pending);
                            return Ok(Applied {
                                changed: true,
                                reply,
                            });
                        }
                        let reply = json!({
                            "kind": "alter_columns",
                            "pending": pending_columns_json(&pending),
                        });
                        self.pending_columns.insert(pending.operation.0, pending);
                        Ok(Applied {
                            changed: true,
                            reply,
                        })
                    }
                }
            }
            Entry::WarehouseEvent {
                warehouse,
                event,
                now,
                gate,
            } => {
                let event = WarehouseEvent::from_report(event)
                    .ok_or_else(|| internal(format!("unknown warehouse event: {event}")))?;
                let catalog = self
                    .catalog
                    .as_mut()
                    .ok_or_else(|| internal("the account is not bootstrapped"))?;
                let at = Timestamp(now.saturating_mul(1000));
                let mut changed = catalog.warehouse_event(ObjectId(warehouse.0), event, at)?;
                // 門が実体を止めて知らせた（drained）ら、その門の稼働は、止めた知らせが届いていなくても閉じる（費用の
                // 上限。仕様書 §6.4）。改名の直後のほかの名前の門の稼働は閉じない。起動の失敗（start_failed）では
                // 閉じない（止まったと確かめていない実体が動き続けていることがある。門が止め直してから知らせる）。
                let drained = matches!(event, WarehouseEvent::Drained);
                let suspended = drained
                    && matches!(
                        catalog.object(ObjectId(warehouse.0)).map(|o| &o.detail),
                        Some(shirokuma_core::catalog::Detail::Warehouse(w))
                            if w.state == shirokuma_core::warehouse::WarehouseState::Suspended
                    );
                if suspended {
                    changed |= self.usage.stop_warehouse(
                        &format!("{:032x}", warehouse.0),
                        gate.as_deref(),
                        at,
                    );
                }
                let state = self.warehouse_state(ObjectId(warehouse.0))?;
                Ok(Applied {
                    changed,
                    reply: json!({ "kind": "warehouse_state", "warehouse": state }),
                })
            }
            Entry::SetLimits {
                max_instances,
                daily_run_seconds,
                storage_bytes,
                warm_pool,
            } => {
                let changed = self.usage.set_limits(Limits {
                    max_instances: *max_instances,
                    daily_run_seconds: *daily_run_seconds,
                    storage_bytes: *storage_bytes,
                    warm_pool: *warm_pool,
                });
                Ok(Applied {
                    changed,
                    reply: json!({ "kind": "done" }),
                })
            }
            Entry::InstanceStart {
                instance,
                size,
                now,
                replaces,
            } => {
                let blocked =
                    shirokuma_core::resource::instance_warehouse(instance).and_then(|warehouse| {
                        self.catalog.as_ref().and_then(|catalog| {
                            catalog.warehouse_monitor_block(ObjectId(warehouse.0))
                        })
                    });
                if let Some(block) = blocked {
                    return Ok(Applied {
                        changed: false,
                        reply: json!({
                            "kind": "instance",
                            "granted": false,
                            "limit": "resource_monitor",
                            "message": block.message(),
                        }),
                    });
                }
                let now = Timestamp(now.saturating_mul(1000));
                let transferred = replaces
                    .as_deref()
                    .and_then(|from| self.usage.transfer(from, instance, now));
                let (reply, changed) = match transferred {
                    Some((grant, changed)) => (grant_json(grant), changed),
                    None => match self.usage.start(instance, size, now) {
                        Ok((grant, changed)) => (grant_json(grant), changed),
                        Err(l) => (denial_json(l), false),
                    },
                };
                let mut reply = reply;
                reply["kind"] = json!("instance");
                Ok(Applied { changed, reply })
            }
            Entry::InstanceStop { instance, now } => {
                let changed = self
                    .usage
                    .stop(instance, Timestamp(now.saturating_mul(1000)));
                Ok(Applied {
                    changed,
                    reply: json!({ "kind": "done" }),
                })
            }
            Entry::GateInstanceStop { gate, size, now } => {
                let changed = self
                    .usage
                    .stop_gate(gate, size, Timestamp(now.saturating_mul(1000)));
                Ok(Applied {
                    changed,
                    reply: json!({ "kind": "done" }),
                })
            }
            Entry::GcCheckpoint {
                generation,
                now,
                roots,
                finish,
                storage_bytes,
            } => self.gc_checkpoint(*generation, *now, roots, *finish, storage_bytes.as_deref()),
            Entry::StorageAdded { bytes } => Ok(Applied {
                changed: self.usage.add_storage(*bytes),
                reply: json!({ "kind": "done" }),
            }),
            Entry::RegisterTableData { table, table_uuid } => {
                let catalog = self
                    .catalog
                    .as_mut()
                    .ok_or_else(|| internal("the account is not bootstrapped"))?;
                let changed = catalog.register_table_data(ObjectId(table.0), table_uuid, None)?;
                Ok(Applied {
                    changed,
                    reply: json!({"kind": "done"}),
                })
            }
            Entry::PublishColumns {
                session,
                operation,
                now,
                ..
            }
            | Entry::AbandonColumns {
                session,
                operation,
                now,
            } => {
                let pending = self.pending_columns.remove(&operation.0).ok_or_else(|| {
                    Error::new(
                        ErrorCode::ObjectNotFound,
                        "the pending column change does not exist",
                    )
                })?;
                let catalog = self
                    .catalog
                    .as_mut()
                    .ok_or_else(|| internal("the account is not bootstrapped"))?;
                let (publish, baseline) = match entry {
                    Entry::PublishColumns {
                        schema_id,
                        added_field,
                        base_schema_id,
                        ..
                    } => (Some((*schema_id, *added_field)), *base_schema_id),
                    _ => (None, None),
                };
                let Some(state) = self.sessions.get_mut(session) else {
                    // 途中でセッションが終わった（外部IDの付け替え）。公開しない。
                    catalog.abandon_column_change(pending.operation, baseline)?;
                    let reply = match publish {
                        Some(_) => error_json(&Error::new(
                            ErrorCode::ObjectNotFound,
                            "Session does not exist.",
                        )),
                        None => json!({ "kind": "abandoned", "objects": [] }),
                    };
                    return Ok(Applied {
                        changed: true,
                        reply,
                    });
                };
                let mut ids = SeededIds {
                    seed: operation.0,
                    next: 1 << 64,
                };
                let mut c = Control {
                    catalog,
                    session: state,
                    now: time_in(self.format, *now),
                    ids: &mut ids,
                };
                let reply = match publish {
                    Some((schema_id, added)) => match c.publish_columns(&pending, schema_id, added)
                    {
                        Ok(rows) => json!({ "kind": "done", "rows": rows }),
                        Err(e) => {
                            let _ = c.abandon_columns(&pending, baseline);
                            error_json(&e)
                        }
                    },
                    None => {
                        c.abandon_columns(&pending, None)?;
                        json!({ "kind": "abandoned", "objects": [] })
                    }
                };
                Ok(Applied {
                    changed: true,
                    reply,
                })
            }
            Entry::PublishTable {
                session,
                operation,
                now,
                ..
            }
            | Entry::AbandonTable {
                session,
                operation,
                now,
            } => {
                let pending = self.pending.get(&operation.0).cloned().ok_or_else(|| {
                    Error::new(
                        ErrorCode::ObjectNotFound,
                        "the pending table does not exist",
                    )
                })?;
                let catalog = self
                    .catalog
                    .as_mut()
                    .ok_or_else(|| internal("the account is not bootstrapped"))?;
                let Some(state) = self.sessions.get_mut(session) else {
                    // 作成の途中でセッションが終わった（外部IDの付け替え）。公開はせず、カタログだけで放棄して
                    // 回収に回す（公開できなかったときと同じ扱い）。
                    let removed = catalog.abandon(pending.operation)?;
                    self.pending.remove(&operation.0);
                    let reply = if matches!(entry, Entry::PublishTable { .. }) {
                        error_json(&Error::new(
                            ErrorCode::ObjectNotFound,
                            "Session does not exist.",
                        ))
                    } else {
                        json!({
                            "kind": "abandoned",
                            "objects": removed.iter().map(|o| format!("{:032x}", o.0)).collect::<Vec<_>>(),
                        })
                    };
                    return Ok(Applied {
                        changed: true,
                        reply,
                    });
                };
                let before_session = state.clone();
                // 公開・放棄ではIDを作らない（作ったら決定的でなくなるので、種を固定にしておく）。
                let mut ids = SeededIds {
                    seed: operation.0,
                    next: 1 << 64,
                };
                let mut c = Control {
                    catalog,
                    session: state,
                    now: time_in(self.format, *now),
                    ids: &mut ids,
                };
                let reply = if let Entry::PublishTable { schema_id, .. } = entry {
                    match c.publish_table(&pending, *schema_id) {
                        Ok(rows) => json!({ "kind": "done", "rows": rows }),
                        Err(e) => {
                            // 公開できなかった（名前や認可が変わった）。放棄して回収に回す（仕様書 §7.4）。
                            let _ = c.abandon_table(&pending);
                            *state = before_session;
                            self.pending.remove(&operation.0);
                            return Ok(Applied {
                                changed: true,
                                reply: error_json(&e),
                            });
                        }
                    }
                } else {
                    let removed = c.abandon_table(&pending)?;
                    json!({
                        "kind": "abandoned",
                        "objects": removed.iter().map(|o| format!("{:032x}", o.0)).collect::<Vec<_>>(),
                    })
                };
                self.pending.remove(&operation.0);
                Ok(Applied {
                    changed: true,
                    reply,
                })
            }
        }
    }

    /// セッションのウェアハウスを使えるなら、その名前（使えなければ `NO_CURRENT_WAREHOUSE`）。
    /// Account DOがIceberg側のテーブルを作るためにContainerを起こす前に確かめる。
    /// ウェアハウスの状態と、実体が使う属性（ウェアハウスのDOの起動・停止の判断）。
    fn warehouse_state(&self, id: ObjectId) -> Result<Json> {
        let catalog = self.catalog()?;
        let o = catalog
            .object(id)
            .filter(|_| catalog.is_live(id))
            .ok_or_else(|| Error::new(ErrorCode::ObjectNotFound, "Warehouse does not exist."))?;
        let shirokuma_core::catalog::Detail::Warehouse(w) = &o.detail else {
            return Err(internal("not a warehouse"));
        };
        let monitor = w
            .resource_monitor
            .and_then(|id| catalog.object(id))
            .map(|m| m.name.as_str().to_string());
        let block = w.monitor_block.map(|b| b.name());
        Ok(json!({
            "id": format!("{:032x}", id.0),
            "name": o.name.as_str(),
            "state": w.state.name(),
            "size": w.size.name(),
            // サイズの変更中（RESIZING）の新しいサイズ。ウェアハウスのDOがこのサイズのインスタンスを起動する。
            "target_size": w.target_size.map(|t| t.name()),
            "auto_suspend": w.auto_suspend,
            "auto_resume": w.auto_resume,
            "max_concurrency_level": w.max_concurrency_level,
            "resource_monitor": monitor,
            "resource_monitor_block": block,
        }))
    }

    /// 動いているインスタンスが、1日の実行時間の上限の中で続けてよいか（`now` はミリ秒）。
    pub fn instance_renew(&self, now: i64) -> Json {
        match self.usage.renew(Timestamp(now.saturating_mul(1000))) {
            Ok(g) => grant_json(g),
            Err(l) => denial_json(l),
        }
    }

    /// 費用の上限（デプロイの設定）。ホストが設定と比べて、違えば [`Entry::SetLimits`] を記録する。
    pub fn task_timing(&self) -> Result<Json> {
        Ok(json!({
            "minute_millis": self.catalog()?.task_minute_micros() / 1000,
        }))
    }

    pub fn limits(&self) -> Json {
        let l = self.usage.limits();
        json!({
            "max_instances": l.max_instances,
            "daily_run_seconds": l.daily_run_seconds,
            "storage_bytes": l.storage_bytes,
            "warm_pool": l.warm_pool,
        })
    }

    /// `SHOW LIMITS`: 費用の上限と使用量（仕様書 §6.4）。ACCOUNTADMINだけ（結果不明の操作が回収を止めている
    /// バイト数は管理者向けの表示。§3.6.6）。
    fn show_limits(&self, session: &str, now: Timestamp) -> Result<ResultSet> {
        use shirokuma_contracts::result::{ColumnType, Value};
        let catalog = self.catalog()?;
        let p = catalog.principal(self.session(session)?);
        let roles = catalog.role_set(&p)?;
        if !roles.contains(catalog.system_roles().accountadmin) {
            return Err(Error::new(
                ErrorCode::InsufficientPrivileges,
                "SHOW LIMITS requires the ACCOUNTADMIN role.",
            ));
        }
        let u = &self.usage;
        let l = u.limits();
        let int = |v: Option<u64>| {
            v.map_or(Value::Null, |n| {
                Value::Int(i64::try_from(n).unwrap_or(i64::MAX))
            })
        };
        let mut r = ResultSet::new(&[
            ("name", ColumnType::Text),
            ("limit", ColumnType::Int),
            ("used", ColumnType::Int),
            ("unit", ColumnType::Text),
        ]);
        let running = u64::try_from(u.running().count()).unwrap_or(u64::MAX);
        let pool = u64::try_from(u.pool_instances()).unwrap_or(u64::MAX);
        let today = u64::try_from(u.run_micros_today(now).max(0) / 1_000_000).unwrap_or(0);
        for (name, limit, used, unit) in [
            (
                "running_instances",
                l.max_instances.map(u64::from),
                Some(running),
                "instances",
            ),
            (
                "daily_run_time",
                l.daily_run_seconds,
                Some(today),
                "seconds",
            ),
            (
                "storage",
                l.storage_bytes,
                Some(u.counted_storage()),
                "bytes",
            ),
            (
                "quarantined_storage",
                None,
                Some(u.quarantined_bytes()),
                "bytes",
            ),
            (
                "oldest_unsettled_operation",
                None,
                // 隔離中のDMLに加え、保護ファイルのないDDLも台帳の結果不明から拾う。
                // 物理変更が確定した CHANGED_UNPUBLISHED は公開待ちで、結果不明ではない。
                self.ledger
                    .operations()
                    .filter(|op| {
                        op.state == OperationState::Unknown
                            || self.data_intents.contains_key(&op.id)
                    })
                    .map(|op| now.0.saturating_sub(op.accepted_at.0).max(0) as u64 / 1_000_000)
                    .max(),
                "seconds",
            ),
            (
                "warm_pool",
                Some(u64::from(l.warm_pool)),
                Some(pool),
                "instances",
            ),
        ] {
            r.push(vec![
                Value::from(name),
                int(limit),
                int(used),
                Value::from(unit),
            ]);
        }
        Ok(r)
    }

    /// 名前（正規化済み）の、今あるウェアハウスのオブジェクトID（32桁の16進）。
    pub fn warehouse_ids(&self, names: &[String]) -> Result<Vec<String>> {
        let Some(catalog) = self.catalog.as_ref() else {
            return Ok(Vec::new());
        };
        let mut ids = Vec::new();
        for name in names {
            let Ok(ident) = Ident::quoted(name, false) else {
                continue;
            };
            if let Some(id) = catalog
                .lookup(ObjectKind::Warehouse, None, &ident)
                .filter(|id| catalog.is_live(*id))
            {
                let id = format!("{:032x}", id.0);
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }
        Ok(ids)
    }

    /// オブジェクトID（32桁の16進）のウェアハウスの状態。なければ `null`（削除・置き換えの後のウェアハウスのDO）。
    /// 権限は見ない（ウェアハウスのDOが、自分の実体を合わせるためだけに使う）。
    pub fn warehouse_info(&self, id: &str) -> Result<Json> {
        let catalog = self.catalog()?;
        let Ok(raw) = u128::from_str_radix(id, 16) else {
            return Ok(Json::Null);
        };
        let id = ObjectId(raw);
        let is_warehouse = catalog
            .object(id)
            .is_some_and(|o| o.kind == ObjectKind::Warehouse);
        if !is_warehouse || !catalog.is_live(id) {
            return Ok(Json::Null);
        }
        self.warehouse_state(id)
    }

    /// 停止中でないウェアハウスのオブジェクトID（ネイティブ版のエッジが再起動の後に、門と自動停止のタイマーを作り直す）。
    pub fn query_targets(&self, key: &str) -> Result<Json> {
        let catalog = self.catalog()?;
        let session = self.session(key)?;
        let roles = catalog.role_set(&catalog.principal(session))?;
        let mut targets = self.active_warehouses()?;
        if let Some(id) = session.warehouse {
            let current = format!("{:032x}", id.0);
            targets.retain(|id| id != &current);
            targets.insert(0, current);
        }
        let targets = targets
            .into_iter()
            .map(|warehouse| {
                let id =
                    ObjectId(u128::from_str_radix(&warehouse, 16).expect("internal warehouse ID"));
                let operate = catalog
                    .check_privilege_with(&roles, id, shirokuma_core::privilege::Privilege::Operate)
                    .is_ok();
                json!({"warehouse": warehouse, "operate": operate})
            })
            .collect::<Vec<_>>();
        Ok(json!({"user": format!("{:032x}", session.user.0), "targets": targets}))
    }

    pub fn active_warehouses(&self) -> Result<Vec<String>> {
        let catalog = self.catalog()?;
        Ok(catalog
            .objects()
            .filter(|o| o.kind == ObjectKind::Warehouse && catalog.is_live(o.id))
            .filter(|o| {
                matches!(&o.detail, shirokuma_core::catalog::Detail::Warehouse(w)
                    if w.state != shirokuma_core::warehouse::WarehouseState::Suspended)
            })
            .map(|o| format!("{:032x}", o.id.0))
            .collect())
    }

    pub fn usable_warehouse(&self, session: &str) -> Result<String> {
        let catalog = self.catalog()?;
        let s = self.session(session)?;
        let roles = catalog.role_set(&catalog.principal(s))?;
        shirokuma_sql::bind::check_warehouse(catalog, s, &roles)?;
        let w = s
            .warehouse
            .and_then(|w| catalog.object(w))
            .ok_or_else(|| internal("the usable warehouse has no object"))?;
        Ok(format!("{:032x}", w.id.0))
    }

    /// 期限内の登録待ちの数（`SHOW REGISTRATIONS` と同じ判定。`session` の主体で見る）。
    pub fn pending_registrations(&self, session: &str, now: i64) -> Result<usize> {
        let catalog = self.catalog()?;
        let p = catalog.principal(self.session(session)?);
        Ok(catalog.show_registrations(&p, self.time(now))?.len())
    }

    /// セッションの持ち主が、今も外部ID `(issuer, subject)` の利用者で、使える（無効でない）か。
    /// 外部IDの付け替えや利用者の無効化の後に、古いセッションを使い続けないために、使い回す前に確かめる。
    pub fn session_owner(&self, session: &str, issuer: &str, subject: &str) -> Result<bool> {
        let catalog = self.catalog()?;
        let Some(s) = self.sessions.get(session) else {
            return Ok(false);
        };
        let expected = ExternalId::new(issuer, subject);
        Ok(catalog.is_live(s.user)
            && catalog
                .user_detail(s.user)
                .is_some_and(|d| !d.disabled && d.external_id == expected))
    }

    /// セッションの文脈（名前）。
    pub fn session_info(&self, key: &str) -> Result<Json> {
        let catalog = self.catalog()?;
        let s = self.session(key)?;
        let name = |id: Option<ObjectId>| {
            id.filter(|i| catalog.is_live(*i))
                .and_then(|i| catalog.object(i))
                .map(|o| o.name.as_str().to_string())
        };
        if s.role_only {
            return Ok(json!({
                "user": name(Some(s.primary_role)),
                "user_id": format!("{:032x}", s.primary_role.0),
                "query_tag": catalog.session_param(s, Param::QueryTag).display(),
                "role": name(Some(s.primary_role)),
                "warehouse": name(s.warehouse),
                "warehouse_id": s.warehouse.filter(|i| catalog.is_live(*i)).map(|i| format!("{:032x}", i.0)),
                "database": name(s.database),
                "schema": name(s.schema),
                "statement_timeout_in_seconds": catalog.effective_timeout(s, Param::StatementTimeoutInSeconds),
                "statement_queued_timeout_in_seconds":
                    catalog.effective_timeout(s, Param::StatementQueuedTimeoutInSeconds),
            }));
        }
        Ok(json!({
            "user": name(Some(s.user)),
            "user_id": format!("{:032x}", s.user.0),
            "query_tag": catalog.session_param(s, Param::QueryTag).display(),
            "role": name(Some(s.primary_role)),
            "warehouse": name(s.warehouse),
            // ウェアハウスのDOを引くオブジェクトID（改名の後も同じDO）。
            "warehouse_id": s.warehouse.filter(|i| catalog.is_live(*i)).map(|i| format!("{:032x}", i.0)),
            "database": name(s.database),
            "schema": name(s.schema),
            // 文の時間の上限（秒。0は無制限）。セッションとウェアハウスの小さい方（仕様書 §5.2）。
            "statement_timeout_in_seconds": catalog.effective_timeout(s, Param::StatementTimeoutInSeconds),
            "statement_queued_timeout_in_seconds":
                catalog.effective_timeout(s, Param::StatementQueuedTimeoutInSeconds),
        }))
    }

    /// Web の表示に使う現在の文脈。管理メニューに使う権限は、要求ごとに判定する。
    /// 通常の SQL 実行で使う session_info には一覧を作る負荷をかけない。
    pub fn workbench_session(&self, key: &str) -> Result<Json> {
        use shirokuma_core::catalog::GrantTarget;
        use shirokuma_core::privilege::{Privilege as P, account_privileges, object_privileges};
        use shirokuma_core::session::SecondaryRoles;
        let catalog = self.catalog()?;
        let session = self.session(key)?;
        let roles = catalog.role_set(&catalog.principal(session))?;
        let available = catalog.available_roles(session.user);
        let names = |ids: &BTreeSet<ObjectId>| {
            let mut names = ids
                .iter()
                .filter_map(|id| catalog.object(*id))
                .map(|o| o.name.as_str())
                .collect::<Vec<_>>();
            names.sort_unstable();
            names
        };
        let mut result = self.session_info(key)?;
        // 再開時にも変換関数が同じ値を返すよう、実行時と同じ優先順位で解決した書式を渡す。
        result["formats"] =
            json!(shirokuma_sql::bind::security_context(catalog, session, &roles).formats);
        result["active_roles"] = json!(names(roles.all()));
        result["available_roles"] = json!(names(&available));
        result["secondary_roles"] = match &session.secondary_roles {
            SecondaryRoles::All => json!("ALL"),
            SecondaryRoles::None => json!("NONE"),
            SecondaryRoles::List(ids) => json!(names(
                &ids.iter()
                    .copied()
                    .filter(|id| available.contains(id))
                    .collect()
            )),
        };
        // 改名や権限の取り消しがあった場合、既に見えないオブジェクトの現在の名前を返さない。
        for (id, field) in [
            (session.database, "database"),
            (session.schema, "schema"),
            (session.warehouse, "warehouse"),
        ] {
            if id.is_some_and(|id| !catalog.is_visible(roles.all(), id)) {
                result[field] = Json::Null;
                if field == "warehouse" {
                    result["warehouse_id"] = Json::Null;
                }
            }
        }
        let account = account_privileges()
            .iter()
            .filter(|&&p| catalog.has_account_privilege(&roles, p))
            .map(|p| p.name())
            .collect::<Vec<_>>();
        // 作成に使えるのは主ロールとその継承先だけ。セカンダリの付与は使わない。
        let primary = roles.primary_closure();
        let create = [P::CreateUser, P::CreateRole, P::CreateWarehouse]
            .into_iter()
            .filter(|&p| catalog.holds(primary, GrantTarget::Account, p))
            .map(P::name)
            .collect::<Vec<_>>();
        let mut warehouses = vec![];
        let mut schemas = vec![];
        let mut has_policy = false;
        let mut owns_role = false;
        let mut manages_users = false;
        for object in catalog.objects() {
            let id = object.id;
            match object.kind {
                ObjectKind::Warehouse if catalog.is_visible(roles.all(), id) => {
                    let privileges = object_privileges(object.kind, false)
                        .iter()
                        .filter(|&&p| catalog.holds(roles.all(), GrantTarget::Object(id), p))
                        .map(|p| p.name())
                        .collect::<Vec<_>>();
                    warehouses.push(json!({"name": object.name.as_str(), "warehouse_id": format!("{:032x}", id.0), "privileges": privileges}));
                }
                ObjectKind::Schema
                    if catalog.is_visible(primary, id)
                        && catalog.holds(primary, GrantTarget::Object(id), P::Usage) =>
                {
                    let privileges = [P::CreateMaskingPolicy, P::CreateRowAccessPolicy]
                        .into_iter()
                        .filter(|&p| catalog.holds(primary, GrantTarget::Object(id), p))
                        .map(P::name)
                        .collect::<Vec<_>>();
                    if !privileges.is_empty()
                        && let Some(db) = object.parent.and_then(|id| catalog.object(id))
                    {
                        schemas.push(json!({"database": db.name.as_str(), "schema": object.name.as_str(), "privileges": privileges}));
                    }
                }
                ObjectKind::MaskingPolicy | ObjectKind::RowAccessPolicy => {
                    has_policy |= catalog.is_visible(roles.all(), id)
                }
                ObjectKind::Role => {
                    owns_role |= roles.contains(object.owner) && catalog.is_live(id)
                }
                ObjectKind::User => manages_users |= catalog.is_visible(roles.all(), id),
                _ => {}
            }
        }
        result["account_privileges"] = json!(account);
        result["create_privileges"] = json!(create);
        result["warehouses"] = Json::Array(warehouses);
        result["policy_schemas"] = Json::Array(schemas);
        result["has_policy"] = json!(has_policy);
        result["owns_role"] = json!(owns_role);
        result["manages_users"] = json!(manages_users);
        Ok(result)
    }

    /// Resolve and authorize a direct stage query before listing and signing stage files.
    pub fn stage_query_plan(&self, session: &str, sql: &str) -> Result<Json> {
        let s = self.session(session)?;
        let c = self.catalog()?;
        let parsed = parse(sql)?;
        let Statement::Query(stmt) = &parsed.statement else {
            return Err(internal("Expected a stage query"));
        };
        let spec = shirokuma_sql::stage::inspect_stage_query(stmt)?
            .ok_or_else(|| internal("Expected a stage reference"))?;
        let resolved = shirokuma_sql::stage::resolve_stage_query(c, s, &spec)?;
        Ok(json!({
            "id": format!("{:032x}", resolved.stage.id.0),
            "version": resolved.stage.version,
            "revision": resolved.revision,
            "root": resolved.stage.root,
            "url": resolved.stage.url,
            "sealed": resolved.stage.sealed,
            "integration": resolved.stage.integration.is_some(),
            "external": resolved.stage.external,
            "path": resolved.spec.path,
            "options": resolved.format.options,
        }))
    }

    /// Resolve and authorize against the live catalog before storage access.
    pub fn stage_plan(&self, session: &str, sql: &str) -> Result<Json> {
        use shirokuma_contracts::command::StageAction;
        let parsed = parse(sql)?;
        if let Statement::Command(Command::CopyInto { spec }) = &parsed.statement {
            return self.copy_plan(session, spec);
        }
        let Statement::Command(Command::StageFiles {
            action,
            name,
            stage_kind,
            path,
            local,
            pattern,
            overwrite,
        }) = parsed.statement
        else {
            return Err(internal("Expected a stage operation"));
        };
        let s = self.session(session)?;
        let c = self.catalog()?;
        let need = match action {
            StageAction::Put | StageAction::Remove => shirokuma_sql::stage::StagePrivilege::Write,
            _ => shirokuma_sql::stage::StagePrivilege::Read,
        };
        let stage = shirokuma_sql::stage::resolve_stage(c, s, stage_kind, &name, &path, need)?;
        if stage.external && action != StageAction::List {
            return Err(Error::new(
                ErrorCode::FeatureNotSupported,
                "External stages support LIST only.",
            ));
        }
        Ok(json!({
            "id": U128(stage.id.0),
            "version": stage.version,
            "revision": stage.revision,
            "root": stage.root,
            "integration": stage.integration.is_some(),
            "action": action,
            "path": path,
            "local": local,
            "pattern": pattern,
            "overwrite": overwrite,
            "url": stage.url,
            "sealed": stage.sealed,
        }))
    }

    /// 文の振り分け先と、必要な能力（ビュー・ポリシーの本体を展開して合成する）。
    pub fn analyze(&self, session: &str, sql: &str) -> Result<(Route, Capabilities)> {
        let catalog = self.catalog()?;
        let s = self.session(session)?;
        if shirokuma_sql::classify::is_ai_usage_history(sql) {
            return Ok((Route::Control, Capabilities::READ));
        }
        let analysis = match parse(sql) {
            Ok(analysis) => analysis,
            Err(error) => {
                let (_, _, select) = shirokuma_sql::parser::parse_ctas(sql).map_err(|_| error)?;
                let (_, read) = self.analyze(session, &select)?;
                return Ok((
                    Route::Warehouse,
                    read.union(Capabilities::ADMIN).union(Capabilities::WRITE),
                ));
            }
        };
        let scope = name_scope(catalog, s);
        // 主ロールが取り消された後でも `USE ROLE` で切り替えられるように、ここでは失敗させない
        // （crates/server の制御プレーンと同じ）。
        let roles = catalog.role_set(&catalog.principal(s)).ok();
        let caps = analysis.capabilities(
            &CatalogDefinitions {
                catalog,
                invoker: roles.as_ref().map(|r| r.all()),
            },
            &scope,
        )?;
        Ok((analysis.route, caps))
    }

    /// AI の文脈（仕様書 ai-governance §4.3）。読み取り専用で、現在のカタログとセッションから作る。
    pub fn ai_context(
        &self,
        session_key: &str,
        model: Option<&str>,
        table: Option<&str>,
    ) -> Result<Json> {
        let catalog = self.catalog()?;
        let session = self.session(session_key)?;
        let principal = catalog.principal(session);
        let Some(user) = principal.user else {
            return Err(Error::new(
                ErrorCode::InsufficientPrivileges,
                "AI context requires a user session.",
            ));
        };
        let roles = catalog.role_set(&principal)?;
        let enabled = matches!(
            catalog.session_param(session, Param::AiEnabled),
            shirokuma_core::param::ParamValue::Bool(true)
        );
        let scope = match catalog.session_param(session, Param::AiDataScope) {
            shirokuma_core::param::ParamValue::Str(scope) => scope,
            _ => "METADATA_ONLY".to_string(),
        };
        let row_error_mode = catalog
            .session_param(session, Param::AiRowErrorMode)
            .display();
        let mut out = json!({
            "user_id": format!("{:032x}", user.0),
            "primary_role_id": format!("{:032x}", roles.primary().0),
            "roles": roles
                .all()
                .iter()
                .map(|role| format!("{:032x}", role.0))
                .collect::<Vec<_>>(),
            "monitor_usage": catalog.has_account_privilege(
                &roles,
                shirokuma_core::privilege::Privilege::MonitorUsage,
            ),
            "enabled": enabled,
            "scope": scope,
            "row_error_mode": row_error_mode,
        });
        if let Some(model) = model {
            let ident = shirokuma_core::ident::Ident::quoted(model, false).map_err(|_| {
                Error::new(
                    ErrorCode::InvalidParameterValue,
                    "AI model must be a normalized single identifier.",
                )
            })?;
            let id = catalog
                .lookup(ObjectKind::AiModel, None, &ident)
                .filter(|id| catalog.is_live(*id))
                .filter(|id| {
                    catalog.is_visible(roles.all(), *id)
                        && catalog.holds(
                            roles.all(),
                            shirokuma_core::catalog::GrantTarget::Object(*id),
                            shirokuma_core::privilege::Privilege::Usage,
                        )
                })
                .ok_or_else(|| Error::not_found("AI MODEL"))?;
            let detail = catalog
                .ai_model_detail(id)
                .ok_or_else(|| Error::not_found("AI MODEL"))?;
            out["model_id"] = json!(format!("{:032x}", id.0));
            out["name"] = json!(detail.model_name);
            out["purposes"] = json!(
                detail
                    .purposes
                    .iter()
                    .map(|purpose| purpose.name())
                    .collect::<Vec<_>>()
            );
            out["dimension"] = match detail.dimension {
                Some(dimension) => json!(dimension),
                None => Json::Null,
            };
        }
        if let Some(table) = table {
            let object = shirokuma_core::ident::ObjectName::parse(table, false).map_err(|_| {
                Error::new(
                    ErrorCode::InvalidParameterValue,
                    "AI context table must be a fully qualified three-part name.",
                )
            })?;
            let parts = object.parts();
            if parts.len() != 3 {
                return Err(Error::new(
                    ErrorCode::InvalidParameterValue,
                    "AI context table must be a fully qualified three-part name.",
                ));
            }
            let database = catalog
                .lookup(ObjectKind::Database, None, &parts[0])
                .filter(|id| catalog.is_live(*id))
                .ok_or_else(|| Error::not_found(table))?;
            let schema = catalog
                .lookup(ObjectKind::Schema, Some(database), &parts[1])
                .filter(|id| catalog.is_live(*id))
                .ok_or_else(|| Error::not_found(table))?;
            let id = catalog
                .lookup(ObjectKind::Table, Some(schema), &parts[2])
                .filter(|id| catalog.is_live(*id))
                .ok_or_else(|| Error::not_found(table))?;
            if !catalog.parents_usable(roles.all(), id) || !catalog.is_visible(roles.all(), id) {
                return Err(Error::not_found(table));
            }
            let columns = catalog
                .object(id)
                .and_then(|object| object.detail.columns())
                .unwrap_or_default();
            let column_names: Vec<&str> =
                columns.iter().map(|column| column.name.as_str()).collect();
            let column_types: Vec<&str> = columns
                .iter()
                .map(|column| column.logical_type.as_str())
                .collect();
            out["table_id"] = json!(format!("{:032x}", id.0));
            out["metadata"] = json!({
                "objectName": catalog.qualified_binding_name(id),
                "columnNames": column_names,
                "columnTypes": column_types,
            });
        }
        Ok(out)
    }

    /// ウェアハウスの文を、この版の状態で束縛する（名前の解決と認可の確定。仕様書 §4.3の13）。
    /// `allowed` はトークンのスコープ（計画08）。与えたら、文の必要な能力をすべて含まなければ拒否する。
    pub fn bind(
        &self,
        session: &str,
        sql: &str,
        operation: U128,
        allowed: Option<Capabilities>,
    ) -> Result<Json> {
        self.bind_at(session, sql, operation, allowed, None)
    }

    pub fn bind_at(
        &self,
        session: &str,
        sql: &str,
        operation: U128,
        allowed: Option<Capabilities>,
        started_ms: Option<i64>,
    ) -> Result<Json> {
        self.bind_at_stage(session, sql, operation, allowed, started_ms, None)
    }

    pub fn bind_at_stage(
        &self,
        session: &str,
        sql: &str,
        operation: U128,
        allowed: Option<Capabilities>,
        started_ms: Option<i64>,
        stage_access: Option<&shirokuma_contracts::scope::StageAccess>,
    ) -> Result<Json> {
        let catalog = self.catalog()?;
        let s = self.session(session)?;
        let analysis = parse(sql)?;
        if let shirokuma_sql::Statement::Command(cmd @ Command::Show { .. }) = &analysis.statement {
            if let Some(allowed) = allowed {
                check_scope(Capabilities::READ, allowed)?;
            }
            let mut catalog = catalog.clone();
            let mut state = s.clone();
            let mut ids = SeededIds { seed: 0, next: 0 };
            let Outcome::Done(mut rows) = (Control {
                catalog: &mut catalog,
                session: &mut state,
                now: self.time(started_ms.unwrap_or_default()),
                ids: &mut ids,
            })
            .execute(cmd, OperationId(0))?
            else {
                return Err(internal("invalid SHOW outcome"));
            };
            if matches!(
                cmd,
                Command::Show {
                    kind: shirokuma_contracts::command::ShowKind::ResourceMonitors,
                    ..
                }
            ) {
                Self::fill_resource_monitor_rows(
                    &catalog,
                    &self.usage,
                    &mut rows,
                    self.time(started_ms.unwrap_or_default()),
                )?;
            }
            return Ok(
                json!({"kind":"done","rows":rows,"show":show_access(&catalog,&state,&rows)?}),
            );
        }
        if analysis.route != Route::Warehouse {
            return Err(internal("control-plane statement passed to the binder"));
        }
        let (_, caps) = self.analyze(session, sql)?;
        if let Some(allowed) = allowed {
            check_scope(caps, allowed)?;
        }
        let maintenance = analysis.is_maintenance();
        let write =
            caps.contains(shirokuma_contracts::capability::Capability::Write) || maintenance;
        // 保存量の上限に達したら、新しい書き込みを止める（仕様書 §6.4、§3.6.6）。
        if write {
            self.usage.check_write().map_err(limit_error)?;
        }
        let op = write.then(|| uuid_string(operation.0));
        let bound = bind_with_history_stage(
            catalog,
            s,
            &analysis.statement,
            op,
            &|id| {
                if write {
                    let physical = shirokuma_sql::control::physical_table(id);
                    if self.ctas.values().any(|c| c.protects(&physical)) {
                        return Err(Error::new(
                            ErrorCode::CatalogVersionChanged,
                            "A pending CTAS is replacing this table.",
                        ));
                    }
                    self.check_physical_write(&physical)
                } else {
                    Ok(())
                }
            },
            &|id, selector| {
                let started_ms = started_ms.ok_or_else(|| {
                    Error::new(
                        ErrorCode::FeatureNotSupported,
                        "Time Travel requires a read-only statement clock.",
                    )
                })?;
                self.historical_read(s, id, selector, started_ms)
            },
            started_ms,
            stage_access,
        )?;
        Ok(match bound {
            Bound::Request(mut req) => {
                if let Some(cache) = req.result_cache.as_mut()
                    && cache.eligible
                    && cache
                        .tables
                        .iter()
                        .any(|pin| self.table_has_pending_write(&pin.table))
                {
                    cache.eligible = false;
                }
                for v in &mut req.views {
                    if v.metadata.is_some()
                        && let Some(suffix) =
                            v.name.strip_prefix("SHIROKUMA.HISTORY_INTERNAL.SNAPSHOTS_")
                    {
                        let id = ObjectId(
                            u128::from_str_radix(suffix, 16)
                                .map_err(|_| internal("Invalid snapshot table"))?,
                        );
                        v.metadata = Some(self.snapshot_rows(
                            s,
                            id,
                            started_ms.ok_or_else(|| internal("Missing snapshot clock"))?,
                        )?);
                    } else if v.metadata.is_some()
                        && let Some(rows) = self.measurements(&v.name, started_ms)
                    {
                        v.metadata = Some(rows);
                    }
                }
                json!({ "kind": "request", "request": req })
            }
            Bound::Done(rows) => json!({ "kind": "done", "rows": rows }),
        })
    }
}

/// 文の必要な能力が、トークンのスコープにすべて含まれるか（仕様書 §9）。
pub fn check_scope(required: Capabilities, allowed: Capabilities) -> Result<()> {
    if required.is_subset_of(allowed) {
        Ok(())
    } else {
        Err(Error::new(
            ErrorCode::InsufficientPrivileges,
            format!(
                "The statement requires capabilities ({}) that the token scope does not allow.",
                required.missing(allowed)
            ),
        ))
    }
}

// SHOW is replayed only as a read. Return a lossless proof for comparison
// with the original projection, including role changes invisible in the rows.
fn show_access(c: &Catalog, s: &Session, rows: &ResultSet) -> Result<String> {
    let roles = c.role_set(&c.principal(s))?;
    let ids = roles.all().iter().map(|r| U128(r.0)).collect::<Vec<_>>();
    Ok(json!([
        U128(s.user.0),
        U128(roles.primary().0),
        ids,
        c.grants_version(),
        s.database.map(|id| U128(id.0)),
        s.schema.map(|id| U128(id.0)),
        rows
    ])
    .to_string())
}

fn name_scope(catalog: &Catalog, session: &Session) -> NameScope {
    let name = |id: Option<ObjectId>| {
        id.and_then(|i| catalog.object(i))
            .map(|o| o.name.as_str().to_string())
    };
    NameScope {
        database: name(session.database),
        schema: name(session.schema),
    }
}

/// UUIDの形の文字列（エンジンの `operation_id`）。
pub fn uuid_string(v: u128) -> String {
    let h = format!("{v:032x}");
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

fn stream_pending_json(p: &shirokuma_sql::control::PendingStream) -> Json {
    json!({
        "operation": format_operation_id(p.operation),
        "stream": format!("{:032x}", p.stream.0),
        "source": format!("{:032x}", p.source.0),
        "namespace": p.namespace,
        "table": p.table,
        "display": p.display,
        "append_only": p.append_only,
    })
}

fn pending_columns_json(p: &PendingColumns) -> Json {
    let change = match &p.change {
        PhysicalColumnChange::Add(c) => json!({
            "kind": "add",
            "column": { "name": c.name, "logical_type": c.logical_type, "nullable": c.nullable },
        }),
        PhysicalColumnChange::Drop(columns) => json!({ "kind": "drop", "columns": columns }),
        PhysicalColumnChange::Rename { from, to } => {
            json!({ "kind": "rename", "from": from, "to": to })
        }
        PhysicalColumnChange::SetType {
            column,
            logical_type,
        } => json!({ "kind": "set_type", "column": column, "logical_type": logical_type }),
        PhysicalColumnChange::DropNotNull(column) => {
            json!({ "kind": "drop_not_null", "column": column })
        }
        PhysicalColumnChange::SetNotNull(column) => {
            json!({ "kind": "set_not_null", "column": column })
        }
    };
    json!({
        "operation": uuid_string(p.operation.0),
        "table": format!("{:032x}", p.table.0),
        "namespace": p.namespace,
        "physical": p.physical,
        "expected_schema_id": p.expected_schema,
        "change": change,
    })
}

fn pending_json(p: &PendingTable) -> Json {
    json!({
        "row_identity": true,
        "operation": uuid_string(p.operation.0),
        "table": format!("{:032x}", p.table.0),
        "namespace": p.namespace,
        "physical": p.physical,
        "display": p.display,
        "qualified": p.qualified,
        "columns": p.columns.iter().map(|c| json!({
            "name": c.name,
            "logical_type": c.logical_type,
            "nullable": c.nullable,
        })).collect::<Vec<_>>(),
    })
}

/// エラーの応答（仕様書 §10.3 の `{ code, sqlstate, message }`）。
pub fn error_json(e: &Error) -> Json {
    json!({
        "error": {
            "code": e.code.as_str(),
            "sqlstate": e.code.sqlstate(),
            "message": e.message,
            "status": shirokuma_contracts::status::http_status(e.code),
        }
    })
}

/// 結果セットの型（テスト用）。
pub fn rows_of(reply: &Json) -> Option<ResultSet> {
    serde_json::from_value(reply.get("rows")?.clone()).ok()
}

/// ブラウザが実行の前に保存する操作 ID の要否。文の解析だけで判断し、
/// 権限とオブジェクトの存在は問い合わせない。解析エラーも実行入口で記録する。
pub(crate) fn operation_id_required(sql: &str) -> bool {
    let Ok(a) = parse(sql) else {
        return shirokuma_sql::parser::parse_ctas(sql).is_ok();
    };
    match &a.statement {
        Statement::Command(cmd) => {
            a.is_copy()
                || a.is_copy_export()
                || a.is_truncate()
                || a.is_maintenance()
                || matches!(
                    cmd,
                    Command::WapWrite { .. }
                        | Command::WapAudit { .. }
                        | Command::WapPublish { .. }
                        | Command::WapDiscard { .. }
                )
                || (cmd.capabilities() == Capabilities::ADMIN
                    && !matches!(cmd, Command::ReconcileOperation { .. })
                    && !warehouse_gates(cmd).1
                    && aborted_warehouse(cmd).is_none())
        }
        Statement::Query(_) => {
            a.is_insert_values()
                || a.is_merge()
                || a.is_overwrite()
                || a.is_insert_select()
                || a.is_simple_delete()
                || a.is_simple_update()
        }
    }
}

/// `ALTER WAREHOUSE w ABORT ALL QUERIES` のウェアハウスの名前。
fn aborted_warehouse(cmd: &Command) -> Option<String> {
    match cmd {
        Command::AlterWarehouse {
            name,
            change: shirokuma_contracts::command::WarehouseChange::AbortAllQueries,
            ..
        } => Some(name.clone()),
        _ => None,
    }
}

/// 実体の起動・停止を合わせるウェアハウスのDOの名前と、起動かサイズの変更か（新しいインスタンスを起動できなければ文をエラーにする）。
/// 作成・変更・改名（前後の名前）・削除のあと、そのウェアハウスのDOがカタログの状態を読み直して合わせる。
fn warehouse_gates(cmd: &Command) -> (Vec<String>, bool) {
    use shirokuma_contracts::command::{ObjectType, WarehouseChange};
    match cmd {
        Command::CreateWarehouse { name, .. } => (vec![name.clone()], false),
        Command::AlterWarehouse {
            change: WarehouseChange::AbortAllQueries,
            ..
        } => (Vec::new(), false),
        // 起動とサイズの変更は、新しいインスタンスを起動できなければ文をエラーにする（費用の上限で許されないサイズ
        // なら WAREHOUSE_SIZE_NOT_AVAILABLE。カタログは元の状態・サイズに戻っている）。
        Command::AlterWarehouse { name, change, .. } => (
            vec![name.clone()],
            match change {
                WarehouseChange::Resume { .. } => true,
                WarehouseChange::Set { options, .. } => options.size.is_some(),
                // UNSET WAREHOUSE_SIZE は XSMALL へのサイズの変更。
                WarehouseChange::Unset(names) => names.iter().any(|n| n == "WAREHOUSE_SIZE"),
                _ => false,
            },
        ),
        Command::Rename {
            object_type: ObjectType::Warehouse,
            name,
            new_name,
            ..
        } => (
            vec![name.last().to_string(), new_name.last().to_string()],
            false,
        ),
        Command::Drop {
            object_type: ObjectType::Warehouse,
            name,
            ..
        } => (vec![name.last().to_string()], false),
        _ => (Vec::new(), false),
    }
}
