//! カタログ: 制御プレーンが持つメタデータと権限の正本（仕様書 §3.2）。
//!
//! すべての変更は [`Catalog::transact`] を通る。変更は作業用の複製に対して行い、
//! 途中でエラーになれば何も変わらない（文ごとに原子的）。成功した変更だけが版を進める。
//!
//! 永続化はコアの外（Account DO、SQLite、PostgreSQL）が行う。コアは状態の遷移と判定だけを決める。

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::error::{Error, ErrorCode, Result};
use crate::id::{ExternalId, ObjectId, OperationId, RegistrationId, Timestamp};
use crate::ident::{Ident, ObjectName};
use crate::kind::{Namespace, ObjectKind, Scope};
use crate::param::{Param, ParamValue, Params};
use crate::privilege::Privilege;
use crate::warehouse::Warehouse;

pub use crate::ai::AiModelDetail;
pub use crate::ml::MlModelDetail;

mod authz;
mod columns;
mod dcl;
mod ddl;
mod pipe;
mod policy;
mod resource;
mod task;
mod users;
mod wap;

pub use authz::{Principal, RoleSet};
pub use columns::{ColumnChange, KeyDefinition, KeyKind, PreparedColumnChange, TableKey};
pub use dcl::{CurrentGrants, FutureScope, GrantInfo, GranteeName, PrivilegeSet, TargetName};
pub use ddl::{
    CloneSpec, ContainerChange, CreateMode, CreateOutcome, DropOutcome, NewObject, PublishOutcome,
    RelationChange, WarehouseChange,
};
pub use pipe::{PipeDetail, PipeRun, PipeRunState};
pub use policy::{PolicyReference, ReferenceReason, TagAssignment, TagDetail, tag_type_family};
pub use task::{TaskDetail, TaskRun, TaskRunState, TaskState, TaskTrigger};
pub use users::{
    BootstrapConfig, DefaultSecondaryRoles, FirstAdmin, LoginOutcome, LoginRejection, Registration,
    UserChange, UserDetail, UserExtras,
};

/// ロールの付与先。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum Grantee {
    Role(ObjectId),
    User(ObjectId),
}

/// 権限の対象。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum GrantTarget {
    Account,
    Object(ObjectId),
}

/// 権限の付与1件の鍵。付与者ごとに別の付与として記録する（仕様書 §4.3の6）。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct GrantKey {
    pub target: GrantTarget,
    pub privilege: Privilege,
    pub grantee: ObjectId,
    pub grantor: ObjectId,
}

/// 将来の付与の鍵（仕様書 §4.3の8）。`scope` はデータベースかスキーマ。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct FutureKey {
    pub scope: ObjectId,
    pub kind: ObjectKind,
    pub privilege: Privilege,
    pub grantee: ObjectId,
}

/// 将来の付与の内容。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct FutureGrant {
    pub grantor: ObjectId,
    pub grant_option: bool,
}

/// システムロールのID（デプロイ時に外から渡す。仕様書 §4.1）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct SystemRoles {
    pub accountadmin: ObjectId,
    pub securityadmin: ObjectId,
    pub useradmin: ObjectId,
    pub sysadmin: ObjectId,
    pub public: ObjectId,
}

impl SystemRoles {
    pub fn all(&self) -> [ObjectId; 5] {
        [
            self.accountadmin,
            self.securityadmin,
            self.useradmin,
            self.sysadmin,
            self.public,
        ]
    }

    pub fn contains(&self, id: ObjectId) -> bool {
        self.all().contains(&id)
    }
}

/// オブジェクトの状態。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ObjectState {
    /// 作成済みで公開前（仕様書 §3.3、§4.3の13）。名前は見えず、権限の判定の対象にもならない。
    Pending(OperationId),
    Active,
    /// 削除済み。`purge_after` を過ぎたら完全に消す（仕様書 §7.3）。
    Dropped {
        // The journal can contain several drops at the same millisecond.
        order: u64,
        at: Timestamp,
        purge_after: Timestamp,
    },
}

/// テーブル・ビューの列。field IDはIcebergのもの（ビューは制御プレーンが振る）。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Column {
    pub field_id: u32,
    pub name: Ident,
    /// 論理型（仕様書 §10.1）。型の解釈は計画03・11で入れる。
    pub logical_type: String,
    pub nullable: bool,
    pub comment: Option<String>,
}

/// ポリシーの定義。本体の式はコアでは解釈しない（段階0の計画02）。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct PolicyDetail {
    /// 引数の名前と型（例: `val STRING`）。
    pub signature: String,
    pub return_type: String,
    pub body: String,
    /// 本体が参照するテーブル（マッピングテーブル）。パースはcrates/sqlが行い、結果のIDを渡す。
    pub referenced_tables: Vec<ObjectId>,
}

/// Streamの定義（仕様書 §9.13.1）。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct StreamDetail {
    /// 元表のオブジェクトID（改名しても同じIDで追う）。
    pub source: ObjectId,
    /// 作成時に固定した元表のIcebergテーブルUUID。
    pub source_table_uuid: String,
    pub append_only: bool,
    /// 消費済みの起点スナップショット。`None` は明示的な空集合。
    pub consumed: Option<i64>,
}

/// Streamの区間の予約（制御プレーンの比較と交換。仕様書 §9.13.1）。
/// 決着するまでStreamがDROPされても残し、回収と別の消費から隔離する。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct StreamReservation {
    pub stream: ObjectId,
    pub source: ObjectId,
    pub source_table_uuid: String,
    pub append_only: bool,
    pub start: Option<i64>,
    pub end: Option<i64>,
    pub operation: OperationId,
}

/// テーブルの物理的な同一性と、制御プレーンが確定したデータの版。
/// 結果キャッシュはエンジンを起こさずに、この版だけで参照先のスナップショットを照合する。
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct TableDataPin {
    pub table_uuid: String,
    /// 確定済みの最新スナップショット。`None` は空表（または初期状態）。
    pub snapshot_id: Option<i64>,
    /// 確定したデータ変更の世代。スナップショットの親が分からない場合も単調に進む。
    pub generation: u64,
}

