//! オブジェクトの作成・公開・CLONE・DROP・UNDROP・改名（仕様書 §3.3、§4.3の8・14・15、§7.2、§7.3）。
//!
//! カタログを更新するDDLは「認可して意図を永続化する時点」と「公開する時点」を分ける（仕様書 §4.3の13）。
//! 操作IDを付けて準備すると、オブジェクトは公開前（Pending）の状態で作られ、名前は見えない。
//! [`Catalog::publish`] で認可と名前を確かめ直して公開し、失敗したら [`Catalog::abandon`] で捨てる。
//! 操作IDを付けなければ、準備と公開を1つの変更で行う。

use alloc::collections::BTreeSet;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use super::{
    AssignmentKey, Catalog, Detail, FutureKey, GrantKey, GrantTarget, MlModelState, NameContext,
    Object, ObjectState, Principal, RoleSet, TaskState,
};
use crate::error::{Error, ErrorCode, Result};
use crate::id::{IdAllocator, ObjectId, OperationId, Timestamp};
use crate::ident::{Ident, ObjectName};
use crate::kind::{ObjectKind, Scope};
use crate::ml::{MlModelDetail, VisibilityScope};
use crate::param::{Param, ParamLevel, ParamValue, Params};
use crate::privilege::{Privilege, object_privileges, read_privilege};

/// 作成の方法。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CreateMode {
    Create,
    OrReplace,
    IfNotExists,
}

/// `ALTER DATABASE | SCHEMA ... SET | UNSET | { ENABLE | DISABLE } MANAGED ACCESS` の1つの変更。
#[derive(Clone, PartialEq, Debug)]
pub enum ContainerChange {
    Comment(Option<String>),
    Param(Param, Option<ParamValue>),
    /// スキーマだけ（仕様書 §4.3の5）。
    ManagedAccess(bool),
}

/// `ALTER TABLE | VIEW` のカタログだけの変更（Icebergのメタデータを変えない）の1つ。
#[derive(Clone, PartialEq, Debug)]
pub enum RelationChange {
    Comment(Option<String>),
    /// ビューだけ。
    Secure(bool),
    ColumnComment(Ident, Option<String>),
}

/// `ALTER WAREHOUSE ... SET | UNSET` の1つの変更（`UNSET` は既定値を入れる）。
#[derive(Clone, PartialEq, Debug)]
pub enum WarehouseChange {
    Size(crate::warehouse::WarehouseSize),
    AutoSuspend(Option<u32>),
    AutoResume(bool),
    InitiallySuspended(bool),
    MaxConcurrencyLevel(u32),
    Comment(Option<String>),
    /// Resource Monitor の割り当て（`None` は解除）。
    ResourceMonitor(Option<ObjectId>),
    Param(Param, Option<ParamValue>),
}

/// 作るオブジェクト。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct NewObject {
    pub kind: ObjectKind,
    pub name: ObjectName,
    pub mode: CreateMode,
    pub detail: Detail,
    pub params: Params,
    pub comment: Option<String>,
}

fn validate_ml_state(season_length: u16, artifact: &[u8]) -> Result<()> {
    if !(2..=64).contains(&season_length) {
        return Err(Error::new(
            ErrorCode::InvalidParameterValue,
            "ML season_length must be between 2 and 64.",
        ));
    }
    if artifact.is_empty() || artifact.len() > 32_768 {
        return Err(Error::new(
            ErrorCode::InvalidParameterValue,
            "The ML model artifact must be between 1 and 32768 bytes.",
        ));
    }
    Ok(())
}

impl NewObject {
    pub fn new(kind: ObjectKind, name: ObjectName, detail: Detail) -> NewObject {
        NewObject {
            kind,
            name,
            mode: CreateMode::Create,
            detail,
            params: Params::new(),
            comment: None,
        }
    }

    pub fn mode(mut self, mode: CreateMode) -> NewObject {
        self.mode = mode;
        self
    }
}

/// 作成の結果。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CreateOutcome {
    Created(ObjectId),
    Replaced {
        created: ObjectId,
        replaced: ObjectId,
    },
    /// `IF NOT EXISTS` で、見える同名のものがあった（何もしない）。
    Existing(ObjectId),
    /// 公開前の状態で作った。[`Catalog::publish`] で公開する。
    Pending(ObjectId),
}

/// 公開の結果。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PublishOutcome {
    Published {
        root: ObjectId,
        replaced: Option<ObjectId>,
    },
    /// `IF NOT EXISTS` で、公開の時点で見える同名のものがあった。作ったものは捨てた。
    Existing(ObjectId),
}

/// CLONEの指定（仕様書 §7.2）。過去の列は登録前に select_clone_schema で確定する。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct CloneSpec {
    pub kind: ObjectKind,
    pub source: ObjectName,
    pub target: ObjectName,
    pub mode: CreateMode,
    /// テーブル単体のCLONEで、元のテーブルへの付与を引き継ぐ。
    pub copy_grants: bool,
}

/// DROPの結果。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DropOutcome {
    /// 削除済みの状態にした（保持期間のあいだ `UNDROP` できる）。
    Dropped(ObjectId),
    /// 即時に消した。
    Removed(ObjectId),
    /// `IF EXISTS` で、見えるものがなかった（何もしない）。
    NotFound,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) struct CloneInfo {
    /// (新しいID, 複製元のID)。先頭がCLONEの対象そのもの。
    pairs: Vec<(ObjectId, ObjectId)>,
    versions: Vec<(u64, ObjectId)>,
    copy_grants: bool,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) struct PendingOp {
    principal: Principal,
    kind: ObjectKind,
    parent: Option<ObjectId>,
    name: Ident,
    mode: CreateMode,
    root: ObjectId,
    objects: Vec<ObjectId>,
    clone: Option<CloneInfo>,
    /// 準備の時点で置き換える予定だったオブジェクトとその版。公開の時点で変わっていれば公開しない（仕様書 §4.3の13）。
    expected: Option<(ObjectId, u64)>,
}

enum CreatePlan {
    New,
    Replace(ObjectId),
    Existing(ObjectId),
}

/// 操作IDなしの作成で、準備と公開を同じ変更の中で行うための内部の印。クライアントの操作ID（UUIDv7）は0にならない。
const IMMEDIATE: OperationId = OperationId(0);

fn param_level(kind: ObjectKind) -> Option<ParamLevel> {
    match kind {
        ObjectKind::Database => Some(ParamLevel::Database),
        ObjectKind::Schema => Some(ParamLevel::Schema),
        ObjectKind::Table => Some(ParamLevel::Table),
        ObjectKind::Warehouse => Some(ParamLevel::Warehouse),
        ObjectKind::User => Some(ParamLevel::User),
        _ => None,
    }
}

impl Catalog {
    pub(crate) fn is_system_object(&self, id: ObjectId) -> bool {
        self.system.contains(id)
    }

    fn display_in(&self, parent: Option<ObjectId>, name: &Ident) -> String {
        match parent {
            Some(p) => format!("{}.{}", self.qualified_name(p), name.to_sql()),
            None => name.to_sql(),
        }
    }

    /// 作成の権限（仕様書 §4.3の9・14）。主ロールとその継承だけで判定する。
    fn check_create_privilege(
        &self,
        rs: &RoleSet,
        kind: ObjectKind,
        parent: Option<ObjectId>,
        display: &str,
    ) -> Result<()> {
        let roles = rs.primary_closure();
        let what = format!("create {}", kind.keyword());
        match kind.scope() {
            Scope::Account => {
                let ok = match kind.create_privilege() {
                    Some(p) => self.holds(roles, GrantTarget::Account, p),
                    None => roles.contains(&self.system.accountadmin),
                };
                if ok {
                    Ok(())
                } else {
                    Err(Error::insufficient(&what, display))
                }
            }
            Scope::Database | Scope::Schema => {
                let parent = parent.ok_or_else(|| Error::internal("missing parent"))?;
                let mut chain = alloc::vec![parent];
                if kind.scope() == Scope::Schema
                    && let Some(db) = self.objects.get(&parent).and_then(|o| o.parent)
                {
                    chain.push(db);
                }
                if !chain
                    .iter()
                    .all(|c| self.holds(roles, GrantTarget::Object(*c), Privilege::Usage))
                {
                    return Err(Error::not_found(display));
                }
                let create = kind
                    .create_privilege()
                    .ok_or_else(|| Error::internal("no create privilege"))?;
                if self.holds(roles, GrantTarget::Object(parent), create) {
                    Ok(())
                } else {
                    Err(Error::insufficient(&what, &self.qualified_name(parent)))
                }
            }
        }
    }

    /// Resolve an authorized existing table before CTAS planning.
    pub fn table_create_target(
        &self,
        p: &Principal,
        ctx: NameContext,
        name: &ObjectName,
        mode: CreateMode,
    ) -> Result<Option<(ObjectId, ObjectId, u64)>> {
        let rs = self.role_set(p)?;
        let kind = ObjectKind::Table;
        let parent = self.resolve_parent(kind, ctx, name)?;
        let display = Self::display(name);
        self.check_create_privilege(&rs, kind, parent, &display)?;
        match self.plan_create(&rs, kind, parent, name.name(), mode, &display)? {
            CreatePlan::Existing(old) | CreatePlan::Replace(old) => {
                let db = parent
                    .and_then(|schema| self.objects[&schema].parent)
                    .ok_or_else(|| Error::internal("table without database"))?;
                Ok(Some((db, old, self.objects[&old].version)))
            }
            _ => Ok(None),
        }
    }

    /// 同じ名前の扱い（仕様書 §4.3の14・15）。
    fn plan_create(
        &self,
        rs: &RoleSet,
        kind: ObjectKind,
        parent: Option<ObjectId>,
        name: &Ident,
        mode: CreateMode,
        display: &str,
    ) -> Result<CreatePlan> {
        let roles = rs.primary_closure();
        if matches!(
            kind,
            ObjectKind::Table | ObjectKind::View | ObjectKind::Stream
        ) {
            let other = if kind == ObjectKind::Stream {
                crate::kind::Namespace::Relations
            } else {
                crate::kind::Namespace::Streams
            };
            if self.lookup_namespace(other, parent, name).is_some() {
                return Err(Error::already_exists(display));
            }
        }
        let Some(existing) = self.lookup_namespace(kind.namespace(), parent, name) else {
            return Ok(CreatePlan::New);
        };
        let visible = self.is_visible(roles, existing);
        let same_kind = self.objects[&existing].kind == kind;
        match mode {
            CreateMode::Create => Err(Error::already_exists(display)),
            CreateMode::IfNotExists => {
                if visible && same_kind {
                    Ok(CreatePlan::Existing(existing))
                } else {
                    Err(Error::already_exists(display))
                }
            }
            CreateMode::OrReplace => {
                if !visible || !same_kind {
                    return Err(Error::already_exists(display));
                }
                if self.is_system_object(existing) {
                    return Err(Error::new(
                        ErrorCode::SystemObjectProtected,
                        format!("System object '{display}' cannot be replaced."),
                    ));
                }
                if !roles.contains(&self.objects[&existing].owner) {
                    return Err(Error::insufficient("replace", display));
                }
                self.check_column_lock(existing)?;
                self.check_drop_dependents(existing)?;
                Ok(CreatePlan::Replace(existing))
            }
        }
    }

