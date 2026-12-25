//! 制御プレーンの文をコアで実行する（仕様書 §9「制御」）。
//!
//! 文の結果は [`ResultSet`]（`SHOW` はSnowflakeの主要な列と同じ列名）。テーブルを作る文は、
//! Iceberg側のテーブルを先に作ってから公開する（仕様書 §3.3）ので、[`Outcome::CreateTable`] を返し、
//! 呼び出し側が物理的なテーブルを作った後で [`Control::publish_table`]（失敗したら
//! [`Control::abandon_table`]）を呼ぶ。

mod routine;
mod stage;
pub use stage::validate as validate_file_format;
use std::collections::BTreeSet;
use std::ops::ControlFlow;

use shirokuma_contracts::command::{
    AddOrDrop, ColumnAlteration, Command, Container, ContainerChange, GrantOn, Name, ObjectType,
    ParamChange, ParamLiteral, ParamScope, PolicyType, RelationChange, ResourceMonitorAction,
    SecondaryRoles, ShowGrants, ShowIn, ShowKind, ShowPage, TaskAction, UserChange, UserSetting,
    WarehouseChange, WarehouseOptions,
};
use shirokuma_contracts::result::{ColumnType, ResultSet, Value};
use shirokuma_core::catalog::tag_type_family;
use shirokuma_core::catalog::{
    Catalog, Column, ColumnChange, ContainerChange as CoreContainerChange, CreateOutcome,
    DefaultSecondaryRoles, Detail, DropOutcome, GrantInfo, GrantTarget, Grantee, KeyDefinition,
    KeyKind, NameContext, NewObject, Object, ObjectState, PipeDetail, PolicyDetail, Principal,
    PublishOutcome, ReferenceReason, RelationChange as CoreRelationChange,
    StorageIntegrationDetail, TableKey, TagDetail, TargetName, TaskDetail, TaskState,
    UserChange as CoreUserChange, UserDetail, UserExtras, WarehouseChange as CoreWarehouseChange,
};
use shirokuma_core::error::{Error, ErrorCode, Result};
use shirokuma_core::id::{
    ExternalId, IdAllocator, ObjectId, OperationId, RegistrationId, Timestamp,
};
use shirokuma_core::ident::{Ident, ObjectName};
use shirokuma_core::kind::ObjectKind;
use shirokuma_core::param::{Param, ParamValue, Params};
use shirokuma_core::privilege::Privilege;
use shirokuma_core::resource::{
    ResourceMonitorAction as CoreMonitorAction, ResourceMonitorDetail,
    ResourceMonitorTrigger as CoreMonitorTrigger,
};
use shirokuma_core::session::{SecondaryRolesSpec, Session};
use shirokuma_core::warehouse::{self, Warehouse, WarehouseEvent, WarehouseSize};
use sqlparser::ast::{ObjectName as SqlObjectName, Query, Visit, Visitor};

use crate::Statement;
use crate::classify::normalize_name;
use crate::names::{self, ident, object_kind, object_name};
use crate::query;

fn key_definition(key: &shirokuma_contracts::command::TableKey) -> Result<KeyDefinition> {
    use shirokuma_contracts::command::KeyKind as Kind;
    Ok(KeyDefinition {
        name: key.name.as_deref().map(ident).transpose()?,
        kind: match &key.kind {
            Kind::Primary => KeyKind::Primary,
            Kind::Unique => KeyKind::Unique,
            Kind::Foreign { table, columns } => KeyKind::Foreign {
                table: object_name(table)?,
                columns: columns.iter().map(|n| ident(n)).collect::<Result<_>>()?,
            },
        },
    })
}

fn table_keys(
    columns: &[Column],
    keys: &[shirokuma_contracts::command::TableKey],
) -> Result<Vec<TableKey>> {
    keys.iter()
        .map(|key| {
            let fields = key
                .columns
                .iter()
                .map(|name| {
                    columns
                        .iter()
                        .find(|col| col.name.as_str() == name)
                        .map(|col| col.field_id)
                        .ok_or_else(|| {
                            Error::new(
                                ErrorCode::ObjectNotFound,
                                format!("Unknown key column '{name}'."),
                            )
                        })
                })
                .collect::<Result<Vec<_>>>()?;
            Ok(TableKey {
                definition: key_definition(key)?,
                fields,
            })
        })
        .collect()
}

/// A column renamed after the selected snapshot may share its old name with
/// an argument of a policy assigned later. Reject before physical registration.
pub fn validate_clone_policy_names(catalog: &Catalog, target: ObjectId) -> Result<()> {
    let o = catalog
        .object(target)
        .ok_or_else(|| Error::internal("Missing CLONE table"))?;
    let src = o
        .cloned_from
        .ok_or_else(|| Error::internal("Missing CLONE source"))?;
    let columns = o.detail.columns().unwrap_or_default();
    for a in catalog.assignments_on(src) {
        let detail = catalog
            .object(a.policy)
            .and_then(|p| p.detail.policy())
            .ok_or_else(|| Error::internal("Missing policy"))?;
        if crate::bind::signature_names(&detail.signature)?
            .iter()
            .any(|arg| columns.iter().any(|c| c.name.as_str() == arg))
        {
            return Err(Error::new(
                ErrorCode::PolicyViolation,
                "Selected schema conflicts with a policy argument.",
            ));
        }
    }
    for assignment in catalog.tag_assignments_on(src) {
        let Some(detail) = catalog.object(assignment.tag).and_then(|t| t.detail.tag()) else {
            continue;
        };
        for policy in detail.masking_policies.values() {
            let Some(detail) = catalog.object(*policy).and_then(|p| p.detail.policy()) else {
                continue;
            };
            if crate::bind::signature_names(&detail.signature)?
                .iter()
                .any(|arg| columns.iter().any(|c| c.name.as_str() == arg))
            {
                return Err(Error::new(
                    ErrorCode::PolicyViolation,
                    "Selected schema conflicts with a tag policy argument.",
                ));
            }
        }
    }
    Ok(())
}

/// テーブルのIcebergのnamespace（`d_<データベースID>`。仕様書 §3.3）。
pub fn physical_namespace(database: ObjectId) -> String {
    format!("d_{:032x}", database.0)
}

/// テーブルのIcebergの名前（`t_<テーブルID>`。仕様書 §3.3）。
pub fn physical_table(table: ObjectId) -> String {
    format!("t_{:032x}", table.0)
}

/// 物理的なテーブルの列。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct PhysicalColumn {
    pub name: String,
    pub logical_type: String,
    pub nullable: bool,
}

/// 公開前のテーブル。呼び出し側がIceberg側のテーブルを作ってから公開する。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct PendingTable {
    pub operation: OperationId,
    pub table: ObjectId,
    pub database: ObjectId,
    pub namespace: String,
    pub physical: String,
    pub columns: Vec<PhysicalColumn>,
    /// 利用者に返す名前。
    pub display: String,
    /// `DB.SCHEMA.NAME` の形の完全な名前（タグ・アクセス履歴の観測名に使う）。
    pub qualified: String,
    /// 列のマスキングポリシー。公開と同じ変更で割り当てる（保護のない時点を作らない）。
    pub masks: Vec<PendingMask>,
    like_source: Option<Box<LikeSource>>,
}

#[derive(Clone, PartialEq, Eq, Debug)]
struct LikeSource {
    object: ObjectId,
    name: ObjectName,
    principal: Principal,
}
impl PendingTable {
    /// Recheck the source binding and its original reader before publishing a journaled LIKE.
    pub fn check_like_source(&self, catalog: &Catalog, context: NameContext) -> Result<()> {
        if let Some(source) = &self.like_source {
            let current =
                catalog.resolve(&source.principal, ObjectKind::Table, context, &source.name)?;
            if current != source.object {
                return Err(Error::new(
                    ErrorCode::CatalogVersionChanged,
                    "The source table was replaced.",
                ));
            }
            catalog.check_privilege(&source.principal, current, Privilege::Select)?;
        }
        Ok(())
    }
}

/// `CREATE TABLE` の列のマスキングポリシー（名前は完全な名前に解決済み）。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct PendingMask {
    pub column: Ident,
    pub policy: ObjectName,
    /// `USING` の追加の列（マスクする列そのものは除く）。
    pub using: Vec<Ident>,
}

/// Iceberg側に送る列の変更（列の名前は物理的な名前。カタログの識別子と同じ）。
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum PhysicalColumnChange {
    Add(PhysicalColumn),
    Drop(Vec<String>),
    Rename {
        from: String,
        to: String,
    },
    SetType {
        column: String,
        logical_type: String,
    },
    DropNotNull(String),
    SetNotNull(String),
}

/// 公開前の Stream。呼び出し側が元表の確定済みの版を確かめてから公開する。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct PendingStream {
    pub operation: OperationId,
    pub stream: ObjectId,
    pub source: ObjectId,
    /// 元表の物理的な名前空間と名前。
    pub namespace: String,
    pub table: String,
    /// 利用者に返す名前。
    pub display: String,
    pub append_only: bool,
}

/// 公開前の列の変更。呼び出し側がIcebergにコミットしてから公開する（仕様書 §4.3の13）。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct PendingColumns {
    pub operation: OperationId,
    pub table: ObjectId,
    pub namespace: String,
    pub physical: String,
    /// Iceberg側に期待する現在のschema ID（公開済みのもの。記録のない古いテーブルでは `None`）。
    pub expected_schema: Option<i32>,
    pub change: PhysicalColumnChange,
}

/// 文の結果。
#[derive(Clone, PartialEq, Debug)]
pub enum Outcome {
    Done(ResultSet),
    CreateTable(PendingTable),
    CreateStream(PendingStream),
    AlterColumns(PendingColumns),
    /// `EXECUTE TASK` が作った実行（呼び出し側が所有ロールで実行する）。
    ExecuteTask {
        rows: ResultSet,
        runs: Vec<OperationId>,
    },
}

/// 制御プレーンの文の実行。カタログとセッションは呼び出し側が持ち、時刻とIDは外から渡す。
pub struct Control<'a> {
    pub catalog: &'a mut Catalog,
    pub session: &'a mut Session,
    pub now: Timestamp,
    pub ids: &'a mut dyn IdAllocator,
}

/// パラメータの名前。仕様書 §5.3にない名前は `INVALID_PARAMETER_VALUE`。
fn param(name: &str) -> Result<Param> {
    Param::from_name(name).ok_or_else(|| {
        Error::new(
            ErrorCode::InvalidParameterValue,
            format!("Invalid parameter '{name}'."),
        )
    })
}

/// 登録待ちのID（32桁の16進数。ログインの応答と `SHOW REGISTRATIONS` の `id`）。形が違うIDは、ない場合と同じエラー。
fn registration_id(s: &str) -> Result<RegistrationId> {
    let missing = || {
        Error::new(
            ErrorCode::ObjectNotFound,
            "Registration does not exist or has expired.",
        )
    };
    if s.len() != 32 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(missing());
    }
    u128::from_str_radix(s, 16)
        .map(RegistrationId)
        .map_err(|_| missing())
}

fn param_value(v: &ParamLiteral) -> ParamValue {
    match v {
        ParamLiteral::Str(s) => ParamValue::Str(s.clone()),
        ParamLiteral::Int(n) => ParamValue::Int(*n),
        ParamLiteral::Bool(b) => ParamValue::Bool(*b),
    }
}

/// `SET`／`UNSET` を、パラメータごとの変更（`None` は `UNSET`）にする。
fn param_changes(change: &ParamChange) -> Result<Vec<(Param, Option<ParamValue>)>> {
    match change {
        ParamChange::Set(items) => items
            .iter()
            .map(|(n, v)| Ok((param(n)?, Some(param_value(v)))))
            .collect(),
        ParamChange::Unset(names) => names.iter().map(|n| Ok((param(n)?, None))).collect(),
    }
}

/// 作成の属性から、利用者の属性と、パラメータ・コメントを作る（外部IDを与えなければ空のまま）。
fn new_user(name: &Ident, settings: &[UserSetting]) -> Result<(UserDetail, UserExtras)> {
    let mut detail = UserDetail::new(name.as_str(), ExternalId::new("", ""));
    let mut extra = UserExtras::default();
    for change in user_changes(&UserChange::Set(settings.to_vec()), name.as_str())? {
        match change {
            CoreUserChange::LoginName(v) => detail.login_name = v,
            CoreUserChange::DisplayName(v) => detail.display_name = v,
            CoreUserChange::Email(v) => detail.email = v,
            CoreUserChange::Disabled(v) => detail.disabled = v,
            CoreUserChange::ExternalId(v) => detail.external_id = v,
            CoreUserChange::DefaultRole(v) => detail.default_role = v,
            CoreUserChange::DefaultSecondaryRoles(v) => detail.default_secondary_roles = v,
            CoreUserChange::DefaultWarehouse(v) => detail.default_warehouse = v,
            CoreUserChange::DefaultNamespace(v) => detail.default_namespace = v,
            CoreUserChange::Comment(v) => extra.comment = v,
            CoreUserChange::Param(p, Some(v)) => {
                extra.params.insert(p, v);
            }
            CoreUserChange::Param(_, None) => {
                return Err(Error::internal("unexpected user setting"));
            }
        }
    }
    Ok((detail, extra))
}

/// `ALTER USER` の変更を、コアの変更にする。`UNSET DEFAULT_SECONDARY_ROLES` は既定値（`('ALL')`）に、
/// `UNSET LOGIN_NAME` は利用者の名前に、`UNSET DISABLED` は `FALSE` に戻す。
fn user_changes(change: &UserChange, user: &str) -> Result<Vec<CoreUserChange>> {
    match change {
        UserChange::Set(items) => items
            .iter()
            .map(|item| {
                Ok(match item {
                    UserSetting::LoginName(v) => CoreUserChange::LoginName(v.clone()),
                    UserSetting::DisplayName(v) => CoreUserChange::DisplayName(Some(v.clone())),
                    UserSetting::Email(v) => CoreUserChange::Email(Some(v.clone())),
                    UserSetting::Comment(v) => CoreUserChange::Comment(Some(v.clone())),
                    UserSetting::Disabled(v) => CoreUserChange::Disabled(*v),
                    UserSetting::ExternalId { issuer, subject } => {
                        CoreUserChange::ExternalId(ExternalId::new(issuer.clone(), subject.clone()))
                    }
                    UserSetting::DefaultRole(r) => CoreUserChange::DefaultRole(Some(ident(r)?)),
                    UserSetting::DefaultSecondaryRoles(all) => {
                        CoreUserChange::DefaultSecondaryRoles(if *all {
                            DefaultSecondaryRoles::All
                        } else {
                            DefaultSecondaryRoles::None
                        })
                    }
                    UserSetting::DefaultWarehouse(w) => {
                        CoreUserChange::DefaultWarehouse(Some(ident(w)?))
                    }
                    UserSetting::DefaultNamespace(n) => {
                        CoreUserChange::DefaultNamespace(Some(object_name(n)?))
                    }
                    UserSetting::Param(n, v) => {
                        CoreUserChange::Param(param(n)?, Some(param_value(v)))
                    }
                })
            })
            .collect(),
        UserChange::Unset(names) => names
            .iter()
            .map(|n| {
                Ok(match n.as_str() {
                    "DEFAULT_ROLE" => CoreUserChange::DefaultRole(None),
                    "DEFAULT_WAREHOUSE" => CoreUserChange::DefaultWarehouse(None),
                    "DEFAULT_NAMESPACE" => CoreUserChange::DefaultNamespace(None),
                    "DEFAULT_SECONDARY_ROLES" => {
                        CoreUserChange::DefaultSecondaryRoles(DefaultSecondaryRoles::All)
                    }
                    "LOGIN_NAME" => CoreUserChange::LoginName(user.to_string()),
                    "DISPLAY_NAME" => CoreUserChange::DisplayName(None),
                    "EMAIL" => CoreUserChange::Email(None),
                    "COMMENT" => CoreUserChange::Comment(None),
                    "DISABLED" => CoreUserChange::Disabled(false),
                    _ => CoreUserChange::Param(param(n)?, None),
                })
            })
            .collect(),
    }
}

fn ok() -> ResultSet {
    ResultSet::status("Statement executed successfully.")
}

fn unsupported(message: &str) -> Error {
    Error::new(ErrorCode::FeatureNotSupported, message.to_string())
}

fn ts(t: Timestamp) -> Value {
    Value::Int(t.0)
}

/// SQLの `LIKE`（大文字・小文字を区別しない。`%` と `_`、`\` でエスケープ）。
///
/// 動的計画法で、型紙と文字列の長さの積に比例する手間で判定する（`%` が多くても指数的にならない）。
pub fn like(pattern: &str, text: &str) -> bool {
    enum Tok {
        Any,
        One,
        Lit(char),
    }
    let mut toks = Vec::new();
    let mut chars = pattern
        .to_uppercase()
        .chars()
        .collect::<Vec<_>>()
        .into_iter();
    while let Some(c) = chars.next() {
        toks.push(match c {
            '%' => Tok::Any,
            '_' => Tok::One,
            '\\' => match chars.next() {
                Some(n) => Tok::Lit(n),
                None => Tok::Lit('\\'),
            },
            other => Tok::Lit(other),
        });
    }
    let t: Vec<char> = text.to_uppercase().chars().collect();
    // prev[j]: 型紙のここまでが文字列の先頭j文字に一致するか。
    let mut prev = vec![false; t.len() + 1];
    prev[0] = true;
    for tok in &toks {
        let mut cur = vec![false; t.len() + 1];
        match tok {
            Tok::Any => {
                let mut seen = false;
                for j in 0..=t.len() {
                    seen |= prev[j];
                    cur[j] = seen;
                }
            }
            Tok::One => {
                cur[1..].copy_from_slice(&prev[..t.len()]);
            }
            Tok::Lit(c) => {
                for j in 1..=t.len() {
                    cur[j] = prev[j - 1] && t[j - 1] == *c;
                }
            }
        }
        prev = cur;
    }
    prev[t.len()]
}

/// 文が参照する関係の名前（正規化済み）。CTEの名前は除く。
pub fn referenced_relations<V: Visit>(node: &V) -> Vec<Vec<String>> {
    struct C {
        ctes: crate::classify::CteScopes,
        out: Vec<Vec<String>>,
    }
    impl Visitor for C {
        type Break = ();
        fn pre_visit_query(&mut self, q: &Query) -> ControlFlow<()> {
            self.ctes.enter(q);
            ControlFlow::Continue(())
        }
        fn post_visit_query(&mut self, q: &Query) -> ControlFlow<()> {
            self.ctes.leave(q);
            ControlFlow::Continue(())
        }
        fn pre_visit_relation(&mut self, r: &SqlObjectName) -> ControlFlow<()> {
            if let Some(parts) = normalize_name(r)
                && !(parts.len() == 1 && self.ctes.contains(&parts[0]))
                && !self.out.contains(&parts)
            {
                self.out.push(parts);
            }
            ControlFlow::Continue(())
        }
    }
    let mut c = C {
        ctes: Default::default(),
        out: Vec::new(),
    };
    let _ = node.visit(&mut c);
    c.out
}