/// ML モデルの非公開の学習結果。公開メタデータ（`MlModelDetail`）とは分けて管理する。
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct MlModelState {
    pub season_length: u16,
    /// 学習済みの成果物（1〜32768 バイト）。SHOW・DESCRIBE には出さない。
    pub artifact: Vec<u8>,
}

/// 元表の物理テーブルUUIDごとに、Accountの記録で確定した最新のスナップショットと親子関係を持つ。
/// WHEN はエンジンを起動せずに、この確定情報だけで変更の有無を判定する。
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct SourceSnapshot {
    /// 最新と分かっているスナップショット。`None` は空表として確定している状態。
    pub latest: Option<i64>,
    /// 観測したスナップショットの親。照合遅れの古い確定を最新へ巻き戻さないために使う。
    pub parents: BTreeMap<i64, Option<i64>>,
    /// 最新のスナップショットのコミット時刻（ミリ秒。分かるときだけ）。
    pub latest_time_ms: Option<i64>,
}

impl SourceSnapshot {
    /// `cur` から親をたどって `target` に到達するか（`cur == target` を含む）。
    fn reaches(&self, mut cur: Option<i64>, target: i64) -> bool {
        let mut seen = BTreeSet::new();
        while let Some(id) = cur {
            if id == target {
                return true;
            }
            if !seen.insert(id) {
                break;
            }
            cur = self.parents.get(&id).copied().flatten();
        }
        false
    }

    /// 1つの確定を記録する。古い確定や親の遅延が最新を巻き戻さない。空表への巻き戻しもしない。
    fn observe(
        &mut self,
        snapshot: Option<i64>,
        parent: Option<i64>,
        time_ms: Option<i64>,
    ) -> bool {
        let before = self.clone();
        let Some(id) = snapshot else {
            return *self != before;
        };
        self.parents.entry(id).or_insert(parent);
        match self.latest {
            None => {
                self.latest = Some(id);
                if time_ms.is_some() {
                    self.latest_time_ms = time_ms;
                }
            }
            Some(current) if current == id => {}
            Some(current) => {
                if self.reaches(Some(current), id) {
                    // 既に最新の祖先。遅れて届いた古い確定なので最新を戻さない。
                } else if self.reaches(Some(id), current) {
                    self.latest = Some(id);
                    self.latest_time_ms = time_ms.or(self.latest_time_ms);
                } else {
                    let newer = match (self.latest_time_ms, time_ms) {
                        (Some(old), Some(new)) if old != new => new > old,
                        _ => id > current,
                    };
                    if newer {
                        self.latest = Some(id);
                        self.latest_time_ms = time_ms;
                    }
                }
            }
        }
        *self != before
    }
}

/// 種類ごとの属性。
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Detail {
    User(UserDetail),
    Role,
    Warehouse(Warehouse),
    ResourceMonitor(crate::resource::ResourceMonitorDetail),
    Database,
    Schema {
        managed_access: bool,
    },
    Table {
        columns: Vec<Column>,
        keys: Vec<TableKey>,
    },
    View {
        secure: bool,
        definition: String,
        columns: Vec<Column>,
        /// 定義が参照するオブジェクト（作成時にcrates/sqlが解決して渡す）。
        referenced: Vec<ObjectId>,
    },
    Stage {
        external: bool,
        url: Option<String>,
        sealed: Option<String>,
        format: Option<ObjectId>,
        options: BTreeMap<String, String>,
        integration: Option<ObjectId>,
    },
    FileFormat {
        options: BTreeMap<String, String>,
    },
    Sequence {
        start: i64,
        next: Option<i64>,
        increment: i64,
    },
    Function {
        args: Vec<(String, String)>,
        referenced: Vec<ObjectId>,
        return_type: String,
        body: String,
        secure: bool,
    },
    MaskingPolicy(PolicyDetail),
    RowAccessPolicy(PolicyDetail),
    Tag(TagDetail),
    Stream(StreamDetail),
    Task(TaskDetail),
    StorageIntegration(StorageIntegrationDetail),
    Pipe(PipeDetail),
    AiModel(AiModelDetail),
    MlModel(MlModelDetail),
}

/// Storage Integration の接続定義（資格情報はここに置かない）。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct StorageIntegrationDetail {
    pub provider: String,
    pub enabled: bool,
    pub allowed_locations: Vec<String>,
}

impl Detail {
    /// 属性が種類に合っているか。
    pub fn matches(&self, kind: ObjectKind) -> bool {
        matches!(
            (self, kind),
            (Detail::User(_), ObjectKind::User)
                | (Detail::Role, ObjectKind::Role)
                | (Detail::Warehouse(_), ObjectKind::Warehouse)
                | (Detail::ResourceMonitor(_), ObjectKind::ResourceMonitor)
                | (Detail::Database, ObjectKind::Database)
                | (Detail::Schema { .. }, ObjectKind::Schema)
                | (Detail::Table { .. }, ObjectKind::Table)
                | (Detail::View { .. }, ObjectKind::View)
                | (Detail::Stage { .. }, ObjectKind::Stage)
                | (Detail::FileFormat { .. }, ObjectKind::FileFormat)
                | (Detail::Sequence { .. }, ObjectKind::Sequence)
                | (Detail::Function { .. }, ObjectKind::Function)
                | (Detail::MaskingPolicy(_), ObjectKind::MaskingPolicy)
                | (Detail::RowAccessPolicy(_), ObjectKind::RowAccessPolicy)
                | (Detail::Tag(_), ObjectKind::Tag)
                | (Detail::Stream(_), ObjectKind::Stream)
                | (Detail::Task(_), ObjectKind::Task)
                | (
                    Detail::StorageIntegration(_),
                    ObjectKind::StorageIntegration
                )
                | (Detail::Pipe(_), ObjectKind::Pipe)
                | (Detail::AiModel(_), ObjectKind::AiModel)
                | (Detail::MlModel(_), ObjectKind::MlModel)
        )
    }

    pub fn is_external_stage(&self) -> bool {
        matches!(self, Detail::Stage { external: true, .. })
    }

