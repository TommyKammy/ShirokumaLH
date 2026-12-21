//! カタログ: 制御プレーンが持つメタデータと権限の正本（仕様書 §3.2）。
//!
//! すべての変更は [`Catalog::transact`] を通る。変更は作業用の複製に対して行い、
//! 途中でエラーになれば何も変わらない（文ごとに原子的）。成功した変更だけが版を進める。
//!
//! 永続化はコアの外（Account DO、SQLite、PostgreSQL）が行う。コアは状態の遷移と判定だけを決める。

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::vec::Vec;

use crate::error::{Error, ErrorCode, Result};
use crate::id::{ExternalId, ObjectId, OperationId, RegistrationId, Timestamp};
use crate::ident::{Ident, ObjectName};
use crate::kind::{Namespace, ObjectKind, Scope};
use crate::param::{Param, ParamValue, Params};
use crate::privilege::Privilege;
use crate::warehouse::Warehouse;

mod authz;
mod columns;
mod dcl;
mod ddl;
mod policy;
mod users;

pub use authz::{Principal, RoleSet};
pub use columns::{ColumnChange, KeyDefinition, KeyKind, PreparedColumnChange, TableKey};
pub use dcl::{CurrentGrants, FutureScope, GrantInfo, GranteeName, PrivilegeSet, TargetName};
pub use ddl::{
    CloneSpec, ContainerChange, CreateMode, CreateOutcome, DropOutcome, NewObject, PublishOutcome,
    RelationChange, WarehouseChange,
};
pub use policy::{PolicyReference, ReferenceReason};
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

/// 種類ごとの属性。
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Detail {
    User(UserDetail),
    Role,
    Warehouse(Warehouse),
    ResourceMonitor,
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
    Tag,
    Stream,
    Task,
}

impl Detail {
    /// 属性が種類に合っているか。
    pub fn matches(&self, kind: ObjectKind) -> bool {
        matches!(
            (self, kind),
            (Detail::User(_), ObjectKind::User)
                | (Detail::Role, ObjectKind::Role)
                | (Detail::Warehouse(_), ObjectKind::Warehouse)
                | (Detail::ResourceMonitor, ObjectKind::ResourceMonitor)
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
                | (Detail::Tag, ObjectKind::Tag)
                | (Detail::Stream, ObjectKind::Stream)
                | (Detail::Task, ObjectKind::Task)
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
        self.grants
            .retain(|k, _| k.target != GrantTarget::Object(id) && k.grantee != id);
        self.future_grants
            .retain(|k, _| k.scope != id && k.grantee != id);
        self.assignments.retain(|_, a| a.target != id);
        self.role_edges
            .retain(|(g, r), _| *r != id && *g != Grantee::Role(id) && *g != Grantee::User(id));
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
        Ok(())
    }

    /// ユーザーが持つ外部IDからユーザーを引く（削除済みは含まない）。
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