impl Control<'_> {
    fn principal(&self) -> Principal {
        self.catalog.principal(self.session)
    }

    fn ctx(&self) -> NameContext {
        self.session.name_context()
    }

    fn name_of(&self, id: ObjectId) -> String {
        self.catalog
            .object(id)
            .map(|o| o.name.as_str().to_string())
            .unwrap_or_default()
    }

    fn owner_name(&self, o: &Object) -> Value {
        Value::Text(self.name_of(o.owner))
    }

    /// 文を実行する。`op` はテーブルを作る文の操作ID（公開前の状態の鍵）。
    pub fn execute(&mut self, cmd: &Command, op: OperationId) -> Result<Outcome> {
        let p = self.principal();
        let ctx = self.ctx();
        let done = |r: ResultSet| Ok(Outcome::Done(r));
        if !self.check_signature(cmd, &p, ctx)? {
            return done(ok());
        }
        match cmd {
            Command::Sequence {
                mode,
                if_exists,
                name,
                start,
                increment,
                comment,
            } => {
                let target = object_name(name)?;
                if let Some(mode) = mode {
                    let first = start.unwrap_or(1);
                    let mut new = NewObject::new(
                        ObjectKind::Sequence,
                        target,
                        Detail::Sequence {
                            start: first,
                            next: Some(first),
                            increment: increment.unwrap_or(1),
                        },
                    )
                    .mode(names::create_mode(*mode));
                    new.comment = comment.clone();
                    self.create_simple(&p, ctx, new)
                } else {
                    match self.catalog.resolve(&p, ObjectKind::Sequence, ctx, &target) {
                        Ok(id) => {
                            self.catalog
                                .alter_sequence(&p, id, *increment, comment.clone())?
                        }
                        Err(e) if *if_exists && e.code == ErrorCode::ObjectNotFound => {}
                        Err(e) => return Err(e),
                    }
                    done(ok())
                }
            }
            Command::CreateFunction {
                mode,
                name,
                args,
                return_type,
                body,
                secure,
                comment,
            } => {
                let target = object_name(name)?;
                let fctx = self.object_context(ObjectKind::Function, &target)?;
                let expr = query::parse_expr(body)?;
                let owner = Principal::role(p.primary_role);
                let referenced = self.resolve_references(&owner, fctx, &expr)?;
                routine::validate(self.catalog, &owner, fctx, &target, &expr, args)?;
                for ty in args.iter().map(|(_, ty)| ty).chain([return_type]) {
                    check_type_parameters(ty)?;
                    if type_family(ty).is_none() {
                        return Err(Error::new(
                            ErrorCode::FeatureNotSupported,
                            "Unsupported SQL function type.",
                        ));
                    }
                }
                let mut new = NewObject::new(
                    ObjectKind::Function,
                    target,
                    Detail::Function {
                        args: args.clone(),
                        return_type: return_type.clone(),
                        body: body.clone(),
                        secure: *secure,
                        referenced,
                    },
                )
                .mode(names::create_mode(*mode));
                new.comment = comment.clone();
                self.create_simple(&p, ctx, new)
            }
            Command::UseRole { name } => {
                self.catalog.use_role(self.session, &ident(name)?)?;
                done(ok())
            }
            Command::UseWarehouse { name } => {
                self.catalog.use_warehouse(self.session, &ident(name)?)?;
                done(ok())
            }
            Command::UseDatabase { name } => {
                self.catalog.use_database(self.session, &ident(name)?)?;
                done(ok())
            }
            Command::UseSchema { name } => {
                self.catalog.use_schema(self.session, &object_name(name)?)?;
                done(ok())
            }
            Command::CreateRole {
                mode,
                name,
                comment,
            } => {
                let mut new = NewObject::new(
                    ObjectKind::Role,
                    ObjectName::simple(ident(name)?),
                    Detail::Role,
                )
                .mode(names::create_mode(*mode));
                new.comment = comment.clone();
                self.create_simple(&p, ctx, new)
            }
            Command::CreateWarehouse {
                mode,
                name,
                options,
            } => {
                let w = Warehouse::new(&warehouse_options(options)?)?;
                let mut new = NewObject::new(
                    ObjectKind::Warehouse,
                    ObjectName::simple(ident(name)?),
                    Detail::Warehouse(w),
                )
                .mode(names::create_mode(*mode));
                new.comment = options.comment.clone();
                let r = self.create_simple(&p, ctx, new)?;
                // Snowflakeと同じく、作ったウェアハウスをセッションの現在のウェアハウスにする。
                if let Some(id) = self
                    .catalog
                    .lookup(ObjectKind::Warehouse, None, &ident(name)?)
                    && self.catalog.is_live(id)
                {
                    let _ = self.catalog.use_warehouse(self.session, &ident(name)?);
                }
                Ok(r)
            }
            Command::CreateResourceMonitor {
                mode,
                name,
                credit_quota,
                triggers,
            } => {
                let detail = ResourceMonitorDetail {
                    credit_quota: *credit_quota,
                    triggers: triggers
                        .iter()
                        .map(|t| CoreMonitorTrigger {
                            percent: t.percent,
                            action: match t.action {
                                ResourceMonitorAction::Notify => CoreMonitorAction::Notify,
                                ResourceMonitorAction::Suspend => CoreMonitorAction::Suspend,
                                ResourceMonitorAction::SuspendImmediate => {
                                    CoreMonitorAction::SuspendImmediate
                                }
                            },
                        })
                        .collect(),
                };
                let new = NewObject::new(
                    ObjectKind::ResourceMonitor,
                    ObjectName::simple(ident(name)?),
                    Detail::ResourceMonitor(detail),
                )
                .mode(names::create_mode(*mode));
                self.create_simple(&p, ctx, new)
            }
            Command::CreateDatabase {
                mode,
                name,
                data_retention_time_in_days,
                comment,
            } => {
                let mut new = NewObject::new(
                    ObjectKind::Database,
                    ObjectName::simple(ident(name)?),
                    Detail::Database,
                )
                .mode(names::create_mode(*mode));
                new.params = retention(*data_retention_time_in_days);
                new.comment = comment.clone();
                let r = self.create_simple(&p, ctx, new)?;
                // Snowflakeと同じく、作ったデータベース（とPUBLICスキーマがあればそれ）を現在のものにする。
                let _ = self.catalog.use_database(self.session, &ident(name)?);
                Ok(r)
            }
            Command::CreateSchema {
                mode,
                name,
                managed_access,
                data_retention_time_in_days,
                comment,
            } => {
                let mut new = NewObject::new(
                    ObjectKind::Schema,
                    object_name(name)?,
                    Detail::Schema {
                        managed_access: *managed_access,
                    },
                )
                .mode(names::create_mode(*mode));
                new.params = retention(*data_retention_time_in_days);
                new.comment = comment.clone();
                let r = self.create_simple(&p, ctx, new)?;
                let _ = self.catalog.use_schema(self.session, &object_name(name)?);
                Ok(r)
            }
            Command::CreateTable {
                keys,
                mode,
                name,
                columns,
                comment,
            } => {
                if columns.iter().any(|c| c.default.is_some()) {
                    return Err(unsupported(
                        "Column defaults are not supported yet (planned for stage 1A).",
                    ));
                }
                let mut seen = BTreeSet::new();
                let mut cols = Vec::with_capacity(columns.len());
                let mut masks = Vec::new();
                for (i, c) in columns.iter().enumerate() {
                    check_type_parameters(&c.data_type)?;
                    if let Some(m) = &c.masking {
                        masks.push(self.pending_mask(&p, ctx, &c.name, m)?);
                    }
                    if !seen.insert(c.name.clone()) {
                        return Err(Error::new(
                            ErrorCode::ObjectAlreadyExists,
                            format!("Duplicate column name '{}'.", c.name),
                        ));
                    }
                    cols.push(Column {
                        field_id: u32::try_from(i + 1).unwrap_or(u32::MAX),
                        name: ident(&c.name)?,
                        logical_type: c.data_type.clone(),
                        nullable: c.nullable,
                        comment: c.comment.clone(),
                    });
                }
                let keys = table_keys(&cols, keys)?;
                self.prepare_table(&p, ctx, op, name, *mode, cols, keys, comment.clone(), masks)
            }
            Command::CreateStream {
                mode,
                name,
                source,
                append_only,
                comment,
            } => {
                let target = object_name(name)?;
                let source_name = object_name(source)?;
                let source_id = self
                    .catalog
                    .resolve(&p, ObjectKind::Table, ctx, &source_name)?;
                self.catalog
                    .check_privilege(&p, source_id, Privilege::Select)?;
                let target_ctx = self.object_context(ObjectKind::Stream, &target)?;
                if let Some(schema) = target_ctx.schema
                    && (self
                        .catalog
                        .lookup(ObjectKind::Table, Some(schema), target.name())
                        .is_some()
                        || self
                            .catalog
                            .lookup(ObjectKind::View, Some(schema), target.name())
                            .is_some())
                {
                    return Err(Error::already_exists(&target.to_sql()));
                }
                let new = {
                    let mut new = NewObject::new(
                        ObjectKind::Stream,
                        target.clone(),
                        Detail::Stream(shirokuma_core::catalog::StreamDetail {
                            source: source_id,
                            source_table_uuid: String::new(),
                            append_only: *append_only,
                            consumed: None,
                        }),
                    )
                    .mode(names::create_mode(*mode));
                    new.comment = comment.clone();
                    new
                };
                let id = self.ids.allocate();
                match self
                    .catalog
                    .prepare_create(&p, ctx, op, id, new, self.now)?
                {
                    CreateOutcome::Pending(id) => {
                        let ns = self
                            .catalog
                            .table_database(source_id)
                            .map(physical_namespace)
                            .ok_or_else(|| Error::internal("source table without database"))?;
                        Ok(Outcome::CreateStream(PendingStream {
                            operation: op,
                            stream: id,
                            source: source_id,
                            namespace: ns,
                            table: physical_table(source_id),
                            display: target.name().as_str().to_string(),
                            append_only: *append_only,
                        }))
                    }
                    CreateOutcome::Existing(_) => Ok(Outcome::Done(ResultSet::status(format!(
                        "{} already exists, statement succeeded.",
                        target.name().as_str()
                    )))),
                    other => Err(Error::internal(format!(
                        "unexpected outcome of prepare stream: {other:?}"
                    ))),
                }
            }
            Command::CreateTask {
                mode,
                name,
                warehouse,
                schedule_minutes,
                after,
                when_stream,
                body,
                comment,
            } => {
                let target = object_name(name)?;
                let target_ctx = self.object_context(ObjectKind::Task, &target)?;
                let schema = target_ctx
                    .schema
                    .ok_or_else(|| Error::internal("task target without schema"))?;
                let wh_name = match warehouse.0.as_slice() {
                    [w] => ident(w)?,
                    _ => {
                        return Err(Error::new(
                            ErrorCode::SyntaxError,
                            "WAREHOUSE must be a simple name.",
                        ));
                    }
                };
                let wh_id = self
                    .catalog
                    .lookup(ObjectKind::Warehouse, None, &wh_name)
                    .filter(|id| self.catalog.is_live(*id))
                    .ok_or_else(|| Error::not_found(&wh_name.to_sql()))?;
                self.catalog.check_privilege(&p, wh_id, Privilege::Usage)?;
                let parent = if let Some(after) = after {
                    let parent_name = object_name(after)?;
                    let parent_id =
                        self.catalog
                            .resolve(&p, ObjectKind::Task, target_ctx, &parent_name)?;
                    let parent_obj = self
                        .catalog
                        .object(parent_id)
                        .filter(|o| o.is_active() && o.kind == ObjectKind::Task)
                        .ok_or_else(|| Error::not_found(&parent_name.to_sql()))?;
                    if parent_obj.parent != Some(schema) {
                        return Err(Error::new(
                            ErrorCode::InvalidParameterValue,
                            "A child task must be in the same schema as its parent.",
                        ));
                    }
                    if parent_obj.owner != p.primary_role {
                        return Err(Error::new(
                            ErrorCode::InvalidParameterValue,
                            "A child task must have the same owner role as its parent.",
                        ));
                    }
                    let existing_target = self
                        .catalog
                        .lookup(ObjectKind::Task, Some(schema), target.name())
                        .filter(|id| self.catalog.is_live(*id));
                    if existing_target == Some(parent_id) {
                        return Err(Error::new(
                            ErrorCode::InvalidParameterValue,
                            "A task cannot depend on itself.",
                        ));
                    }
                    let mut seen = BTreeSet::new();
                    let mut cur = Some(parent_id);
                    while let Some(id) = cur {
                        if Some(id) == existing_target || !seen.insert(id) {
                            return Err(Error::new(
                                ErrorCode::InvalidParameterValue,
                                "Task dependency cycle.",
                            ));
                        }
                        cur = self.catalog.task_detail(id).and_then(|d| d.parent);
                    }
                    Some(parent_id)
                } else {
                    None
                };
                if schedule_minutes.is_some() && parent.is_some() {
                    return Err(Error::new(
                        ErrorCode::InvalidParameterValue,
                        "A task cannot have both SCHEDULE and AFTER.",
                    ));
                }
                let when_stream = if let Some(stream) = when_stream {
                    let stream_name = object_name(stream)?;
                    Some(self.catalog.resolve_existing(
                        ObjectKind::Stream,
                        target_ctx,
                        &stream_name,
                    )?)
                } else {
                    None
                };
                let mut new = NewObject::new(
                    ObjectKind::Task,
                    target,
                    Detail::Task(TaskDetail {
                        warehouse: wh_id,
                        schedule_minutes: *schedule_minutes,
                        parent,
                        when_stream,
                        body: body.clone(),
                        state: TaskState::Suspended,
                        next_run_at: None,
                    }),
                )
                .mode(names::create_mode(*mode));
                new.comment = comment.clone();
                self.create_simple(&p, ctx, new)
            }
            Command::AlterTask {
                if_exists,
                name,
                action,
            } => {
                let target = object_name(name)?;
                let resume = matches!(action, TaskAction::Resume);
                let _ = self
                    .catalog
                    .alter_task_state(&p, ctx, &target, resume, *if_exists, self.now)?;
                done(ResultSet::status(format!(
                    "Task {} {}.",
                    target.name().as_str(),
                    if resume { "resumed" } else { "suspended" }
                )))
            }
            Command::ExecuteTask { name } => {
                let target = object_name(name)?;
                let run_id = shirokuma_core::operation::derived_operation_id(
                    self.now,
                    op.0 ^ 0x6578_6563_7574_655f,
                    b"task-manual",
                );
                let id = self
                    .catalog
                    .start_manual_task(&p, ctx, &target, run_id, self.now)?;
                Ok(Outcome::ExecuteTask {
                    rows: ResultSet::status(format!("Task {} executed.", target.name().as_str())),
                    runs: vec![id],
                })
            }
            Command::CreateAiModel {
                name,
                model_name,
                purposes,
                dimension,
            } => {
                let mut parsed = Vec::with_capacity(purposes.len());
                for purpose in purposes {
                    parsed.push(
                        shirokuma_core::ai::AiPurpose::from_name(purpose).ok_or_else(|| {
                            Error::new(
                                ErrorCode::InvalidParameterValue,
                                format!("Unknown AI model purpose {purpose}."),
                            )
                        })?,
                    );
                }
                let detail =
                    shirokuma_core::ai::AiModelDetail::new(model_name.clone(), parsed, *dimension)?;
                let new = NewObject::new(
                    ObjectKind::AiModel,
                    object_name(name)?,
                    Detail::AiModel(detail),
                );
                self.create_simple(&p, ctx, new)
            }
            Command::CreateMlModel { .. } | Command::AlterMlModel { .. } => Err(Error::new(
                ErrorCode::FeatureNotSupported,
                "ML model training requires the ML execution path.",
            )),
            Command::CreateStorageIntegration {
                mode,
                name,
                provider,
                enabled,
                allowed_locations,
                comment,
            } => {
                let target = ObjectName::simple(ident(name)?);
                let detail = StorageIntegrationDetail {
                    provider: provider.clone(),
                    enabled: *enabled,
                    allowed_locations: allowed_locations.clone(),
                };
                for location in allowed_locations {
                    crate::stage::parse_s3_location(location).map_err(|_| {
                        Error::new(
                            ErrorCode::InvalidParameterValue,
                            "Invalid STORAGE_ALLOWED_LOCATIONS entry.",
                        )
                    })?;
                }
                let mut new = NewObject::new(
                    ObjectKind::StorageIntegration,
                    target,
                    Detail::StorageIntegration(detail),
                )
                .mode(names::create_mode(*mode));
                new.comment = comment.clone();
                self.create_simple(&p, ctx, new)
            }
            Command::AlterStorageIntegration {
                if_exists,
                name,
                enabled,
                comment,
                allowed_locations,
            } => {
                let target = ident(name)?;
                if let Some(locations) = allowed_locations {
                    if locations.is_empty() {
                        return Err(Error::new(
                            ErrorCode::InvalidParameterValue,
                            "STORAGE_ALLOWED_LOCATIONS cannot be empty.",
                        ));
                    }
                    for location in locations {
                        crate::stage::parse_s3_location(location).map_err(|_| {
                            Error::new(
                                ErrorCode::InvalidParameterValue,
                                "Invalid STORAGE_ALLOWED_LOCATIONS entry.",
                            )
                        })?;
                    }
                }
                match self.catalog.alter_storage_integration(
                    &p,
                    &target,
                    *enabled,
                    comment.clone(),
                    allowed_locations.clone(),
                ) {
                    Err(e) if *if_exists && e.code == ErrorCode::ObjectNotFound => {}
                    result => result?,
                }
                done(ok())
            }
            Command::CreatePipe {
                mode,
                name,
                auto_ingest,
                body,
                comment,
            } => {
                if !*auto_ingest {
                    return Err(unsupported(
                        "Only pipes with AUTO_INGEST = TRUE are supported.",
                    ));
                }
                let target = object_name(name)?;
                let target_ctx = self.object_context(ObjectKind::Pipe, &target)?;
                let roles = self.catalog.role_set(&p)?;
                let warehouse = self
                    .session
                    .warehouse
                    .filter(|id| {
                        self.catalog.is_live(*id)
                            && self.catalog.holds(
                                roles.all(),
                                GrantTarget::Object(*id),
                                Privilege::Usage,
                            )
                    })
                    .ok_or_else(|| {
                        Error::new(
                            ErrorCode::NoCurrentWarehouse,
                            "No active warehouse selected in the current session. Select an active warehouse with the 'use warehouse' command.",
                        )
                    })?;
                let analysis = crate::parse(body)?;
                let Statement::Command(Command::CopyInto { spec }) = &analysis.statement else {
                    return Err(unsupported(
                        "A pipe body must be a single COPY INTO statement.",
                    ));
                };
                if spec.stage_kind != shirokuma_contracts::command::StageKind::Named {
                    return Err(unsupported("A pipe must read from a named stage."));
                }
                if spec.force {
                    return Err(unsupported("FORCE is not allowed in a pipe definition."));
                }
                let mut pipe_session = self.session.clone();
                pipe_session.database = target_ctx.database;
                pipe_session.schema = target_ctx.schema;
                let stage = crate::stage::resolve_stage(
                    self.catalog,
                    &pipe_session,
                    spec.stage_kind,
                    &spec.stage,
                    &spec.path,
                    crate::stage::StagePrivilege::Read,
                )?;
                let table = self.catalog.resolve(
                    &p,
                    ObjectKind::Table,
                    target_ctx,
                    &object_name(&spec.target)?,
                )?;
                self.catalog.check_privilege(&p, table, Privilege::Insert)?;
                let format = crate::stage::resolve_stage_format(
                    self.catalog,
                    &pipe_session,
                    &stage,
                    spec.format.as_ref(),
                    Some(&spec.options),
                )?;
                let mut new = NewObject::new(
                    ObjectKind::Pipe,
                    target,
                    Detail::Pipe(PipeDetail {
                        warehouse,
                        table,
                        stage: stage.id,
                        format: format.format,
                        body: body.clone(),
                        paused: false,
                        next_check_at: Some(self.now),
                    }),
                )
                .mode(names::create_mode(*mode));
                new.comment = comment.clone();
                self.create_simple(&p, ctx, new)
            }
            Command::AlterPipe {
                if_exists,
                name,
                paused,
            } => {
                let target = object_name(name)?;
                self.catalog
                    .alter_pipe_paused(&p, ctx, &target, *paused, *if_exists, self.now)?;
                done(ResultSet::status(format!(
                    "Pipe {} {}.",
                    target.name().as_str(),
                    if *paused { "paused" } else { "resumed" }
                )))
            }
            Command::CreateTableLike { mode, name, source } => {
                // 列の定義（名前・型・NULLの可否・コメント）だけを写す。データとポリシーは写さない。
                let source = object_name(source)?;
                let src = self.catalog.resolve(&p, ObjectKind::Table, ctx, &source)?;
                self.catalog.check_privilege(&p, src, Privilege::Select)?;
                let cols = self
                    .catalog
                    .object(src)
                    .and_then(|o| o.detail.columns())
                    .ok_or_else(|| Error::internal("table without columns"))?
                    .iter()
                    .enumerate()
                    .map(|(i, c)| Column {
                        field_id: u32::try_from(i + 1).unwrap_or(u32::MAX),
                        ..c.clone()
                    })
                    .collect();
                let mut outcome = self.prepare_table(
                    &p,
                    ctx,
                    op,
                    name,
                    *mode,
                    cols,
                    Vec::new(),
                    None,
                    Vec::new(),
                )?;
                if let Outcome::CreateTable(pending) = &mut outcome {
                    pending.like_source = Some(Box::new(LikeSource {
                        object: src,
                        name: source,
                        principal: p,
                    }));
                }
                Ok(outcome)
            }
            Command::Storage {
                object_type,
                name,
                mode,
                if_exists,
                settings,
            } => self.storage(*object_type, name, *mode, *if_exists, settings),
            Command::StageFiles { .. } => Err(Error::internal(
                "Stage access requires the storage adapter.",
            )),
            Command::CreateView {
                mode,
                secure,
                name,
                columns,
                column_comments,
                query: text,
                comment,
            } => {
                let target = object_name(name)?;
                let vctx = self.object_context(ObjectKind::View, &target)?;
                let stmt = query::parse_statement(text)?;
                let referenced = self.resolve_references(&p, vctx, &stmt)?;
                // 置き換える前のビューに（ほかのビューを通してでも）依存する定義は、公開すると
                // 自分自身を参照して読めなくなるので拒否する。
                if let Some(schema) = vctx.schema
                    && let Some(existing) =
                        self.catalog
                            .lookup(ObjectKind::View, Some(schema), target.name())
                    && self.depends_on(&referenced, existing)
                {
                    return Err(Error::new(
                        ErrorCode::SyntaxError,
                        format!(
                            "SQL compilation error: view {} cannot reference itself",
                            target.to_sql()
                        ),
                    ));
                }
                let plan = crate::viewcols::plan_view(self.catalog, &p, vctx, stmt, columns)?;
                let cols = plan
                    .columns
                    .iter()
                    .enumerate()
                    .map(|(i, c)| {
                        Ok(Column {
                            field_id: u32::try_from(i + 1).unwrap_or(u32::MAX),
                            name: ident(&c.name)?,
                            logical_type: c.logical_type.clone(),
                            nullable: c.nullable,
                            comment: column_comments.get(i).cloned().flatten(),
                        })
                    })
                    .collect::<Result<Vec<_>>>()?;
                let definition = plan.definition;
                let mut new = NewObject::new(
                    ObjectKind::View,
                    target,
                    Detail::View {
                        secure: *secure,
                        definition,
                        columns: cols,
                        referenced,
                    },
                )
                .mode(names::create_mode(*mode));
                new.comment = comment.clone();
                self.create_simple(&p, ctx, new)
            }
            Command::CreatePolicy {
                policy_type,
                mode,
                name,
                args,
                return_type,
                body,
                comment,
            } => {
                let kind = object_kind(policy_type.object_type());
                let target = object_name(name)?;
                check_type_parameters(return_type)?;
                for arg in args {
                    check_type_parameters(&arg.data_type)?;
                }
                let pctx = self.object_context(kind, &target)?;
                let expr = query::parse_expr(body)?;
                let referenced_tables = self.resolve_policy_tables(&p, pctx, &expr)?;
                let signature = args
                    .iter()
                    .map(|a| {
                        Ok(format!(
                            "{} {}",
                            Ident::quoted(&a.name, false)?.to_sql(),
                            a.data_type
                        ))
                    })
                    .collect::<Result<Vec<_>>>()?
                    .join(", ");
                let detail = PolicyDetail {
                    signature,
                    return_type: return_type.clone(),
                    body: body.clone(),
                    referenced_tables,
                };
                let detail = match policy_type {
                    PolicyType::Masking => Detail::MaskingPolicy(detail),
                    PolicyType::RowAccess => Detail::RowAccessPolicy(detail),
                };
                let mut new = NewObject::new(kind, target, detail).mode(names::create_mode(*mode));
                new.comment = comment.clone();
                self.create_simple(&p, ctx, new)
            }
            Command::CreateTag {
                mode,
                name,
                comment,
            } => {
                let target = object_name(name)?;
                let mut new =
                    NewObject::new(ObjectKind::Tag, target, Detail::Tag(TagDetail::default()))
                        .mode(names::create_mode(*mode));
                new.comment = comment.clone();
                self.create_simple(&p, ctx, new)
            }
            Command::AlterTagMasking {
                if_exists,
                name,
                set,
                policy,
            } => {
                let target = object_name(name)?;
                // IF EXISTS はタグ自体が見つからない場合だけ成功にする。参照先のポリシー不在は
                // 握りつぶさない（仕様書 §9.10.1）。
                let Some(_) = self
                    .catalog
                    .tag_masking_target(&p, ctx, &target, *if_exists)?
                else {
                    return done(ResultSet::status(format!(
                        "{} does not exist, statement succeeded.",
                        target.name().as_str()
                    )));
                };
                if *set {
                    let policy_name = object_name(policy.as_ref().ok_or_else(|| {
                        Error::new(
                            ErrorCode::SyntaxError,
                            "SET MASKING POLICY needs a policy name.",
                        )
                    })?)?;
                    let id = self.catalog.resolve_policy_for(
                        &p,
                        ObjectKind::MaskingPolicy,
                        ctx,
                        &policy_name,
                    )?;
                    let detail = self
                        .catalog
                        .object(id)
                        .and_then(|o| o.detail.policy())
                        .ok_or_else(|| Error::internal("masking policy without detail"))?;
                    let args = crate::bind::signature_names(&detail.signature)?;
                    let types = signature_types(&detail.signature);
                    if args.len() != 1 || types.len() != 1 {
                        return Err(Error::new(
                            ErrorCode::InvalidParameterValue,
                            "A tag masking policy must take exactly one argument.",
                        ));
                    }
                    let arg_key = tag_type_family(&types[0]);
                    let ret_key = tag_type_family(&detail.return_type);
                    if arg_key.is_none() || arg_key != ret_key {
                        return Err(Error::new(
                            ErrorCode::InvalidParameterValue,
                            "A tag masking policy must have matching argument and return types.",
                        ));
                    }
                    self.catalog.set_tag_masking_policy(
                        &p,
                        ctx,
                        &target,
                        &policy_name,
                        arg_key.unwrap_or_default().to_string(),
                    )?;
                    done(ok())
                } else {
                    let policy_name = policy.as_ref().map(object_name).transpose()?;
                    self.catalog.unset_tag_masking_policy(
                        &p,
                        ctx,
                        &target,
                        policy_name.as_ref(),
                    )?;
                    done(ok())
                }
            }
            Command::SetTag {
                table,
                column,
                tags,
            } => {
                let table_name = object_name(table)?;
                let column = column.as_deref().map(ident).transpose()?;
                let entries = tags
                    .iter()
                    .map(|t| Ok((object_name(&t.name)?, t.value.clone())))
                    .collect::<Result<Vec<_>>>()?;
                self.catalog
                    .set_tags(&p, ctx, &table_name, column.as_ref(), &entries)?;
                done(ok())
            }
            Command::UnsetTag {
                table,
                column,
                tags,
            } => {
                let table_name = object_name(table)?;
                let column = column.as_deref().map(ident).transpose()?;
                let tags = tags.iter().map(object_name).collect::<Result<Vec<_>>>()?;
                self.catalog
                    .unset_tags(&p, ctx, &table_name, column.as_ref(), &tags)?;
                done(ok())
            }
            Command::AlterPolicyComment {
                policy_type,
                if_exists,
                name,
                comment,
            } => {
                let kind = object_kind(policy_type.object_type());
                let target = object_name(name)?;
                if self.catalog.set_policy_comment(
                    &p,
                    ctx,
                    kind,
                    &target,
                    comment.clone(),
                    *if_exists,
                )? {
                    done(ok())
                } else {
                    done(ResultSet::status(format!(
                        "{} does not exist, statement succeeded.",
                        target.name().as_str()
                    )))
                }
            }
            Command::AlterPolicyBody {
                policy_type,
                if_exists,
                name,
                body,
            } => {
                let kind = object_kind(policy_type.object_type());
                let target = object_name(name)?;
                let id = match self.catalog.resolve(&p, kind, ctx, &target) {
                    Ok(id) => id,
                    Err(e) if *if_exists && e.code == ErrorCode::ObjectNotFound => {
                        return done(ResultSet::status(format!(
                            "{} does not exist, statement succeeded.",
                            target.name().as_str()
                        )));
                    }
                    Err(e) => return Err(e),
                };
                let pctx = self.context_of(id);
                let expr = query::parse_expr(body)?;
                let referenced = self.resolve_policy_tables(&p, pctx, &expr)?;
                self.catalog
                    .set_policy_body(&p, ctx, kind, &target, body.clone(), referenced)?;
                done(ok())
            }
            Command::AlterColumnMasking {
                table,
                column,
                policy,
                using,
                force,
            } => {
                let table = object_name(table)?;
                let column = ident(column)?;
                match policy {
                    Some(policy) => {
                        // `USING` の先頭はマスクする列そのもの（Snowflakeと同じ）。コアには追加の列だけを渡す。
                        let extra = match using.split_first() {
                            None => &[][..],
                            Some((first, rest)) if ident(first)? == column => rest,
                            Some(_) => {
                                return Err(Error::new(
                                    ErrorCode::InvalidParameterValue,
                                    "The first column in USING must be the masked column.",
                                ));
                            }
                        };
                        let using = extra.iter().map(|u| ident(u)).collect::<Result<Vec<_>>>()?;
                        let policy = object_name(policy)?;
                        // 割り当ては作業用の複製で行い、コアの認可（ポリシーが見えるか、`APPLY` があるか）を
                        // 通った後で引数を確かめる。見えないポリシーの引数の数を明かさない。
                        let mut work = self.catalog.clone();
                        if *force && self.has_masking_policy(&p, ctx, &table, &column)? {
                            // `FORCE`: 解除と割り当てを同じ複製で行い、両方が成功したときだけ反映する
                            // （保護のない時点を作らない）。
                            work.unset_masking_policy(&p, ctx, &table, &column)?;
                        }
                        work.set_masking_policy(&p, ctx, &table, &column, &policy, &using)?;
                        self.check_policy_args(
                            &p,
                            ctx,
                            ObjectKind::MaskingPolicy,
                            &policy,
                            &std::iter::once(column.clone())
                                .chain(using.iter().cloned())
                                .collect::<Vec<_>>(),
                            (ObjectKind::Table, &table),
                        )?;
                        *self.catalog = work;
                    }
                    None => self
                        .catalog
                        .unset_masking_policy(&p, ctx, &table, &column)?,
                }
                done(ok())
            }
            Command::AlterRowAccess {
                action,
                object_type,
                target,
                policy,
                columns,
            } => {
                let kind = object_kind(*object_type);
                let target = object_name(target)?;
                let policy = object_name(policy)?;
                match action {
                    AddOrDrop::Add => {
                        let cols = columns
                            .iter()
                            .map(|c| ident(c))
                            .collect::<Result<Vec<_>>>()?;
                        // 認可を通った後で引数を確かめる（上と同じ）。
                        let mut work = self.catalog.clone();
                        work.add_row_access_policy(&p, ctx, kind, &target, &policy, &cols)?;
                        self.check_policy_args(
                            &p,
                            ctx,
                            ObjectKind::RowAccessPolicy,
                            &policy,
                            &cols,
                            (kind, &target),
                        )?;
                        *self.catalog = work;
                    }
                    AddOrDrop::Drop => self
                        .catalog
                        .drop_row_access_policy(&p, ctx, kind, &target, &policy)?,
                }
                done(ok())
            }
            Command::Drop {
                signature: _,
                object_type,
                if_exists,
                name,
            } => {
                let outcome = if *object_type == ObjectType::Role {
                    let role = match name.0.as_slice() {
                        [r] => ident(r)?,
                        _ => return Err(Error::new(ErrorCode::SyntaxError, "invalid role name")),
                    };
                    self.catalog.drop_role(&p, &role, *if_exists)?
                } else {
                    if *object_type == ObjectType::User && name.0.len() != 1 {
                        return Err(Error::new(ErrorCode::SyntaxError, "invalid user name"));
                    }
                    self.catalog.drop(
                        &p,
                        ctx,
                        object_kind(*object_type),
                        &object_name(name)?,
                        *if_exists,
                        self.now,
                    )?
                };
                // 削除したものを現在の文脈から外す。
                if let DropOutcome::Dropped(id) | DropOutcome::Removed(id) = outcome {
                    if self.session.database == Some(id) {
                        self.session.database = None;
                        self.session.schema = None;
                    }
                    if self.session.schema == Some(id) {
                        self.session.schema = None;
                    }
                    if self.session.warehouse == Some(id) {
                        self.session.warehouse = None;
                    }
                }
                done(match outcome {
                    DropOutcome::NotFound => ResultSet::status(format!(
                        "Drop statement executed successfully ({} already dropped).",
                        name.last()
                    )),
                    _ => ResultSet::status(format!("{} successfully dropped.", name.last())),
                })
            }
            Command::GrantRole { role, to } => {
                self.catalog
                    .grant_role(&p, &ident(role)?, &names::grantee(to)?)?;
                done(ok())
            }
            Command::RevokeRole { role, from } => {
                self.catalog
                    .revoke_role(&p, &ident(role)?, &names::grantee(from)?)?;
                done(ok())
            }
            Command::Grant {
                privileges,
                on,
                to,
                with_grant_option,
            } => {
                let privs = names::privileges(privileges)?;
                let to = ident(to)?;
                match on {
                    GrantOn::Account | GrantOn::Object { .. } => self.catalog.grant(
                        &p,
                        ctx,
                        &privs,
                        &target_name(on)?,
                        &to,
                        *with_grant_option,
                    )?,
                    GrantOn::All {
                        object_type,
                        container,
                    } => self.catalog.grant_on_all(
                        &p,
                        ctx,
                        &privs,
                        object_kind(*object_type),
                        &names::future_scope(container)?,
                        &to,
                        *with_grant_option,
                    )?,
                    GrantOn::Future {
                        object_type,
                        container,
                    } => self.catalog.grant_future(
                        &p,
                        ctx,
                        &privs,
                        object_kind(*object_type),
                        &names::future_scope(container)?,
                        &to,
                        *with_grant_option,
                    )?,
                }
                done(ok())
            }
            Command::Revoke {
                grant_option_for,
                privileges,
                on,
                from,
                cascade,
            } => {
                let privs = names::privileges(privileges)?;
                let from = ident(from)?;
                match on {
                    GrantOn::Account | GrantOn::Object { .. } => self.catalog.revoke(
                        &p,
                        ctx,
                        &privs,
                        &target_name(on)?,
                        &from,
                        *grant_option_for,
                        *cascade,
                    )?,
                    GrantOn::Future {
                        object_type,
                        container,
                    } => {
                        if *grant_option_for {
                            return Err(unsupported(
                                "REVOKE GRANT OPTION FOR ... ON FUTURE is not supported.",
                            ));
                        }
                        self.catalog.revoke_future(
                            &p,
                            ctx,
                            &privs,
                            object_kind(*object_type),
                            &names::future_scope(container)?,
                            &from,
                        )?
                    }
                    GrantOn::All {
                        object_type,
                        container,
                    } => self.catalog.revoke_on_all(
                        &p,
                        ctx,
                        &privs,
                        object_kind(*object_type),
                        &names::future_scope(container)?,
                        &from,
                        *grant_option_for,
                        *cascade,
                    )?,
                }
                done(ok())
            }
            Command::GrantOwnership {
                on,
                to,
                current_grants,
            } => {
                let to = ident(to)?;
                let current = current_grants.map(|c| match c {
                    shirokuma_contracts::command::CurrentGrants::Copy => {
                        shirokuma_core::catalog::CurrentGrants::Copy
                    }
                    shirokuma_contracts::command::CurrentGrants::Revoke => {
                        shirokuma_core::catalog::CurrentGrants::Revoke
                    }
                });
                match on {
                    GrantOn::Object {
                        object_type, name, ..
                    } => self.catalog.grant_ownership(
                        &p,
                        ctx,
                        object_kind(*object_type),
                        &object_name(name)?,
                        &to,
                        current,
                    )?,
                    GrantOn::All {
                        object_type,
                        container,
                    } => self.catalog.grant_ownership_on_all(
                        &p,
                        ctx,
                        object_kind(*object_type),
                        &names::future_scope(container)?,
                        &to,
                        current,
                    )?,
                    _ => {
                        return Err(Error::new(
                            ErrorCode::SyntaxError,
                            "OWNERSHIP can be granted on an object or ON ALL ... IN",
                        ));
                    }
                }
                done(ok())
            }
            Command::UseSecondaryRoles { roles } => {
                let spec = match roles {
                    SecondaryRoles::All => SecondaryRolesSpec::All,
                    SecondaryRoles::None => SecondaryRolesSpec::None,
                    SecondaryRoles::Roles(names) => SecondaryRolesSpec::Names(
                        names.iter().map(|n| ident(n)).collect::<Result<_>>()?,
                    ),
                };
                self.catalog.use_secondary_roles(self.session, &spec)?;
                done(ok())
            }
            Command::AlterSession { change } => {
                self.catalog
                    .alter_session_all(self.session, param_changes(change)?)?;
                done(ok())
            }
            Command::AlterAccount { change } => {
                self.catalog
                    .set_account_params(&p, param_changes(change)?)?;
                done(ok())
            }
            Command::AlterUser {
                if_exists,
                name,
                change,
            } => {
                let user = ident(name)?;
                let changes = user_changes(change, user.as_str())?;
                match self.catalog.alter_user_all(&p, &user, changes) {
                    Err(e) if *if_exists && e.code == ErrorCode::ObjectNotFound => done(ok()),
                    r => {
                        r?;
                        done(ok())
                    }
                }
            }
            Command::CreateUserFromRegistration {
                name,
                settings,
                registration,
            } => {
                let reg = registration_id(registration)?;
                let display = ident(name)?;
                let (detail, extra) = new_user(&display, settings)?;
                let id = self.ids.allocate();
                self.catalog.create_user_from_registration(
                    &p,
                    id,
                    reg,
                    display.clone(),
                    detail,
                    extra,
                    self.now,
                )?;
                done(ResultSet::status(format!(
                    "User {} successfully created.",
                    display.as_str()
                )))
            }
            Command::CreateUser {
                mode,
                name,
                settings,
            } => {
                let display = ident(name)?;
                let (detail, extra) = new_user(&display, settings)?;
                if detail.external_id.issuer.is_empty() {
                    return Err(Error::new(
                        ErrorCode::InvalidParameterValue,
                        "CREATE USER needs EXTERNAL_ID.",
                    ));
                }
                let mut new = NewObject::new(
                    ObjectKind::User,
                    ObjectName::simple(display),
                    Detail::User(detail),
                )
                .mode(names::create_mode(*mode));
                new.params = extra.params;
                new.comment = extra.comment;
                self.create_simple(&p, ctx, new)
            }
            Command::AlterWarehouse {
                if_exists,
                name,
                change,
            } => {
                if let WarehouseChange::SetResourceMonitor { name: monitor } = change {
                    let warehouse = ident(name)?;
                    if *if_exists {
                        // IF EXISTS はウェアハウスの有無だけに掛ける。参照先の Monitor がなければエラーにする。
                        match self.catalog.resolve(
                            &p,
                            ObjectKind::Warehouse,
                            ctx,
                            &ObjectName::simple(warehouse.clone()),
                        ) {
                            Err(e) if e.code == ErrorCode::ObjectNotFound => return done(ok()),
                            Err(e) => return Err(e),
                            Ok(_) => {}
                        }
                    }
                    let result = self.catalog.assign_resource_monitor(
                        &p,
                        &warehouse,
                        Some(&ident(monitor)?),
                    );
                    result?;
                    return done(ok());
                }
                if matches!(change, WarehouseChange::UnsetResourceMonitor) {
                    let warehouse = ident(name)?;
                    if *if_exists {
                        match self.catalog.resolve(
                            &p,
                            ObjectKind::Warehouse,
                            ctx,
                            &ObjectName::simple(warehouse.clone()),
                        ) {
                            Err(e) if e.code == ErrorCode::ObjectNotFound => return done(ok()),
                            Err(e) => return Err(e),
                            Ok(_) => {}
                        }
                    }
                    self.catalog.assign_resource_monitor(&p, &warehouse, None)?;
                    return done(ok());
                }
                // 起動・停止（仕様書 §6.3）。カタログの状態を変え、実体の起動・停止はウェアハウスのDOが合わせる。
                let state_event = match change {
                    WarehouseChange::Suspend => Some((WarehouseEvent::Suspend, false)),
                    WarehouseChange::Resume { if_suspended } => {
                        Some((WarehouseEvent::Resume, *if_suspended))
                    }
                    _ => None,
                };
                if matches!(change, WarehouseChange::AbortAllQueries) {
                    // 中断はウェアハウスのDO（門）とエンジンが行う。ここでは OPERATE を確かめるだけ。
                    return match self.catalog.authorize_warehouse(
                        &p,
                        &ident(name)?,
                        Privilege::Operate,
                    ) {
                        Err(e) if *if_exists && e.code == ErrorCode::ObjectNotFound => done(ok()),
                        r => {
                            r?;
                            done(ok())
                        }
                    };
                }
                if let Some((event, if_suspended)) = state_event {
                    return match self.catalog.alter_warehouse_state(
                        &p,
                        &ident(name)?,
                        event,
                        if_suspended,
                    ) {
                        Err(e) if *if_exists && e.code == ErrorCode::ObjectNotFound => done(ok()),
                        r => {
                            r?;
                            done(ok())
                        }
                    };
                }
                let changes = warehouse_changes(change)?;
                match self.catalog.alter_warehouse(&p, &ident(name)?, changes) {
                    Err(e) if *if_exists && e.code == ErrorCode::ObjectNotFound => done(ok()),
                    r => {
                        r?;
                        done(ok())
                    }
                }
            }
            Command::AlterColumns { table, change } => {
                let table_name = object_name(table)?;
                // 何も変えない場合（IF [NOT] EXISTS）でも OWNERSHIP を要る（認可を変更の有無に依らせない）。
                let skip = |c: &Self| {
                    let id = c.catalog.resolve(&p, ObjectKind::Table, ctx, &table_name)?;
                    c.catalog.check_privilege(&p, id, Privilege::Ownership)?;
                    done(ok())
                };
                let change = match change {
                    ColumnAlteration::Add {
                        keys,
                        if_not_exists,
                        column,
                    } => {
                        if column.default.is_some() {
                            return Err(unsupported(
                                "Column defaults are not supported yet (planned for stage 1A).",
                            ));
                        }
                        if !column.nullable {
                            return Err(unsupported(
                                "Adding a NOT NULL column is not supported yet (existing rows have no value).",
                            ));
                        }
                        if column.masking.is_some() {
                            return Err(unsupported(
                                "Masking policies in ADD COLUMN are not supported yet (use ALTER TABLE ... MODIFY COLUMN ... SET MASKING POLICY).",
                            ));
                        }
                        check_type_parameters(&column.data_type)?;
                        let name = ident(&column.name)?;
                        if *if_not_exists && self.column_of(&p, ctx, &table_name, &name)?.is_some()
                        {
                            return skip(self);
                        }
                        ColumnChange::Add {
                            keys: keys.iter().map(key_definition).collect::<Result<_>>()?,
                            name,
                            logical_type: column.data_type.clone(),
                            comment: column.comment.clone(),
                        }
                    }
                    ColumnAlteration::Drop { if_exists, columns } => {
                        let mut names = Vec::with_capacity(columns.len());
                        for c in columns {
                            let n = ident(c)?;
                            if *if_exists && self.column_of(&p, ctx, &table_name, &n)?.is_none() {
                                continue;
                            }
                            names.push(n);
                        }
                        if names.is_empty() {
                            return skip(self);
                        }
                        ColumnChange::Drop(names)
                    }
                    ColumnAlteration::Rename { from, to } => ColumnChange::Rename {
                        from: ident(from)?,
                        to: ident(to)?,
                    },
                    ColumnAlteration::SetType { column, data_type } => {
                        check_type_parameters(data_type)?;
                        let column = ident(column)?;
                        if let Some(current) = self.column_of(&p, ctx, &table_name, &column)? {
                            check_widening(&current.logical_type, data_type)?;
                        }
                        ColumnChange::SetType {
                            column,
                            logical_type: data_type.clone(),
                        }
                    }
                    ColumnAlteration::DropNotNull(column) => {
                        ColumnChange::DropNotNull(ident(column)?)
                    }
                    ColumnAlteration::SetNotNull(column) => {
                        ColumnChange::SetNotNull(ident(column)?)
                    }
                };
                let prepared =
                    self.catalog
                        .prepare_column_change(&p, ctx, op, &table_name, change)?;
                let new_name = match &prepared.change {
                    ColumnChange::Add { name, .. } | ColumnChange::Rename { to: name, .. } => {
                        Some(name.clone())
                    }
                    _ => None,
                };
                if let Some(name) = new_name
                    && let Err(e) = self.check_policy_arg_collision(prepared.table, &name)
                {
                    self.catalog.abandon_column_change(op, None)?;
                    return Err(e);
                }
                let database = self
                    .catalog
                    .object(prepared.table)
                    .and_then(|t| t.parent)
                    .and_then(|s| self.catalog.object(s))
                    .and_then(|s| s.parent)
                    .ok_or_else(|| Error::internal("table without a database"))?;
                let physical_change = match prepared.change {
                    ColumnChange::Add {
                        name, logical_type, ..
                    } => PhysicalColumnChange::Add(PhysicalColumn {
                        name: name.as_str().to_string(),
                        logical_type,
                        nullable: true,
                    }),
                    ColumnChange::Drop(names) => PhysicalColumnChange::Drop(
                        names.iter().map(|n| n.as_str().to_string()).collect(),
                    ),
                    ColumnChange::Rename { from, to } => PhysicalColumnChange::Rename {
                        from: from.as_str().to_string(),
                        to: to.as_str().to_string(),
                    },
                    ColumnChange::SetType {
                        column,
                        logical_type,
                    } => PhysicalColumnChange::SetType {
                        column: column.as_str().to_string(),
                        logical_type,
                    },
                    ColumnChange::DropNotNull(c) => {
                        PhysicalColumnChange::DropNotNull(c.as_str().to_string())
                    }
                    ColumnChange::SetNotNull(c) => {
                        PhysicalColumnChange::SetNotNull(c.as_str().to_string())
                    }
                };
                Ok(Outcome::AlterColumns(PendingColumns {
                    operation: op,
                    table: prepared.table,
                    namespace: physical_namespace(
                        self.catalog
                            .table_database(prepared.table)
                            .unwrap_or(database),
                    ),
                    physical: physical_table(prepared.table),
                    expected_schema: prepared.expected_schema,
                    change: physical_change,
                }))
            }
            Command::AlterRelation {
                object_type,
                if_exists,
                name,
                change,
            } => {
                let change = match change {
                    RelationChange::RetentionDays(days) => {
                        self.catalog.set_object_param(
                            &p,
                            ctx,
                            ObjectKind::Table,
                            &object_name(name)?,
                            Param::DataRetentionTimeInDays,
                            days.map(ParamValue::Int),
                        )?;
                        return done(ok());
                    }
                    RelationChange::MaxDataExtensionDays(days) => {
                        self.catalog.set_object_param(
                            &p,
                            ctx,
                            ObjectKind::Table,
                            &object_name(name)?,
                            Param::MaxDataExtensionTimeInDays,
                            days.map(ParamValue::Int),
                        )?;
                        return done(ok());
                    }
                    RelationChange::Comment(v) => CoreRelationChange::Comment(v.clone()),
                    RelationChange::Secure(on) => CoreRelationChange::Secure(*on),
                    RelationChange::ColumnComment { column, comment } => {
                        CoreRelationChange::ColumnComment(ident(column)?, comment.clone())
                    }
                };
                let kind = object_kind(*object_type);
                match self
                    .catalog
                    .alter_relation(&p, ctx, kind, &object_name(name)?, vec![change])
                {
                    Err(e) if *if_exists && e.code == ErrorCode::ObjectNotFound => done(ok()),
                    r => {
                        r?;
                        done(ok())
                    }
                }
            }
            Command::AlterContainer {
                object_type,
                if_exists,
                name,
                change,
            } => {
                let changes = container_changes(change)?;
                let kind = object_kind(*object_type);
                match self
                    .catalog
                    .alter_container(&p, ctx, kind, &object_name(name)?, changes)
                {
                    Err(e) if *if_exists && e.code == ErrorCode::ObjectNotFound => done(ok()),
                    r => {
                        r?;
                        done(ok())
                    }
                }
            }
            Command::Clone { .. } => Err(Error::internal(
                "CLONE requires the account publication journal",
            )),
            Command::Swap {
                object_type,
                name,
                other,
            } => {
                self.catalog.swap(
                    &p,
                    ctx,
                    object_kind(*object_type),
                    &object_name(name)?,
                    &object_name(other)?,
                )?;
                done(ResultSet::status("Statement executed successfully."))
            }
            Command::Undrop { object_type, name } => {
                self.catalog.undrop(
                    &p,
                    ctx,
                    object_kind(*object_type),
                    &object_name(name)?,
                    self.now,
                )?;
                done(ResultSet::status("Statement executed successfully."))
            }
            Command::Rename {
                object_type,
                if_exists,
                name,
                new_name,
            } => {
                let kind = object_kind(*object_type);
                let old = object_name(name)?;
                let new = object_name(new_name)?;
                match self.catalog.rename(&p, ctx, kind, &old, &new, *if_exists)? {
                    None => done(ResultSet::status(format!(
                        "{} does not exist, statement succeeded.",
                        old.name().as_str()
                    ))),
                    Some(_) => done(ResultSet::status("Statement executed successfully.")),
                }
            }
            Command::ShowRegistrations => {
                let mut regs = self.catalog.show_registrations(&p, self.now)?;
                regs.sort_by_key(|r| (r.first_seen, r.id.0));
                let mut r = ResultSet::new(&[
                    ("id", ColumnType::Text),
                    ("display_name", ColumnType::Text),
                    ("issuer", ColumnType::Text),
                    ("subject", ColumnType::Text),
                    ("created_on", ColumnType::Timestamp),
                    ("expires_on", ColumnType::Timestamp),
                ]);
                for reg in regs {
                    r.push(vec![
                        Value::Text(format!("{:032x}", reg.id.0)),
                        Value::from(reg.display_name.clone()),
                        Value::Text(reg.external_id.issuer.clone()),
                        Value::Text(reg.external_id.subject.clone()),
                        Value::Int(reg.first_seen.0),
                        Value::Int(reg.expires_at().0),
                    ]);
                }
                done(r)
            }
            // 操作の台帳は Account DO が持つ（crates/sql/src/operations.rs の show_operations で答える）。
            Command::ReconcileOperation { .. } | Command::ShowOperations { .. } => {
                Err(Error::internal(
                    "SHOW OPERATIONS is answered by the account with its operation ledger",
                ))
            }
            // 費用の上限と使用量は Account DO が持つ（crates/adapters/cloudflare の account.rs）。
            Command::ShowLimits => Err(Error::internal(
                "SHOW LIMITS is answered by the account with its usage",
            )),
            Command::ShowWaps { table } => {
                let name = object_name(table)?;
                let id = self.catalog.resolve(&p, ObjectKind::Table, ctx, &name)?;
                self.catalog.check_privilege(&p, id, Privilege::Ownership)?;
                let mut r =
                    ResultSet::new(&[("name", ColumnType::Text), ("state", ColumnType::Text)]);
                for candidate in self.catalog.wap_candidates_on(id) {
                    r.push(vec![
                        Value::Text(candidate.name.clone()),
                        Value::Text(candidate.state.name().to_string()),
                    ]);
                }
                done(r)
            }
            Command::WapWrite { .. }
            | Command::WapAudit { .. }
            | Command::WapPublish { .. }
            | Command::WapDiscard { .. } => Err(Error::internal(
                "WAP statements are handled by the account journal",
            )),
            Command::ShowParameters { like, scope } => {
                done(self.show_parameters(&p, ctx, like.as_deref(), scope)?)
            }
            Command::ShowGrants { target } => done(self.show_grants(&p, ctx, target)?),
            Command::Show {
                history,
                kind,
                like,
                scope,
                page,
            } => {
                let r = self.show(&p, *kind, like.as_deref(), scope, *history)?;
                let mut r = paginate(r, page)?;
                if page.terse {
                    let keep: Vec<_> = r
                        .columns
                        .iter()
                        .map(|col| {
                            matches!(
                                col.name.as_str(),
                                "created_on"
                                    | "name"
                                    | "database_name"
                                    | "schema_name"
                                    | "table_name"
                                    | "kind"
                                    | "column_name"
                                    | "dropped_on"
                            )
                        })
                        .collect();
                    let mut it = keep.iter();
                    r.columns.retain(|_| it.next() == Some(&true));
                    for row in &mut r.rows {
                        let mut it = keep.iter();
                        row.retain(|_| it.next() == Some(&true));
                    }
                }
                done(r)
            }
            Command::ShowPolicyReferences { policy } => {
                done(self.show_policy_references(&p, ctx, &object_name(policy)?)?)
            }
            Command::Describe {
                object_type, name, ..
            } => done(self.describe(&p, ctx, *object_type, name)?),
            Command::CopyInto { .. }
            | Command::CopyExport { .. }
            | Command::Truncate { .. }
            | Command::ClusterBy { .. }
            | Command::DropClusteringKey { .. }
            | Command::Compact { .. } => Err(Error::internal(
                "TRUNCATE, COPY and table maintenance are routed to the warehouse, not the control plane",
            )),
            Command::Begin => Err(unsupported(
                "Multi-statement transactions are not supported (every statement is auto-committed).",
            )),
            Command::Commit | Command::Rollback => done(ok()),
        }
    }

    /// `SHOW POLICY REFERENCES FOR POLICY p`（仕様書 §7.2、§9.10）。名前が同じマスキングポリシーと
    /// 行アクセスポリシーがあれば、両方の依存を返す。どちらもポリシーの `OWNERSHIP` が要る。
    /// 見えない対象は、IDと理由と解除できる時期だけを返す（名前・種類・列は返さない）。
    fn show_policy_references(
        &self,
        p: &Principal,
        ctx: NameContext,
        policy: &ObjectName,
    ) -> Result<ResultSet> {
        let mut r = ResultSet::new(&[
            ("policy_name", ColumnType::Text),
            ("policy_kind", ColumnType::Text),
            ("ref_entity_id", ColumnType::Text),
            ("ref_entity_name", ColumnType::Text),
            ("ref_entity_domain", ColumnType::Text),
            ("ref_column_name", ColumnType::Text),
            ("ref_arg_column_names", ColumnType::Text),
            ("reason", ColumnType::Text),
            ("releasable_after", ColumnType::Timestamp),
        ]);
        let mut found = false;
        for kind in [ObjectKind::MaskingPolicy, ObjectKind::RowAccessPolicy] {
            let refs = match self.catalog.policy_references(p, ctx, kind, policy) {
                Ok(refs) => refs,
                Err(e) if e.code == ErrorCode::ObjectNotFound => continue,
                Err(e) => return Err(e),
            };
            found = true;
            let pol = self.catalog.resolve(p, kind, ctx, policy)?;
            let policy_name = self.catalog.qualified_name(pol);
            let mut refs = refs;
            refs.sort_by(|a, b| {
                (a.target_name.is_none(), &a.target_name, a.target.0).cmp(&(
                    b.target_name.is_none(),
                    &b.target_name,
                    b.target.0,
                ))
            });
            for rf in refs {
                if rf.releasable_after.is_some_and(|end| end <= self.now) {
                    continue;
                }
                let target = self.catalog.object(rf.target);
                let visible = rf.target_name.is_some();
                let column = |field: &u32| {
                    target
                        .and_then(|o| o.detail.columns())
                        .and_then(|cs| cs.iter().find(|c| c.field_id == *field))
                        .map(|c| c.name.as_str().to_string())
                        .unwrap_or_default()
                };
                let (masked, args): (Option<&u32>, &[u32]) = match kind {
                    ObjectKind::MaskingPolicy => match rf.columns.split_first() {
                        Some((first, rest)) => (Some(first), rest),
                        None => (None, &[]),
                    },
                    _ => (None, &rf.columns[..]),
                };
                let hide = |v: Value| if visible { v } else { Value::Null };
                r.push(vec![
                    Value::Text(policy_name.clone()),
                    Value::Text(kind.keyword().into()),
                    Value::Text(format!("{:032x}", rf.target.0)),
                    Value::from(rf.target_name.clone()),
                    hide(
                        target
                            .map(|o| Value::Text(o.kind.keyword().into()))
                            .unwrap_or(Value::Null),
                    ),
                    hide(
                        masked
                            .map(|f| Value::Text(column(f)))
                            .unwrap_or(Value::Null),
                    ),
                    hide(if args.is_empty() {
                        Value::Null
                    } else {
                        Value::Text(args.iter().map(column).collect::<Vec<_>>().join(", "))
                    }),
                    Value::Text(
                        match rf.reason {
                            ReferenceReason::Assigned => "ASSIGNED",
                            ReferenceReason::InheritedByClone => "INHERITED_BY_CLONE",
                        }
                        .into(),
                    ),
                    rf.releasable_after.map(ts).unwrap_or(Value::Null),
                ]);
            }
        }
        if !found {
            return Err(Error::not_found(&policy.to_sql()));
        }
        Ok(r)
    }

    /// `SHOW PARAMETERS [LIKE] [IN ...]`（列はSnowflakeと同じ。名前の順）。
    fn show_parameters(
        &self,
        p: &Principal,
        ctx: NameContext,
        like_pattern: Option<&str>,
        scope: &ParamScope,
    ) -> Result<ResultSet> {
        let object = |kind: ObjectKind, name: ObjectName| {
            self.catalog.object_param_entries(p, ctx, kind, &name)
        };
        let mut entries = match scope {
            ParamScope::Session => self.catalog.session_param_entries(self.session),
            ParamScope::Account => self.catalog.account_param_entries(),
            ParamScope::User(None) => {
                let me = self
                    .catalog
                    .object(self.session.user)
                    .map(|o| o.name.clone())
                    .ok_or_else(|| Error::internal("unknown user"))?;
                self.catalog.user_param_entries(p, &me)?
            }
            ParamScope::User(Some(u)) => self.catalog.user_param_entries(p, &ident(u)?)?,
            ParamScope::Warehouse(w) => {
                object(ObjectKind::Warehouse, ObjectName::simple(ident(w)?))?
            }
            ParamScope::Database(d) => object(ObjectKind::Database, ObjectName::simple(ident(d)?))?,
            ParamScope::Schema(n) => object(ObjectKind::Schema, object_name(n)?)?,
            ParamScope::Table(n) => object(ObjectKind::Table, object_name(n)?)?,
        };
        entries.sort_by_key(|e| e.param.name());
        let mut r = ResultSet::new(&[
            ("key", ColumnType::Text),
            ("value", ColumnType::Text),
            ("default", ColumnType::Text),
            ("level", ColumnType::Text),
            ("description", ColumnType::Text),
            ("type", ColumnType::Text),
        ]);
        for e in entries {
            let key = e.param.name();
            if like_pattern.is_some_and(|pat| !like(pat, key)) {
                continue;
            }
            r.push(vec![
                Value::from(key),
                Value::Text(e.value.display()),
                Value::Text(e.param.default_value().display()),
                Value::from(e.level.map_or("", |l| l.name())),
                Value::from(""),
                Value::from(e.param.default_value().type_name()),
            ]);
        }
        Ok(r)
    }

    /// テーブルを公開前の状態で作り、Iceberg側の作成を呼び出し側に頼む（仕様書 §3.3、§4.3の13）。
    #[allow(clippy::too_many_arguments)]
    fn prepare_table(
        &mut self,
        p: &Principal,
        ctx: NameContext,
        op: OperationId,
        name: &Name,
        mode: shirokuma_contracts::command::CreateMode,
        cols: Vec<Column>,
        keys: Vec<TableKey>,
        comment: Option<String>,
        masks: Vec<PendingMask>,
    ) -> Result<Outcome> {
        let id = self.ids.allocate();
        let mut new = NewObject::new(
            ObjectKind::Table,
            object_name(name)?,
            Detail::Table {
                keys,
                columns: cols.clone(),
            },
        )
        .mode(names::create_mode(mode));
        new.comment = comment;
        match self.catalog.prepare_create(p, ctx, op, id, new, self.now)? {
            CreateOutcome::Pending(id) => {
                let database = self
                    .catalog
                    .object(id)
                    .and_then(|t| t.parent)
                    .and_then(|s| self.catalog.object(s))
                    .and_then(|s| s.parent)
                    .ok_or_else(|| Error::internal("table without a database"))?;
                if !masks.is_empty() {
                    // 割り当てを先に試す（公開した複製の上で）。誤りはIceberg側のテーブルを作る前に返す。
                    let mut work = self.catalog.clone();
                    work.publish(op, self.now)?;
                    let saved = std::mem::replace(&mut *self.catalog, work);
                    let tried = self.apply_masks(p, id, &masks);
                    *self.catalog = saved;
                    if let Err(e) = tried {
                        self.catalog.abandon(op)?;
                        return Err(e);
                    }
                }
                Ok(Outcome::CreateTable(PendingTable {
                    operation: op,
                    table: id,
                    database,
                    namespace: physical_namespace(database),
                    physical: physical_table(id),
                    columns: cols
                        .iter()
                        .map(|c| PhysicalColumn {
                            name: c.name.as_str().to_string(),
                            logical_type: c.logical_type.clone(),
                            nullable: c.nullable,
                        })
                        .collect(),
                    display: name.last().to_string(),
                    qualified: self.catalog.qualified_binding_name(id),
                    masks,
                    like_source: None,
                }))
            }
            CreateOutcome::Existing(_) => Ok(Outcome::Done(ResultSet::status(format!(
                "{} already exists, statement succeeded.",
                name.last()
            )))),
            other => Err(Error::internal(format!(
                "unexpected outcome of prepare_create: {other:?}"
            ))),
        }
    }

    /// 操作IDなしで作る（テーブル以外）。
    fn create_simple(
        &mut self,
        p: &Principal,
        ctx: NameContext,
        new: NewObject,
    ) -> Result<Outcome> {
        let kind = new.kind;
        let display = new.name.name().as_str().to_string();
        let id = self.ids.allocate();
        let outcome = self.catalog.create(p, ctx, id, new, self.now)?;
        Ok(Outcome::Done(match outcome {
            CreateOutcome::Existing(_) => {
                ResultSet::status(format!("{display} already exists, statement succeeded."))
            }
            _ => ResultSet::status(format!(
                "{} {display} successfully created.",
                title_case(kind.keyword())
            )),
        }))
    }

    /// Iceberg側のテーブルを作った後で公開する。`schema_id` はIceberg側のschema ID（作成の応答）。
    pub fn publish_table(
        &mut self,
        pending: &PendingTable,
        schema_id: Option<i32>,
    ) -> Result<ResultSet> {
        // 公開と列のマスキングポリシーの割り当ては、複製の上で行い、両方が成功したときだけ反映する。
        let work = self.catalog.clone();
        let saved = std::mem::replace(&mut *self.catalog, work);
        let published = (|| {
            let outcome = self.catalog.publish(pending.operation, self.now)?;
            if let PublishOutcome::Published { root, .. } = outcome {
                if let Some(s) = schema_id {
                    self.catalog.record_published_schema(root, s)?;
                }
                if !pending.masks.is_empty() {
                    let p = self.principal();
                    self.apply_masks(&p, root, &pending.masks)?;
                }
            }
            Ok(outcome)
        })();
        let outcome = match published {
            Ok(o) => o,
            Err(e) => {
                *self.catalog = saved;
                return Err(e);
            }
        };
        match outcome {
            PublishOutcome::Published { .. } => Ok(ResultSet::status(format!(
                "Table {} successfully created.",
                pending.display
            ))),
            PublishOutcome::Existing(_) => Ok(ResultSet::status(format!(
                "{} already exists, statement succeeded.",
                pending.display
            ))),
        }
    }

    /// 元表の確定済みの版を起点にして Stream を公開する。
    pub fn publish_stream(
        &mut self,
        pending: &PendingStream,
        source_table_uuid: &str,
        source_snapshot: Option<i64>,
    ) -> Result<ResultSet> {
        let outcome = self.catalog.publish_stream(
            pending.operation,
            source_table_uuid,
            source_snapshot,
            self.now,
        )?;
        Ok(match outcome {
            PublishOutcome::Published { .. } => {
                ResultSet::status(format!("Stream {} successfully created.", pending.display))
            }
            PublishOutcome::Existing(_) => ResultSet::status(format!(
                "{} already exists, statement succeeded.",
                pending.display
            )),
        })
    }

    /// 公開しない Stream を捨てる。
    pub fn abandon_stream(&mut self, pending: &PendingStream) -> Result<Vec<ObjectId>> {
        self.catalog.abandon(pending.operation)
    }

    /// Icebergに列の変更をコミットした後で公開する。`schema_id` はコミット後のschema ID、`added_field` は
    /// 追加した列のfield ID。
    pub fn publish_columns(
        &mut self,
        pending: &PendingColumns,
        schema_id: i32,
        added_field: Option<u32>,
    ) -> Result<ResultSet> {
        self.catalog
            .publish_column_change(pending.operation, schema_id, added_field, self.now)?;
        Ok(ok())
    }

    /// 列の変更を公開しない（Iceberg側にコミットしていても見えない。公開済みのschema IDで読むため）。
    /// `baseline` はコミットしたときの変更前のschema ID（[`Catalog::abandon_column_change`]）。
    pub fn abandon_columns(
        &mut self,
        pending: &PendingColumns,
        baseline: Option<i32>,
    ) -> Result<()> {
        self.catalog
            .abandon_column_change(pending.operation, baseline)
    }

    /// 列の定義のマスキングポリシーを確かめ、名前を完全な名前にする。
    /// 新しい列名が、テーブルに掛かったポリシーの引数名と同じでないか（仕様書 §8.2。
    /// 同じだと読み取り時に引数の束縛が曖昧になり、エンジンが拒否する）。
    fn check_policy_arg_collision(&self, table: ObjectId, name: &Ident) -> Result<()> {
        for a in self.catalog.assignments_on(table) {
            let Some(detail) = self
                .catalog
                .object(a.policy)
                .and_then(|o| o.detail.policy())
            else {
                continue;
            };
            for arg in crate::bind::signature_names(&detail.signature)? {
                if ident(&arg)? == *name {
                    return Err(Error::new(
                        ErrorCode::InvalidParameterValue,
                        format!(
                            "Column '{}' has the same name as an argument of policy {}.",
                            name.to_sql(),
                            self.catalog.qualified_name(a.policy)
                        ),
                    ));
                }
            }
        }
        Ok(())
    }

    fn pending_mask(
        &self,
        p: &Principal,
        ctx: NameContext,
        column: &str,
        m: &shirokuma_contracts::command::ColumnMasking,
    ) -> Result<PendingMask> {
        let column = ident(column)?;
        let extra = match m.using.split_first() {
            None => &[][..],
            Some((first, rest)) if ident(first)? == column => rest,
            Some(_) => {
                return Err(Error::new(
                    ErrorCode::InvalidParameterValue,
                    "The first column in USING must be the masked column.",
                ));
            }
        };
        let id = self.catalog.resolve_policy_for(
            p,
            ObjectKind::MaskingPolicy,
            ctx,
            &object_name(&m.policy)?,
        )?;
        Ok(PendingMask {
            column,
            policy: self.full_name(id)?,
            using: extra.iter().map(|u| ident(u)).collect::<Result<_>>()?,
        })
    }

    /// 列のマスキングポリシーを割り当てる（`ALTER TABLE ... SET MASKING POLICY` と同じ認可と引数の検査）。
    fn apply_masks(&mut self, p: &Principal, table: ObjectId, masks: &[PendingMask]) -> Result<()> {
        let tname = self.full_name(table)?;
        let none = NameContext::default();
        for m in masks {
            self.catalog
                .set_masking_policy(p, none, &tname, &m.column, &m.policy, &m.using)?;
            self.check_policy_args(
                p,
                none,
                ObjectKind::MaskingPolicy,
                &m.policy,
                &std::iter::once(m.column.clone())
                    .chain(m.using.iter().cloned())
                    .collect::<Vec<_>>(),
                (ObjectKind::Table, &tname),
            )?;
        }
        Ok(())
    }

    /// スキーマの中のオブジェクトの完全な名前（`DB.SCHEMA.NAME`）。
    fn full_name(&self, id: ObjectId) -> Result<ObjectName> {
        let mut parts = Vec::new();
        let mut cur = Some(id);
        while let Some(i) = cur {
            let o = self
                .catalog
                .object(i)
                .ok_or_else(|| Error::internal("object is missing"))?;
            parts.push(o.name.clone());
            cur = o.parent;
        }
        parts.reverse();
        ObjectName::new(parts)
    }

    /// 見えるテーブルの列（なければ `None`）。
    fn column_of(
        &self,
        p: &Principal,
        ctx: NameContext,
        table: &ObjectName,
        column: &Ident,
    ) -> Result<Option<Column>> {
        let id = self.catalog.resolve(p, ObjectKind::Table, ctx, table)?;
        Ok(self
            .catalog
            .object(id)
            .and_then(|o| o.detail.columns())
            .and_then(|cs| cs.iter().find(|c| &c.name == column))
            .cloned())
    }

    /// 公開しない（Iceberg側のテーブルは回収の手順で消す。仕様書 §7.4）。
    pub fn abandon_table(&mut self, pending: &PendingTable) -> Result<Vec<ObjectId>> {
        self.catalog.abandon(pending.operation)
    }

    /// 作るオブジェクトの親を補った名前の文脈（ビューやポリシーの定義の中の名前を補う）。
    fn object_context(&self, kind: ObjectKind, name: &ObjectName) -> Result<NameContext> {
        let ctx = self.ctx();
        let parts = name.parts();
        let (db, schema) = match (kind.scope(), parts.len()) {
            (_, 1) => (
                ctx.database.ok_or_else(no_db)?,
                ctx.schema.ok_or_else(no_schema)?,
            ),
            (_, 2) => {
                let db = ctx.database.ok_or_else(no_db)?;
                let s = self
                    .catalog
                    .lookup(ObjectKind::Schema, Some(db), &parts[0])
                    .ok_or_else(|| Error::not_found(&parts[0].to_sql()))?;
                (db, s)
            }
            _ => {
                let db = self
                    .catalog
                    .lookup(ObjectKind::Database, None, &parts[0])
                    .ok_or_else(|| Error::not_found(&parts[0].to_sql()))?;
                let s = self
                    .catalog
                    .lookup(ObjectKind::Schema, Some(db), &parts[1])
                    .ok_or_else(|| Error::not_found(&parts[1].to_sql()))?;
                (db, s)
            }
        };
        Ok(NameContext {
            database: Some(db),
            schema: Some(schema),
        })
    }

    /// オブジェクトの親の文脈。
    fn context_of(&self, id: ObjectId) -> NameContext {
        let schema = self.catalog.object(id).and_then(|o| o.parent);
        NameContext {
            database: schema
                .and_then(|s| self.catalog.object(s))
                .and_then(|s| s.parent),
            schema,
        }
    }

    /// 定義が参照するテーブル・ビューを、作る人から見える名前で解決する。
    fn resolve_references<V: Visit>(
        &self,
        p: &Principal,
        ctx: NameContext,
        node: &V,
    ) -> Result<Vec<ObjectId>> {
        let mut out = Vec::new();
        for parts in referenced_relations(node) {
            let name = ObjectName::new(parts.iter().map(|s| ident(s)).collect::<Result<_>>()?)?;
            let id = match self.catalog.resolve(p, ObjectKind::Table, ctx, &name) {
                Ok(id) => id,
                Err(e) if e.code == ErrorCode::ObjectNotFound => {
                    match self.catalog.resolve(p, ObjectKind::View, ctx, &name) {
                        Ok(id) => id,
                        Err(e) if e.code == ErrorCode::ObjectNotFound => {
                            match self.catalog.resolve(p, ObjectKind::Stream, ctx, &name) {
                                Ok(_) => {
                                    return Err(Error::new(
                                        ErrorCode::FeatureNotSupported,
                                        "Definitions cannot reference streams.",
                                    ));
                                }
                                Err(e) => return Err(e),
                            }
                        }
                        Err(e) => return Err(e),
                    }
                }
                Err(e) => return Err(e),
            };
            // One ID per distinct spelling, in referenced_relations order.
            out.push(id);
        }
        Ok(out)
    }

    /// ポリシーの本体が参照するテーブル。ビューは参照できない（束縛でも拒否するので、作成・変更の時点で拒否する）。
    fn resolve_policy_tables<V: Visit>(
        &self,
        p: &Principal,
        ctx: NameContext,
        node: &V,
    ) -> Result<Vec<ObjectId>> {
        let ids = self.resolve_references(p, ctx, node)?;
        if let Some(view) = ids.iter().find(|id| {
            self.catalog
                .object(**id)
                .is_some_and(|o| o.kind == ObjectKind::View)
        }) {
            return Err(Error::new(
                ErrorCode::FeatureNotSupported,
                format!(
                    "A policy body can reference tables only ({} is a view).",
                    self.catalog.qualified_name(*view)
                ),
            ));
        }
        Ok(ids)
    }

    /// 割り当てを公開する前に、ポリシーの引数を確かめる（数が列の数と一致し、名前が対象の列と重ならない）。
    ///
    /// コアの割り当て（認可を含む）が成功した後に呼ぶ。ポリシーは権限を見ずに名前で引く（アカウントの
    /// `APPLY` だけでポリシーを名指しできる場合がある）。
    fn check_policy_args(
        &self,
        p: &Principal,
        ctx: NameContext,
        kind: ObjectKind,
        policy: &ObjectName,
        columns: &[Ident],
        (target_kind, target): (ObjectKind, &ObjectName),
    ) -> Result<()> {
        let count = columns.len();
        let name_of = |id: Option<ObjectId>| {
            id.and_then(|i| self.catalog.object(i))
                .map(|o| o.name.as_str().to_string())
        };
        let scope = crate::classify::NameScope {
            database: name_of(ctx.database),
            schema: name_of(ctx.schema),
        };
        let parts: Vec<String> = policy
            .parts()
            .iter()
            .map(|i| i.as_str().to_string())
            .collect();
        let Some(detail) =
            crate::definitions::lookup_in_schema(self.catalog, &scope, &[kind], &parts)
                .and_then(|id| self.catalog.object(id))
                .and_then(|o| o.detail.policy())
        else {
            return Ok(());
        };
        let args = crate::bind::signature_names(&detail.signature)?;
        if args.len() != count {
            return Err(Error::new(
                ErrorCode::InvalidParameterValue,
                format!(
                    "Policy {} takes {} argument(s), but {count} column(s) were given.",
                    policy.to_sql(),
                    args.len()
                ),
            ));
        }
        let target_cols = self
            .catalog
            .resolve(p, target_kind, ctx, target)
            .ok()
            .and_then(|t| self.catalog.object(t))
            .and_then(|o| o.detail.columns());
        // 引数と列の型が合うか（マスキングでは戻り値の型もマスクする列と合うか）。
        if let Some(cols) = target_cols {
            let arg_types = signature_types(&detail.signature);
            let col_type = |n: &Ident| {
                cols.iter()
                    .find(|c| &c.name == n)
                    .map(|c| c.logical_type.as_str())
            };
            let mut pairs: Vec<(String, &str, &str)> = Vec::new();
            for ((name, ty), col) in args.iter().zip(&arg_types).zip(columns) {
                if let Some(ct) = col_type(col) {
                    pairs.push((format!("argument {name}"), ty.as_str(), ct));
                }
            }
            if kind == ObjectKind::MaskingPolicy
                && let Some(ct) = columns.first().and_then(col_type)
            {
                pairs.push(("return type".into(), detail.return_type.as_str(), ct));
            }
            for (what, ty, ct) in pairs {
                if let (Some(a), Some(b)) = (type_family(ty), type_family(ct))
                    && a != b
                {
                    return Err(Error::new(
                        ErrorCode::InvalidParameterValue,
                        format!(
                            "The {what} of policy {} is {ty}, which does not match the column type {ct}.",
                            policy.to_sql()
                        ),
                    ));
                }
            }
        }
        // エンジンは引数を対象の列と並べて評価するので、同じ名前の列があると読めなくなる。
        if let Some(cols) = target_cols
            && let Some(dup) = args
                .iter()
                .find(|a| cols.iter().any(|c| c.name.as_str() == a.as_str()))
        {
            return Err(Error::new(
                ErrorCode::InvalidParameterValue,
                format!(
                    "The argument {dup} of policy {} has the same name as a column of {}; rename the argument.",
                    policy.to_sql(),
                    target.to_sql()
                ),
            ));
        }
        Ok(())
    }

    /// 参照先（ビューの定義を順にたどる）に `target` が含まれるか。
    ///
    /// ビューの定義の中の名前は、読むときと同じく現在の名前で引き直す（作成時に記録したIDは、
    /// 参照先が置き換えられると古くなるので使わない）。
    fn depends_on(&self, referenced: &[ObjectId], target: ObjectId) -> bool {
        let mut stack: Vec<ObjectId> = referenced.to_vec();
        let mut seen = BTreeSet::new();
        while let Some(id) = stack.pop() {
            if id == target {
                return true;
            }
            if !seen.insert(id) {
                continue;
            }
            let Some(Detail::View { definition, .. }) = self.catalog.object(id).map(|o| &o.detail)
            else {
                continue;
            };
            let Ok(stmt) = query::parse_statement(definition) else {
                continue;
            };
            let scope = crate::definitions::scope_of(self.catalog, id);
            for parts in referenced_relations(&stmt) {
                if let Some(next) = crate::definitions::lookup_in_schema(
                    self.catalog,
                    &scope,
                    &[ObjectKind::Table, ObjectKind::View],
                    &parts,
                ) {
                    stack.push(next);
                }
            }
        }
        false
    }

    /// 列にマスキングポリシーが割り当て済みか。
    fn has_masking_policy(
        &self,
        p: &Principal,
        ctx: NameContext,
        table: &ObjectName,
        column: &Ident,
    ) -> Result<bool> {
        let id = self.catalog.resolve(p, ObjectKind::Table, ctx, table)?;
        let Some(field) = self
            .catalog
            .object(id)
            .and_then(|o| o.detail.columns())
            .and_then(|cols| cols.iter().find(|c| &c.name == column))
            .map(|c| c.field_id)
        else {
            return Ok(false);
        };
        Ok(self.catalog.assignments_on(id).any(|a| {
            a.columns.first() == Some(&field)
                && self
                    .catalog
                    .object(a.policy)
                    .is_some_and(|o| o.kind == ObjectKind::MaskingPolicy)
        }))
    }

    fn grant_row(&self, r: &mut ResultSet, g: &GrantInfo, role_type: bool) {
        let (granted_on, name) = match g.target {
            GrantTarget::Account => ("ACCOUNT".to_string(), self.catalog.account_name().to_sql()),
            GrantTarget::Object(id) => (
                self.catalog
                    .object(id)
                    .map(|o| o.kind.keyword().to_string())
                    .unwrap_or_default(),
                self.catalog.qualified_name(id),
            ),
        };
        let (granted_to, grantee_name) = match g.grantee {
            Grantee::Role(id) => ("ROLE", self.name_of(id)),
            Grantee::User(id) => ("USER", self.name_of(id)),
        };
        let mut row = vec![
            Value::Null,
            Value::Text(g.privilege.name().to_string()),
            Value::Text(granted_on),
            Value::Text(name),
            Value::Text(granted_to.into()),
            Value::Text(grantee_name),
            Value::Bool(g.grant_option),
        ];
        if role_type {
            row.push(if g.grantor.is_some() {
                Value::Text("ROLE".into())
            } else {
                Value::Null
            });
        }
        row.push(Value::Text(
            g.grantor.map(|id| self.name_of(id)).unwrap_or_default(),
        ));
        r.push(row);
    }

    fn show_grants(
        &self,
        p: &Principal,
        ctx: NameContext,
        target: &ShowGrants,
    ) -> Result<ResultSet> {
        let grants = match target {
            ShowGrants::Current => {
                let user = self
                    .catalog
                    .object(self.session.user)
                    .map(|u| u.name.clone())
                    .ok_or_else(|| Error::internal("session user does not exist"))?;
                self.catalog.show_grants_to_user(p, &user)?
            }
            ShowGrants::On(on) => self.catalog.show_grants_on(p, ctx, &target_name(on)?)?,
            ShowGrants::ToRole(r) => self.catalog.show_grants_to_role(p, &ident(r)?)?,
            ShowGrants::ToUser(u) => self.catalog.show_grants_to_user(p, &ident(u)?)?,
            ShowGrants::OfRole(r) => self.catalog.show_grants_of_role(p, &ident(r)?)?,
            ShowGrants::Future(container) => {
                let scope = names::future_scope(container)?;
                let scope_name = match container {
                    Container::Database(n) | Container::Schema(n) => n.0.join("."),
                };
                let mut r = ResultSet::new(&[
                    ("created_on", ColumnType::Timestamp),
                    ("privilege", ColumnType::Text),
                    ("grant_on", ColumnType::Text),
                    ("name", ColumnType::Text),
                    ("grant_to", ColumnType::Text),
                    ("grantee_name", ColumnType::Text),
                    ("grant_option", ColumnType::Bool),
                ]);
                for (k, g) in self.catalog.show_future_grants(p, ctx, &scope)? {
                    r.push(vec![
                        Value::Null,
                        Value::Text(k.privilege.name().into()),
                        Value::Text(k.kind.keyword().into()),
                        Value::Text(format!("{scope_name}.<{}>", k.kind.keyword())),
                        Value::Text("ROLE".into()),
                        Value::Text(self.name_of(k.grantee)),
                        Value::Bool(g.grant_option),
                    ]);
                }
                return Ok(r);
            }
            ShowGrants::FutureToRole(role) => {
                let mut r = ResultSet::new(&[
                    ("created_on", ColumnType::Timestamp),
                    ("privilege", ColumnType::Text),
                    ("grant_on", ColumnType::Text),
                    ("name", ColumnType::Text),
                    ("grant_to", ColumnType::Text),
                    ("grantee_name", ColumnType::Text),
                    ("grant_option", ColumnType::Bool),
                ]);
                let mut rows = self
                    .catalog
                    .show_future_grants_to_role(p, &ident(role)?)?
                    .into_iter()
                    .map(|(k, g)| {
                        let name = format!(
                            "{}.<{}>",
                            self.catalog.qualified_name(k.scope),
                            k.kind.keyword()
                        );
                        (name, k, g)
                    })
                    .collect::<Vec<_>>();
                rows.sort_by(|a, b| {
                    (&a.0, a.1.privilege.name()).cmp(&(&b.0, b.1.privilege.name()))
                });
                for (name, k, g) in rows {
                    r.push(vec![
                        Value::Null,
                        Value::Text(k.privilege.name().into()),
                        Value::Text(k.kind.keyword().into()),
                        Value::Text(name),
                        Value::Text("ROLE".into()),
                        Value::Text(self.name_of(k.grantee)),
                        Value::Bool(g.grant_option),
                    ]);
                }
                return Ok(r);
            }
        };
        // ロールの付与（SHOW GRANTS・TO USER・OF ROLE）は、Snowflakeと同じく権限の列を持たない形にする。
        if matches!(
            target,
            ShowGrants::Current | ShowGrants::ToUser(_) | ShowGrants::OfRole(_)
        ) {
            let mut r = ResultSet::new(&[
                ("created_on", ColumnType::Timestamp),
                ("role", ColumnType::Text),
                ("granted_to", ColumnType::Text),
                ("grantee_name", ColumnType::Text),
                ("granted_by", ColumnType::Text),
            ]);
            for g in &grants {
                let GrantTarget::Object(role) = g.target else {
                    continue;
                };
                let (granted_to, grantee_name) = match g.grantee {
                    Grantee::Role(id) => ("ROLE", self.name_of(id)),
                    Grantee::User(id) => ("USER", self.name_of(id)),
                };
                r.push(vec![
                    Value::Null,
                    Value::Text(self.name_of(role)),
                    Value::Text(granted_to.into()),
                    Value::Text(grantee_name),
                    Value::Text(g.grantor.map(|id| self.name_of(id)).unwrap_or_default()),
                ]);
            }
            return Ok(r);
        }
        let on = matches!(target, ShowGrants::On(_));
        let mut cols = vec![
            ("created_on", ColumnType::Timestamp),
            ("privilege", ColumnType::Text),
            ("granted_on", ColumnType::Text),
            ("name", ColumnType::Text),
            ("granted_to", ColumnType::Text),
            ("grantee_name", ColumnType::Text),
            ("grant_option", ColumnType::Bool),
        ];
        // SHOW GRANTS ON だけ、付与者の種類の列がある（Snowflakeと同じ）。
        if on {
            cols.push(("granted_by_role_type", ColumnType::Text));
        }
        cols.push(("granted_by", ColumnType::Text));
        let mut r = ResultSet::new(&cols);
        for g in &grants {
            self.grant_row(&mut r, g, on);
        }
        Ok(r)
    }

    /// 現在の利用者の既定の名前空間（`DEFAULT_NAMESPACE`）。なければ空。
    fn default_namespace(&self) -> Vec<Ident> {
        self.catalog
            .user_detail(self.session.user)
            .and_then(|d| d.default_namespace.as_ref())
            .map(|n| n.parts().to_vec())
            .unwrap_or_default()
    }

    /// `SHOW ... IN` の範囲にあるスキーマ（見えるもの）。
    fn schemas_in(&self, p: &Principal, scope: &ShowIn) -> Result<Vec<ObjectId>> {
        let databases: Vec<ObjectId> = match scope {
            ShowIn::Schema(n) => {
                let id = if n.0.is_empty() {
                    self.session.schema.ok_or_else(no_schema)?
                } else {
                    self.catalog
                        .resolve(p, ObjectKind::Schema, self.ctx(), &object_name(n)?)?
                };
                return Ok(vec![id]);
            }
            ShowIn::Database(n) => vec![self.database_in(p, n)?],
            ShowIn::Current => match self.session.database {
                Some(d) if self.catalog.is_visible(self.catalog.role_set(p)?.all(), d) => {
                    vec![d]
                }
                _ => self.visible_ids(p, ObjectKind::Database, None)?,
            },
            ShowIn::Account => self.visible_ids(p, ObjectKind::Database, None)?,
            ShowIn::Table(_) | ShowIn::View(_) => {
                return Err(Error::new(ErrorCode::SyntaxError, "invalid IN clause"));
            }
        };
        let mut out = Vec::new();
        for d in databases {
            out.extend(self.visible_ids(p, ObjectKind::Schema, Some(d))?);
        }
        Ok(out)
    }

    fn database_in(&self, p: &Principal, n: &Name) -> Result<ObjectId> {
        if n.0.is_empty() {
            self.session.database.ok_or_else(no_db)
        } else {
            self.catalog
                .resolve(p, ObjectKind::Database, self.ctx(), &object_name(n)?)
        }
    }

    fn visible_ids(
        &self,
        p: &Principal,
        kind: ObjectKind,
        parent: Option<ObjectId>,
    ) -> Result<Vec<ObjectId>> {
        Ok(self
            .catalog
            .list_visible(p, kind, parent, false)?
            .into_iter()
            .filter(|o| self.catalog.is_live(o.id))
            .map(|o| o.id)
            .collect())
    }

    fn visible(
        &self,
        p: &Principal,
        kind: ObjectKind,
        parent: Option<ObjectId>,
    ) -> Result<Vec<Object>> {
        let mut v: Vec<Object> = self
            .catalog
            .list_visible(p, kind, parent, false)?
            .into_iter()
            .filter(|o| self.catalog.is_live(o.id))
            .collect();
        v.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(v)
    }

    fn show(
        &self,
        p: &Principal,
        kind: ShowKind,
        pattern: Option<&str>,
        scope: &ShowIn,
        history: bool,
    ) -> Result<ResultSet> {
        let visible = |kind, parent| -> Result<Vec<Object>> {
            if !history {
                return self.visible(p, kind, parent);
            }
            let mut objects = self.catalog.list_visible(p, kind, parent, true)?;
            objects.retain(|o| match o.state {
                ObjectState::Dropped { purge_after, .. } => purge_after > self.now,
                _ => self.catalog.is_live(o.id),
            });
            objects.sort_by_key(|o| (o.name.clone(), o.created_at));
            Ok(objects)
        };
        let add_history = |r: &mut ResultSet| {
            if history {
                r.columns.push(shirokuma_contracts::result::ResultColumn {
                    name: "dropped_on".into(),
                    column_type: ColumnType::Timestamp,
                });
            }
        };
        let push = |r: &mut ResultSet, o: &Object, mut row: Vec<Value>| {
            if history {
                row.push(match o.state {
                    ObjectState::Dropped { at, .. } => ts(at),
                    _ => Value::Null,
                });
            }
            r.push(row);
        };
        let keep = |o: &Object| pattern.is_none_or(|pat| like(pat, o.name.as_str()));
        match kind {
            ShowKind::Users => {
                // `OWNERSHIP` または `MONITOR` のある利用者だけ（仕様書 §9.2）。外部IDは DESCRIBE USER で見る。
                let mut r = ResultSet::new(&[
                    ("name", ColumnType::Text),
                    ("created_on", ColumnType::Timestamp),
                    ("login_name", ColumnType::Text),
                    ("display_name", ColumnType::Text),
                    ("email", ColumnType::Text),
                    ("comment", ColumnType::Text),
                    ("disabled", ColumnType::Bool),
                    ("default_warehouse", ColumnType::Text),
                    ("default_namespace", ColumnType::Text),
                    ("default_role", ColumnType::Text),
                    ("default_secondary_roles", ColumnType::Text),
                    ("owner", ColumnType::Text),
                ]);
                for o in self.visible(p, ObjectKind::User, None)? {
                    let Detail::User(d) = &o.detail else {
                        continue;
                    };
                    if !keep(&o) {
                        continue;
                    }
                    r.push(vec![
                        Value::Text(o.name.as_str().into()),
                        ts(o.created_at),
                        Value::Text(d.login_name.clone()),
                        d.display_name.clone().into(),
                        d.email.clone().into(),
                        o.comment.clone().into(),
                        Value::Bool(d.disabled),
                        d.default_warehouse
                            .as_ref()
                            .map(|w| w.as_str().to_string())
                            .into(),
                        d.default_namespace.as_ref().map(|n| n.to_sql()).into(),
                        d.default_role
                            .as_ref()
                            .map(|n| n.as_str().to_string())
                            .into(),
                        Value::Text(secondary_roles_text(&d.default_secondary_roles)),
                        self.owner_name(&o),
                    ]);
                }
                Ok(r)
            }
            ShowKind::Roles => {
                // 使えるロールと、権限のあるロール。`MANAGE GRANTS` を持てば、すべてのロール（付与の対象として
                // 名前を特定できる範囲と同じ。仕様書 §4.1）。SYSADMINの下に付いていないロールは
                // `in_sysadmin_hierarchy` が `N`（システムロールは空）。
                let rs = self.catalog.role_set(p)?;
                let roles: Vec<Object> = if self
                    .catalog
                    .has_account_privilege(&rs, Privilege::ManageGrants)
                {
                    let mut v: Vec<Object> = self
                        .catalog
                        .objects()
                        .filter(|o| o.kind == ObjectKind::Role && self.catalog.is_live(o.id))
                        .cloned()
                        .collect();
                    v.sort_by(|a, b| a.name.cmp(&b.name));
                    v
                } else {
                    // 今のセッションで有効でなくても、付与されていて USE ROLE できるロールは出す。
                    let mut ids: BTreeSet<ObjectId> = self
                        .visible(p, ObjectKind::Role, None)?
                        .into_iter()
                        .map(|o| o.id)
                        .collect();
                    ids.extend(self.catalog.available_roles(self.session.user));
                    let mut v: Vec<Object> = ids
                        .into_iter()
                        .filter(|id| self.catalog.is_live(*id))
                        .filter_map(|id| self.catalog.object(id).cloned())
                        .collect();
                    v.sort_by(|a, b| a.name.cmp(&b.name));
                    v
                };
                let system = *self.catalog.system_roles();
                let under = self.catalog.role_closure([system.sysadmin]);
                let edges: Vec<_> = self.catalog.role_grants().collect();
                let default_role = self
                    .catalog
                    .user_detail(self.session.user)
                    .and_then(|d| d.default_role.clone());
                let mut r = ResultSet::new(&[
                    ("created_on", ColumnType::Timestamp),
                    ("name", ColumnType::Text),
                    ("is_default", ColumnType::Text),
                    ("is_current", ColumnType::Text),
                    ("is_inherited", ColumnType::Text),
                    ("assigned_to_users", ColumnType::Int),
                    ("granted_to_roles", ColumnType::Int),
                    ("granted_roles", ColumnType::Int),
                    ("owner", ColumnType::Text),
                    ("comment", ColumnType::Text),
                    ("in_sysadmin_hierarchy", ColumnType::Text),
                ]);
                for o in roles {
                    if !keep(&o) {
                        continue;
                    }
                    let count = |f: &dyn Fn(&(Grantee, ObjectId, ObjectId)) -> bool| {
                        edges.iter().filter(|e| f(e)).count() as i64
                    };
                    let users =
                        count(&|(g, role, _)| *role == o.id && matches!(g, Grantee::User(_)));
                    let to_roles =
                        count(&|(g, role, _)| *role == o.id && matches!(g, Grantee::Role(_)));
                    let granted = count(&|(g, _, _)| *g == Grantee::Role(o.id));
                    r.push(vec![
                        ts(o.created_at),
                        Value::Text(o.name.as_str().into()),
                        yn(default_role.as_ref() == Some(&o.name)),
                        yn(self.session.primary_role == o.id),
                        yn(rs.contains(o.id) && self.session.primary_role != o.id),
                        Value::Int(users),
                        Value::Int(to_roles),
                        Value::Int(granted),
                        self.owner_name(&o),
                        o.comment.clone().into(),
                        if system.all().contains(&o.id) {
                            Value::Null
                        } else {
                            yn(under.contains(&o.id))
                        },
                    ]);
                }
                Ok(r)
            }
            ShowKind::Warehouses => {
                let mut r = ResultSet::new(&[
                    ("name", ColumnType::Text),
                    ("state", ColumnType::Text),
                    ("type", ColumnType::Text),
                    ("size", ColumnType::Text),
                    ("is_current", ColumnType::Text),
                    ("auto_suspend", ColumnType::Int),
                    ("auto_resume", ColumnType::Bool),
                    ("created_on", ColumnType::Timestamp),
                    ("owner", ColumnType::Text),
                    ("comment", ColumnType::Text),
                    // Snowflakeでは SHOW PARAMETERS IN WAREHOUSE の値。ここでは末尾に足す（独自の列）。
                    ("max_concurrency_level", ColumnType::Int),
                    // サイズの変更で2つのインスタンスが同時に動いている間の、動き始めた時刻と、最後のサイズの変更で
                    // 同時に動いた時間（ミリ秒）。費用を利用者に示す（仕様書 §6.2。独自の列）。
                    ("resize_overlap_since", ColumnType::Timestamp),
                    ("last_resize_overlap_ms", ColumnType::Int),
                    // 割り当てた Resource Monitor（仕様書 §6.1）。未割り当ては NULL。
                    ("resource_monitor", ColumnType::Text),
                ]);
                for o in self.visible(p, ObjectKind::Warehouse, None)? {
                    let Detail::Warehouse(w) = &o.detail else {
                        continue;
                    };
                    if !keep(&o) {
                        continue;
                    }
                    let monitor = w
                        .resource_monitor
                        .and_then(|id| self.catalog.object(id))
                        .map(|m| Value::Text(m.name.as_str().into()))
                        .unwrap_or(Value::Null);
                    r.push(vec![
                        Value::Text(o.name.as_str().into()),
                        Value::Text(warehouse_state(w).into()),
                        Value::Text("STANDARD".into()),
                        Value::Text(warehouse_size_name(w.size).into()),
                        yn(self.session.warehouse == Some(o.id)),
                        w.auto_suspend
                            .map_or(Value::Null, |s| Value::Int(i64::from(s))),
                        Value::Bool(w.auto_resume),
                        ts(o.created_at),
                        self.owner_name(&o),
                        o.comment.clone().into(),
                        Value::Int(i64::from(w.max_concurrency_level)),
                        w.overlap_since.map_or(Value::Null, ts),
                        w.last_overlap_micros
                            .map_or(Value::Null, |us| Value::Int(us / 1000)),
                        monitor,
                    ]);
                }
                Ok(r)
            }
            ShowKind::ResourceMonitors => {
                let rs = self.catalog.role_set(p)?;
                let mut monitors: Vec<&Object> = self
                    .catalog
                    .objects()
                    .filter(|o| o.is_active() && o.kind == ObjectKind::ResourceMonitor)
                    .filter(|o| self.catalog.can_see_resource_monitor(rs.all(), o.id) && keep(o))
                    .collect();
                monitors.sort_by(|a, b| a.name.cmp(&b.name));
                let mut r = ResultSet::new(&[
                    ("name", ColumnType::Text),
                    ("credit_quota", ColumnType::Int),
                    ("used_credits", ColumnType::Int),
                    ("remaining_credits", ColumnType::Int),
                    ("used_micros", ColumnType::Int),
                    ("comment", ColumnType::Text),
                    ("owner", ColumnType::Text),
                    ("created_on", ColumnType::Timestamp),
                    ("triggers", ColumnType::Text),
                    ("fired_triggers", ColumnType::Text),
                    ("notify_fired", ColumnType::Bool),
                    ("notified", ColumnType::Bool),
                    ("suspend_fired", ColumnType::Bool),
                    ("suspend_immediate_fired", ColumnType::Bool),
                    ("notification_count", ColumnType::Int),
                    ("last_notified_on", ColumnType::Timestamp),
                    ("notifications", ColumnType::Text),
                ]);
                for o in monitors {
                    let Detail::ResourceMonitor(detail) = &o.detail else {
                        continue;
                    };
                    let triggers = detail
                        .triggers
                        .iter()
                        .map(|t| {
                            format!(
                                "{}@{}",
                                match t.action {
                                    CoreMonitorAction::Notify => "NOTIFY",
                                    CoreMonitorAction::Suspend => "SUSPEND",
                                    CoreMonitorAction::SuspendImmediate => "SUSPEND_IMMEDIATE",
                                },
                                t.percent
                            )
                        })
                        .collect::<Vec<_>>()
                        .join(",");
                    let quota = i64::try_from(detail.credit_quota).unwrap_or(i64::MAX);
                    r.push(vec![
                        Value::Text(o.name.as_str().into()),
                        Value::Int(quota),
                        Value::Int(0),
                        Value::Int(quota),
                        Value::Int(0),
                        o.comment.clone().into(),
                        self.owner_name(o),
                        ts(o.created_at),
                        Value::Text(triggers),
                        Value::Text(String::new()),
                        Value::Bool(false),
                        Value::Bool(false),
                        Value::Bool(false),
                        Value::Bool(false),
                        Value::Int(0),
                        Value::Null,
                        Value::Text(String::new()),
                    ]);
                }
                Ok(r)
            }
            ShowKind::Integrations => {
                let mut r = ResultSet::new(&[
                    ("created_on", ColumnType::Timestamp),
                    ("name", ColumnType::Text),
                    ("type", ColumnType::Text),
                    ("storage_provider", ColumnType::Text),
                    ("enabled", ColumnType::Bool),
                    ("comment", ColumnType::Text),
                    ("owner", ColumnType::Text),
                ]);
                add_history(&mut r);
                for o in self.visible(p, ObjectKind::StorageIntegration, None)? {
                    if !keep(&o) {
                        continue;
                    }
                    let Detail::StorageIntegration(detail) = &o.detail else {
                        continue;
                    };
                    push(
                        &mut r,
                        &o,
                        vec![
                            ts(o.created_at),
                            Value::Text(o.name.as_str().into()),
                            Value::Text("EXTERNAL_STAGE".into()),
                            Value::Text(detail.provider.clone()),
                            Value::Bool(detail.enabled),
                            o.comment.clone().into(),
                            self.owner_name(&o),
                        ],
                    );
                }
                Ok(r)
            }
            ShowKind::AiModels => {
                let mut r = ResultSet::new(&[
                    ("created_on", ColumnType::Timestamp),
                    ("name", ColumnType::Text),
                    ("model_name", ColumnType::Text),
                    ("purposes", ColumnType::Text),
                    ("dimension", ColumnType::Int),
                    ("owner", ColumnType::Text),
                ]);
                for o in self.visible(p, ObjectKind::AiModel, None)? {
                    if !keep(&o) {
                        continue;
                    }
                    let Detail::AiModel(detail) = &o.detail else {
                        continue;
                    };
                    let purposes = detail
                        .purposes
                        .iter()
                        .map(|purpose| purpose.name())
                        .collect::<Vec<_>>()
                        .join(", ");
                    r.push(vec![
                        ts(o.created_at),
                        Value::Text(o.name.as_str().into()),
                        Value::Text(detail.model_name.clone()),
                        Value::Text(purposes),
                        detail
                            .dimension
                            .map_or(Value::Null, |n| Value::Int(i64::from(n))),
                        self.owner_name(&o),
                    ]);
                }
                Ok(r)
            }
            ShowKind::MlModels => {
                let mut r = ResultSet::new(&[
                    ("created_on", ColumnType::Timestamp),
                    ("name", ColumnType::Text),
                    ("database_name", ColumnType::Text),
                    ("schema_name", ColumnType::Text),
                    ("kind", ColumnType::Text),
                    ("season_length", ColumnType::Int),
                    ("owner", ColumnType::Text),
                    ("comment", ColumnType::Text),
                ]);
                for s in self.schemas_in(p, scope)? {
                    let db = self.catalog.object(s).and_then(|o| o.parent);
                    for o in self.visible(p, ObjectKind::MlModel, Some(s))? {
                        if !keep(&o) {
                            continue;
                        }
                        let Detail::MlModel(detail) = &o.detail else {
                            continue;
                        };
                        let season = self
                            .catalog
                            .ml_model_state(o.id)
                            .map(|state| state.season_length)
                            .unwrap_or(7);
                        push(
                            &mut r,
                            &o,
                            vec![
                                ts(o.created_at),
                                Value::Text(o.name.as_str().into()),
                                Value::Text(db.map(|d| self.name_of(d)).unwrap_or_default()),
                                Value::Text(self.name_of(s)),
                                Value::Text(detail.kind.name().into()),
                                Value::Int(i64::from(season)),
                                self.owner_name(&o),
                                o.comment.clone().into(),
                            ],
                        );
                    }
                }
                Ok(r)
            }
            ShowKind::Pipes => {
                let mut r = ResultSet::new(&[
                    ("created_on", ColumnType::Timestamp),
                    ("name", ColumnType::Text),
                    ("database_name", ColumnType::Text),
                    ("schema_name", ColumnType::Text),
                    ("definition", ColumnType::Text),
                    ("owner", ColumnType::Text),
                    ("comment", ColumnType::Text),
                    ("pipe_execution_paused", ColumnType::Bool),
                ]);
                add_history(&mut r);
                for s in self.schemas_in(p, scope)? {
                    let db = self.catalog.object(s).and_then(|o| o.parent);
                    let db_name = Value::Text(db.map(|d| self.name_of(d)).unwrap_or_default());
                    let schema_name = Value::Text(self.name_of(s));
                    for o in self.visible(p, ObjectKind::Pipe, Some(s))? {
                        if !keep(&o) {
                            continue;
                        }
                        let Detail::Pipe(detail) = &o.detail else {
                            continue;
                        };
                        push(
                            &mut r,
                            &o,
                            vec![
                                ts(o.created_at),
                                Value::Text(o.name.as_str().into()),
                                db_name.clone(),
                                schema_name.clone(),
                                Value::Text(detail.body.clone()),
                                self.owner_name(&o),
                                o.comment.clone().into(),
                                Value::Bool(detail.paused),
                            ],
                        );
                    }
                }
                Ok(r)
            }
            ShowKind::Databases => {
                let mut r = ResultSet::new(&[
                    ("created_on", ColumnType::Timestamp),
                    ("name", ColumnType::Text),
                    ("is_default", ColumnType::Text),
                    ("is_current", ColumnType::Text),
                    ("owner", ColumnType::Text),
                    ("comment", ColumnType::Text),
                    ("options", ColumnType::Text),
                    ("retention_time", ColumnType::Int),
                    ("kind", ColumnType::Text),
                ]);
                let namespace = self.default_namespace();
                add_history(&mut r);
                for o in visible(ObjectKind::Database, None)? {
                    if !keep(&o) {
                        continue;
                    }
                    push(
                        &mut r,
                        &o,
                        vec![
                            ts(o.created_at),
                            Value::Text(o.name.as_str().into()),
                            yn(namespace.first() == Some(&o.name)),
                            yn(self.session.database == Some(o.id)),
                            self.owner_name(&o),
                            o.comment.clone().into(),
                            Value::Text(String::new()),
                            self.retention(o.id),
                            Value::Text("STANDARD".into()),
                        ],
                    );
                }
                Ok(r)
            }
            ShowKind::Schemas => {
                let mut r = ResultSet::new(&[
                    ("created_on", ColumnType::Timestamp),
                    ("name", ColumnType::Text),
                    ("is_default", ColumnType::Text),
                    ("is_current", ColumnType::Text),
                    ("database_name", ColumnType::Text),
                    ("owner", ColumnType::Text),
                    ("comment", ColumnType::Text),
                    ("options", ColumnType::Text),
                    ("retention_time", ColumnType::Int),
                ]);
                let databases = match scope {
                    ShowIn::Database(n) => vec![self.database_in(p, n)?],
                    ShowIn::Current => match self.session.database {
                        Some(d) => vec![d],
                        None => self.visible_ids(p, ObjectKind::Database, None)?,
                    },
                    ShowIn::Account => self.visible_ids(p, ObjectKind::Database, None)?,
                    _ => return Err(Error::new(ErrorCode::SyntaxError, "invalid IN clause")),
                };
                let namespace = self.default_namespace();
                add_history(&mut r);
                for d in databases {
                    let db_name = self.catalog.object(d).map(|o| o.name.clone());
                    for o in visible(ObjectKind::Schema, Some(d))? {
                        if !keep(&o) {
                            continue;
                        }
                        let managed = matches!(
                            o.detail,
                            Detail::Schema {
                                managed_access: true
                            }
                        );
                        push(
                            &mut r,
                            &o,
                            vec![
                                ts(o.created_at),
                                Value::Text(o.name.as_str().into()),
                                yn(namespace.len() == 2
                                    && namespace.first() == db_name.as_ref()
                                    && namespace.get(1) == Some(&o.name)),
                                yn(self.session.schema == Some(o.id)),
                                Value::Text(self.name_of(d)),
                                self.owner_name(&o),
                                o.comment.clone().into(),
                                Value::Text(if managed { "MANAGED ACCESS" } else { "" }.into()),
                                self.retention(o.id),
                            ],
                        );
                    }
                }
                Ok(r)
            }
            ShowKind::Tables
            | ShowKind::Sequences
            | ShowKind::Functions
            | ShowKind::Stages
            | ShowKind::FileFormats
            | ShowKind::Views
            | ShowKind::MaskingPolicies
            | ShowKind::RowAccessPolicies
            | ShowKind::Tags => {
                let (okind, label) = match kind {
                    ShowKind::Sequences => (ObjectKind::Sequence, "SEQUENCE"),
                    ShowKind::Functions => (ObjectKind::Function, "FUNCTION"),
                    ShowKind::Stages => (ObjectKind::Stage, "STAGE"),
                    ShowKind::FileFormats => (ObjectKind::FileFormat, "FILE FORMAT"),
                    ShowKind::Tables => (ObjectKind::Table, "TABLE"),
                    ShowKind::Views => (ObjectKind::View, "VIEW"),
                    ShowKind::MaskingPolicies => (ObjectKind::MaskingPolicy, "MASKING_POLICY"),
                    ShowKind::RowAccessPolicies => {
                        (ObjectKind::RowAccessPolicy, "ROW_ACCESS_POLICY")
                    }
                    ShowKind::Tags => (ObjectKind::Tag, "TAG"),
                    _ => (ObjectKind::RowAccessPolicy, "ROW_ACCESS_POLICY"),
                };
                // 列の順はSnowflakeにそろえる（種類ごとに違う。sql-grammar.md の「結果の列」）。
                let cols: &[(&str, ColumnType)] = match kind {
                    ShowKind::Tables => &[
                        ("created_on", ColumnType::Timestamp),
                        ("name", ColumnType::Text),
                        ("database_name", ColumnType::Text),
                        ("schema_name", ColumnType::Text),
                        ("kind", ColumnType::Text),
                        ("comment", ColumnType::Text),
                        ("owner", ColumnType::Text),
                        ("retention_time", ColumnType::Int),
                    ],
                    ShowKind::Sequences => &[
                        ("created_on", ColumnType::Timestamp),
                        ("name", ColumnType::Text),
                        ("database_name", ColumnType::Text),
                        ("schema_name", ColumnType::Text),
                        ("next_value", ColumnType::Int),
                        ("interval", ColumnType::Int),
                        ("owner", ColumnType::Text),
                        ("comment", ColumnType::Text),
                    ],
                    ShowKind::Functions => &[
                        ("created_on", ColumnType::Timestamp),
                        ("name", ColumnType::Text),
                        ("database_name", ColumnType::Text),
                        ("schema_name", ColumnType::Text),
                        ("arguments", ColumnType::Text),
                        ("is_secure", ColumnType::Bool),
                        ("owner", ColumnType::Text),
                        ("comment", ColumnType::Text),
                    ],
                    ShowKind::Views => &[
                        ("created_on", ColumnType::Timestamp),
                        ("name", ColumnType::Text),
                        ("kind", ColumnType::Text),
                        ("database_name", ColumnType::Text),
                        ("schema_name", ColumnType::Text),
                        ("owner", ColumnType::Text),
                        ("comment", ColumnType::Text),
                        ("text", ColumnType::Text),
                        ("is_secure", ColumnType::Bool),
                        ("is_materialized", ColumnType::Bool),
                    ],
                    _ => &[
                        ("created_on", ColumnType::Timestamp),
                        ("name", ColumnType::Text),
                        ("database_name", ColumnType::Text),
                        ("schema_name", ColumnType::Text),
                        ("kind", ColumnType::Text),
                        ("owner", ColumnType::Text),
                        ("comment", ColumnType::Text),
                        ("options", ColumnType::Text),
                    ],
                };
                let mut r = ResultSet::new(cols);
                add_history(&mut r);
                for s in self.schemas_in(p, scope)? {
                    let db = self.catalog.object(s).and_then(|o| o.parent);
                    for o in visible(okind, Some(s))? {
                        if !keep(&o) {
                            continue;
                        }
                        let created = ts(o.created_at);
                        let name = Value::Text(o.name.as_str().into());
                        let database = Value::Text(db.map(|d| self.name_of(d)).unwrap_or_default());
                        let schema = Value::Text(self.name_of(s));
                        let label = Value::Text(label.into());
                        let owner = self.owner_name(&o);
                        let comment: Value = o.comment.clone().into();
                        let row = match (&o.detail, kind) {
                            (
                                Detail::Sequence {
                                    next, increment, ..
                                },
                                ShowKind::Sequences,
                            ) => vec![
                                created,
                                name,
                                database,
                                schema,
                                next.map_or(Value::Null, Value::Int),
                                Value::Int(*increment),
                                owner,
                                comment,
                            ],
                            (
                                Detail::Function {
                                    args,
                                    return_type,
                                    secure,
                                    ..
                                },
                                ShowKind::Functions,
                            ) => vec![
                                created,
                                name,
                                database,
                                schema,
                                Value::Text(format!(
                                    "{} RETURN {return_type}",
                                    routine::signature(args)
                                )),
                                Value::Bool(*secure),
                                owner,
                                comment,
                            ],
                            (_, ShowKind::Tables) => vec![
                                created,
                                name,
                                database,
                                schema,
                                label,
                                comment,
                                owner,
                                self.retention(o.id),
                            ],
                            (
                                Detail::View {
                                    secure, definition, ..
                                },
                                ShowKind::Views,
                            ) => vec![
                                created,
                                name,
                                label,
                                database,
                                schema,
                                owner,
                                comment,
                                if definition.is_empty() {
                                    Value::Null
                                } else {
                                    Value::Text(definition.clone())
                                },
                                Value::Bool(*secure),
                                Value::Bool(false),
                            ],
                            (_, ShowKind::Views) => continue,
                            (_, ShowKind::Stages | ShowKind::FileFormats) => {
                                let (kind, props) = self.storage_description(p, &o)?;
                                vec![
                                    created,
                                    name,
                                    database,
                                    schema,
                                    Value::Text(kind),
                                    owner,
                                    comment,
                                    Value::Text(
                                        props
                                            .into_iter()
                                            .map(|(k, v)| format!("{k}={v}"))
                                            .collect::<Vec<_>>()
                                            .join(", "),
                                    ),
                                ]
                            }
                            _ => vec![
                                created,
                                name,
                                database,
                                schema,
                                label,
                                owner,
                                comment,
                                Value::Text(String::new()),
                            ],
                        };
                        push(&mut r, &o, row);
                    }
                }
                Ok(r)
            }
            ShowKind::Columns => {
                let mut r = ResultSet::new(&[
                    ("table_name", ColumnType::Text),
                    ("schema_name", ColumnType::Text),
                    ("column_name", ColumnType::Text),
                    ("data_type", ColumnType::Text),
                    ("null?", ColumnType::Text),
                    ("default", ColumnType::Text),
                    ("kind", ColumnType::Text),
                    ("expression", ColumnType::Text),
                    ("comment", ColumnType::Text),
                    ("database_name", ColumnType::Text),
                ]);
                let relations: Vec<Object> = match scope {
                    ShowIn::Table(n) | ShowIn::View(n) => {
                        let k = if matches!(scope, ShowIn::Table(_)) {
                            ObjectKind::Table
                        } else {
                            ObjectKind::View
                        };
                        let id = self.catalog.resolve(p, k, self.ctx(), &object_name(n)?)?;
                        let roles = self.catalog.role_set(p)?;
                        vec![Catalog::redact(
                            roles.all(),
                            self.catalog
                                .object(id)
                                .ok_or_else(|| Error::internal("resolved object is missing"))?,
                        )]
                    }
                    other => {
                        let mut v = Vec::new();
                        for s in self.schemas_in(p, other)? {
                            v.extend(self.visible(p, ObjectKind::Table, Some(s))?);
                            v.extend(self.visible(p, ObjectKind::View, Some(s))?);
                        }
                        v
                    }
                };
                for o in relations {
                    let schema = o.parent;
                    let db = schema
                        .and_then(|s| self.catalog.object(s))
                        .and_then(|s| s.parent);
                    for c in o.detail.columns().unwrap_or(&[]) {
                        if pattern.is_some_and(|pat| !like(pat, c.name.as_str())) {
                            continue;
                        }
                        r.push(vec![
                            Value::Text(o.name.as_str().into()),
                            Value::Text(schema.map(|s| self.name_of(s)).unwrap_or_default()),
                            Value::Text(c.name.as_str().into()),
                            Value::Text(c.logical_type.clone()),
                            Value::Text(if c.nullable { "true" } else { "false" }.into()),
                            Value::Null,
                            Value::Text("COLUMN".into()),
                            Value::Null,
                            c.comment.clone().into(),
                            Value::Text(db.map(|d| self.name_of(d)).unwrap_or_default()),
                        ]);
                    }
                }
                Ok(r)
            }
        }
    }

    fn retention(&self, id: ObjectId) -> Value {
        match self
            .catalog
            .object_param(id, Param::DataRetentionTimeInDays)
        {
            ParamValue::Int(n) => Value::Int(n),
            _ => Value::Null,
        }
    }

    fn describe(
        &self,
        p: &Principal,
        ctx: NameContext,
        object_type: ObjectType,
        name: &Name,
    ) -> Result<ResultSet> {
        let kind = object_kind(object_type);
        let id = self.catalog.resolve(p, kind, ctx, &object_name(name)?)?;
        let roles = self.catalog.role_set(p)?;
        let o = Catalog::redact(
            roles.all(),
            self.catalog
                .object(id)
                .ok_or_else(|| Error::internal("resolved object is missing"))?,
        );
        match &o.detail {
            Detail::Sequence { .. } | Detail::Function { .. } => {
                Ok(routine::description(&o.detail))
            }
            Detail::Stage { .. } | Detail::FileFormat { .. } => {
                let (kind, props) = self.storage_description(p, &o)?;
                let mut rows = ResultSet::new(&[
                    ("property", ColumnType::Text),
                    ("property_value", ColumnType::Text),
                ]);
                for (k, v) in [
                    ("TYPE".into(), kind),
                    ("COMMENT".into(), o.comment.clone().unwrap_or_default()),
                ]
                .into_iter()
                .chain(props)
                {
                    rows.push(vec![Value::Text(k), Value::Text(v)]);
                }
                Ok(rows)
            }
            Detail::StorageIntegration(detail) => {
                let mut rows = ResultSet::new(&[
                    ("property", ColumnType::Text),
                    ("property_value", ColumnType::Text),
                ]);
                let locs = detail
                    .allowed_locations
                    .iter()
                    .map(|s| format!("'{}'", s.replace('\'', "''")))
                    .collect::<Vec<_>>()
                    .join(", ");
                for (k, v) in [
                    ("TYPE".into(), "EXTERNAL_STAGE".into()),
                    ("STORAGE_PROVIDER".into(), detail.provider.clone()),
                    (
                        "ENABLED".into(),
                        if detail.enabled { "true" } else { "false" }.into(),
                    ),
                    ("STORAGE_ALLOWED_LOCATIONS".into(), format!("({locs})")),
                    ("COMMENT".into(), o.comment.clone().unwrap_or_default()),
                ] {
                    rows.push(vec![Value::Text(k), Value::Text(v)]);
                }
                Ok(rows)
            }
            Detail::AiModel(detail) => {
                let mut rows = ResultSet::new(&[
                    ("property", ColumnType::Text),
                    ("property_value", ColumnType::Text),
                ]);
                let purposes = detail
                    .purposes
                    .iter()
                    .map(|purpose| purpose.name())
                    .collect::<Vec<_>>()
                    .join(", ");
                let dimension = detail.dimension.map(|n| n.to_string()).unwrap_or_default();
                for (k, v) in [
                    ("MODEL_NAME".into(), detail.model_name.clone()),
                    ("PURPOSES".into(), purposes),
                    ("DIMENSION".into(), dimension),
                    ("OWNER".into(), self.name_of(o.owner)),
                ] {
                    rows.push(vec![Value::Text(k), Value::Text(v)]);
                }
                Ok(rows)
            }
            Detail::MlModel(detail) => {
                let mut rows = ResultSet::new(&[
                    ("property", ColumnType::Text),
                    ("property_value", ColumnType::Text),
                ]);
                let season = self
                    .catalog
                    .ml_model_state(id)
                    .map(|state| state.season_length.to_string())
                    .unwrap_or_else(|| "7".to_string());
                for (k, v) in [
                    ("NAME".into(), o.name.as_str().to_string()),
                    ("KIND".into(), detail.kind.name().to_string()),
                    ("SEASON_LENGTH".into(), season),
                    ("OWNER".into(), self.name_of(o.owner)),
                    ("COMMENT".into(), o.comment.clone().unwrap_or_default()),
                ] {
                    rows.push(vec![Value::Text(k), Value::Text(v)]);
                }
                Ok(rows)
            }
            Detail::Pipe(detail) => {
                let mut rows = ResultSet::new(&[
                    ("property", ColumnType::Text),
                    ("property_value", ColumnType::Text),
                ]);
                let name_of = |id: ObjectId| self.catalog.qualified_name(id);
                for (k, v) in [
                    ("TYPE".into(), "PIPE".into()),
                    ("OWNER".into(), self.name_of(o.owner)),
                    ("WAREHOUSE".into(), name_of(detail.warehouse)),
                    ("TABLE".into(), name_of(detail.table)),
                    ("STAGE".into(), name_of(detail.stage)),
                    (
                        "PIPE_EXECUTION_PAUSED".into(),
                        if detail.paused { "true" } else { "false" }.into(),
                    ),
                    ("DEFINITION".into(), detail.body.clone()),
                    ("COMMENT".into(), o.comment.clone().unwrap_or_default()),
                ] {
                    rows.push(vec![Value::Text(k), Value::Text(v)]);
                }
                Ok(rows)
            }
            Detail::Table { columns, .. } | Detail::View { columns, .. } => {
                let mut r = ResultSet::new(&[
                    ("name", ColumnType::Text),
                    ("type", ColumnType::Text),
                    ("kind", ColumnType::Text),
                    ("null?", ColumnType::Text),
                    ("default", ColumnType::Text),
                    ("primary key", ColumnType::Text),
                    ("unique key", ColumnType::Text),
                    ("check", ColumnType::Text),
                    ("expression", ColumnType::Text),
                    ("comment", ColumnType::Text),
                    ("policy name", ColumnType::Text),
                    ("privacy domain", ColumnType::Text),
                    ("row access policy", ColumnType::Text),
                ]);
                let assignments: Vec<_> = self.catalog.assignments_on(id).collect();
                let policy_name = |policy: ObjectId| {
                    let apply = match self.catalog.object(policy).map(|o| o.kind) {
                        Some(ObjectKind::RowAccessPolicy) => Privilege::ApplyRowAccessPolicy,
                        _ => Privilege::ApplyMaskingPolicy,
                    };
                    if self.catalog.is_visible(roles.all(), policy)
                        || (self.catalog.has_account_privilege(&roles, apply)
                            && self.catalog.parents_usable(roles.all(), policy))
                    {
                        self.catalog.qualified_name(policy)
                    } else {
                        "[REDACTED]".to_string()
                    }
                };
                let keys = match &o.detail {
                    Detail::Table { keys, .. } => keys.as_slice(),
                    _ => &[],
                };
                for c in columns {
                    let has_key = |kind| {
                        keys.iter()
                            .any(|k| k.definition.kind == kind && k.fields.contains(&c.field_id))
                    };
                    let policy = assignments
                        .iter()
                        .find(|a| {
                            a.columns.first() == Some(&c.field_id)
                                && self
                                    .catalog
                                    .object(a.policy)
                                    .is_some_and(|po| po.kind == ObjectKind::MaskingPolicy)
                        })
                        .map(|a| policy_name(a.policy));
                    let row_access = assignments
                        .iter()
                        .find(|a| {
                            a.columns.contains(&c.field_id)
                                && self
                                    .catalog
                                    .object(a.policy)
                                    .is_some_and(|po| po.kind == ObjectKind::RowAccessPolicy)
                        })
                        .map(|a| policy_name(a.policy));
                    r.push(vec![
                        Value::Text(c.name.as_str().into()),
                        Value::Text(c.logical_type.clone()),
                        Value::Text("COLUMN".into()),
                        yn(c.nullable),
                        Value::Null,
                        yn(has_key(KeyKind::Primary)),
                        yn(has_key(KeyKind::Unique)),
                        Value::Null,
                        Value::Null,
                        c.comment.clone().into(),
                        policy.into(),
                        Value::Null,
                        row_access.into(),
                    ]);
                }
                Ok(r)
            }
            Detail::MaskingPolicy(d) | Detail::RowAccessPolicy(d) => {
                let mut r = ResultSet::new(&[
                    ("name", ColumnType::Text),
                    ("signature", ColumnType::Text),
                    ("return_type", ColumnType::Text),
                    ("body", ColumnType::Text),
                ]);
                // 本体は所有ロールにだけ見せる（仕様書 §8.5）。
                let body = if roles.all().contains(&o.owner) {
                    Value::Text(d.body.clone())
                } else {
                    Value::Null
                };
                r.push(vec![
                    Value::Text(o.name.as_str().into()),
                    Value::Text(format!("({})", d.signature)),
                    Value::Text(d.return_type.clone()),
                    body,
                ]);
                Ok(r)
            }
            Detail::Tag(d) => {
                let mut r = ResultSet::new(&[
                    ("name", ColumnType::Text),
                    ("owner", ColumnType::Text),
                    ("comment", ColumnType::Text),
                    ("masking_policies", ColumnType::Text),
                ]);
                let policies = d
                    .masking_policies
                    .iter()
                    .filter(|(_, id)| self.catalog.is_visible(roles.all(), **id))
                    .map(|(ty, id)| format!("{ty}={}", self.catalog.qualified_name(*id)))
                    .collect::<Vec<_>>()
                    .join(",");
                r.push(vec![
                    Value::Text(o.name.as_str().into()),
                    self.owner_name(&o),
                    o.comment.clone().into(),
                    Value::Text(policies),
                ]);
                Ok(r)
            }
            Detail::User(d) => {
                let mut r = ResultSet::new(&[
                    ("property", ColumnType::Text),
                    ("value", ColumnType::Text),
                    ("default", ColumnType::Text),
                    ("description", ColumnType::Text),
                ]);
                let text = |v: Option<String>| v.map_or(Value::Null, Value::Text);
                let rows: Vec<(&str, Value, Value, &str)> = vec![
                    (
                        "NAME",
                        Value::Text(o.name.as_str().into()),
                        Value::Null,
                        "Name",
                    ),
                    (
                        "LOGIN_NAME",
                        Value::Text(d.login_name.clone()),
                        Value::Text(o.name.as_str().into()),
                        "Login name of the user",
                    ),
                    (
                        "DISPLAY_NAME",
                        text(d.display_name.clone()),
                        Value::Null,
                        "Display name of the user",
                    ),
                    (
                        "EMAIL",
                        text(d.email.clone()),
                        Value::Null,
                        "Email address of the user",
                    ),
                    (
                        "COMMENT",
                        text(o.comment.clone()),
                        Value::Null,
                        "User comment",
                    ),
                    (
                        "DISABLED",
                        Value::Text(if d.disabled { "true" } else { "false" }.into()),
                        Value::Text("false".into()),
                        "Whether the user is disabled",
                    ),
                    (
                        "EXTERNAL_ID_ISSUER",
                        Value::Text(d.external_id.issuer.clone()),
                        Value::Null,
                        "Issuer (iss) of the linked external ID",
                    ),
                    (
                        "EXTERNAL_ID_SUBJECT",
                        Value::Text(d.external_id.subject.clone()),
                        Value::Null,
                        "Subject (sub) of the linked external ID",
                    ),
                    (
                        "DEFAULT_WAREHOUSE",
                        text(d.default_warehouse.as_ref().map(|w| w.as_str().to_string())),
                        Value::Null,
                        "Default warehouse for the user",
                    ),
                    (
                        "DEFAULT_NAMESPACE",
                        text(d.default_namespace.as_ref().map(|n| n.to_sql())),
                        Value::Null,
                        "Default database and schema for the user",
                    ),
                    (
                        "DEFAULT_ROLE",
                        text(d.default_role.as_ref().map(|r| r.as_str().to_string())),
                        Value::Null,
                        "Primary default role for the user",
                    ),
                    (
                        "DEFAULT_SECONDARY_ROLES",
                        Value::Text(secondary_roles_text(&d.default_secondary_roles)),
                        Value::Text("[\"ALL\"]".into()),
                        "Secondary default roles for the user",
                    ),
                    (
                        "OWNER",
                        self.owner_name(&o),
                        Value::Null,
                        "Role that owns the user",
                    ),
                ];
                for (property, value, default, description) in rows {
                    r.push(vec![
                        Value::Text(property.into()),
                        value,
                        default,
                        Value::Text(description.into()),
                    ]);
                }
                Ok(r)
            }
            _ => {
                let mut r = ResultSet::new(&[
                    ("created_on", ColumnType::Timestamp),
                    ("name", ColumnType::Text),
                    ("kind", ColumnType::Text),
                    ("owner", ColumnType::Text),
                    ("comment", ColumnType::Text),
                ]);
                r.push(vec![
                    ts(o.created_at),
                    Value::Text(o.name.as_str().into()),
                    Value::Text(o.kind.keyword().into()),
                    self.owner_name(&o),
                    o.comment.clone().into(),
                ]);
                Ok(r)
            }
        }
    }
}