    pub fn columns(&self) -> Option<&[Column]> {
        match self {
            Detail::Table { columns, .. } | Detail::View { columns, .. } => Some(columns),
            _ => None,
        }
    }

    pub fn policy(&self) -> Option<&PolicyDetail> {
        match self {
            Detail::MaskingPolicy(p) | Detail::RowAccessPolicy(p) => Some(p),
            _ => None,
        }
    }

    pub fn tag(&self) -> Option<&TagDetail> {
        match self {
            Detail::Tag(t) => Some(t),
            _ => None,
        }
    }
}

/// カタログのオブジェクト。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Object {
    pub id: ObjectId,
    pub kind: ObjectKind,
    pub name: Ident,
    /// スキーマ内のオブジェクトはスキーマ、スキーマはデータベース、アカウント直下は `None`。
    pub parent: Option<ObjectId>,
    /// 所有ロール（仕様書 §4.3の3）。
    pub owner: ObjectId,
    pub created_at: Timestamp,
    pub state: ObjectState,
    /// 定義の版。定義・名前・パラメータ・ポリシーの割り当てが変わると進む（仕様書 §4.3の13）。
    pub version: u64,
    pub comment: Option<String>,
    pub params: Params,
    pub detail: Detail,
    /// CLONEの複製元。
    pub cloned_from: Option<ObjectId>,
}

impl Object {
    pub fn is_active(&self) -> bool {
        matches!(self.state, ObjectState::Active)
    }

    pub fn is_dropped(&self) -> bool {
        matches!(self.state, ObjectState::Dropped { .. })
    }
}

/// 所有ロールが変わった Task/Pipe の定期実行を止める。新しい所有ロールが
/// `ALTER TASK ... RESUME` / `ALTER PIPE ... PAUSED = FALSE` で明示的に再承認するまで、
/// 定期予約と書き込みを再開しない。
pub(crate) fn stop_periodic_on_owner_change(o: &mut Object) -> bool {
    let stopped = match &mut o.detail {
        Detail::Task(task) if task.state != TaskState::Suspended || task.next_run_at.is_some() => {
            task.state = TaskState::Suspended;
            task.next_run_at = None;
            true
        }
        Detail::Pipe(pipe) if !pipe.paused || pipe.next_check_at.is_some() => {
            pipe.paused = true;
            pipe.next_check_at = None;
            true
        }
        _ => false,
    };
    if stopped {
        o.version += 1;
    }
    stopped
}

/// ポリシーの割り当ての鍵。1つの列にマスキングポリシーは1つ、1つの表に行アクセスポリシーは1つ。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum AssignmentKey {
    Masking { target: ObjectId, column: u32 },
    RowAccess { target: ObjectId },
}

/// ポリシーの割り当て（仕様書 §8.1、§8.2、§7.2）。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct PolicyAssignment {
    pub target: ObjectId,
    pub policy: ObjectId,
    /// マスキングでは `[マスク対象, USINGの列...]`、行アクセスでは引数に束縛する列。field ID。
    pub columns: Vec<u32>,
    /// CLONEで元のテーブルから引き継いだ割り当てか（解除の権限が違う。仕様書 §4.3の14）。
    pub inherited_from_clone: bool,
}

/// タグの付与の内部表現。CLONEで引き継いだ付与は、保護を外すのに追加の権限が要る。
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) struct TagBinding {
    pub value: String,
    pub inherited_from_clone: bool,
}

/// 名前の解決に使うセッションの文脈（現在のデータベースとスキーマ）。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct NameContext {
    pub database: Option<ObjectId>,
    pub schema: Option<ObjectId>,
}

type NameKey = (Namespace, Option<ObjectId>, Ident);

/// A file outcome published atomically with the operation decision.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct LoadRecord {
    pub name: String,
    pub location: String,
    pub etag: String,
    pub size: u64,
    pub at_ms: i64,
    pub parsed: i64,
    pub loaded: i64,
    pub errors: i64,
    pub status: String,
    pub query_id: String,
}

impl LoadRecord {
    pub fn retained(&self, now_ms: i64) -> bool {
        self.at_ms > now_ms.saturating_sub(64 * 86_400_000)
    }
}