    /// 作るオブジェクトの属性を確かめる。ビューとポリシーの参照先は主ロールで読めること。
    fn validate_detail(
        &self,
        rs: &RoleSet,
        user: Option<ObjectId>,
        detail: &Detail,
        replacing: Option<ObjectId>,
    ) -> Result<()> {
        let roles = rs.primary_closure();
        let check_refs = |refs: &[ObjectId]| -> Result<()> {
            for r in refs {
                let Some(o) = self.objects.get(r) else {
                    return Err(Error::not_found("referenced object"));
                };
                let name = self.qualified_name(*r);
                if !self.is_visible(roles, *r) {
                    return Err(Error::not_found(&name));
                }
                let need = read_privilege(o.kind, o.detail.is_external_stage());
                if !self.holds(roles, GrantTarget::Object(*r), need) {
                    return Err(Error::insufficient(need.name(), &name));
                }
            }
            Ok(())
        };
        match detail {
            Detail::Table { columns, keys } => super::columns::validate_keys(columns, keys),
            Detail::View { referenced, .. } | Detail::Function { referenced, .. } => {
                check_refs(referenced)
            }
            Detail::MaskingPolicy(p) | Detail::RowAccessPolicy(p) => {
                check_refs(&p.referenced_tables)
            }
            Detail::User(u) => match self.user_by_external_id(&u.external_id) {
                Some(other) if Some(other) != replacing => Err(Error::new(
                    ErrorCode::ObjectAlreadyExists,
                    "The external ID is already linked to another user.",
                )),
                _ => Ok(()),
            },
            Detail::Stream(stream) => {
                let name = self.qualified_name(stream.source);
                let Some(source) = self.objects.get(&stream.source) else {
                    return Err(Error::not_found(&name));
                };
                if source.kind != ObjectKind::Table
                    || !self.is_live(stream.source)
                    || !self.is_visible(roles, stream.source)
                {
                    return Err(Error::not_found(&name));
                }
                if !self.holds(roles, GrantTarget::Object(stream.source), Privilege::Select) {
                    return Err(Error::insufficient(Privilege::Select.name(), &name));
                }
                Ok(())
            }
            Detail::ResourceMonitor(detail) => detail.validate(),
            Detail::AiModel(detail) => detail.validate(),
            Detail::MlModel(detail) => {
                detail.validate()?;
                if detail.training_scope.time_dependent {
                    return Err(Error::new(
                        ErrorCode::InvalidParameterValue,
                        "An ML model cannot be trained from a time-dependent policy.",
                    ));
                }
                let Some(user) = user else {
                    return Err(Error::not_found("ML MODEL"));
                };
                if detail.training_scope.user != Some(user)
                    || detail.training_scope.primary_role != Some(rs.primary())
                    || detail.training_scope.active_roles.as_ref() != Some(rs.all())
                {
                    return Err(Error::not_found("ML MODEL"));
                }
                for r in &detail.referenced {
                    let Some(referenced) = self.objects.get(r) else {
                        return Err(Error::not_found("referenced object"));
                    };
                    let name = self.qualified_name(*r);
                    if !self.is_visible(roles, *r)
                        || !matches!(referenced.kind, ObjectKind::Table | ObjectKind::View)
                    {
                        return Err(Error::not_found(&name));
                    }
                    if !self.holds(roles, GrantTarget::Object(*r), Privilege::Select) {
                        return Err(Error::insufficient(Privilege::Select.name(), &name));
                    }
                }
                Ok(())
            }
            Detail::StorageIntegration(detail) => {
                if detail.provider != "S3" || detail.allowed_locations.is_empty() {
                    return Err(Error::new(
                        ErrorCode::InvalidParameterValue,
                        "Invalid storage integration definition.",
                    ));
                }
                Ok(())
            }
            Detail::Pipe(pipe) => {
                let wh = self
                    .objects
                    .get(&pipe.warehouse)
                    .filter(|o| o.kind == ObjectKind::Warehouse && self.is_live(pipe.warehouse))
                    .ok_or_else(|| Error::not_found("WAREHOUSE"))?;
                let wh_name = wh.name.to_sql();
                if !self.is_visible(roles, pipe.warehouse) {
                    return Err(Error::not_found(&wh_name));
                }
                if !self.holds(roles, GrantTarget::Object(pipe.warehouse), Privilege::Usage) {
                    return Err(Error::insufficient(Privilege::Usage.name(), &wh_name));
                }
                for (id, kind) in [
                    (pipe.table, ObjectKind::Table),
                    (pipe.stage, ObjectKind::Stage),
                ] {
                    let ok = self
                        .objects
                        .get(&id)
                        .is_some_and(|o| o.kind == kind && o.is_active() && self.is_live(id));
                    if !ok {
                        return Err(Error::not_found(kind.keyword()));
                    }
                }
                if let Some(format) = pipe.format {
                    let ok = self.objects.get(&format).is_some_and(|o| {
                        o.kind == ObjectKind::FileFormat && o.is_active() && self.is_live(format)
                    });
                    if !ok {
                        return Err(Error::not_found("FILE FORMAT"));
                    }
                }
                Ok(())
            }
            Detail::Task(task) => {
                let wh = self
                    .objects
                    .get(&task.warehouse)
                    .filter(|o| o.kind == ObjectKind::Warehouse && self.is_live(task.warehouse))
                    .ok_or_else(|| Error::not_found("WAREHOUSE"))?;
                let wh_name = wh.name.to_sql();
                if !self.is_visible(roles, task.warehouse) {
                    return Err(Error::not_found(&wh_name));
                }
                if !self.holds(roles, GrantTarget::Object(task.warehouse), Privilege::Usage) {
                    return Err(Error::insufficient(Privilege::Usage.name(), &wh_name));
                }
                if task.schedule_minutes == Some(0) {
                    return Err(Error::new(
                        ErrorCode::InvalidParameterValue,
                        "Task schedule must be at least one minute.",
                    ));
                }
                if task.schedule_minutes.is_some() && task.parent.is_some() {
                    return Err(Error::new(
                        ErrorCode::InvalidParameterValue,
                        "A task cannot have both SCHEDULE and AFTER.",
                    ));
                }
                if let Some(parent) = task.parent {
                    if Some(parent) == replacing {
                        return Err(Error::new(
                            ErrorCode::InvalidParameterValue,
                            "A task cannot depend on itself.",
                        ));
                    }
                    let p = self
                        .objects
                        .get(&parent)
                        .filter(|o| o.kind == ObjectKind::Task && o.is_active())
                        .ok_or_else(|| Error::not_found("TASK"))?;
                    let mut seen = BTreeSet::new();
                    let mut cur = Some(p.id);
                    while let Some(id) = cur {
                        if Some(id) == replacing || !seen.insert(id) {
                            return Err(Error::new(
                                ErrorCode::InvalidParameterValue,
                                "Task dependency cycle.",
                            ));
                        }
                        cur = self.objects.get(&id).and_then(|o| match &o.detail {
                            Detail::Task(d) => d.parent,
                            _ => None,
                        });
                    }
                }
                if let Some(stream) = task.when_stream {
                    let ok = self.objects.get(&stream).is_some_and(|o| {
                        o.kind == ObjectKind::Stream && o.is_active() && self.is_live(stream)
                    });
                    if !ok {
                        return Err(Error::not_found("STREAM"));
                    }
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn validate_params(kind: ObjectKind, params: &Params) -> Result<()> {
        if params.is_empty() {
            return Ok(());
        }
        let level = param_level(kind).ok_or_else(|| {
            Error::new(
                ErrorCode::InvalidParameterValue,
                format!("A {} does not take parameters.", kind.keyword()),
            )
        })?;
        for (param, value) in params {
            param.validate(level, value)?;
        }
        Ok(())
    }

    /// オブジェクトを作る。操作IDなしで準備と公開をまとめて行う。
    pub fn create(
        &mut self,
        p: &Principal,
        ctx: NameContext,
        id: ObjectId,
        new: NewObject,
        now: Timestamp,
    ) -> Result<CreateOutcome> {
        self.transact(|c| {
            match c.prepare_create_inner(p, ctx, IMMEDIATE, id, new, now)? {
                CreateOutcome::Pending(_) => {}
                other => return Ok(other),
            }
            Ok(match c.finish(IMMEDIATE, now)? {
                PublishOutcome::Published {
                    root,
                    replaced: None,
                } => CreateOutcome::Created(root),
                PublishOutcome::Published {
                    root,
                    replaced: Some(old),
                } => CreateOutcome::Replaced {
                    created: root,
                    replaced: old,
                },
                PublishOutcome::Existing(e) => CreateOutcome::Existing(e),
            })
        })
    }

    /// 学習済みの ML モデルを、成果物と可視範囲を同じ変更で作る。
    #[allow(clippy::too_many_arguments)]
    pub fn create_ml_model(
        &mut self,
        p: &Principal,
        ctx: NameContext,
        id: ObjectId,
        new: NewObject,
        season_length: u16,
        artifact: Vec<u8>,
        now: Timestamp,
    ) -> Result<CreateOutcome> {
        validate_ml_state(season_length, &artifact)?;
        if new.kind != ObjectKind::MlModel || !matches!(new.detail, Detail::MlModel(_)) {
            return Err(Error::internal("detail does not match ML model kind"));
        }
        self.transact(|c| {
            match c.prepare_create_inner(p, ctx, IMMEDIATE, id, new, now)? {
                CreateOutcome::Pending(_) => {}
                other => return Ok(other),
            }
            let root = match c.finish(IMMEDIATE, now)? {
                PublishOutcome::Published { root, .. } => root,
                other => {
                    return Err(Error::internal(format!(
                        "unexpected ML model publication outcome: {other:?}"
                    )));
                }
            };
            c.ml_states.insert(
                root,
                MlModelState {
                    season_length,
                    artifact,
                },
            );
            Ok(CreateOutcome::Created(root))
        })
    }

    /// 学習前に、ML モデルの作成先の権限と名前の空きを確かめる。
    pub fn ml_create_target(
        &self,
        p: &Principal,
        ctx: NameContext,
        name: &ObjectName,
    ) -> Result<()> {
        let rs = self.role_set(p)?;
        let kind = ObjectKind::MlModel;
        let parent = self.resolve_parent(kind, ctx, name)?;
        let display = Self::display(name);
        if parent.is_some_and(|id| !self.is_live(id)) {
            return Err(Error::not_found(&display));
        }
        self.check_create_privilege(&rs, kind, parent, &display)?;
        let _ = self.plan_create(&rs, kind, parent, name.name(), CreateMode::Create, &display)?;
        Ok(())
    }

    /// 再学習の対象を、所有者の権限で解決する。
    pub fn ml_retrain_target(
        &self,
        p: &Principal,
        ctx: NameContext,
        name: &ObjectName,
    ) -> Result<(ObjectId, MlModelDetail, MlModelState)> {
        let rs = self.role_set(p)?;
        let id = self.resolve_visible(rs.all(), ObjectKind::MlModel, ctx, name)?;
        self.authorize(rs.all(), id, Privilege::Ownership, &self.qualified_name(id))?;
        let o = self
            .objects
            .get(&id)
            .filter(|o| o.is_active())
            .ok_or_else(|| Error::not_found("ML MODEL"))?;
        let Detail::MlModel(detail) = &o.detail else {
            return Err(Error::internal("not an ML model"));
        };
        let state = self
            .ml_states
            .get(&id)
            .cloned()
            .ok_or_else(|| Error::new(ErrorCode::ObjectNotFound, "ML MODEL"))?;
        Ok((id, detail.clone(), state))
    }

    /// 再学習の成功時だけ、既存モデルの成果物と可視範囲を原子的に差し替える。
    pub fn retrain_ml_model(
        &mut self,
        p: &Principal,
        id: ObjectId,
        training_scope: VisibilityScope,
        artifact: Vec<u8>,
        _now: Timestamp,
    ) -> Result<()> {
        self.transact(|c| {
            let rs = c.role_set(p)?;
            let visible = c.is_visible(rs.all(), id);
            if !visible {
                return Err(Error::not_found("ML MODEL"));
            }
            c.authorize(rs.all(), id, Privilege::Ownership, &c.qualified_name(id))?;
            let season = c
                .ml_states
                .get(&id)
                .map(|s| s.season_length)
                .ok_or_else(|| Error::new(ErrorCode::ObjectNotFound, "ML MODEL"))?;
            validate_ml_state(season, &artifact)?;
            let object = c
                .objects
                .get(&id)
                .filter(|o| o.is_active() && o.kind == ObjectKind::MlModel)
                .ok_or_else(|| Error::not_found("ML MODEL"))?;
            let Detail::MlModel(existing) = &object.detail else {
                return Err(Error::internal("not an ML model"));
            };
            let detail = MlModelDetail {
                training_scope,
                ..existing.clone()
            };
            c.validate_detail(&rs, p.user, &Detail::MlModel(detail.clone()), None)?;
            let object = c.object_mut(id)?;
            object.detail = Detail::MlModel(detail);
            object.version += 1;
            if let Some(state) = c.ml_states.get_mut(&id) {
                state.artifact = artifact;
            }
            Ok(())
        })
    }

    /// オブジェクトを公開前の状態で作る（カタログを更新するDDL。仕様書 §4.3の13）。
    pub fn prepare_create(
        &mut self,
        p: &Principal,
        ctx: NameContext,
        op: OperationId,
        id: ObjectId,
        new: NewObject,
        now: Timestamp,
    ) -> Result<CreateOutcome> {
        if op == IMMEDIATE {
            return Err(Error::new(
                ErrorCode::OperationIdConflict,
                "Invalid operation ID.",
            ));
        }
        self.transact(|c| c.prepare_create_inner(p, ctx, op, id, new, now))
    }

    fn prepare_create_inner(
        &mut self,
        p: &Principal,
        ctx: NameContext,
        op: OperationId,
        id: ObjectId,
        new: NewObject,
        now: Timestamp,
    ) -> Result<CreateOutcome> {
        if new.mode == CreateMode::OrReplace {
            self.purge_expired_objects(now);
        }
        if !new.detail.matches(new.kind) {
            return Err(Error::internal("detail does not match kind"));
        }
        if self.objects.contains_key(&id) {
            return Err(Error::internal("object ID is already in use"));
        }
        if self.pending_ops.contains_key(&op) {
            return Err(Error::new(
                ErrorCode::OperationIdConflict,
                "The operation ID is already in use.",
            ));
        }
        let rs = self.role_set(p)?;
        let display = Self::display(&new.name);
        let parent = self.resolve_parent(new.kind, ctx, &new.name)?;
        self.check_create_privilege(&rs, new.kind, parent, &display)?;
        Self::validate_params(new.kind, &new.params)?;
        let replacing =
            match self.plan_create(&rs, new.kind, parent, new.name.name(), new.mode, &display)? {
                CreatePlan::Existing(e) => return Ok(CreateOutcome::Existing(e)),
                CreatePlan::Replace(old) => Some(old),
                CreatePlan::New => None,
            };
        self.validate_detail(&rs, p.user, &new.detail, replacing)?;
        self.objects.insert(
            id,
            Object {
                id,
                kind: new.kind,
                name: new.name.name().clone(),
                parent,
                owner: rs.primary(),
                created_at: now,
                state: ObjectState::Pending(op),
                version: 1,
                comment: new.comment,
                params: new.params,
                detail: new.detail,
                cloned_from: None,
            },
        );
        self.pending_ops.insert(
            op,
            PendingOp {
                principal: p.clone(),
                kind: new.kind,
                parent,
                name: new.name.name().clone(),
                mode: new.mode,
                root: id,
                objects: alloc::vec![id],
                clone: None,
                expected: replacing.map(|o| (o, self.objects[&o].version)),
            },
        );
        Ok(CreateOutcome::Pending(id))
    }

    /// 公開前のオブジェクトを公開する。認可と名前を確かめ直し、変わっていれば公開しない
    /// （エラーを返し、何も変えない。呼び出し側は [`Catalog::abandon`] で捨てる）。
    pub fn publish(&mut self, op: OperationId, now: Timestamp) -> Result<PublishOutcome> {
        self.transact(|c| c.finish(op, now))
    }

    /// 物理CLONEで作ったテーブルのUUIDとスナップショットを、複製先のStreamへ結び付けて公開する。
    /// 内部で複製したテーブルを元にする複製済みの保留中のStreamだけを結び付け、外部参照は変えない。
    pub fn publish_clone(
        &mut self,
        op: OperationId,
        tables: &[(ObjectId, &str, Option<i64>)],
        now: Timestamp,
    ) -> Result<PublishOutcome> {
        self.transact(|c| {
            let pending = c
                .pending_ops
                .get(&op)
                .filter(|p| p.clone.is_some())
                .ok_or_else(|| Error::not_found("pending clone"))?;
            let streams: Vec<ObjectId> = pending
                .objects
                .iter()
                .copied()
                .filter(|id| {
                    c.objects
                        .get(id)
                        .is_some_and(|o| o.kind == ObjectKind::Stream && o.cloned_from.is_some())
                })
                .collect();
            for id in streams {
                let source = match c.objects.get(&id).map(|o| &o.detail) {
                    Some(Detail::Stream(stream)) => stream.source,
                    _ => continue,
                };
                let internally_cloned = c.objects.get(&source).is_some_and(|o| {
                    o.kind == ObjectKind::Table
                        && o.state == ObjectState::Pending(op)
                        && o.cloned_from.is_some()
                });
                if !internally_cloned {
                    continue;
                }
                let Some(binding) = tables.iter().find(|(table, ..)| *table == source) else {
                    return Err(Error::internal("missing CLONE table identity"));
                };
                let (_, uuid, snapshot) = *binding;
                if uuid.is_empty() {
                    return Err(Error::internal("stream source table identity is missing"));
                }
                let Detail::Stream(stream) = &mut c.object_mut(id)?.detail else {
                    continue;
                };
                stream.source_table_uuid = uuid.to_string();
                stream.consumed = snapshot;
            }
            c.finish(op, now)
        })
    }

    /// 準備した Stream の起点を、エンジンで確かめた元表の版に結び付けてから公開する。
    pub fn publish_stream(
        &mut self,
        op: OperationId,
        source_table_uuid: &str,
        source_snapshot: Option<i64>,
        now: Timestamp,
    ) -> Result<PublishOutcome> {
        self.transact(|c| {
            let root = c
                .pending_ops
                .get(&op)
                .filter(|p| p.kind == ObjectKind::Stream)
                .map(|p| p.root)
                .ok_or_else(|| Error::not_found("pending stream"))?;
            let source = c
                .stream_detail(root)
                .map(|d| d.source)
                .ok_or_else(|| Error::internal("pending stream has no detail"))?;
            if !c.is_live(source) {
                return Err(Error::not_found(&c.qualified_name(source)));
            }
            if source_table_uuid.is_empty() {
                return Err(Error::internal("stream source table identity is missing"));
            }
            if let Detail::Stream(detail) = &mut c.object_mut(root)?.detail {
                detail.source_table_uuid = source_table_uuid.to_string();
                detail.consumed = source_snapshot;
            }
            c.observe_source_snapshot_inner(source_table_uuid, source_snapshot, None, None);
            c.note_table_pin_inner(source, source_table_uuid, source_snapshot);
            c.finish(op, now)
        })
    }

    /// 公開前のオブジェクトを捨てる。消したオブジェクトのIDを返す（Iceberg側の回収に使う。仕様書 §7.4）。
    pub fn abandon(&mut self, op: OperationId) -> Result<Vec<ObjectId>> {
        self.transact(|c| {
            let pending = c.pending_ops.remove(&op).ok_or_else(|| {
                Error::new(ErrorCode::ObjectNotFound, "Operation does not exist.")
            })?;
            for id in &pending.objects {
                c.remove_object_fully(*id);
            }
            Ok(pending.objects)
        })
    }

    /// 公開前の操作の一覧（再起動後の照合に使う）。
    pub fn pending_operations(&self) -> impl Iterator<Item = (OperationId, ObjectId)> + '_ {
        self.pending_ops
            .iter()
            .filter(|(op, _)| **op != IMMEDIATE)
            .map(|(op, p)| (*op, p.root))
    }

    fn finish(&mut self, op: OperationId, now: Timestamp) -> Result<PublishOutcome> {
        let pending = self
            .pending_ops
            .remove(&op)
            .ok_or_else(|| Error::new(ErrorCode::ObjectNotFound, "Operation does not exist."))?;
        let rs = self.role_set(&pending.principal)?;
        let display = self.display_in(pending.parent, &pending.name);
        if let Some(parent) = pending.parent
            && !self.is_live(parent)
        {
            return Err(Error::not_found(&display));
        }
        self.check_create_privilege(&rs, pending.kind, pending.parent, &display)?;
        if let Some(ci) = &pending.clone {
            self.check_clone_sources(&rs, ci)?;
            for ((target, src), expected) in ci.pairs.iter().zip(&ci.versions) {
                let source = &self.objects[src];
                if (source.version, source.owner) != *expected {
                    return Err(Error::new(
                        ErrorCode::CatalogVersionChanged,
                        "The CLONE source changed during registration.",
                    ));
                }
                self.validate_clone_columns(*target, *src)?;
            }
        }
        let replaced = match self.plan_create(
            &rs,
            pending.kind,
            pending.parent,
            &pending.name,
            pending.mode,
            &display,
        )? {
            CreatePlan::Existing(e) => {
                for id in &pending.objects {
                    self.remove_object_fully(*id);
                }
                return Ok(PublishOutcome::Existing(e));
            }
            CreatePlan::Replace(old) => Some(old),
            CreatePlan::New => None,
        };
        let observed = replaced.map(|o| (o, self.objects[&o].version));
        if observed != pending.expected {
            return Err(Error::new(
                ErrorCode::CatalogVersionChanged,
                format!(
                    "'{display}' changed after the statement was prepared. Retry the statement."
                ),
            ));
        }
        if pending.clone.is_none() {
            let detail = self.objects[&pending.root].detail.clone();
            if let Detail::Stream(stream) = &detail
                && stream.source_table_uuid.is_empty()
            {
                return Err(Error::internal("stream source version is missing"));
            }
            self.validate_detail(&rs, pending.principal.user, &detail, replaced)?;
        }
        if let Some(old) = replaced {
            if self.objects[&old].kind == ObjectKind::Role {
                // 置き換えるロールの所有物と付与者は、ロールの削除と同じく主ロールへ移す（仕様書 §4.3の10）。
                self.drop_role_internal(old, rs.primary())?;
            } else {
                self.drop_internal(old, now)?;
            }
        }
        for id in &pending.objects {
            self.object_mut(*id)?.state = ObjectState::Active;
            self.index_add(*id)?;
        }
        if let Some(ci) = &pending.clone {
            self.apply_clone_grants(pending.kind, ci);
            self.check_stage_read_prerequisite(None)?;
        }
        for id in &pending.objects {
            self.apply_future_grants(*id);
        }
        if let Detail::User(u) = &self.objects[&pending.root].detail {
            let ext = u.external_id.clone();
            self.registrations.retain(|_, r| r.external_id != ext);
        }
        Ok(PublishOutcome::Published {
            root: pending.root,
            replaced,
        })
    }

    /// 将来の付与を新しいオブジェクトに適用する。同じ種類にスキーマとデータベースの両方の指定が
    /// あれば、スキーマの指定だけを使う（仕様書 §4.3の8）。
    fn apply_future_grants(&mut self, id: ObjectId) {
        let Some(o) = self.objects.get(&id) else {
            return;
        };
        let kind = o.kind;
        let external = o.detail.is_external_stage();
        let (schema, db) = self.schema_and_database(id);
        let pick = |scope: ObjectId| -> Vec<(FutureKey, super::FutureGrant)> {
            let lo = FutureKey {
                scope,
                kind,
                privilege: Privilege::FIRST,
                grantee: ObjectId::MIN,
            };
            let hi = FutureKey {
                scope,
                kind,
                privilege: Privilege::LAST,
                grantee: ObjectId::MAX,
            };
            self.future_grants
                .range(lo..=hi)
                .map(|(k, v)| (*k, *v))
                .collect()
        };
        let mut rows = schema.map(pick).unwrap_or_default();
        if rows.is_empty() {
            rows = db.map(pick).unwrap_or_default();
        }
        let valid = object_privileges(kind, external);
        // 内部ステージの WRITE には READ が先に要る（仕様書 §4.2）。将来の付与でも同じにする。
        let gets_read: BTreeSet<ObjectId> = rows
            .iter()
            .filter(|(k, _)| k.privilege == Privilege::Read)
            .map(|(k, _)| k.grantee)
            .collect();
        for (k, fg) in rows {
            if !valid.contains(&k.privilege) {
                continue;
            }
            if k.privilege == Privilege::Write && !gets_read.contains(&k.grantee) {
                continue;
            }
            let key = GrantKey {
                target: GrantTarget::Object(id),
                privilege: k.privilege,
                grantee: k.grantee,
                grantor: fg.grantor,
            };
            let entry = self.grants.entry(key).or_insert(false);
            *entry |= fg.grant_option;
        }
    }

    // ---- CLONE ----

    /// ポリシーの本体が参照するテーブル（マッピングテーブル）。CLONEの対象にしない（仕様書 §7.2）。
    fn mapping_tables(&self) -> BTreeSet<ObjectId> {
        self.objects
            .values()
            .filter(|o| !matches!(o.state, ObjectState::Pending(_)))
            .filter_map(|o| o.detail.policy())
            .flat_map(|p| p.referenced_tables.iter().copied())
            .collect()
    }

    /// CLONEする（仕様書 §7.2）。`op` を付けると公開前の状態で作る。
    pub fn clone_object(
        &mut self,
        p: &Principal,
        ctx: NameContext,
        op: Option<OperationId>,
        spec: &CloneSpec,
        ids: &mut dyn IdAllocator,
        now: Timestamp,
    ) -> Result<CreateOutcome> {
        if op == Some(IMMEDIATE) {
            return Err(Error::new(
                ErrorCode::OperationIdConflict,
                "Invalid operation ID.",
            ));
        }
        self.transact(|c| {
            let op_id = op.unwrap_or(IMMEDIATE);
            match c.prepare_clone_inner(p, ctx, op_id, spec, ids, now)? {
                CreateOutcome::Pending(root) if op.is_some() => Ok(CreateOutcome::Pending(root)),
                CreateOutcome::Pending(_) => Ok(match c.finish(IMMEDIATE, now)? {
                    PublishOutcome::Published {
                        root,
                        replaced: None,
                    } => CreateOutcome::Created(root),
                    PublishOutcome::Published {
                        root,
                        replaced: Some(old),
                    } => CreateOutcome::Replaced {
                        created: root,
                        replaced: old,
                    },
                    PublishOutcome::Existing(e) => CreateOutcome::Existing(e),
                }),
                other => Ok(other),
            }
        })
    }

    fn prepare_clone_inner(
        &mut self,
        p: &Principal,
        ctx: NameContext,
        op: OperationId,
        spec: &CloneSpec,
        ids: &mut dyn IdAllocator,
        now: Timestamp,
    ) -> Result<CreateOutcome> {
        if !matches!(
            spec.kind,
            ObjectKind::Database | ObjectKind::Schema | ObjectKind::Table
        ) {
            return Err(Error::new(
                ErrorCode::FeatureNotSupported,
                format!("CLONE of a {} is not supported.", spec.kind.keyword()),
            ));
        }
        if self.pending_ops.contains_key(&op) {
            return Err(Error::new(
                ErrorCode::OperationIdConflict,
                "The operation ID is already in use.",
            ));
        }
        let rs = self.role_set(p)?;
        let roles = rs.primary_closure().clone();
        if spec.mode == CreateMode::OrReplace {
            self.purge_expired_objects(now);
        }
        let source = self.resolve_visible(&roles, spec.kind, ctx, &spec.source)?;
        let display = Self::display(&spec.target);
        let parent = self.resolve_parent(spec.kind, ctx, &spec.target)?;
        self.check_create_privilege(&rs, spec.kind, parent, &display)?;
        let replacing = match self.plan_create(
            &rs,
            spec.kind,
            parent,
            spec.target.name(),
            spec.mode,
            &display,
        )? {
            CreatePlan::Existing(e) => return Ok(CreateOutcome::Existing(e)),
            CreatePlan::Replace(old) => Some(old),
            CreatePlan::New => None,
        };
        if replacing == Some(source) {
            return Err(Error::new(
                ErrorCode::InvalidState,
                "A CLONE cannot replace its own source.",
            ));
        }

        // 複製する範囲: 公開済みの子孫のうち、ポリシーとマッピングテーブルを除く。
        let mapping = self.mapping_tables();
        let mut members = alloc::vec![source];
        let mut frontier = alloc::vec![source];
        while let Some(parent_id) = frontier.pop() {
            let children: Vec<ObjectId> = self
                .objects
                .values()
                .filter(|o| o.parent == Some(parent_id) && o.is_active())
                .filter(|o| {
                    o.kind != ObjectKind::Tag
                        && o.kind != ObjectKind::MlModel
                        && !o.kind.is_policy()
                        && !mapping.contains(&o.id)
                })
                .map(|o| o.id)
                .collect();
            for c in children {
                members.push(c);
                frontier.push(c);
            }
        }
        let mut pairs: Vec<(ObjectId, ObjectId)> = Vec::with_capacity(members.len());
        for src in &members {
            let new = ids.allocate();
            if self.objects.contains_key(&new) || pairs.iter().any(|(n, _)| *n == new) {
                return Err(Error::internal("allocated object ID is already in use"));
            }
            pairs.push((new, *src));
        }
        let info = CloneInfo {
            versions: members
                .iter()
                .map(|id| (self.objects[id].version, self.objects[id].owner))
                .collect(),
            pairs: pairs.clone(),
            copy_grants: spec.copy_grants,
        };
        self.check_clone_sources(&rs, &info)?;

        let map = |src: ObjectId| pairs.iter().find(|(_, s)| *s == src).map(|(n, _)| *n);
        let root = pairs[0].0;
        for (new, src) in &pairs {
            let o = self.objects[src].clone();
            let is_root = *src == source;
            let new_parent = if is_root {
                parent
            } else {
                o.parent.and_then(map)
            };
            self.objects.insert(
                *new,
                Object {
                    id: *new,
                    kind: o.kind,
                    name: if is_root {
                        spec.target.name().clone()
                    } else {
                        o.name.clone()
                    },
                    parent: new_parent,
                    // CLONEで作ったオブジェクトそのものは主ロールが所有する。子は元の子の所有ロールを引き継ぐ。
                    owner: if is_root { rs.primary() } else { o.owner },
                    created_at: now,
                    state: ObjectState::Pending(op),
                    version: 1,
                    comment: o.comment.clone(),
                    params: o.params.clone(),
                    detail: {
                        let mut detail = o.detail.clone();
                        if let Detail::Stage {
                            format: Some(id), ..
                        } = &mut detail
                        {
                            *id = map(*id).unwrap_or(*id);
                        }
                        if let Detail::View { referenced, .. }
                        | Detail::Function { referenced, .. } = &mut detail
                        {
                            for r in referenced {
                                *r = map(*r).unwrap_or(*r);
                            }
                        }
                        if let Detail::Stream(stream) = &mut detail {
                            stream.source = map(stream.source).unwrap_or(stream.source);
                        }
                        if let Detail::Pipe(pipe) = &mut detail {
                            pipe.table = map(pipe.table).unwrap_or(pipe.table);
                            pipe.stage = map(pipe.stage).unwrap_or(pipe.stage);
                            pipe.format = pipe.format.map(|id| map(id).unwrap_or(id));
                            // 複製先は明示的な再開まで自動取り込みを予約しない。
                            pipe.paused = true;
                            pipe.next_check_at = None;
                        }
                        if let Detail::Task(task) = &mut detail {
                            task.parent = task.parent.map(|id| map(id).unwrap_or(id));
                            task.when_stream = task.when_stream.map(|id| map(id).unwrap_or(id));
                            // 複製先は明示的な再開まで定期実行を予約しない。
                            task.state = TaskState::Suspended;
                            task.next_run_at = None;
                        }
                        detail
                    },
                    cloned_from: Some(*src),
                },
            );
        }
        self.pending_ops.insert(
            op,
            PendingOp {
                principal: p.clone(),
                kind: spec.kind,
                parent,
                name: spec.target.name().clone(),
                mode: spec.mode,
                root,
                objects: pairs.iter().map(|(n, _)| *n).collect(),
                clone: Some(info),
                expected: replacing.map(|o| (o, self.objects[&o].version)),
            },
        );
        Ok(CreateOutcome::Pending(root))
    }

    /// Resolve by physical schema ID, never by a reused column name.
    pub fn select_clone_schema(
        &mut self,
        op: OperationId,
        table: ObjectId,
        schema: i32,
    ) -> Result<()> {
        let source = self
            .objects
            .get(&table)
            .filter(|o| o.state == ObjectState::Pending(op))
            .and_then(|o| o.cloned_from)
            .ok_or_else(|| Error::internal("Missing pending CLONE"))?;
        if self.published_schema(source).unwrap_or(0) != schema {
            let old = self
                .schema_history
                .get(&(source, schema))
                .cloned()
                .ok_or_else(|| {
                    Error::new(
                        ErrorCode::TimeTravelDataNotAvailable,
                        "Historical table definition is unavailable.",
                    )
                })?;
            self.object_mut(table)?.detail = old;
        }
        self.validate_clone_columns(table, source)?;
        self.published_schemas.insert(table, schema);
        Ok(())
    }

    fn validate_clone_columns(&self, target: ObjectId, source: ObjectId) -> Result<()> {
        let columns = self.objects[&target].detail.columns().unwrap_or_default();
        let current = self.objects[&source].detail.columns().unwrap_or_default();
        for field in self.assignments_on(source).flat_map(|a| &a.columns) {
            if !columns.iter().any(|c| {
                c.field_id == *field
                    && current
                        .iter()
                        .any(|v| v.field_id == *field && v.logical_type == c.logical_type)
            }) {
                return Err(Error::new(
                    ErrorCode::PolicyViolation,
                    "Selected schema cannot enforce a current policy.",
                ));
            }
        }
        for (field, _) in self
            .tag_assignments
            .iter()
            .filter(|((_, t, column), _)| t == &source && column.is_some())
            .filter_map(|((_, _, column), _)| column.map(|field| (field, ())))
        {
            if !columns.iter().any(|c| {
                c.field_id == field
                    && current
                        .iter()
                        .any(|v| v.field_id == field && v.logical_type == c.logical_type)
            }) {
                return Err(Error::new(
                    ErrorCode::PolicyViolation,
                    "Selected schema cannot enforce a current tag.",
                ));
            }
        }
        Ok(())
    }

    /// 複製元のすべてを主ロールで読めるか（仕様書 §4.3の14）。読めない子が1つでもあればエラー。
    fn check_clone_sources(&self, rs: &RoleSet, ci: &CloneInfo) -> Result<()> {
        let roles = rs.primary_closure();
        let (_, source) = ci.pairs[0];
        let source_name = self.qualified_name(source);
        if !self.is_visible(roles, source) {
            return Err(Error::not_found(&source_name));
        }
        for (_, src) in &ci.pairs {
            let o = self
                .objects
                .get(src)
                .filter(|_| self.is_live(*src))
                .ok_or_else(|| Error::not_found(&source_name))?;
            let need = read_privilege(o.kind, o.detail.is_external_stage());
            if !self.holds(roles, GrantTarget::Object(*src), need) {
                return Err(Error::insufficient(
                    "read every object in the clone source",
                    &source_name,
                ));
            }
            for a in self.assignments.values().filter(|a| a.target == *src) {
                if !self.is_live(a.policy)
                    || self.objects[&a.policy]
                        .detail
                        .policy()
                        .is_none_or(|p| p.referenced_tables.iter().any(|id| !self.is_live(*id)))
                {
                    return Err(Error::new(
                        ErrorCode::InvalidState,
                        "The clone source is protected by a policy that is no longer available.",
                    ));
                }
            }
            for ((tag, _, _), _) in self
                .tag_assignments
                .iter()
                .filter(|((_, t, _), _)| t == src)
            {
                let tag_obj = self
                    .objects
                    .get(tag)
                    .filter(|o| self.is_live(*tag) && o.kind == ObjectKind::Tag);
                let Some(tag_obj) = tag_obj else {
                    return Err(Error::new(
                        ErrorCode::InvalidState,
                        "The clone source has a tag that is no longer available.",
                    ));
                };
                for pol in tag_obj
                    .detail
                    .tag()
                    .into_iter()
                    .flat_map(|detail| detail.masking_policies.values())
                {
                    if !self.is_live(*pol)
                        || self
                            .objects
                            .get(pol)
                            .and_then(|o| o.detail.policy())
                            .is_none_or(|p| p.referenced_tables.iter().any(|id| !self.is_live(*id)))
                    {
                        return Err(Error::new(
                            ErrorCode::InvalidState,
                            "The clone source is protected by a tag policy that is no longer available.",
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    /// CLONEの付与と割り当て（仕様書 §7.2）。子は元の子への付与を引き継ぐ。CLONE元そのものへの付与は、
    /// テーブル単体の `COPY GRANTS` のときだけ引き継ぐ。ポリシーの割り当ては、元のポリシーを指したまま引き継ぐ。
    fn apply_clone_grants(&mut self, kind: ObjectKind, ci: &CloneInfo) {
        let root_src = ci.pairs[0].1;
        for (new, src) in &ci.pairs {
            let copy = *src != root_src || (ci.copy_grants && kind == ObjectKind::Table);
            if copy {
                let rows: Vec<(GrantKey, bool)> = self
                    .grants_on(GrantTarget::Object(*src))
                    .map(|(k, v)| (*k, *v))
                    .collect();
                let new_owner = self.objects[new].owner;
                for (k, v) in rows {
                    // 複製元で所有を根拠にしていた付与が、複製先の所有のもとで根拠を失うなら、
                    // 付与者を複製先の所有ロールに付け替える（所有権の移転と同じ。後の RESTRICT・CASCADE を保つ）。
                    let closure = self.role_closure([k.grantor]);
                    let grantor = if self.root_authority(&closure, GrantTarget::Object(*src))
                        && !self.root_authority(&closure, GrantTarget::Object(*new))
                    {
                        new_owner
                    } else {
                        k.grantor
                    };
                    let entry = self
                        .grants
                        .entry(GrantKey {
                            target: GrantTarget::Object(*new),
                            grantor,
                            ..k
                        })
                        .or_insert(false);
                    *entry |= v;
                }
            }
            let inherited: Vec<(AssignmentKey, super::PolicyAssignment)> = self
                .assignments
                .iter()
                .filter(|(_, a)| a.target == *src)
                .map(|(k, a)| (*k, a.clone()))
                .collect();
            for (k, a) in inherited {
                let key = match k {
                    AssignmentKey::Masking { column, .. } => AssignmentKey::Masking {
                        target: *new,
                        column,
                    },
                    AssignmentKey::RowAccess { .. } => AssignmentKey::RowAccess { target: *new },
                };
                self.assignments.insert(
                    key,
                    super::PolicyAssignment {
                        target: *new,
                        policy: a.policy,
                        columns: a.columns,
                        inherited_from_clone: true,
                    },
                );
            }
            let inherited_tags: Vec<(ObjectId, Option<u32>, super::TagBinding)> = self
                .tag_assignments
                .iter()
                .filter(|((_, target, _), _)| target == src)
                .map(|((tag, _, column), binding)| (*tag, *column, binding.clone()))
                .collect();
            for (tag, column, binding) in inherited_tags {
                self.tag_assignments.insert(
                    (tag, *new, column),
                    super::TagBinding {
                        value: binding.value,
                        inherited_from_clone: true,
                    },
                );
            }
        }
    }

    // ---- DROP・UNDROP ----

    /// 生きた依存の保護（仕様書 §7.2、§9.10）。消す範囲（自分と子孫）の外から参照されているポリシーと、
    /// CLONEで引き継いだ割り当てのあるポリシーが参照するマッピングテーブルは消せない。
    pub(crate) fn check_drop_dependents(&self, id: ObjectId) -> Result<()> {
        let mut drop_scope: BTreeSet<ObjectId> = self.descendants(id).into_iter().collect();
        drop_scope.insert(id);
        self.check_wap_drop(&drop_scope, id)?;
        if self
            .objects
            .get(&id)
            .is_some_and(|o| o.kind == ObjectKind::StorageIntegration)
            && self.objects.values().any(|o| {
                o.is_active()
                    && matches!(&o.detail, Detail::Stage { integration: Some(i), .. } if *i == id)
            })
        {
            return Err(Error::new(
                ErrorCode::ObjectHasDependents,
                format!(
                    "Storage integration '{}' is used by a stage. Drop or change the stage first.",
                    self.qualified_name(id)
                ),
            ));
        }
        if self
            .objects
            .get(&id)
            .is_some_and(|o| o.kind == ObjectKind::ResourceMonitor)
            && self.resource_monitor_assigned(id)
        {
            return Err(Error::new(
                ErrorCode::ObjectHasDependents,
                format!(
                    "Resource monitor '{}' is assigned to a warehouse. Unassign it first.",
                    self.qualified_name(id)
                ),
            ));
        }
        if self.objects.values().any(|o| {
            o.kind == ObjectKind::Task
                && o.is_active()
                && matches!(&o.detail, Detail::Task(d) if d.parent == Some(id))
        }) {
            return Err(Error::new(
                ErrorCode::ObjectHasDependents,
                format!(
                    "'{}' has dependent tasks. Drop them first.",
                    self.qualified_name(id)
                ),
            ));
        }
        let blocked = || {
            Error::new(
                ErrorCode::ObjectHasDependents,
                format!(
                    "'{}' is still referenced by policy assignments. Check SHOW POLICY REFERENCES.",
                    self.qualified_name(id)
                ),
            )
        };
        for a in self.assignments.values() {
            if drop_scope.contains(&a.policy)
                && (a.inherited_from_clone || !drop_scope.contains(&a.target))
            {
                return Err(blocked());
            }
        }
        // タグは使用中（表・列に付与中）なら削除・置換できない。参照先の対象が同じ削除の範囲に
        // 入っている場合だけ一緒に消える。タグに付いたマスキングポリシーも外から参照中なら守る。
        for (tag, target, _) in self.tag_assignments.keys() {
            if drop_scope.contains(tag) && !drop_scope.contains(target) {
                return Err(Error::new(
                    ErrorCode::ObjectHasDependents,
                    format!(
                        "'{}' is still attached to objects. Unset the tag first.",
                        self.qualified_name(id)
                    ),
                ));
            }
        }
        for o in self.objects.values() {
            if let Detail::Tag(detail) = &o.detail {
                for pol in detail.masking_policies.values() {
                    if drop_scope.contains(pol) && !drop_scope.contains(&o.id) {
                        return Err(blocked());
                    }
                }
            }
        }
        let inherited_tag_policies: BTreeSet<ObjectId> = self
            .objects
            .values()
            .filter_map(|o| {
                let Detail::Tag(detail) = &o.detail else {
                    return None;
                };
                let inherited = self
                    .tag_assignments
                    .iter()
                    .any(|((tag, _, _), binding)| *tag == o.id && binding.inherited_from_clone);
                inherited.then(|| detail.masking_policies.values().copied())
            })
            .flatten()
            .collect();
        for t in &drop_scope {
            if self.objects.get(t).map(|o| o.kind) != Some(ObjectKind::Table) {
                continue;
            }
            let protected = self.objects.values().any(|q| {
                q.detail
                    .policy()
                    .is_some_and(|pd| pd.referenced_tables.contains(t))
                    && (inherited_tag_policies.contains(&q.id)
                        || self
                            .assignments
                            .values()
                            .any(|a| a.policy == q.id && a.inherited_from_clone))
            });
            if protected {
                return Err(blocked());
            }
        }
        Ok(())
    }

    /// 削除の本体。データベース・スキーマ・テーブルは削除済みにし、それ以外は即時に消す。
    pub(crate) fn drop_internal(&mut self, id: ObjectId, now: Timestamp) -> Result<DropOutcome> {
        let kind = self
            .objects
            .get(&id)
            .ok_or_else(|| Error::internal("unknown object"))?
            .kind;
        self.index_remove(id);
        if kind.retained_on_drop() {
            let days = match self.object_param(id, Param::DataRetentionTimeInDays) {
                ParamValue::Int(n) => n,
                _ => 1,
            };
            self.object_mut(id)?.state = ObjectState::Dropped {
                order: self.version,
                at: now,
                purge_after: now.plus_days(days),
            };
            Ok(DropOutcome::Dropped(id))
        } else {
            if kind == ObjectKind::View {
                let mut view = self.objects[&id].clone();
                view.state = ObjectState::Dropped {
                    order: self.version,
                    at: now,
                    purge_after: now,
                };
                if self.deleted_views.len() >= 1024 {
                    self.deleted_views.pop_front();
                }
                self.deleted_views.push_back(view);
            }
            self.remove_object_fully(id);
            Ok(DropOutcome::Removed(id))
        }
    }

    /// `DROP <種類> [IF EXISTS] name`。見えないものは、`IF EXISTS` なら何もせず成功、なければ存在しないエラー。
    pub fn drop(
        &mut self,
        p: &Principal,
        ctx: NameContext,
        kind: ObjectKind,
        name: &ObjectName,
        if_exists: bool,
        now: Timestamp,
    ) -> Result<DropOutcome> {
        if kind == ObjectKind::Role {
            return self.drop_role(p, name.name(), if_exists);
        }
        self.transact(|c| {
            let rs = c.role_set(p)?;
            let roles = rs.all();
            let display = Self::display(name);
            let parent = match c.resolve_parent(kind, ctx, name) {
                Ok(parent) => parent,
                Err(e) if if_exists && e.code == ErrorCode::ObjectNotFound => {
                    return Ok(DropOutcome::NotFound);
                }
                Err(e) => return Err(e),
            };
            let found = c
                .lookup(kind, parent, name.name())
                .filter(|id| c.is_visible(roles, *id));
            let Some(id) = found else {
                return if if_exists {
                    Ok(DropOutcome::NotFound)
                } else {
                    Err(Error::not_found(&display))
                };
            };
            if !roles.contains(&c.objects[&id].owner) {
                return Err(Error::insufficient("drop", &c.qualified_name(id)));
            }
            // Release dependencies when retention ends, even with scheduled GC disabled.
            c.purge_expired_objects(now);
            c.check_drop_dependents(id)?;
            c.drop_internal(id, now)
        })
    }

    /// `UNDROP <種類> name`。同じ論理名で最後に削除されたものを戻す（仕様書 §7.3）。
    pub fn undrop(
        &mut self,
        p: &Principal,
        ctx: NameContext,
        kind: ObjectKind,
        name: &ObjectName,
        now: Timestamp,
    ) -> Result<ObjectId> {
        if !kind.retained_on_drop() {
            return Err(Error::new(
                ErrorCode::FeatureNotSupported,
                format!("UNDROP {} is not supported.", kind.keyword()),
            ));
        }
        self.transact(|c| {
            let rs = c.role_set(p)?;
            let roles = rs.all();
            let display = Self::display(name);
            let parent = c.resolve_parent(kind, ctx, name)?;
            let candidate = c
                .objects
                .values()
                .filter(|o| o.kind == kind && o.parent == parent && &o.name == name.name())
                .filter_map(|o| match o.state {
                    ObjectState::Dropped {
                        order, purge_after, ..
                    } if purge_after > now => Some((order, o.id)),
                    _ => None,
                })
                .max();
            // 最後に削除されたものを先に選び、それから権限を見る（見えるものの中から古いものを戻さない）。
            let Some((_, id)) = candidate.filter(|(_, id)| c.is_visible_ignoring_state(roles, *id))
            else {
                return Err(Error::not_found(&display));
            };
            if !roles.contains(&c.objects[&id].owner) {
                return Err(Error::insufficient("undrop", &display));
            }
            if c.lookup_namespace(kind.namespace(), parent, name.name())
                .is_some()
            {
                return Err(Error::already_exists(&display));
            }
            c.object_mut(id)?.state = ObjectState::Active;
            c.index_add(id)?;
            Ok(id)
        })
    }

    /// 保持期間を過ぎた削除済みのオブジェクトと、期限切れの登録待ちを消す。消したオブジェクトのIDを返す
    /// （Iceberg側の回収に使う。仕様書 §7.4）。
    pub fn purge_expired(&mut self, now: Timestamp) -> Result<Vec<ObjectId>> {
        self.transact(|c| {
            c.registrations.retain(|_, r| r.expires_at() > now);
            Ok(c.purge_expired_objects(now))
        })
    }

    fn purge_expired_objects(&mut self, now: Timestamp) -> Vec<ObjectId> {
        let roots: Vec<ObjectId> = self
                .objects
                .values()
                .filter(|o| matches!(o.state, ObjectState::Dropped { purge_after, .. } if purge_after <= now))
                .map(|o| o.id)
                .collect();
        let mut all = BTreeSet::new();
        for r in roots {
            all.insert(r);
            all.extend(self.descendants(r));
        }
        // A reservation with a dropped parent is abandoned by its own journal.
        all.retain(|id| !matches!(self.objects[id].state, ObjectState::Pending(_)));
        for id in &all {
            self.remove_object_fully(*id);
        }
        all.into_iter().collect()
    }

    // ---- 改名・入れ替え ----

    /// `ALTER <種類> name RENAME TO new_name`。テーブルなどは別のスキーマへ移せる。
    pub fn rename(
        &mut self,
        p: &Principal,
        ctx: NameContext,
        kind: ObjectKind,
        name: &ObjectName,
        new_name: &ObjectName,
        if_exists: bool,
    ) -> Result<Option<ObjectId>> {
        self.transact(|c| {
            let rs = c.role_set(p)?;
            let roles = rs.all();
            let id = match c.resolve_visible(roles, kind, ctx, name) {
                Ok(id) => id,
                Err(e) if if_exists && e.code == ErrorCode::ObjectNotFound => return Ok(None),
                Err(e) => return Err(e),
            };
            let qualified = c.qualified_name(id);
            if c.is_system_object(id) {
                return Err(Error::new(
                    ErrorCode::SystemObjectProtected,
                    format!("System object '{qualified}' cannot be renamed."),
                ));
            }
            if !roles.contains(&c.objects[&id].owner) {
                return Err(Error::insufficient("rename", &qualified));
            }
            let new_display = Self::display(new_name);
            let old_parent = c.objects[&id].parent;
            let new_parent = c.resolve_parent(kind, ctx, new_name)?;
            if new_parent != old_parent {
                if kind.scope() == Scope::Database {
                    return Err(Error::new(
                        ErrorCode::FeatureNotSupported,
                        "A schema cannot be moved to another database.",
                    ));
                }
                // ポリシーの本体の名前はポリシーのスキーマで補うので、移すと参照先が変わる。
                if kind.is_policy() {
                    return Err(Error::new(
                        ErrorCode::FeatureNotSupported,
                        "A policy cannot be moved to another schema.",
                    ));
                }
                let target = new_parent.ok_or_else(|| Error::internal("missing parent"))?;
                // テーブルのIcebergの名前空間はデータベースごとなので、別のデータベースへは移せない。
                let database_of = |s: Option<ObjectId>| s.and_then(|s| c.objects.get(&s)?.parent);
                if kind == ObjectKind::Table && database_of(old_parent) != database_of(new_parent) {
                    return Err(Error::new(
                        ErrorCode::FeatureNotSupported,
                        "A table cannot be moved to another database.",
                    ));
                }
                if !c.is_visible(roles, target)
                    || !c.parents_usable(roles, target)
                    || !c.holds(roles, GrantTarget::Object(target), Privilege::Usage)
                {
                    return Err(Error::not_found(&new_display));
                }
            }
            if let Some(other) = c.lookup_namespace(kind.namespace(), new_parent, new_name.name())
                && other != id
            {
                return Err(Error::already_exists(&new_display));
            }
            c.index_remove(id);
            let o = c.object_mut(id)?;
            o.name = new_name.name().clone();
            o.parent = new_parent;
            c.index_add(id)?;
            c.bump_object_version(id);
            Ok(Some(id))
        })
    }

    /// `ALTER <種類> a SWAP WITH b`（データベース・スキーマ・テーブル。仕様書 §9）。両方の `OWNERSHIP` が要る。
    pub fn swap(
        &mut self,
        p: &Principal,
        ctx: NameContext,
        kind: ObjectKind,
        a: &ObjectName,
        b: &ObjectName,
    ) -> Result<()> {
        if !kind.retained_on_drop() {
            return Err(Error::new(
                ErrorCode::FeatureNotSupported,
                format!("SWAP WITH is not supported for a {}.", kind.keyword()),
            ));
        }
        self.transact(|c| {
            let rs = c.role_set(p)?;
            let roles = rs.all();
            let ia = c.resolve_visible(roles, kind, ctx, a)?;
            let ib = c.resolve_visible(roles, kind, ctx, b)?;
            for id in [ia, ib] {
                if !roles.contains(&c.objects[&id].owner) {
                    return Err(Error::insufficient("swap", &c.qualified_name(id)));
                }
            }
            if ia == ib {
                return Ok(());
            }
            c.index_remove(ia);
            c.index_remove(ib);
            let (na, pa) = (c.objects[&ia].name.clone(), c.objects[&ia].parent);
            let (nb, pb) = (c.objects[&ib].name.clone(), c.objects[&ib].parent);
            {
                let oa = c.object_mut(ia)?;
                oa.name = nb;
                oa.parent = pb;
            }
            {
                let ob = c.object_mut(ib)?;
                ob.name = na;
                ob.parent = pa;
            }
            c.index_add(ia)?;
            c.index_add(ib)?;
            c.bump_object_version(ia);
            c.bump_object_version(ib);
            Ok(())
        })
    }

    // ---- パラメータ ----

    /// `ALTER ACCOUNT SET|UNSET param`（ACCOUNTADMINだけ）。`value` が `None` なら `UNSET`。
    pub fn set_account_param(
        &mut self,
        p: &Principal,
        param: Param,
        value: Option<ParamValue>,
    ) -> Result<()> {
        self.set_account_params(p, alloc::vec![(param, value)])
    }

    /// 1つの `ALTER ACCOUNT` の文の変更をまとめて適用する（1つでも失敗したら何も変えない）。
    pub fn set_account_params(
        &mut self,
        p: &Principal,
        changes: Vec<(Param, Option<ParamValue>)>,
    ) -> Result<()> {
        self.transact(|c| {
            let rs = c.role_set(p)?;
            if !rs.contains(c.system.accountadmin) {
                return Err(Error::insufficient("alter", "ACCOUNT"));
            }
            for (param, value) in changes {
                match value {
                    Some(v) => {
                        param.validate(ParamLevel::Account, &v)?;
                        c.account_params.insert(param, v);
                    }
                    None => {
                        c.account_params.remove(&param);
                    }
                }
            }
            Ok(())
        })
    }

    /// オブジェクトのパラメータ（データベースは `MODIFY`、それ以外は `OWNERSHIP`。仕様書 §9.5・§9.6）。
    pub fn set_object_param(
        &mut self,
        p: &Principal,
        ctx: NameContext,
        kind: ObjectKind,
        name: &ObjectName,
        param: Param,
        value: Option<ParamValue>,
    ) -> Result<()> {
        let level = match kind {
            ObjectKind::Database
            | ObjectKind::Schema
            | ObjectKind::Table
            | ObjectKind::Warehouse => {
                param_level(kind).ok_or_else(|| Error::internal("no level"))?
            }
            _ => {
                return Err(Error::new(
                    ErrorCode::InvalidParameterValue,
                    format!("A {} does not take parameters.", kind.keyword()),
                ));
            }
        };
        self.transact(|c| {
            let rs = c.role_set(p)?;
            let id = c.resolve_visible(rs.all(), kind, ctx, name)?;
            let need = match kind {
                ObjectKind::Database | ObjectKind::Warehouse => Privilege::Modify,
                _ => Privilege::Ownership,
            };
            c.check_privilege_with(&rs, id, need)?;
            let o = c.object_mut(id)?;
            match value {
                Some(v) => {
                    param.validate(level, &v)?;
                    o.params.insert(param, v);
                }
                None => {
                    o.params.remove(&param);
                }
            }
            c.bump_object_version(id);
            Ok(())
        })
    }

    /// 見えるオブジェクトの一覧（`SHOW`）。`include_dropped` で削除済みも含める（`SHOW ... HISTORY`）。
    pub fn list_visible(
        &self,
        p: &Principal,
        kind: ObjectKind,
        parent: Option<ObjectId>,
        include_dropped: bool,
    ) -> Result<Vec<Object>> {
        let rs = self.role_set(p)?;
        let roles = rs.all();
        Ok(self
            .objects
            .values()
            .filter(|o| o.kind == kind && (parent.is_none() || o.parent == parent))
            .filter(|o| {
                if o.is_active() {
                    self.is_visible(roles, o.id)
                } else {
                    include_dropped
                        && o.is_dropped()
                        && o.parent.is_none_or(|p| self.is_live(p))
                        && self.is_visible_ignoring_state(roles, o.id)
                }
            })
            .map(|o| Self::redact(roles, o))
            .collect())
    }

    /// 利用者に返す形。Secure Viewとsecureな関数の定義と参照先は、所有ロールにだけ見せる（仕様書 §8.3）。
    pub fn redact(roles: &BTreeSet<ObjectId>, o: &Object) -> Object {
        let mut out = o.clone();
        if let Detail::Stage { sealed, .. } = &mut out.detail {
            *sealed = None;
        }
        if !roles.contains(&o.owner) {
            match &mut out.detail {
                Detail::View {
                    secure: true,
                    definition,
                    referenced,
                    ..
                } => {
                    definition.clear();
                    referenced.clear();
                }
                Detail::Function {
                    secure: true,
                    body,
                    referenced,
                    ..
                } => {
                    body.clear();
                    referenced.clear();
                }
                _ => {}
            }
        }
        out
    }
}

impl Catalog {
    fn warehouse_mut(&mut self, id: ObjectId) -> Result<&mut crate::warehouse::Warehouse> {
        match &mut self.object_mut(id)?.detail {
            Detail::Warehouse(w) => Ok(w),
            _ => Err(Error::internal("not a warehouse")),
        }
    }

    /// `ALTER TABLE | VIEW` のカタログだけの変更（仕様書 §9.6）。`OWNERSHIP` が要る。1つでも失敗したら何も変えない。
    pub fn alter_relation(
        &mut self,
        p: &Principal,
        ctx: NameContext,
        kind: ObjectKind,
        name: &ObjectName,
        changes: Vec<RelationChange>,
    ) -> Result<()> {
        if !matches!(kind, ObjectKind::Table | ObjectKind::View) {
            return Err(Error::internal("not a table or view"));
        }
        self.transact(|c| {
            let rs = c.role_set(p)?;
            let id = c.resolve_visible(rs.all(), kind, ctx, name)?;
            c.check_privilege_with(&rs, id, Privilege::Ownership)?;
            for change in changes {
                let o = c.object_mut(id)?;
                match (change, &mut o.detail) {
                    (RelationChange::Comment(v), _) => o.comment = v,
                    (RelationChange::Secure(on), Detail::View { secure, .. }) => *secure = on,
                    (RelationChange::Secure(_), _) => {
                        return Err(Error::new(
                            ErrorCode::SyntaxError,
                            "SECURE applies only to views.",
                        ));
                    }
                    (RelationChange::ColumnComment(column, v), detail) => {
                        let col = match detail {
                            Detail::Table { columns, .. } | Detail::View { columns, .. } => {
                                columns.iter_mut().find(|c| c.name == column)
                            }
                            _ => None,
                        }
                        .ok_or_else(|| {
                            Error::new(
                                ErrorCode::ObjectNotFound,
                                format!("Column '{}' does not exist.", column.to_sql()),
                            )
                        })?;
                        col.comment = v;
                    }
                }
            }
            c.bump_object_version(id);
            Ok(())
        })
    }

    /// `ALTER STORAGE INTEGRATION ... SET ENABLED = ... | STORAGE_ALLOWED_LOCATIONS = (...) | COMMENT`.
    pub fn alter_storage_integration(
        &mut self,
        p: &Principal,
        name: &Ident,
        enabled: Option<bool>,
        comment: Option<Option<String>>,
        allowed_locations: Option<Vec<String>>,
    ) -> Result<()> {
        self.transact(|c| {
            let display = name.to_sql();
            let id = c
                .lookup(ObjectKind::StorageIntegration, None, name)
                .filter(|id| c.is_live(*id))
                .ok_or_else(|| Error::not_found(&display))?;
            c.check_privilege(p, id, Privilege::Ownership)?;
            let o = c.object_mut(id)?;
            let Detail::StorageIntegration(detail) = &mut o.detail else {
                return Err(Error::internal("not a storage integration"));
            };
            if let Some(enabled) = enabled {
                detail.enabled = enabled;
            }
            if let Some(locations) = allowed_locations {
                if locations.is_empty() {
                    return Err(Error::new(
                        ErrorCode::InvalidParameterValue,
                        "STORAGE_ALLOWED_LOCATIONS cannot be empty.",
                    ));
                }
                detail.allowed_locations = locations;
            }
            if let Some(comment) = comment {
                o.comment = comment;
            }
            c.bump_object_version(id);
            Ok(())
        })
    }

    /// A change of storage class needs a replacement and a new set of grants.
    pub fn alter_storage(
        &mut self,
        p: &Principal,
        id: ObjectId,
        detail: Detail,
        comment: Option<String>,
    ) -> Result<()> {
        self.transact(|c| {
            c.check_privilege(p, id, Privilege::Ownership)?;
            let o = c
                .objects
                .get_mut(&id)
                .ok_or_else(|| Error::not_found("storage object"))?;
            if !matches!(
                (&o.detail, &detail),
                (Detail::Stage { .. }, Detail::Stage { .. })
                    | (Detail::FileFormat { .. }, Detail::FileFormat { .. })
            ) || o.detail.is_external_stage() != detail.is_external_stage()
            {
                return Err(Error::new(
                    ErrorCode::InvalidParameterValue,
                    "Cannot change storage class with ALTER.",
                ));
            }
            o.detail = detail;
            if comment.is_some() {
                o.comment = comment;
            }
            c.bump_object_version(id);
            Ok(())
        })
    }

    /// `ALTER DATABASE | SCHEMA ... SET | UNSET | { ENABLE | DISABLE } MANAGED ACCESS`（仕様書 §9.5）。
    /// データベースの `SET｜UNSET` は `MODIFY`、スキーマの変更は `OWNERSHIP` が要る。1つでも失敗したら何も変えない。
    pub fn alter_container(
        &mut self,
        p: &Principal,
        ctx: NameContext,
        kind: ObjectKind,
        name: &ObjectName,
        changes: Vec<ContainerChange>,
    ) -> Result<()> {
        if !matches!(kind, ObjectKind::Database | ObjectKind::Schema) {
            return Err(Error::internal("not a database or schema"));
        }
        self.transact(|c| {
            let rs = c.role_set(p)?;
            let id = c.resolve_visible(rs.all(), kind, ctx, name)?;
            let need = if kind == ObjectKind::Database {
                Privilege::Modify
            } else {
                Privilege::Ownership
            };
            c.check_privilege_with(&rs, id, need)?;
            let level = param_level(kind).ok_or_else(|| Error::internal("no parameter level"))?;
            for change in changes {
                match change {
                    ContainerChange::Comment(v) => c.object_mut(id)?.comment = v,
                    ContainerChange::Param(param, Some(v)) => {
                        param.validate(level, &v)?;
                        c.object_mut(id)?.params.insert(param, v);
                    }
                    ContainerChange::Param(param, None) => {
                        c.object_mut(id)?.params.remove(&param);
                    }
                    ContainerChange::ManagedAccess(on) => match &mut c.object_mut(id)?.detail {
                        Detail::Schema { managed_access, .. } => *managed_access = on,
                        _ => {
                            return Err(Error::new(
                                ErrorCode::SyntaxError,
                                "MANAGED ACCESS applies only to schemas.",
                            ));
                        }
                    },
                }
            }
            c.bump_object_version(id);
            Ok(())
        })
    }

    /// `ALTER WAREHOUSE w SET | UNSET ...`（仕様書 §6.1、§9.4）。`MODIFY` が要る。1つでも失敗したら何も変えない。
    /// サイズの変更は状態機械（[`crate::warehouse::WarehouseEvent::Resize`]）を通す。
    pub fn alter_warehouse(
        &mut self,
        p: &Principal,
        name: &Ident,
        changes: Vec<WarehouseChange>,
    ) -> Result<()> {
        use crate::warehouse::WarehouseEvent;
        self.transact(|c| {
            let rs = c.role_set(p)?;
            let id = c.resolve_visible(
                rs.all(),
                ObjectKind::Warehouse,
                NameContext::default(),
                &ObjectName::simple(name.clone()),
            )?;
            c.check_privilege_with(&rs, id, Privilege::Modify)?;
            for change in changes {
                match change {
                    WarehouseChange::ResourceMonitor(monitor) => {
                        c.set_warehouse_resource_monitor_id(&rs, id, monitor)?;
                    }
                    WarehouseChange::Size(size) => {
                        c.warehouse_mut(id)?.apply(WarehouseEvent::Resize(size))?;
                    }
                    WarehouseChange::AutoSuspend(v) => c.warehouse_mut(id)?.set_auto_suspend(v)?,
                    WarehouseChange::AutoResume(v) => c.warehouse_mut(id)?.auto_resume = v,
                    WarehouseChange::InitiallySuspended(v) => {
                        c.warehouse_mut(id)?.initially_suspended = v;
                    }
                    WarehouseChange::MaxConcurrencyLevel(n) => {
                        if n == 0 {
                            return Err(Error::new(
                                ErrorCode::InvalidParameterValue,
                                "MAX_CONCURRENCY_LEVEL must be at least 1.",
                            ));
                        }
                        c.warehouse_mut(id)?.max_concurrency_level = n;
                    }
                    WarehouseChange::Comment(v) => c.object_mut(id)?.comment = v,
                    WarehouseChange::Param(param, Some(v)) => {
                        param.validate(ParamLevel::Warehouse, &v)?;
                        c.object_mut(id)?.params.insert(param, v);
                    }
                    WarehouseChange::Param(param, None) => {
                        c.object_mut(id)?.params.remove(&param);
                    }
                }
            }
            c.bump_object_version(id);
            Ok(())
        })
    }

    /// `ALTER WAREHOUSE w SUSPEND | RESUME [IF SUSPENDED] | SET WAREHOUSE_SIZE = ...`（仕様書 §6.3、§9.4）。
    /// 起動・停止は `OPERATE`、サイズの変更は `MODIFY` が要る。状態が変わったら `true`。
    pub fn alter_warehouse_state(
        &mut self,
        p: &Principal,
        name: &Ident,
        event: crate::warehouse::WarehouseEvent,
        if_suspended: bool,
    ) -> Result<bool> {
        use crate::warehouse::{WarehouseEvent as E, WarehouseState as S};
        let need = match event {
            E::Resume | E::Suspend => Privilege::Operate,
            E::Resize(_) => Privilege::Modify,
            _ => {
                return Err(Error::internal("not a statement event"));
            }
        };
        self.transact(|c| {
            let rs = c.role_set(p)?;
            let id = c.resolve_visible(
                rs.all(),
                ObjectKind::Warehouse,
                NameContext::default(),
                &ObjectName::simple(name.clone()),
            )?;
            c.check_privilege_with(&rs, id, need)?;
            let w = c.warehouse_mut(id)?;
            if event == E::Resume && w.monitor_block.is_some() {
                return Err(Error::new(
                    ErrorCode::ResourceLimitExceeded,
                    w.monitor_block
                        .map(|block| block.message())
                        .unwrap_or("The warehouse is suspended by a resource monitor."),
                ));
            }
            if if_suspended && event == E::Resume && w.state != S::Suspended {
                return Ok(false);
            }
            w.apply(event)
        })
    }

    /// ウェアハウスへの権限を確かめる（何も変えない。`ABORT ALL QUERIES` の `OPERATE`）。
    pub fn authorize_warehouse(
        &self,
        p: &Principal,
        name: &Ident,
        need: Privilege,
    ) -> Result<ObjectId> {
        let rs = self.role_set(p)?;
        let id = self.resolve_visible(
            rs.all(),
            ObjectKind::Warehouse,
            NameContext::default(),
            &ObjectName::simple(name.clone()),
        )?;
        self.check_privilege_with(&rs, id, need)?;
        Ok(id)
    }

    /// 実体（ComputeLauncher）や実行の側から届く出来事（準備完了、実行の終了、自動停止、クエリの到着）。
    pub fn warehouse_event(
        &mut self,
        id: ObjectId,
        event: crate::warehouse::WarehouseEvent,
        now: crate::id::Timestamp,
    ) -> Result<bool> {
        self.transact(|c| {
            if !c.is_live(id) {
                return Err(Error::new(
                    ErrorCode::ObjectNotFound,
                    "Warehouse does not exist.",
                ));
            }
            if event == crate::warehouse::WarehouseEvent::QueryArrived
                && let Some(block) = c.warehouse_monitor_block(id)
            {
                return Err(Error::new(
                    ErrorCode::ResourceLimitExceeded,
                    block.message(),
                ));
            }
            c.warehouse_mut(id)?.apply_at(event, now)
        })
    }
}

impl Catalog {
    pub fn alter_sequence(
        &mut self,
        p: &Principal,
        id: ObjectId,
        step: Option<i64>,
        comment: Option<String>,
    ) -> Result<()> {
        self.transact(|c| {
            c.check_privilege(p, id, Privilege::Ownership)?;
            let o = c.object_mut(id)?;
            let Detail::Sequence { increment, .. } = &mut o.detail else {
                return Err(Error::not_found("sequence"));
            };
            if let Some(n) = step {
                if n <= 0 {
                    return Err(Error::new(
                        ErrorCode::InvalidParameterValue,
                        "Sequence increment must be positive.",
                    ));
                }
                *increment = n;
            }
            if comment.is_some() {
                o.comment = comment;
            }
            c.bump_object_version(id);
            Ok(())
        })
    }

    /// Reserve a disjoint block for each sequence in one durable account entry.
    /// Consuming a block changes the watermark, never the definition version.
    pub fn reserve_sequences(&mut self, ids: &[(ObjectId, u64)]) -> Result<Vec<(i64, i64, u32)>> {
        self.transact(|c| {
            ids.iter()
                .map(|&(id, version)| {
                    if !c.is_live(id) || c.object(id).is_none_or(|o| o.version != version) {
                        return Err(Error::new(
                            ErrorCode::CommitConflict,
                            "Sequence changed during admission.",
                        ));
                    }
                    let Detail::Sequence {
                        next, increment, ..
                    } = &mut c.object_mut(id)?.detail
                    else {
                        return Err(Error::not_found("sequence"));
                    };
                    let first = next.filter(|_| *increment > 0).ok_or_else(|| {
                        Error::new(ErrorCode::SequenceExhausted, "The sequence is exhausted.")
                    })?;
                    let step = i128::from(*increment);
                    let available = (i128::from(i64::MAX) - i128::from(first)) / step + 1;
                    let count = available.min(65536) as u32;
                    *next = i64::try_from(i128::from(first) + i128::from(count) * step).ok();
                    Ok((first, *increment, count))
                })
                .collect()
        })
    }
}