/// ポリシーの引数の型（`"VAL" VARCHAR, N NUMBER(10,2)` から `["VARCHAR", "NUMBER(10,2)"]`）。
fn signature_types(signature: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut quoted = false;
    let mut current = String::new();
    for ch in signature.chars() {
        match ch {
            '"' => quoted = !quoted,
            '(' if !quoted => depth += 1,
            ')' if !quoted => depth = depth.saturating_sub(1),
            ',' if !quoted && depth == 0 => {
                out.push(std::mem::take(&mut current));
                continue;
            }
            _ => {}
        }
        current.push(ch);
    }
    out.push(current);
    out.iter()
        .map(|piece| {
            let piece = piece.trim();
            // 先頭の引数名（引用符付きなら閉じる引用符まで）を除いた残りが型。
            let rest = if let Some(after) = piece.strip_prefix('"') {
                let mut chars = after.char_indices();
                let mut end = after.len();
                while let Some((i, c)) = chars.next() {
                    if c == '"' {
                        if after[i + 1..].starts_with('"') {
                            chars.next();
                            continue;
                        }
                        end = i + 1;
                        break;
                    }
                }
                &after[end..]
            } else {
                piece.split_once(char::is_whitespace).map_or("", |(_, r)| r)
            };
            rest.trim().to_ascii_uppercase()
        })
        .collect()
}