/// カタログ。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Catalog {
    account_name: Ident,
    version: u64,
    grants_version: u64,
    objects: BTreeMap<ObjectId, Object>,
    // ACCOUNT_USAGE only. Never part of name resolution, grants, or UNDROP.
    deleted_views: alloc::collections::VecDeque<Object>,
    /// 公開済み（Active）のオブジェクトの名前の索引。
    names: BTreeMap<NameKey, ObjectId>,
    /// ロールの付与: (付与先, ロール) → 付与者。
    role_edges: BTreeMap<(Grantee, ObjectId), ObjectId>,
    /// 権限の付与 → `WITH GRANT OPTION` か。
    grants: BTreeMap<GrantKey, bool>,
    future_grants: BTreeMap<FutureKey, FutureGrant>,
    assignments: BTreeMap<AssignmentKey, PolicyAssignment>,
    /// タグの付与: (タグ, 対象, 列のfield ID) → 値とCLONE由来か。列が `None` なら表全体。
    tag_assignments: BTreeMap<(ObjectId, ObjectId, Option<u32>), TagBinding>,
    account_params: Params,
    system: SystemRoles,
    /// システムロールの間の付与（取り消せない）。
    system_edges: BTreeSet<(Grantee, ObjectId)>,
    /// システムロールに最初から付いているアカウントの権限（取り消せない）。
    system_grants: BTreeSet<GrantKey>,
    setup_pending: bool,
    registrations: BTreeMap<RegistrationId, Registration>,
    registration_limit: u32,
    /// 直近1時間に受け付けた登録待ちの時刻（受付の頻度の上限。仕様書 §4.1）。
    pub(crate) recent_registrations: Vec<Timestamp>,
    pub(crate) registration_rate_per_hour: u32,
    pending_ops: BTreeMap<OperationId, ddl::PendingOp>,
    /// 公開前の列の変更（仕様書 §4.3の13）。
    pending_columns: BTreeMap<OperationId, columns::PendingColumnChange>,
    /// テーブルごとの公開済みのIcebergのschema ID（仕様書 §3.6.5）。
    published_schemas: BTreeMap<ObjectId, i32>,
    // A logical move or SWAP never moves an Iceberg table.
    table_databases: BTreeMap<ObjectId, ObjectId>,
    // Logical types and keys of superseded Iceberg schemas (for AT/BEFORE CLONE).
    schema_history: BTreeMap<(ObjectId, i32), Detail>,
    // Public schema transitions, independent of data snapshot commits.
    schema_timeline: BTreeMap<ObjectId, Vec<(i64, i32)>>,
    loads: BTreeMap<ObjectId, Vec<LoadRecord>>,
    /// Stream の区間の予約。Stream のDROP後も決着まで残す。
    stream_reservations: BTreeMap<ObjectId, StreamReservation>,
    /// Task の実行履歴。Task の DROP 後も未決着の実行と履歴を残す。
    task_runs: BTreeMap<OperationId, TaskRun>,
    /// Pipe の実行履歴。Pipe の DROP 後も未決着の実行と履歴を残す。
    pipe_runs: BTreeMap<OperationId, PipeRun>,
    /// 元表の物理テーブルUUIDごとの確定済みスナップショット（Task の WHEN を制御プレーンで判定する）。
    source_snapshots: BTreeMap<String, SourceSnapshot>,
    /// テーブルオブジェクトごとの物理テーブルUUIDと確定済みデータの版（結果キャッシュ用）。
    table_pins: BTreeMap<ObjectId, TableDataPin>,
    /// ML モデルの非公開の成果物と季節周期。
    ml_states: BTreeMap<ObjectId, MlModelState>,
    /// Task の予定間隔の1分（マイクロ秒）。開発用の短縮値も記録に残して再生できる。
    task_minute_micros: i64,
    /// WAP 候補（仕様書 §9.13.4）。テーブルIDと候補名で引く。
    pub(crate) wap_candidates: BTreeMap<(ObjectId, String), crate::wap::WapCandidate>,
    /// WAP WRITE の処理中の予約（テーブルごとに1件）。
    pub(crate) wap_reservations: BTreeMap<ObjectId, crate::wap::WapReservation>,
}

impl Catalog {
    pub fn loads(&self, id: ObjectId) -> &[LoadRecord] {
        self.loads.get(&id).map(Vec::as_slice).unwrap_or_default()
    }
    pub fn record_loads(&mut self, id: ObjectId, rows: Vec<LoadRecord>, now_ms: i64) {
        let history = self.loads.entry(id).or_default();
        history.retain(|r| r.retained(now_ms));
        history.extend(rows);
    }
    /// アカウント名。
    pub fn account_name(&self) -> &Ident {
        &self.account_name
    }

    /// カタログ全体の版。成功した変更ごとに1つ進む。
    pub fn version(&self) -> u64 {
        self.version
    }

    /// 権限グラフ（ロールの付与、権限の付与、将来の付与、所有権、オブジェクトの状態）の版。
    pub fn grants_version(&self) -> u64 {
        self.grants_version
    }

    pub fn system_roles(&self) -> &SystemRoles {
        &self.system
    }

    pub fn object(&self, id: ObjectId) -> Option<&Object> {
        self.objects.get(&id)
    }

    pub fn deleted_views(&self) -> impl Iterator<Item = &Object> {
        self.deleted_views.iter()
    }

    pub fn objects(&self) -> impl Iterator<Item = &Object> {
        self.objects.values()
    }

    pub fn account_params(&self) -> &Params {
        &self.account_params
    }

    /// Stream の定義（なければ `None`）。
    /// Task の予定の1分（マイクロ秒）。既定は 60 秒。
    pub fn task_minute_micros(&self) -> i64 {
        self.task_minute_micros
    }

    /// Task の予定の1分を、記録に残す単位で設定する（開発・試験用。既定 60000 ミリ秒）。
    pub fn set_task_minute_millis(&mut self, minute_millis: i64) -> Result<bool> {
        if !(1..=86_400_000).contains(&minute_millis) {
            return Err(Error::new(
                ErrorCode::InvalidParameterValue,
                "Task minute must be a positive number of milliseconds.",
            ));
        }
        let micros = minute_millis.saturating_mul(1000);
        self.transact(|c| {
            let changed = c.task_minute_micros != micros;
            c.task_minute_micros = micros;
            Ok(changed)
        })
    }

    pub fn stream_detail(&self, id: ObjectId) -> Option<&StreamDetail> {
        match &self.objects.get(&id)?.detail {
            Detail::Stream(detail) => Some(detail),
            _ => None,
        }
    }

    pub fn ai_model_detail(&self, id: ObjectId) -> Option<&AiModelDetail> {
        match &self.objects.get(&id)?.detail {
            Detail::AiModel(detail) => Some(detail),
            _ => None,
        }
    }

    pub fn ml_model_detail(&self, id: ObjectId) -> Option<&MlModelDetail> {
        match &self.objects.get(&id)?.detail {
            Detail::MlModel(detail) => Some(detail),
            _ => None,
        }
    }

    /// ML モデルの非公開の成果物と季節周期（学習済みでなければ `None`）。
    pub fn ml_model_state(&self, id: ObjectId) -> Option<&MlModelState> {
        self.ml_states.get(&id)
    }

    /// ML モデルの推論を認可する（仕様書 §9.14.4）。可視範囲の不一致や権限不足は
    /// 存在しないモデルと同じ `OBJECT_NOT_FOUND` にする。
    pub fn authorize_ml_inference(
        &self,
        p: &Principal,
        model: ObjectId,
        current: &crate::ml::VisibilityScope,
    ) -> Result<()> {
        let not_found = || Error::not_found("ML MODEL");
        let Some(user) = p.user else {
            return Err(not_found());
        };
        let rs = self.role_set(p).map_err(|_| not_found())?;
        let roles = rs.all();
        if current.user != Some(user)
            || current.primary_role != Some(rs.primary())
            || current.active_roles.as_ref() != Some(roles)
            || !current.has_all_fields()
        {
            return Err(not_found());
        }
        let detail = self
            .objects
            .get(&model)
            .filter(|o| o.kind == ObjectKind::MlModel && self.is_live(model))
            .and_then(|o| match &o.detail {
                Detail::MlModel(detail) => Some(detail),
                _ => None,
            })
            .ok_or_else(not_found)?;
        detail.validate().map_err(|_| not_found())?;
        if !crate::ml::visibility_matches(&detail.training_scope, current)
            || !self.parents_usable(roles, model)
            || !self.holds(roles, GrantTarget::Object(model), Privilege::Usage)
        {
            return Err(not_found());
        }
        for r in &detail.referenced {
            let ok = self.objects.get(r).is_some_and(|o| {
                matches!(o.kind, ObjectKind::Table | ObjectKind::View) && self.is_live(*r)
            }) && self.parents_usable(roles, *r)
                && self.holds(roles, GrantTarget::Object(*r), Privilege::Select);
            if !ok {
                return Err(not_found());
            }
        }
        Ok(())
    }

    /// 物理テーブルUUIDの確定済み最新スナップショット。`None` は未観測、`Some(None)` は空表として確定。
    pub fn source_snapshot(&self, table_uuid: &str) -> Option<Option<i64>> {
        self.source_snapshots.get(table_uuid).map(|s| s.latest)
    }

    /// 元表の1コミットを記録する（親と時刻は分かるときだけ）。照合の遅れで最新を巻き戻さない。
    pub fn observe_source_snapshot(
        &mut self,
        table_uuid: &str,
        snapshot: Option<i64>,
        parent: Option<i64>,
        time_ms: Option<i64>,
    ) -> Result<bool> {
        self.transact(
            |c| Ok(c.observe_source_snapshot_inner(table_uuid, snapshot, parent, time_ms)),
        )
    }

    pub(crate) fn observe_source_snapshot_inner(
        &mut self,
        table_uuid: &str,
        snapshot: Option<i64>,
        parent: Option<i64>,
        time_ms: Option<i64>,
    ) -> bool {
        if table_uuid.is_empty() {
            return false;
        }
        let existed = self.source_snapshots.contains_key(table_uuid);
        let state = self
            .source_snapshots
            .entry(table_uuid.to_string())
            .or_default();
        let observed = state.observe(snapshot, parent, time_ms);
        !existed || observed
    }

    /// テーブルの物理的な同一性と初期スナップショットを記録する。
    /// UUID が変わったテーブルは旧い結果キャッシュと結び付かないよう世代を進める。
    pub fn register_table_data(
        &mut self,
        table: ObjectId,
        table_uuid: &str,
        snapshot_id: Option<i64>,
    ) -> Result<bool> {
        if table_uuid.is_empty() {
            return Ok(false);
        }
        self.transact(|c| {
            if !matches!(
                c.objects.get(&table),
                Some(o) if o.kind == ObjectKind::Table && o.is_active()
            ) {
                return Ok(false);
            }
            let observed = c.observe_source_snapshot_inner(table_uuid, snapshot_id, None, None);
            let latest = c
                .source_snapshots
                .get(table_uuid)
                .map(|s| s.latest)
                .unwrap_or(snapshot_id);
            let mut changed = observed;
            match c.table_pins.get(&table).cloned() {
                None => {
                    c.table_pins.insert(
                        table,
                        TableDataPin {
                            table_uuid: table_uuid.to_string(),
                            snapshot_id: latest,
                            generation: 0,
                        },
                    );
                    changed = true;
                }
                Some(mut pin) => {
                    if pin.table_uuid != table_uuid {
                        pin.table_uuid = table_uuid.to_string();
                        pin.snapshot_id = latest;
                        pin.generation = pin.generation.saturating_add(1);
                        c.table_pins.insert(table, pin);
                        changed = true;
                    } else if pin.snapshot_id != latest {
                        pin.snapshot_id = latest;
                        pin.generation = pin.generation.saturating_add(1);
                        c.table_pins.insert(table, pin);
                        changed = true;
                    }
                }
            }
            Ok(changed)
        })
    }

    /// テーブルの1コミットを記録する。親子関係で古い確定を最新に巻き戻さず、
    /// 最新スナップショットが変わったときだけテーブルの世代を進める。
    pub fn observe_table_commit(
        &mut self,
        table: Option<ObjectId>,
        table_uuid: &str,
        snapshot_id: Option<i64>,
        parent: Option<i64>,
        time_ms: Option<i64>,
    ) -> Result<bool> {
        if table_uuid.is_empty() {
            return Ok(false);
        }
        self.transact(|c| {
            let observed =
                c.observe_source_snapshot_inner(table_uuid, snapshot_id, parent, time_ms);
            let mut changed = observed;
            if let Some(id) = table {
                changed |= c.note_table_pin_inner(id, table_uuid, snapshot_id);
            }
            Ok(changed)
        })
    }

    /// テーブルオブジェクトの確定済みデータの版。未登録（旧い記録）なら `None`。
    pub fn table_data_pin(&self, table: ObjectId) -> Option<TableDataPin> {
        self.objects
            .get(&table)
            .filter(|o| o.kind == ObjectKind::Table)
            .and(self.table_pins.get(&table))
            .cloned()
    }

    /// トランザクションの内側で、観測したスナップショットをテーブルの版へ反映する。
    pub(crate) fn note_table_pin_inner(
        &mut self,
        table: ObjectId,
        table_uuid: &str,
        snapshot_id: Option<i64>,
    ) -> bool {
        if table_uuid.is_empty()
            || !matches!(self.objects.get(&table), Some(o) if o.kind == ObjectKind::Table)
        {
            return false;
        }
        let latest = self
            .source_snapshots
            .get(table_uuid)
            .map(|s| s.latest)
            .unwrap_or(snapshot_id);
        match self.table_pins.get(&table).cloned() {
            Some(mut pin) if pin.table_uuid == table_uuid => {
                if pin.snapshot_id == latest {
                    false
                } else {
                    pin.snapshot_id = latest;
                    pin.generation = pin.generation.saturating_add(1);
                    self.table_pins.insert(table, pin);
                    true
                }
            }
            other => {
                let generation = other.map(|p| p.generation.saturating_add(1)).unwrap_or(0);
                self.table_pins.insert(
                    table,
                    TableDataPin {
                        table_uuid: table_uuid.to_string(),
                        snapshot_id: latest,
                        generation,
                    },
                );
                true
            }
        }
    }