/// VARIANT / OBJECT / ARRAY are parameterless logical types.
fn check_type_parameters(ty: &str) -> Result<()> {
    let upper = ty.trim().to_ascii_uppercase();
    let (base, args) = match upper.find('(') {
        Some(i) => (upper[..i].trim(), Some(&upper[i + 1..])),
        None => (upper.as_str(), None),
    };
    if matches!(base, "VARIANT" | "OBJECT" | "ARRAY") && args.is_some() {
        return Err(Error::new(
            ErrorCode::SyntaxError,
            format!("invalid type: {ty}"),
        ));
    }
    Ok(())
}

/// 型の系統（比べられない型は `None`）。
fn type_family(ty: &str) -> Option<&'static str> {
    let base = ty
        .split('(')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_uppercase();
    Some(match base.as_str() {
        "NUMBER" | "DECIMAL" | "NUMERIC" | "INT" | "INTEGER" | "BIGINT" | "SMALLINT"
        | "TINYINT" | "BYTEINT" | "FLOAT" | "FLOAT4" | "FLOAT8" | "DOUBLE" | "DOUBLE PRECISION"
        | "REAL" => "NUMBER",
        "VARCHAR" | "STRING" | "TEXT" | "CHAR" | "CHARACTER" | "CHARACTER VARYING" => "TEXT",
        "BOOLEAN" => "BOOLEAN",
        "DATE" => "DATE",
        "TIME" => "TIME",
        "TIMESTAMP" | "TIMESTAMP_NTZ" | "TIMESTAMP_LTZ" | "TIMESTAMP_TZ" | "DATETIME" => {
            "TIMESTAMP"
        }
        "BINARY" | "VARBINARY" => "BINARY",
        "VARIANT" => "VARIANT",
        "OBJECT" => "OBJECT",
        "ARRAY" => "ARRAY",
        _ => return None,
    })
}