    /// Stream の予約の一覧。
    pub fn stream_reservations(&self) -> impl Iterator<Item = &StreamReservation> {
        self.stream_reservations.values()
    }

    /// Stream の予約（なければ `None`）。
    pub fn stream_reservation(&self, stream: ObjectId) -> Option<&StreamReservation> {
        self.stream_reservations.get(&stream)
    }

    /// Stream の区間を操作IDに排他的に予約する（比較と交換）。
    pub fn reserve_stream(
        &mut self,
        stream: ObjectId,
        operation: OperationId,
        expected_start: Option<i64>,
        end: Option<i64>,
    ) -> Result<()> {
        self.transact(|c| {
            let detail = c
                .objects
                .get(&stream)
                .filter(|o| o.is_active() && o.kind == ObjectKind::Stream)
                .and_then(|o| match &o.detail {
                    Detail::Stream(d) => Some(d.clone()),
                    _ => None,
                })
                .ok_or_else(|| Error::not_found("STREAM"))?;
            if !c.is_live(detail.source) {
                return Err(Error::not_found(&c.qualified_name(detail.source)));
            }
            if detail.consumed != expected_start {
                return Err(Error::new(
                    ErrorCode::CatalogVersionChanged,
                    "The stream start changed before the interval was reserved.",
                ));
            }
            if let Some(existing) = c.stream_reservations.get(&stream) {
                if existing.operation == operation
                    && existing.start == expected_start
                    && existing.end == end
                {
                    return Ok(());
                }
                return Err(Error::new(
                    ErrorCode::CommitConflict,
                    "The stream interval is already reserved by another operation.",
                ));
            }
            c.stream_reservations.insert(
                stream,
                StreamReservation {
                    stream,
                    source: detail.source,
                    source_table_uuid: detail.source_table_uuid.clone(),
                    append_only: detail.append_only,
                    start: expected_start,
                    end,
                    operation,
                },
            );
            Ok(())
        })
    }

    /// 出力のコミットが成立した後に、予約を確認してオフセットを終点まで進める。
    /// 出力のコミットと制御プレーンの記録は別なので、同じ操作・終点の予約だけを進める。
    pub fn advance_stream(
        &mut self,
        stream: ObjectId,
        operation: OperationId,
        end: Option<i64>,
    ) -> Result<()> {
        self.transact(|c| {
            let reservation = c.stream_reservations.get(&stream).cloned().ok_or_else(|| {
                Error::new(
                    ErrorCode::CommitConflict,
                    "The stream interval was not reserved by this operation.",
                )
            })?;
            if reservation.operation != operation || reservation.end != end {
                return Err(Error::new(
                    ErrorCode::CommitConflict,
                    "The stream interval does not match this operation.",
                ));
            }
            if let Some(object) = c.objects.get_mut(&stream) {
                let Detail::Stream(detail) = &mut object.detail else {
                    return Err(Error::new(
                        ErrorCode::CommitConflict,
                        "The reserved stream no longer exists.",
                    ));
                };
                if detail.consumed != reservation.start {
                    return Err(Error::new(
                        ErrorCode::CommitConflict,
                        "The stream start changed after the interval was reserved.",
                    ));
                }
                detail.consumed = end;
                object.version += 1;
            }
            c.stream_reservations.remove(&stream);
            Ok(())
        })
    }

    /// 不成立が確定した操作の予約を解放する。オフセットは進めない。
    pub fn release_stream_reservation(
        &mut self,
        stream: ObjectId,
        operation: OperationId,
    ) -> Result<()> {
        self.transact(|c| {
            if c.stream_reservations
                .get(&stream)
                .is_some_and(|r| r.operation == operation)
            {
                c.stream_reservations.remove(&stream);
            }
            Ok(())
        })
    }

    /// すべての権限の付与。
    pub fn privilege_grants(&self) -> impl Iterator<Item = (&GrantKey, bool)> {
        self.grants.iter().map(|(k, v)| (k, *v))
    }

    /// すべてのロールの付与: (付与先, ロール, 付与者)。
    pub fn role_grants(&self) -> impl Iterator<Item = (Grantee, ObjectId, ObjectId)> + '_ {
        self.role_edges.iter().map(|((g, r), by)| (*g, *r, *by))
    }

    pub fn future_grants(&self) -> impl Iterator<Item = (&FutureKey, &FutureGrant)> {
        self.future_grants.iter()
    }

    /// 対象に割り当てられたポリシー（エンジンへ渡す。計画04）。
    pub fn assignments_on(&self, target: ObjectId) -> impl Iterator<Item = &PolicyAssignment> {
        self.assignments
            .values()
            .filter(move |a| a.target == target)
    }

    /// 公開済みのオブジェクトを名前で引く（権限は見ない）。
    pub fn lookup(
        &self,
        kind: ObjectKind,
        parent: Option<ObjectId>,
        name: &Ident,
    ) -> Option<ObjectId> {
        self.names
            .get(&(kind.namespace(), parent, name.clone()))
            .copied()
            .filter(|id| self.objects.get(id).is_some_and(|o| o.kind == kind))
    }

    /// 同じ名前の空間で名前を引く（テーブルとビューの衝突の検出に使う）。
    pub(crate) fn lookup_namespace(
        &self,
        namespace: Namespace,
        parent: Option<ObjectId>,
        name: &Ident,
    ) -> Option<ObjectId> {
        self.names.get(&(namespace, parent, name.clone())).copied()
    }

    /// オブジェクトと、その親がすべて公開済みか。
    pub fn is_live(&self, id: ObjectId) -> bool {
        let mut current = Some(id);
        while let Some(c) = current {
            match self.objects.get(&c) {
                Some(o) if o.is_active() => current = o.parent,
                _ => return false,
            }
        }
        true
    }

    /// `DB.SCHEMA.NAME` の形の完全な名前。
    pub fn qualified_name(&self, id: ObjectId) -> String {
        let mut parts = Vec::new();
        let mut current = Some(id);
        while let Some(c) = current {
            match self.objects.get(&c) {
                Some(o) => {
                    parts.push(o.name.to_sql());
                    current = o.parent;
                }
                None => break,
            }
        }
        parts.reverse();
        parts.join(".")
    }

    /// `DB.SCHEMA.NAME` の形の完全な名前（束縛の `Binding.name` と同じく引用符を付けない）。
    pub fn qualified_binding_name(&self, id: ObjectId) -> String {
        let mut parts = Vec::new();
        let mut current = Some(id);
        while let Some(c) = current {
            match self.objects.get(&c) {
                Some(o) => {
                    parts.push(o.name.as_str().to_string());
                    current = o.parent;
                }
                None => break,
            }
        }
        parts.reverse();
        parts.join(".")
    }

    /// 子孫（自分を含まない。状態を問わない）。
    pub(crate) fn descendants(&self, id: ObjectId) -> Vec<ObjectId> {
        let mut out = Vec::new();
        let mut frontier = alloc::vec![id];
        while let Some(p) = frontier.pop() {
            for o in self.objects.values() {
                if o.parent == Some(p) {
                    out.push(o.id);
                    frontier.push(o.id);
                }
            }
        }
        out
    }

    /// スキーマ内のオブジェクトのスキーマとデータベース、スキーマのデータベース。
    pub(crate) fn schema_and_database(&self, id: ObjectId) -> (Option<ObjectId>, Option<ObjectId>) {
        let Some(o) = self.objects.get(&id) else {
            return (None, None);
        };
        match o.kind.scope() {
            Scope::Account => (None, None),
            Scope::Database => (None, o.parent),
            Scope::Schema => {
                let schema = o.parent;
                let db = schema
                    .and_then(|s| self.objects.get(&s))
                    .and_then(|s| s.parent);
                (schema, db)
            }
        }
    }

    /// オブジェクトのパラメータの値（テーブル > スキーマ > データベース > アカウント > 既定値）。
    pub fn object_param(&self, id: ObjectId, param: Param) -> ParamValue {
        let mut chain: Vec<&Params> = Vec::new();
        let mut current = Some(id);
        while let Some(c) = current {
            match self.objects.get(&c) {
                Some(o) => {
                    chain.push(&o.params);
                    current = o.parent;
                }
                None => break,
            }
        }
        crate::param::resolve_object(param, &chain, &self.account_params)
    }

    // ---- 変更の土台 ----

    /// 変更を原子的に適用する。エラーなら何も変えない。
    ///
    /// 適用後に、ログインできるACCOUNTADMINが1人以上いた状態から0人になる変更を拒否する（仕様書 §4.1）。
    pub(crate) fn transact<T>(&mut self, f: impl FnOnce(&mut Catalog) -> Result<T>) -> Result<T> {
        let mut next = self.clone();
        let out = f(&mut next)?;
        self.check_column_changes(&next)?;
        if self.loginable_admin_count() > 0 && next.loginable_admin_count() == 0 {
            return Err(Error::new(
                ErrorCode::LastAccountadmin,
                "This operation would leave no user who can log in with the ACCOUNTADMIN role.",
            ));
        }
        if next != *self {
            next.version = self.version + 1;
            if next.privilege_graph_differs(self) {
                next.grants_version = self.grants_version + 1;
            }
        }
        *self = next;
        Ok(out)
    }

    fn privilege_graph_differs(&self, other: &Catalog) -> bool {
        self.role_edges != other.role_edges
            || self.grants != other.grants
            || self.future_grants != other.future_grants
            || self.objects.len() != other.objects.len()
            || self
                .objects
                .values()
                .zip(other.objects.values())
                .any(|(a, b)| {
                    a.id != b.id || a.owner != b.owner || a.state != b.state || a.parent != b.parent
                })
    }

    fn name_key(o: &Object) -> NameKey {
        (o.kind.namespace(), o.parent, o.name.clone())
    }

    pub fn table_database(&self, id: ObjectId) -> Option<ObjectId> {
        self.table_databases
            .get(&id)
            .copied()
            .or_else(|| self.schema_and_database(id).1)
    }

    pub(crate) fn index_add(&mut self, id: ObjectId) -> Result<()> {
        let o = self
            .objects
            .get(&id)
            .ok_or_else(|| Error::internal("index_add: unknown object"))?;
        let key = Self::name_key(o);
        if self.names.contains_key(&key) {
            return Err(Error::internal("index_add: name already taken"));
        }
        if o.kind == ObjectKind::Table
            && let Some(db) = self.schema_and_database(id).1
        {
            self.table_databases.entry(id).or_insert(db);
        }
        self.names.insert(key, id);
        Ok(())
    }

    pub(crate) fn index_remove(&mut self, id: ObjectId) {
        if let Some(o) = self.objects.get(&id) {
            let key = Self::name_key(o);
            if self.names.get(&key) == Some(&id) {
                self.names.remove(&key);
            }
        }
    }

    pub(crate) fn object_mut(&mut self, id: ObjectId) -> Result<&mut Object> {
        self.objects
            .get_mut(&id)
            .ok_or_else(|| Error::internal("unknown object"))
    }

    pub(crate) fn bump_object_version(&mut self, id: ObjectId) {
        if let Some(o) = self.objects.get_mut(&id) {
            o.version += 1;
        }
    }

    /// オブジェクトと、それに付いた付与・将来の付与・割り当て・ロールの付与をすべて消す。
    pub(crate) fn remove_object_fully(&mut self, id: ObjectId) {
        self.index_remove(id);
        self.objects.remove(&id);
        self.table_databases.remove(&id);
        self.published_schemas.remove(&id);
        self.schema_timeline.remove(&id);
        self.schema_history.retain(|(t, _), _| *t != id);
        self.loads.remove(&id);
        self.table_pins.remove(&id);
        self.ml_states.remove(&id);
        self.remove_wap_state(id);
        self.grants
            .retain(|k, _| k.target != GrantTarget::Object(id) && k.grantee != id);
        self.future_grants
            .retain(|k, _| k.scope != id && k.grantee != id);
        self.assignments.retain(|_, a| a.target != id);
        self.tag_assignments
            .retain(|(tag, target, _), _| *tag != id && *target != id);
        self.role_edges
            .retain(|(g, r), _| *r != id && *g != Grantee::Role(id) && *g != Grantee::User(id));
        // stream_reservations は操作の決着まで残す（DROP後の結果不明でも迂回させない）。
    }

    /// 内部の整合性を確かめる（テスト用）。名前の索引、所有ロール、付与の参照先。
    pub fn check_invariants(&self) -> core::result::Result<(), String> {
        let mut expected = BTreeMap::new();
        for o in self.objects.values() {
            if o.is_active() && expected.insert(Self::name_key(o), o.id).is_some() {
                return Err(alloc::format!("duplicate active name {}", o.name));
            }
            match self.objects.get(&o.owner) {
                Some(r) if r.kind == ObjectKind::Role => {}
                _ => return Err(alloc::format!("owner of {} is not a role", o.name)),
            }
            if let Some(p) = o.parent
                && !self.objects.contains_key(&p)
            {
                return Err(alloc::format!("parent of {} is missing", o.name));
            }
            if !o.detail.matches(o.kind) {
                return Err(alloc::format!(
                    "detail of {} does not match its kind",
                    o.name
                ));
            }
        }
        if expected != self.names {
            return Err(String::from("name index is out of sync"));
        }
        for (id, reservation) in &self.stream_reservations {
            if reservation.stream != *id {
                return Err(String::from("invalid stream reservation"));
            }
        }
        for k in self.grants.keys() {
            if let GrantTarget::Object(t) = k.target
                && !self.objects.contains_key(&t)
            {
                return Err(String::from("grant on a missing object"));
            }
            for r in [k.grantee, k.grantor] {
                if self.objects.get(&r).map(|o| o.kind) != Some(ObjectKind::Role) {
                    return Err(String::from("grant refers to a missing role"));
                }
            }
        }
        for a in self.assignments.values() {
            if !self.objects.contains_key(&a.target) || !self.objects.contains_key(&a.policy) {
                return Err(String::from("assignment refers to a missing object"));
            }
        }
        for (tag, target, column) in self.tag_assignments.keys() {
            let Some(tag_obj) = self.objects.get(tag) else {
                return Err(String::from("tag assignment refers to a missing tag"));
            };
            if tag_obj.kind != ObjectKind::Tag || !self.objects.contains_key(target) {
                return Err(String::from("tag assignment refers to a missing object"));
            }
            if let Some(field) = column
                && !self
                    .objects
                    .get(target)
                    .and_then(|o| o.detail.columns())
                    .is_some_and(|cs| cs.iter().any(|c| c.field_id == *field))
            {
                return Err(String::from("tag assignment refers to a missing column"));
            }
        }
        if let Some(err) = self.check_wap_invariants().err() {
            return Err(err);
        }
        Ok(())
    }
    pub fn user_by_external_id(&self, external_id: &ExternalId) -> Option<ObjectId> {
        self.objects.values().find_map(|o| match &o.detail {
            Detail::User(u) if o.is_active() && &u.external_id == external_id => Some(o.id),
            _ => None,
        })
    }

    pub(crate) fn display(name: &ObjectName) -> String {
        name.to_sql()
    }
}