fn no_db() -> Error {
    Error::new(
        ErrorCode::NoCurrentDatabase,
        "Cannot perform operation. This session does not have a current database.",
    )
}

fn no_schema() -> Error {
    Error::new(
        ErrorCode::NoCurrentSchema,
        "Cannot perform operation. This session does not have a current schema.",
    )
}

/// `DEFAULT_SECONDARY_ROLES` の表示（Snowflakeと同じく `["ALL"]` か `[]`）。
fn secondary_roles_text(v: &DefaultSecondaryRoles) -> String {
    match v {
        DefaultSecondaryRoles::All => "[\"ALL\"]".into(),
        DefaultSecondaryRoles::None => "[]".into(),
    }
}

fn yn(b: bool) -> Value {
    Value::Text(if b { "Y" } else { "N" }.into())
}

fn title_case(keyword: &str) -> String {
    keyword
        .split(' ')
        .map(|w| {
            let mut c = w.chars();
            match c.next() {
                Some(f) => f.to_uppercase().collect::<String>() + &c.as_str().to_lowercase(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn retention(days: Option<i64>) -> Params {
    let mut p = Params::new();
    if let Some(d) = days {
        p.insert(Param::DataRetentionTimeInDays, ParamValue::Int(d));
    }
    p
}

fn target_name(on: &GrantOn) -> Result<TargetName> {
    match on {
        GrantOn::Account => Ok(TargetName::Account),
        GrantOn::Object {
            object_type, name, ..
        } => Ok(TargetName::Object {
            kind: object_kind(*object_type),
            name: object_name(name)?,
        }),
        _ => Err(Error::new(ErrorCode::SyntaxError, "invalid grant target")),
    }
}

fn warehouse_options(o: &WarehouseOptions) -> Result<warehouse::WarehouseOptions> {
    let size = match &o.size {
        Some(s) => Some(WarehouseSize::from_name(s).ok_or_else(|| {
            Error::new(
                ErrorCode::InvalidParameterValue,
                format!("Invalid value '{s}' for WAREHOUSE_SIZE."),
            )
        })?),
        None => None,
    };
    Ok(warehouse::WarehouseOptions {
        size,
        auto_suspend: o.auto_suspend,
        auto_resume: o.auto_resume,
        initially_suspended: o.initially_suspended,
        max_concurrency_level: o.max_concurrency_level,
    })
}

/// `ALTER WAREHOUSE ... SET | UNSET` を、コアの変更にする。`UNSET` は作成時の既定値に戻す（仕様書 §6.1）。
fn warehouse_changes(change: &WarehouseChange) -> Result<Vec<CoreWarehouseChange>> {
    use CoreWarehouseChange as C;
    match change {
        WarehouseChange::Set { options, params } => {
            let o = warehouse_options(options)?;
            let mut out = Vec::new();
            if let Some(size) = o.size {
                out.push(C::Size(size));
            }
            if let Some(v) = o.auto_suspend {
                out.push(C::AutoSuspend(v));
            }
            if let Some(v) = o.auto_resume {
                out.push(C::AutoResume(v));
            }
            if let Some(v) = o.initially_suspended {
                out.push(C::InitiallySuspended(v));
            }
            if let Some(v) = o.max_concurrency_level {
                out.push(C::MaxConcurrencyLevel(v));
            }
            if let Some(v) = &options.comment {
                out.push(C::Comment(Some(v.clone())));
            }
            for (n, v) in params {
                out.push(C::Param(param(n)?, Some(param_value(v))));
            }
            Ok(out)
        }
        WarehouseChange::Unset(names) => names
            .iter()
            .map(|n| {
                Ok(match n.as_str() {
                    "WAREHOUSE_SIZE" => C::Size(WarehouseSize::XSmall),
                    "AUTO_SUSPEND" => C::AutoSuspend(Some(Warehouse::DEFAULT_AUTO_SUSPEND)),
                    "AUTO_RESUME" => C::AutoResume(true),
                    "INITIALLY_SUSPENDED" => C::InitiallySuspended(false),
                    "MAX_CONCURRENCY_LEVEL" => {
                        C::MaxConcurrencyLevel(Warehouse::DEFAULT_MAX_CONCURRENCY_LEVEL)
                    }
                    "COMMENT" => C::Comment(None),
                    _ => C::Param(param(n)?, None),
                })
            })
            .collect(),
        WarehouseChange::Suspend
        | WarehouseChange::Resume { .. }
        | WarehouseChange::AbortAllQueries => Err(Error::internal("not an attribute change")),
        WarehouseChange::SetResourceMonitor { .. } | WarehouseChange::UnsetResourceMonitor => Err(
            Error::internal("resource monitor assignment is handled separately"),
        ),
    }
}

fn container_changes(change: &ContainerChange) -> Result<Vec<CoreContainerChange>> {
    use CoreContainerChange as C;
    Ok(match change {
        ContainerChange::Set { comment, params } => {
            let mut out = Vec::new();
            if let Some(v) = comment {
                out.push(C::Comment(Some(v.clone())));
            }
            for (n, v) in params {
                out.push(C::Param(param(n)?, Some(param_value(v))));
            }
            out
        }
        ContainerChange::Unset(names) => names
            .iter()
            .map(|n| {
                Ok(match n.as_str() {
                    "COMMENT" => C::Comment(None),
                    _ => C::Param(param(n)?, None),
                })
            })
            .collect::<Result<_>>()?,
        ContainerChange::ManagedAccess(on) => vec![C::ManagedAccess(*on)],
    })
}

fn warehouse_size_name(size: WarehouseSize) -> &'static str {
    size.name()
}

fn warehouse_state(w: &Warehouse) -> &'static str {
    w.state.name()
}

/// 権限の名前（テストと表示用）。
pub fn privilege_name(p: Privilege) -> &'static str {
    p.name()
}

/// 論理型の分類（型の拡大の判定用。Icebergの型と同じ分け方。仕様書 §10.1）。
#[derive(PartialEq, Eq)]
pub(crate) enum TypeClass {
    Decimal {
        precision: u32,
        scale: u32,
    },
    Long,
    Double,
    /// 長さ（省略は最大）。
    Text(Option<u32>),
    Other(String),
}

pub(crate) fn type_class(logical: &str) -> TypeClass {
    let upper = logical.trim().to_ascii_uppercase();
    let (base, args) = match upper.find('(') {
        Some(i) => (
            upper[..i].trim().to_string(),
            upper[i + 1..].trim_end_matches(')').to_string(),
        ),
        None => (upper.clone(), String::new()),
    };
    let nums: Vec<u32> = args
        .split(',')
        .filter_map(|s| s.trim().parse::<u32>().ok())
        .collect();
    match base.as_str() {
        "NUMBER" | "DECIMAL" | "NUMERIC" => TypeClass::Decimal {
            precision: nums.first().copied().unwrap_or(38),
            scale: nums.get(1).copied().unwrap_or(0),
        },
        "INT" | "INTEGER" | "BIGINT" | "SMALLINT" | "TINYINT" | "BYTEINT" => TypeClass::Long,
        "FLOAT" | "FLOAT4" | "FLOAT8" | "DOUBLE" | "DOUBLE PRECISION" | "REAL" => TypeClass::Double,
        "VARCHAR" | "STRING" | "TEXT" | "CHAR" | "CHARACTER" => {
            TypeClass::Text(nums.first().copied())
        }
        _ => TypeClass::Other(upper),
    }
}

/// `SET DATA TYPE` は拡大だけ（仕様書 §9.6: 精度を上げる数値、長さを延ばす文字列。尺度は変えない）。
/// `SHOW ... STARTS WITH '...' LIMIT n FROM '...'` を名前（`name` の列）に当てる。行の順は変えない
/// （Snowflakeと同じく、`FROM` は名前が辞書順でその文字列より後ろの行だけを返す）。
pub fn paginate(mut r: ResultSet, page: &ShowPage) -> Result<ResultSet> {
    if page.starts_with.is_none() && page.limit.is_none() && page.from.is_none() {
        return Ok(r);
    }
    let i = r
        .columns
        .iter()
        .position(|c| c.name == "name")
        .ok_or_else(|| Error::internal("SHOW result without a name column"))?;
    let name_of = |row: &Vec<Value>| match &row[i] {
        Value::Text(s) => s.clone(),
        _ => String::new(),
    };
    r.rows.retain(|row| {
        let name = name_of(row);
        page.starts_with
            .as_ref()
            .is_none_or(|prefix| name.starts_with(prefix.as_str()))
            && page
                .from
                .as_ref()
                .is_none_or(|from| name.as_str() > from.as_str())
    });
    if let Some(limit) = page.limit {
        r.rows.truncate(limit as usize);
    }
    Ok(r)
}

fn check_widening(from: &str, to: &str) -> Result<()> {
    let ok = match (type_class(from), type_class(to)) {
        (
            TypeClass::Decimal {
                precision: p1,
                scale: s1,
            },
            TypeClass::Decimal {
                precision: p2,
                scale: s2,
            },
        ) => s1 == s2 && p2 >= p1,
        (TypeClass::Long, TypeClass::Long) | (TypeClass::Double, TypeClass::Double) => true,
        (TypeClass::Text(a), TypeClass::Text(b)) => match (a, b) {
            (_, None) => true,
            (None, Some(_)) => false,
            (Some(a), Some(b)) => b >= a,
        },
        (a, b) => a == b,
    };
    if ok {
        Ok(())
    } else {
        Err(Error::new(
            ErrorCode::InvalidParameterValue,
            format!("Cannot change column type from {from} to {to}: only widening is supported."),
        ))
    }
}