#[cfg(test)]
mod stream_tests {
    use super::*;
    use crate::id::ExternalId;

    #[test]
    fn advance_stream_rejects_a_live_stream_whose_start_changed() {
        let now = Timestamp(1);
        let system = SystemRoles {
            accountadmin: ObjectId(1),
            securityadmin: ObjectId(2),
            useradmin: ObjectId(3),
            sysadmin: ObjectId(4),
            public: ObjectId(5),
        };
        let mut catalog = Catalog::bootstrap(BootstrapConfig {
            account_name: Ident::parse("TEST", false).unwrap(),
            system_roles: system,
            first_admin: FirstAdmin::ExternalId {
                user_id: ObjectId(10),
                external_id: ExternalId::new("issuer", "admin"),
                name: Ident::parse("ADMIN", false).unwrap(),
            },
            registration_limit: 100,
            now,
        })
        .unwrap();
        let source = ObjectId(1000);
        let stream = ObjectId(1001);
        let owner = catalog.system_roles().accountadmin;
        catalog.objects.insert(
            source,
            Object {
                id: source,
                kind: ObjectKind::Table,
                name: Ident::parse("SRC", false).unwrap(),
                parent: None,
                owner,
                created_at: now,
                state: ObjectState::Active,
                version: 1,
                comment: None,
                params: Default::default(),
                detail: Detail::Table {
                    columns: Vec::new(),
                    keys: Vec::new(),
                },
                cloned_from: None,
            },
        );
        catalog.objects.insert(
            stream,
            Object {
                id: stream,
                kind: ObjectKind::Stream,
                name: Ident::parse("S", false).unwrap(),
                parent: None,
                owner,
                created_at: now,
                state: ObjectState::Active,
                version: 1,
                comment: None,
                params: Default::default(),
                detail: Detail::Stream(StreamDetail {
                    source,
                    source_table_uuid: "00000000-0000-0000-0000-000000000001".into(),
                    append_only: false,
                    consumed: Some(5),
                }),
                cloned_from: None,
            },
        );
        catalog
            .reserve_stream(stream, OperationId(1), Some(5), Some(9))
            .unwrap();
        if let Detail::Stream(detail) = &mut catalog.objects.get_mut(&stream).unwrap().detail {
            detail.consumed = Some(6);
        }
        let error = catalog
            .advance_stream(stream, OperationId(1), Some(9))
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::CommitConflict);
        assert!(catalog.stream_reservation(stream).is_some());
        assert_eq!(catalog.stream_detail(stream).unwrap().consumed, Some(6));
    }
}
