//! ウェアハウスの文の束縛（仕様書 §3.4、§4.3の13、§8）。
//!
//! 制御プレーンが文の開始時に、名前を解決し、認可を確定してから、ウェアハウスに送る形
//! （[`WarehouseRequest`]）を作る。エンジンは論理名の正本を持たず、受け取った束縛だけで実行する。
//!
//! - 識別子を正規化する。引用符なしは大文字にして引用符で囲み、エンジンが大文字・小文字を区別して
//!   比べても同じ意味になるようにする（エンジンは識別子の正規化を無効にしている）。
//! - テーブル・ビューの名前は `"DB"."SCHEMA"."NAME"` の完全な名前に書き換え、束縛の名前と揃える。
//! - ビューの中は所有ロールの権限で解決する（definer）。ポリシーの本体の中のマッピングテーブルは、
//!   ポリシーの所有ロールの権限で解決する。ポリシーは常に実行者のロールで評価する（エンジンが行う）。

mod routine;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;

use shirokuma_contracts::command::Command;
use shirokuma_contracts::result::ResultSet;
use shirokuma_contracts::scope::{
    MaskBinding, PolicyArgBinding, PolicyBindings, RowAccessBinding, SecurityContext, TableBinding,
    ViewBinding, WarehouseRequest,
};
use shirokuma_core::catalog::{Catalog, Detail, GrantTarget, NameContext, Principal, RoleSet};
use shirokuma_core::error::{Error, ErrorCode, Result};
use shirokuma_core::id::ObjectId;
use shirokuma_core::ident::{Ident, ObjectName};
use shirokuma_core::kind::ObjectKind;
use shirokuma_core::privilege::Privilege;
use shirokuma_core::session::Session;
use sqlparser::ast::{
    AssignmentTarget, Expr, Ident as SqlIdent, JoinConstraint, ObjectName as SqlObjectName,
    ObjectNamePart, Query, Select, SelectItem, Statement, TableAlias, TableFactor, TableObject,
    VisitMut, VisitorMut,
};

use crate::analyze;
use crate::classify::{normalize_ident, normalize_name};
use crate::control::{physical_namespace, physical_table};
use crate::names::ident;
use crate::query;

/// 束縛の結果。
#[derive(Clone, PartialEq, Debug)]
pub enum Bound {
    /// ウェアハウスで実行する。
    Request(WarehouseRequest),
    /// 実行するまでもなく終わった（`TRUNCATE IF EXISTS` で対象がない場合など）。
    Done(ResultSet),
}

/// 1つの文で作る束縛（テーブル・ビュー）の数の上限。
const MAX_BINDINGS: usize = 1000;

/// 入れ子のビュー・ポリシーの深さの上限。
const MAX_DEPTH: usize = 16;

/// ウェアハウスの文を束縛する。`operation_id` は書き込みの文の操作ID。
pub fn bind(
    catalog: &Catalog,
    session: &Session,
    statement: &analyze::Statement,
    operation_id: Option<String>,
) -> Result<Bound> {
    bind_guarded(catalog, session, statement, operation_id, &|_| Ok(()))
}

/// Run the account's quarantine check after authorizing the actual write target.
pub fn bind_guarded(
    catalog: &Catalog,
    session: &Session,
    statement: &analyze::Statement,
    operation_id: Option<String>,
    check_write: &dyn Fn(ObjectId) -> Result<()>,
) -> Result<Bound> {
    bind_with_history(
        catalog,
        session,
        statement,
        operation_id,
        check_write,
        &|_, _| Err(history_unsupported()),
        None,
    )
}

fn history_unsupported() -> Error {
    Error::new(
        ErrorCode::FeatureNotSupported,
        "Time Travel is available on base tables in SELECT queries only.",
    )
}

type HistoryResolver<'a> = dyn Fn(ObjectId, crate::time_travel::Selector) -> Result<shirokuma_contracts::scope::HistoricalRead>
    + 'a;

/// The caller provides a single statement clock and access to the commit journal.
pub fn bind_with_history(
    catalog: &Catalog,
    session: &Session,
    statement: &analyze::Statement,
    operation_id: Option<String>,
    check_write: &dyn Fn(ObjectId) -> Result<()>,
    history: &HistoryResolver<'_>,
    started_ms: Option<i64>,
) -> Result<Bound> {
    let principal = catalog.principal(session);
    let roles = catalog.role_set(&principal)?;
    check_warehouse(catalog, session, &roles)?;
    let name_of = |id: Option<ObjectId>| {
        id.and_then(|i| catalog.object(i))
            .map(|o| o.name.as_str().to_string())
    };
    let binder = Binder {
        started_ms,
        history,
        check_write,
        catalog,
        timezone: catalog
            .session_param(session, shirokuma_core::param::Param::Timezone)
            .display(),
        invoker: &roles,
        budget: Cell::new(MAX_BINDINGS),
        sequences: RefCell::default(),
        protected_function: Cell::new(false),
        functions: RefCell::default(),
        sequence_calls: RefCell::default(),
        profile_owners: RefCell::default(),
        object_versions: RefCell::default(),
        time_dependent_policy: Cell::new(false),
        // 文の開始時のセッションの文脈。ビュー・ポリシーの中でも実行者のセッションの値を使う（Snowflakeと同じ）。
        context: vec![
            ("CURRENT_DATABASE", name_of(session.database)),
            ("CURRENT_SCHEMA", name_of(session.schema)),
            ("CURRENT_WAREHOUSE", name_of(session.warehouse)),
            (
                "CURRENT_ACCOUNT",
                Some(catalog.account_name().as_str().to_string()),
            ),
        ],
    };
    let ctx = session.name_context();
    let (sql, tables, views) = match statement {
        analyze::Statement::Command(Command::CopyInto { spec }) => {
            let id = catalog.resolve(
                &principal,
                ObjectKind::Table,
                ctx,
                &crate::names::object_name(&spec.target)?,
            )?;
            catalog.check_privilege(&principal, id, Privilege::Insert)?;
            check_write(id)?;
            let (canonical, quoted) = binder.canonical(id)?;
            let binding = binder.table_binding(id, canonical, 0)?;
            // Shape-only target for frozen DML planning. The engine receives typed
            // COPY input separately, never interpolated file contents.
            (
                format!("INSERT INTO {quoted} SELECT NULL WHERE FALSE"),
                vec![binding],
                vec![],
            )
        }
        analyze::Statement::Command(Command::Truncate { if_exists, name }) => {
            let name = crate::names::object_name(name)?;
            let id = match catalog.resolve(&principal, ObjectKind::Table, ctx, &name) {
                Ok(id) => id,
                Err(e) if e.code == ErrorCode::ObjectNotFound && *if_exists => {
                    return Ok(Bound::Done(ResultSet::status(format!(
                        "{} does not exist, statement succeeded.",
                        name.name().as_str()
                    ))));
                }
                Err(e) => return Err(e),
            };
            catalog.check_privilege(&principal, id, Privilege::Truncate)?;
            check_write(id)?;
            let (canonical, quoted) = binder.canonical(id)?;
            let binding = binder.table_binding(id, canonical, 0)?;
            (
                format!("TRUNCATE TABLE {quoted}"),
                vec![binding],
                Vec::new(),
            )
        }
        analyze::Statement::Command(_) => {
            return Err(Error::internal(
                "control-plane statement passed to the binder",
            ));
        }
        analyze::Statement::Query(stmt) => {
            let mut stmt = stmt.as_ref().clone();
            let target = write_target(&stmt)?;
            let mut r = Rewriter::new(&binder, principal.clone(), ctx, 0);
            r.system_read = matches!(stmt, Statement::Query(_));
            r.target = target;
            r.rewrite(&mut stmt)?;
            if binder.protected_function.get() && matches!(stmt, Statement::Explain { .. }) {
                return Err(Error::new(ErrorCode::PolicyViolation, REDACTED_ERROR));
            }
            (stmt.to_string(), r.tables, r.views)
        }
    };
    // 過去の台帳は保存済みの束縛と同一でなければ再生できない。書き込みに表示用データを足さない。
    let read = matches!(statement, analyze::Statement::Query(stmt) if matches!(stmt.as_ref(), Statement::Query(_)));
    if operation_id.is_some() || !read {
        binder.profile_owners.borrow_mut().clear();
    } else {
        for view in &views {
            if view.bindings.iter().any(|b| b.namespace == "__audit__") {
                binder
                    .profile_owners
                    .borrow_mut()
                    .remove(&format!("view:{}", view.name));
            }
        }
    }
    Ok(Bound::Request(WarehouseRequest {
        profile_owners: binder
            .profile_owners
            .into_inner()
            .into_iter()
            .map(|(key, ids)| (key, ids.into_iter().collect()))
            .collect(),
        sql,
        bindings: tables,
        views,
        security: Box::new(SecurityContext {
            sequences: binder.sequences.into_inner(),
            protected_function: binder.protected_function.get(),
            functions: binder.functions.into_inner(),
            ..security_context(catalog, session, &roles)
        }),
        operation_id,
        child_id: 0,
        result_authorization: if read {
            Some(Box::new(shirokuma_contracts::scope::ResultAuthorization {
                user_id: format!("{:032x}", session.user.0),
                primary_role_id: format!("{:032x}", roles.primary().0),
                effective_role_ids: roles
                    .all()
                    .iter()
                    .map(|id| format!("{:032x}", id.0))
                    .collect(),
                grants_version: catalog.grants_version(),
                object_versions: binder
                    .object_versions
                    .into_inner()
                    .into_iter()
                    .map(|(id, v)| (format!("{:032x}", id.0), v))
                    .collect(),
                time_dependent_policy: binder.time_dependent_policy.get(),
            }))
        } else {
            None
        },
        rows_per_resultset: match catalog
            .session_param(session, shirokuma_core::param::Param::RowsPerResultset)
        {
            shirokuma_core::param::ParamValue::Int(n) => n as u64,
            _ => return Err(Error::internal("ROWS_PER_RESULTSET must be an integer")),
        },
    }))
}

/// 実行者の文脈（`CURRENT_ROLE()`・`IS_ROLE_IN_SESSION()` とポリシーの評価に使う）。
pub fn security_context(catalog: &Catalog, session: &Session, roles: &RoleSet) -> SecurityContext {
    let name = |id: ObjectId| {
        catalog
            .object(id)
            .map(|o| o.name.as_str().to_string())
            .unwrap_or_default()
    };
    use shirokuma_core::param::Param::*;
    let formats = [
        Timezone,
        DateInputFormat,
        DateOutputFormat,
        TimestampInputFormat,
        TimestampOutputFormat,
        BinaryInputFormat,
        BinaryOutputFormat,
    ]
    .into_iter()
    .map(|p| {
        (
            p.name().to_string(),
            catalog.session_param(session, p).display(),
        )
    })
    .collect();
    SecurityContext {
        sequences: Default::default(),
        functions: Default::default(),
        protected_function: false,
        formats,
        user: name(session.user),
        role: name(roles.primary()),
        roles: roles.all().iter().map(|r| name(*r)).collect(),
    }
}

/// 現在のウェアハウスがあり、使えるか（`USAGE`）。
/// セッションのウェアハウスを、有効なロールの集合で使えるか（ウェアハウスの文と、Iceberg側のテーブルの作成で
/// Containerを起こす前に確かめる）。
pub fn check_warehouse(catalog: &Catalog, session: &Session, roles: &RoleSet) -> Result<()> {
    let usable = session.warehouse.is_some_and(|w| {
        catalog.is_live(w)
            && catalog.is_visible(roles.all(), w)
            && catalog.holds(roles.all(), GrantTarget::Object(w), Privilege::Usage)
    });
    if usable {
        Ok(())
    } else {
        Err(Error::new(
            ErrorCode::NoCurrentWarehouse,
            "No active warehouse selected in the current session. Select an active warehouse with the 'use warehouse' command.",
        ))
    }
}

/// 書き込みの対象の名前と、要る権限。
fn write_target(stmt: &Statement) -> Result<Option<(Vec<String>, Vec<Privilege>)>> {
    let name_of = |n: &SqlObjectName| {
        normalize_name(n)
            .ok_or_else(|| Error::new(ErrorCode::SyntaxError, format!("invalid table name '{n}'")))
    };
    Ok(match stmt {
        Statement::Insert(i) => match &i.table {
            TableObject::TableName(n) => Some((
                name_of(n)?,
                if i.overwrite {
                    vec![Privilege::Insert, Privilege::Delete]
                } else {
                    vec![Privilege::Insert]
                },
            )),
            other => {
                return Err(Error::new(
                    ErrorCode::FeatureNotSupported,
                    format!("INSERT INTO {other} is not supported."),
                ));
            }
        },
        Statement::Merge(m) => {
            use sqlparser::ast::MergeAction;
            let TableFactor::Table {
                name, args: None, ..
            } = &m.table
            else {
                return Err(Error::new(
                    ErrorCode::FeatureNotSupported,
                    "MERGE target must be a table.",
                ));
            };
            // Matching reveals target rows. Every clause must be authorized,
            // including branches that will not be taken for this input.
            let mut privs = vec![Privilege::Select];
            for clause in &m.clauses {
                let p = match clause.action {
                    MergeAction::Update(_) => Privilege::Update,
                    MergeAction::Delete { .. } => Privilege::Delete,
                    MergeAction::Insert(_) => Privilege::Insert,
                };
                if !privs.contains(&p) {
                    privs.push(p);
                }
            }
            Some((name_of(name)?, privs))
        }
        Statement::Update(u) => {
            let TableFactor::Table { name, .. } = &u.table.relation else {
                return Err(Error::new(
                    ErrorCode::FeatureNotSupported,
                    "UPDATE target must be a table.",
                ));
            };
            let mut privs = vec![Privilege::Update];
            // 条件や右辺で列を読むなら `SELECT` も要る（仕様書 §9.11）。
            if u.selection.is_some()
                || u.from.is_some()
                || u.assignments.iter().any(|a| reads_columns(&a.value))
            {
                privs.push(Privilege::Select);
            }
            Some((name_of(name)?, privs))
        }
        Statement::Delete(d) => {
            let tables = match &d.from {
                sqlparser::ast::FromTable::WithFromKeyword(t)
                | sqlparser::ast::FromTable::WithoutKeyword(t) => t,
            };
            let [first] = tables.as_slice() else {
                return Err(Error::new(
                    ErrorCode::FeatureNotSupported,
                    "DELETE from more than one table is not supported.",
                ));
            };
            let TableFactor::Table { name, .. } = &first.relation else {
                return Err(Error::new(
                    ErrorCode::FeatureNotSupported,
                    "DELETE target must be a table.",
                ));
            };
            let mut privs = vec![Privilege::Delete];
            if d.selection.is_some() || d.using.is_some() {
                privs.push(Privilege::Select);
            }
            Some((name_of(name)?, privs))
        }
        Statement::Explain { statement, .. } => write_target(statement)?,
        _ => None,
    })
}

/// 式が列を読むか。
fn reads_columns(e: &Expr) -> bool {
    struct V(bool);
    impl sqlparser::ast::Visitor for V {
        type Break = ();
        fn pre_visit_expr(&mut self, e: &Expr) -> ControlFlow<()> {
            if matches!(e, Expr::Identifier(_) | Expr::CompoundIdentifier(_)) {
                self.0 = true;
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(())
        }
        fn pre_visit_relation(&mut self, _: &SqlObjectName) -> ControlFlow<()> {
            self.0 = true;
            ControlFlow::Break(())
        }
    }
    let mut v = V(false);
    let _ = sqlparser::ast::Visit::visit(e, &mut v);
    v.0
}

struct Binder<'a> {
    started_ms: Option<i64>,
    history: &'a HistoryResolver<'a>,
    check_write: &'a dyn Fn(ObjectId) -> Result<()>,
    timezone: String,
    catalog: &'a Catalog,
    /// 実行者の有効なロール（ビュー・ポリシーの所有者かの判定に使う）。
    invoker: &'a RoleSet,
    /// エンジンが持たないコンテキスト関数の値（束縛のときに文字列に置き換える）。
    context: Vec<(&'static str, Option<String>)>,
    /// 文全体で作れる束縛の残りの数（共有する依存先を持つビューの入れ子で、束縛が指数的に増えるのを防ぐ）。
    budget: Cell<usize>,
    sequences: RefCell<BTreeMap<String, u64>>,
    sequence_calls: RefCell<BTreeSet<String>>,
    protected_function: Cell<bool>,
    functions: RefCell<BTreeMap<String, shirokuma_contracts::scope::SqlFunction>>,
    profile_owners: RefCell<BTreeMap<String, BTreeSet<String>>>,
    object_versions: RefCell<BTreeMap<ObjectId, u64>>,
    time_dependent_policy: Cell<bool>,
}

fn quoted_ident(v: &str) -> SqlIdent {
    SqlIdent::with_quote('"', v)
}

/// 正規化した識別子に置き換える（引用符なしは大文字にして引用符で囲む）。
fn normalize_in_place(i: &mut SqlIdent) {
    if i.quote_style != Some('"') {
        *i = quoted_ident(&normalize_ident(i));
    }
}

fn normalize_object_name(n: &mut SqlObjectName) {
    for p in &mut n.0 {
        if let ObjectNamePart::Identifier(i) = p {
            normalize_in_place(i);
        }
    }
}

/// `* EXCLUDE ... | EXCEPT ... | REPLACE (... AS c) | RENAME (c AS d)` の列名（式は式の訪問で正規化する）。
fn normalize_wildcard_options(o: &mut sqlparser::ast::WildcardAdditionalOptions) {
    use sqlparser::ast::{ExcludeSelectItem, RenameSelectItem};
    match &mut o.opt_exclude {
        Some(ExcludeSelectItem::Single(n)) => normalize_object_name(n),
        Some(ExcludeSelectItem::Multiple(ns)) => ns.iter_mut().for_each(normalize_object_name),
        None => {}
    }
    if let Some(e) = &mut o.opt_except {
        normalize_in_place(&mut e.first_element);
        e.additional_elements
            .iter_mut()
            .for_each(normalize_in_place);
    }
    if let Some(r) = &mut o.opt_replace {
        for item in &mut r.items {
            normalize_in_place(&mut item.column_name);
        }
    }
    let renames: &mut [sqlparser::ast::IdentWithAlias] = match &mut o.opt_rename {
        Some(RenameSelectItem::Single(r)) => std::slice::from_mut(r),
        Some(RenameSelectItem::Multiple(rs)) => rs,
        None => &mut [],
    };
    for r in renames {
        normalize_in_place(&mut r.ident);
        normalize_in_place(&mut r.alias);
    }
}

/// `OVER w`・`OVER (w ...)` の窓の名前。
fn normalize_window_type(w: &mut sqlparser::ast::WindowType) {
    match w {
        sqlparser::ast::WindowType::NamedWindow(n) => normalize_in_place(n),
        sqlparser::ast::WindowType::WindowSpec(spec) => {
            if let Some(n) = &mut spec.window_name {
                normalize_in_place(n);
            }
        }
    }
}

/// 結合の条件（条件を持つすべての結合の種類。半結合・反結合・ASOFを含む）。
pub(crate) fn join_constraint(op: &sqlparser::ast::JoinOperator) -> Option<&JoinConstraint> {
    use sqlparser::ast::JoinOperator as J;
    match op {
        J::Join(c)
        | J::Inner(c)
        | J::Left(c)
        | J::LeftOuter(c)
        | J::Right(c)
        | J::RightOuter(c)
        | J::FullOuter(c)
        | J::CrossJoin(c)
        | J::Semi(c)
        | J::LeftSemi(c)
        | J::RightSemi(c)
        | J::Anti(c)
        | J::LeftAnti(c)
        | J::RightAnti(c)
        | J::StraightJoin(c)
        | J::AsOf { constraint: c, .. } => Some(c),
        _ => None,
    }
}

fn join_constraint_mut(op: &mut sqlparser::ast::JoinOperator) -> Option<&mut JoinConstraint> {
    use sqlparser::ast::JoinOperator as J;
    match op {
        J::Join(c)
        | J::Inner(c)
        | J::Left(c)
        | J::LeftOuter(c)
        | J::Right(c)
        | J::RightOuter(c)
        | J::FullOuter(c)
        | J::CrossJoin(c)
        | J::Semi(c)
        | J::LeftSemi(c)
        | J::RightSemi(c)
        | J::Anti(c)
        | J::LeftAnti(c)
        | J::RightAnti(c)
        | J::StraightJoin(c)
        | J::AsOf { constraint: c, .. } => Some(c),
        _ => None,
    }
}

/// 結合の `USING (...)` の列を正規化する。
fn normalize_join_columns(t: &mut sqlparser::ast::TableWithJoins) {
    for j in &mut t.joins {
        if let Some(JoinConstraint::Using(cols)) = join_constraint_mut(&mut j.join_operator) {
            for c in cols {
                normalize_object_name(c);
            }
        }
    }
}

fn normalize_alias(a: &mut Option<TableAlias>) {
    if let Some(a) = a {
        normalize_in_place(&mut a.name);
        for c in &mut a.columns {
            normalize_in_place(&mut c.name);
        }
    }
}

impl Binder<'_> {
    fn spend(&self) -> Result<()> {
        let left = self.budget.get();
        if left == 0 {
            return Err(Error::new(
                ErrorCode::FeatureNotSupported,
                format!(
                    "The statement references too many tables and views through nested definitions (more than {MAX_BINDINGS})."
                ),
            ));
        }
        self.budget.set(left - 1);
        Ok(())
    }

    /// 完全な名前（束縛の名前と、文に書き戻す引用符付きの形）。
    fn canonical(&self, id: ObjectId) -> Result<(String, String)> {
        let o = self
            .catalog
            .object(id)
            .ok_or_else(|| Error::internal("object is missing"))?;
        let schema = o
            .parent
            .and_then(|s| self.catalog.object(s))
            .ok_or_else(|| Error::internal("object without a schema"))?;
        let db = schema
            .parent
            .and_then(|d| self.catalog.object(d))
            .ok_or_else(|| Error::internal("schema without a database"))?;
        let parts = [db.name.as_str(), schema.name.as_str(), o.name.as_str()];
        if parts.iter().any(|p| p.contains('.')) {
            return Err(Error::new(
                ErrorCode::FeatureNotSupported,
                "Names containing '.' are not supported in queries yet.",
            ));
        }
        let quoted = parts
            .iter()
            .map(|p| quoted_ident(p).to_string())
            .collect::<Vec<_>>()
            .join(".");
        Ok((parts.join("."), quoted))
    }

    fn context_of(&self, id: ObjectId) -> NameContext {
        let schema = self.catalog.object(id).and_then(|o| o.parent);
        NameContext {
            database: schema
                .and_then(|s| self.catalog.object(s))
                .and_then(|s| s.parent),
            schema,
        }
    }

    fn table_binding(&self, id: ObjectId, name: String, depth: usize) -> Result<TableBinding> {
        self.spend()?;
        let o = self
            .catalog
            .object(id)
            .ok_or_else(|| Error::internal("table is missing"))?;
        let database = self
            .context_of(id)
            .database
            .ok_or_else(|| Error::internal("table without a database"))?;
        self.object_versions.borrow_mut().insert(id, o.version);
        let policies = self.policies(id, o.detail.columns().unwrap_or(&[]), depth)?;
        let timestamp_zones = o
            .detail
            .columns()
            .unwrap_or(&[])
            .iter()
            .filter_map(|c| {
                let zone = match c.logical_type.split('(').next()? {
                    "TIMESTAMP_LTZ" => &self.timezone,
                    "TIMESTAMP_TZ" => "UTC",
                    _ => return None,
                };
                Some((c.field_id, zone.to_string()))
            })
            .collect();
        Ok(TableBinding {
            history: None,
            string_limits: Vec::new(),
            timestamp_zones,
            name,
            namespace: physical_namespace(self.catalog.table_database(id).unwrap_or(database)),
            table: physical_table(id),
            snapshot_id: None,
            // 公開済みのschema IDで読む（公開できなかった列の変更を見せない。仕様書 §3.6.5、§4.3の13）。
            schema_id: self.catalog.published_schema(id),
            policies: if policies == PolicyBindings::default() {
                None
            } else {
                Some(policies)
            },
        })
    }

    /// 表・ビューに掛かったポリシー。本体の中の名前は、ポリシーの所有ロールの権限で解決する。
    fn policies(
        &self,
        target: ObjectId,
        columns: &[shirokuma_core::catalog::Column],
        depth: usize,
    ) -> Result<PolicyBindings> {
        let mut out = PolicyBindings::default();
        let mut owners = BTreeSet::new();
        if depth >= MAX_DEPTH && self.catalog.assignments_on(target).next().is_some() {
            // マッピングテーブルのポリシーが元のテーブルを参照する循環など。
            return Err(Error::new(
                ErrorCode::SyntaxError,
                "SQL compilation error: policies are nested too deeply",
            ));
        }
        let column_name = |field: u32| {
            columns
                .iter()
                .find(|c| c.field_id == field)
                .map(|c| c.name.as_str().to_string())
                .ok_or_else(|| Error::internal("policy column is missing"))
        };
        for a in self.catalog.assignments_on(target) {
            let policy = self
                .catalog
                .object(a.policy)
                .ok_or_else(|| Error::internal("policy is missing"))?;
            let detail = policy
                .detail
                .policy()
                .ok_or_else(|| Error::internal("not a policy"))?;
            self.object_versions
                .borrow_mut()
                .insert(policy.id, policy.version);
            let arg_names = signature_names(&detail.signature)?;
            if arg_names.len() != a.columns.len() {
                return Err(Error::internal("policy arguments do not match the columns"));
            }
            let args = arg_names
                .iter()
                .zip(&a.columns)
                .map(|(n, f)| {
                    Ok(PolicyArgBinding {
                        name: n.clone(),
                        column: column_name(*f)?,
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            let mut expr = query::parse_expr(&detail.body)?;
            let mut r = Rewriter::new(
                self,
                Principal::role(policy.owner),
                self.context_of(a.policy),
                depth + 1,
            );
            r.policy_body = true;
            r.bind_ids(&expr, &detail.referenced_tables)?;
            // ポリシーの所有者でなければ、本体を束縛する途中のエラーの中身を伏せる（仕様書 §8.5）。
            redact_unless(
                self.invoker.all().contains(&policy.owner),
                r.rewrite(&mut expr),
            )?;
            // 複数のポリシーが同じマッピングテーブルを参照しても、束縛は1つにする（エンジンが同じ名前を二度登録しない）。
            for t in r.tables {
                if !out.mapping.iter().any(|m| m.name == t.name) {
                    out.mapping.push(t);
                }
            }
            owners.insert(crate::history::ownership(policy));
            let visible = self.invoker.all().contains(&policy.owner);
            let name = self.catalog.qualified_name(a.policy);
            match policy.kind {
                ObjectKind::RowAccessPolicy => {
                    out.row_access = Some(RowAccessBinding {
                        policy: name,
                        body: expr.to_string(),
                        args,
                        visible,
                    });
                }
                ObjectKind::MaskingPolicy => out.masks.push(MaskBinding {
                    policy: name,
                    column: args
                        .first()
                        .map(|a| a.column.clone())
                        .ok_or_else(|| Error::internal("masking policy without arguments"))?,
                    body: expr.to_string(),
                    args,
                    visible,
                }),
                _ => return Err(Error::internal("not a policy")),
            }
        }
        if !owners.is_empty() {
            // policy::ResolvedPolicies::label と同じ順序。同一表示名の境界は全所有者を要求する。
            let label = out
                .row_access
                .iter()
                .map(|r| r.policy.as_str())
                .chain(out.masks.iter().map(|m| m.policy.as_str()))
                .collect::<Vec<_>>()
                .join(", ");
            self.profile_owners
                .borrow_mut()
                .entry(format!("policy:{label}"))
                .or_default()
                .extend(owners);
        }
        Ok(out)
    }

    fn view_binding(&self, id: ObjectId, name: String, depth: usize) -> Result<ViewBinding> {
        self.spend()?;
        if depth >= MAX_DEPTH {
            return Err(Error::new(
                ErrorCode::SyntaxError,
                "SQL compilation error: views are nested too deeply",
            ));
        }
        let o = self
            .catalog
            .object(id)
            .ok_or_else(|| Error::internal("view is missing"))?;
        self.object_versions.borrow_mut().insert(id, o.version);
        let Detail::View {
            secure,
            definition,
            columns,
            referenced,
        } = &o.detail
        else {
            return Err(Error::internal("not a view"));
        };
        // Secure Viewの所有者でなければ、内側を束縛する途中のエラーの中身（参照先の名前など）を伏せる（仕様書 §8.5）。
        if *secure {
            self.profile_owners
                .borrow_mut()
                .entry(format!("view:{name}"))
                .or_default()
                .insert(crate::history::ownership(o));
        }
        let visible = !*secure || self.invoker.all().contains(&o.owner);
        let mut stmt = redact_unless(visible, query::parse_statement(definition))?;
        let mut r = Rewriter::new(
            self,
            Principal::role(o.owner),
            self.context_of(id),
            depth + 1,
        );
        if o.cloned_from.is_some() {
            redact_unless(visible, r.bind_ids(&stmt, referenced))?;
        }
        redact_unless(visible, r.rewrite(&mut stmt))?;
        let policies = self.policies(id, columns, depth)?;
        Ok(ViewBinding {
            metadata: None,
            name,
            sql: stmt.to_string(),
            secure: *secure,
            visible: self.invoker.all().contains(&o.owner),
            bindings: r.tables,
            views: r.views,
            row_access: policies.row_access,
            row_access_mapping: policies.mapping,
        })
    }
}

/// 保護対象の内側のエラーで、利用者に見せる文（エンジンと同じ文言）。
pub const REDACTED_ERROR: &str = "An error occurred while evaluating a protected object.";

fn redact_unless<T>(visible: bool, r: Result<T>) -> Result<T> {
    match r {
        Err(e) if !visible => Err(Error::new(e.code, REDACTED_ERROR)),
        other => other,
    }
}

/// ポリシーの引数の名前（`"VAL" STRING, R VARCHAR` から `["VAL", "R"]`）。
pub(crate) fn signature_names(signature: &str) -> Result<Vec<String>> {
    let tokens = crate::lexer::tokenize(signature)?;
    let mut out = Vec::new();
    let mut expect_name = true;
    let mut depth = 0usize;
    for t in &tokens {
        if t.is_symbol("(") {
            depth += 1;
        } else if t.is_symbol(")") {
            depth = depth.saturating_sub(1);
        } else if t.is_symbol(",") && depth == 0 {
            expect_name = true;
        } else if expect_name {
            let name = match &t.kind {
                crate::lexer::Kind::Word(w) => Ident::unquoted(w)?,
                crate::lexer::Kind::Quoted(q) => Ident::quoted(q, false)?,
                _ => return Err(Error::internal("invalid policy signature")),
            };
            out.push(name.as_str().to_string());
            expect_name = false;
        }
    }
    Ok(out)
}

/// 名前の解決と識別子の正規化。
struct Rewriter<'b, 'a> {
    binder: &'b Binder<'a>,
    principal: Principal,
    ctx: NameContext,
    depth: usize,
    /// 書き込みの対象（最初の出現にだけ、`SELECT` の代わりにこの権限を求める）。
    target: Option<(Vec<String>, Vec<Privilege>)>,
    /// システムビューは実行者本人の読み取り文だけで参照できる。
    system_read: bool,
    /// ポリシーの本体（ビューは参照できない）。
    policy_body: bool,
    bound: Option<BTreeMap<Vec<String>, ObjectId>>,
    ctes: crate::classify::CteScopes,
    version: Option<(crate::time_travel::Selector, bool)>,
    seen: BTreeSet<ObjectId>,
    tables: Vec<TableBinding>,
    views: Vec<ViewBinding>,
}

impl<'b, 'a> Rewriter<'b, 'a> {
    fn new(binder: &'b Binder<'a>, principal: Principal, ctx: NameContext, depth: usize) -> Self {
        Rewriter {
            binder,
            principal,
            ctx,
            depth,
            target: None,
            system_read: false,
            policy_body: false,
            bound: None,
            ctes: Default::default(),
            version: None,
            seen: BTreeSet::new(),
            tables: Vec::new(),
            views: Vec::new(),
        }
    }

    // Policy mapping tables and cloned views keep the ID resolved at
    // definition time. A SWAP must not redirect a policy to a different table.
    fn bind_ids<V: sqlparser::ast::Visit>(&mut self, node: &V, ids: &[ObjectId]) -> Result<()> {
        let names = crate::control::referenced_relations(node);
        if names.len() != ids.len() {
            return Err(Error::new(ErrorCode::PolicyViolation, REDACTED_ERROR));
        }
        self.bound = Some(names.into_iter().zip(ids.iter().copied()).collect());
        Ok(())
    }

    fn rewrite<V: VisitMut>(&mut self, node: &mut V) -> Result<()> {
        match node.visit(self) {
            ControlFlow::Continue(()) => Ok(()),
            ControlFlow::Break(e) => Err(e),
        }
    }

    fn relation(&mut self, relation: &mut SqlObjectName) -> Result<()> {
        let parts = normalize_name(relation).ok_or_else(|| {
            Error::new(
                ErrorCode::SyntaxError,
                format!("invalid table name '{relation}'"),
            )
        })?;
        let version = self.version.take();
        if version.is_some()
            && ((parts.len() == 1 && self.ctes.contains(&parts[0]))
                || crate::information::View::parse(&parts).is_some()
                || (parts.len() == 3
                    && parts[0] == "SHIROKUMA"
                    && matches!(parts[1].as_str(), "ACCOUNT_USAGE" | "HISTORY_INTERNAL")))
        {
            return Err(history_unsupported());
        }
        if parts.len() == 3 && parts[..2] == ["SHIROKUMA", "HISTORY_INTERNAL"] {
            return if self.views.iter().any(|v| v.name == parts.join(".")) {
                Ok(())
            } else {
                Err(crate::history::denied())
            };
        }
        if let Some(view) = crate::history::usage(
            &parts,
            self.binder.catalog,
            self.binder.invoker,
            self.system_read,
        )? {
            self.binder.time_dependent_policy.set(true);
            normalize_object_name(relation);
            if !self.views.iter().any(|v| v.name == view.name) {
                self.binder.spend()?;
                self.views.push(view);
            }
            return Ok(());
        }
        let is_target = self.target.as_ref().is_some_and(|(t, _)| *t == parts);
        if parts.len() == 1 && self.ctes.contains(&parts[0]) && !is_target {
            normalize_object_name(relation);
            return Ok(());
        }
        let catalog = self.binder.catalog;
        if let Some(view) = crate::information::View::parse(&parts) {
            if !self.system_read {
                return Err(Error::new(
                    ErrorCode::FeatureNotSupported,
                    "INFORMATION_SCHEMA views are available in read-only queries only.",
                ));
            }
            let source = crate::information::Information::resolve(
                catalog,
                self.binder.invoker,
                &self.principal,
                self.ctx,
                &parts,
            )?;
            let canonical = source.name(&parts[parts.len() - 1]);
            *relation = SqlObjectName(
                canonical
                    .split('.')
                    .map(|p| ObjectNamePart::Identifier(quoted_ident(p)))
                    .collect(),
            );
            if self.views.iter().any(|v| v.name == canonical) {
                return Ok(());
            }
            self.binder.spend()?;
            // 行の追加・削除・権限変更に依存するため、保存済みの結果から再表示しない。
            self.binder.time_dependent_policy.set(true);
            self.views.push(ViewBinding {
                name: canonical,
                metadata: Some(source.rows(view, self.binder.started_ms)),
                sql: String::new(),
                secure: false,
                visible: true,
                bindings: Vec::new(),
                views: Vec::new(),
                row_access: None,
                row_access_mapping: Vec::new(),
            });
            return Ok(());
        }
        let name = ObjectName::new(parts.iter().map(|s| ident(s)).collect::<Result<_>>()?)?;
        let (id, kind) = if let Some(bound) = &self.bound {
            let object = bound
                .get(&parts)
                .and_then(|id| catalog.object(*id))
                .ok_or_else(|| Error::not_found(&name.to_sql()))?;
            (object.id, object.kind)
        } else {
            match catalog.resolve(&self.principal, ObjectKind::Table, self.ctx, &name) {
                Ok(id) => (id, ObjectKind::Table),
                Err(e) if e.code == ErrorCode::ObjectNotFound => (
                    catalog.resolve(&self.principal, ObjectKind::View, self.ctx, &name)?,
                    ObjectKind::View,
                ),
                Err(e) => return Err(e),
            }
        };
        let privileges = if is_target {
            let (_, privs) = self.target.take().unwrap_or_default();
            if kind != ObjectKind::Table {
                return Err(Error::new(
                    ErrorCode::FeatureNotSupported,
                    format!("Cannot write to view {}.", catalog.qualified_name(id)),
                ));
            }
            privs
        } else {
            vec![Privilege::Select]
        };
        for p in privileges {
            catalog.check_privilege(&self.principal, id, p)?;
        }
        if is_target {
            (self.binder.check_write)(id)?;
        }
        let (mut canonical, _) = self.binder.canonical(id)?;
        // DataFusion registers providers by qualified name. Keep an aliased
        // historical occurrence distinct even when the current table is also read.
        let aliased = matches!(version, Some((_, true)));
        let history = if let Some((point, _)) = version {
            if kind != ObjectKind::Table {
                return Err(history_unsupported());
            }
            let history = (self.binder.history)(id, point)?;
            if aliased {
                canonical.push_str(&format!("$HISTORY_{}", self.tables.len()));
            }
            Some(history)
        } else {
            None
        };
        *relation = SqlObjectName(
            canonical
                .split('.')
                .map(|p| ObjectNamePart::Identifier(quoted_ident(p)))
                .collect(),
        );
        if !aliased && !self.seen.insert(id) {
            if self
                .tables
                .iter()
                .any(|b| b.name == canonical && b.history != history)
            {
                return Err(Error::new(
                    ErrorCode::FeatureNotSupported,
                    "Use aliases when reading different table versions.",
                ));
            }
            return Ok(());
        }
        if self.tables.iter().any(|b| b.name == canonical)
            || self.views.iter().any(|v| v.name == canonical)
        {
            return Err(Error::new(
                ErrorCode::SyntaxError,
                "Ambiguous table binding.",
            ));
        }
        match kind {
            ObjectKind::Table => {
                let mut b = self.binder.table_binding(id, canonical, self.depth)?;
                b.history = history;
                if is_target {
                    let table = catalog
                        .object(id)
                        .ok_or_else(|| Error::internal("missing write target"))?;
                    b.string_limits = table
                        .detail
                        .columns()
                        .unwrap_or_default()
                        .iter()
                        .filter_map(|column| {
                            let (name, args) = column.logical_type.split_once('(')?;
                            if !matches!(
                                name.trim().to_ascii_uppercase().as_str(),
                                "VARCHAR" | "STRING" | "TEXT" | "CHAR" | "CHARACTER"
                            ) {
                                return None;
                            }
                            let length = args.strip_suffix(')')?.trim().parse::<u32>().ok()?;
                            Some((column.field_id, length))
                        })
                        .collect();
                }
                self.tables.push(b);
            }
            _ => {
                if self.policy_body {
                    return Err(Error::new(
                        ErrorCode::FeatureNotSupported,
                        "A policy body can reference tables only.",
                    ));
                }
                let v = self.binder.view_binding(id, canonical, self.depth)?;
                self.views.push(v);
            }
        }
        Ok(())
    }
}

fn brk<T>(r: Result<T>) -> ControlFlow<Error> {
    match r {
        Ok(_) => ControlFlow::Continue(()),
        Err(e) => ControlFlow::Break(e),
    }
}

impl VisitorMut for Rewriter<'_, '_> {
    type Break = Error;

    fn pre_visit_query(&mut self, q: &mut Query) -> ControlFlow<Error> {
        if let Some(with) = &mut q.with {
            for cte in &mut with.cte_tables {
                normalize_in_place(&mut cte.alias.name);
                for c in &mut cte.alias.columns {
                    normalize_in_place(&mut c.name);
                }
            }
        }
        self.ctes.enter(q);
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, q: &mut Query) -> ControlFlow<Error> {
        self.ctes.leave(q);
        ControlFlow::Continue(())
    }

    fn pre_visit_select(&mut self, s: &mut Select) -> ControlFlow<Error> {
        if self.system_read && s.into.is_some() {
            return ControlFlow::Break(Error::new(
                ErrorCode::FeatureNotSupported,
                "SELECT INTO is not supported.",
            ));
        }
        let mut generated_names = BTreeSet::new();
        for (index, item) in s.projection.iter_mut().enumerate() {
            match item {
                SelectItem::UnnamedExpr(e) if routine::needs_alias(e) => {
                    let mut name = match e {
                        Expr::CompoundIdentifier(_) => "NEXTVAL".to_string(),
                        _ => e.to_string(),
                    };
                    if !generated_names.insert(name.clone()) {
                        name.push_str(&format!("_{}", index + 1));
                    }
                    *item = SelectItem::ExprWithAlias {
                        alias: quoted_ident(&name),
                        expr: e.clone(),
                    };
                }
                SelectItem::Wildcard(opts) => normalize_wildcard_options(opts),
                SelectItem::ExprWithAlias { alias, .. } => normalize_in_place(alias),
                SelectItem::ExprWithAliases { aliases, .. } => {
                    for a in aliases {
                        normalize_in_place(a);
                    }
                }
                SelectItem::QualifiedWildcard(kind, opts) => {
                    if let sqlparser::ast::SelectItemQualifiedWildcardKind::ObjectName(n) = kind {
                        normalize_object_name(n);
                    }
                    normalize_wildcard_options(opts);
                }
                _ => {}
            }
        }
        for t in &mut s.from {
            normalize_join_columns(t);
        }
        // `WINDOW w AS (...)` の名前と、継承する窓の名前。
        for sqlparser::ast::NamedWindowDefinition(name, expr) in &mut s.named_window {
            normalize_in_place(name);
            match expr {
                sqlparser::ast::NamedWindowExpr::NamedWindow(n) => normalize_in_place(n),
                sqlparser::ast::NamedWindowExpr::WindowSpec(spec) => {
                    if let Some(n) = &mut spec.window_name {
                        normalize_in_place(n);
                    }
                }
            }
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_relation(&mut self, relation: &mut SqlObjectName) -> ControlFlow<Error> {
        brk(self.relation(relation))
    }

    fn pre_visit_table_factor(&mut self, f: &mut TableFactor) -> ControlFlow<Error> {
        if let TableFactor::Table {
            version,
            alias,
            args,
            ..
        } = f
            && let Some(v) = version.take()
        {
            if !self.system_read || self.depth != 0 || self.policy_body || args.is_some() {
                return ControlFlow::Break(history_unsupported());
            }
            // The table name is the first child visited by pre_visit_relation.
            self.version = Some((
                match crate::time_travel::parse(&v) {
                    Ok(point) => point,
                    Err(error) => return ControlFlow::Break(error),
                },
                alias.is_some(),
            ));
        }
        if let TableFactor::TableFunction {
            expr: Expr::Function(func),
            alias,
        } = f
            && let Some(parts) = normalize_name(&func.name)
            && crate::history::is_function(&parts)
        {
            if !self.system_read {
                return ControlFlow::Break(crate::history::denied());
            }
            if let Err(e) = self.binder.spend() {
                return ControlFlow::Break(e);
            }
            let view = match crate::history::history(
                self.binder.catalog,
                &self.principal,
                self.ctx,
                self.binder.invoker,
                &parts,
                func,
                self.views.len(),
            ) {
                Ok(view) => view,
                Err(e) => return ControlFlow::Break(e),
            };
            let name = SqlObjectName(
                view.name
                    .split('.')
                    .map(|p| ObjectNamePart::Identifier(quoted_ident(p)))
                    .collect(),
            );
            self.binder.time_dependent_policy.set(true);
            if !self.views.iter().any(|v| v.name == view.name) {
                self.views.push(view);
            }
            *f = TableFactor::Table {
                name,
                alias: alias.take(),
                args: None,
                with_hints: vec![],
                version: None,
                with_ordinality: false,
                partitions: vec![],
                json_path: None,
                sample: None,
                index_hints: vec![],
            };
        }
        match f {
            TableFactor::NestedJoin {
                table_with_joins,
                alias,
            } => {
                // 括弧で囲んだ結合の `USING` の列も正規化する。
                normalize_join_columns(table_with_joins);
                normalize_alias(alias);
            }
            TableFactor::Table { alias, .. }
            | TableFactor::Derived { alias, .. }
            | TableFactor::TableFunction { alias, .. }
            | TableFactor::Function { alias, .. }
            | TableFactor::UNNEST { alias, .. } => normalize_alias(alias),
            _ => {}
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, e: &mut Expr) -> ControlFlow<Error> {
        if let Expr::Function(f) = e {
            if self.policy_body
                && normalize_name(&f.name).is_some_and(|parts| {
                    matches!(
                        parts.last().map(String::as_str),
                        Some(
                            "CURRENT_TIMESTAMP"
                                | "CURRENT_DATE"
                                | "CURRENT_TIME"
                                | "LOCALTIMESTAMP"
                                | "LOCALTIME"
                                | "SYSDATE"
                                | "NOW"
                        )
                    )
                })
            {
                self.binder.time_dependent_policy.set(true);
            }
            // `CURRENT_DATABASE()` などは、文の開始時のセッションの値に置き換える。
            if let Some(parts) = normalize_name(&f.name)
                && let [name] = parts.as_slice()
                && matches!(&f.args, sqlparser::ast::FunctionArguments::None)
                    | matches!(&f.args, sqlparser::ast::FunctionArguments::List(l) if l.args.is_empty())
                && let Some((_, value)) = self.binder.context.iter().find(|(n, _)| n == name)
            {
                *e = match value {
                    Some(v) => Expr::value(sqlparser::ast::Value::SingleQuotedString(v.clone())),
                    None => Expr::value(sqlparser::ast::Value::Null),
                };
                return ControlFlow::Continue(());
            }
            if let Some(over) = &mut f.over {
                normalize_window_type(over);
            }
        }
        match e {
            Expr::Identifier(i) => normalize_in_place(i),
            Expr::CompoundIdentifier(parts) => {
                for p in parts {
                    normalize_in_place(p);
                }
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }

    fn post_visit_expr(&mut self, e: &mut Expr) -> ControlFlow<Error> {
        brk(self.expand_routine(e))
    }

    fn pre_visit_statement(&mut self, s: &mut Statement) -> ControlFlow<Error> {
        // WITH ... INSERT などは外側が Query、内側が DML になる。CTE を先に
        // 訪問した場合も、読み取りとして束縛済みの入力をそのまま渡さない。
        if self.system_read && !matches!(s, Statement::Query(_)) {
            return ControlFlow::Break(Error::new(
                ErrorCode::FeatureNotSupported,
                "Nested writes are not supported in a query.",
            ));
        }
        match s {
            Statement::Insert(i) => {
                for c in &mut i.columns {
                    normalize_object_name(c);
                }
            }
            Statement::Merge(m) => {
                use sqlparser::ast::MergeAction;
                for clause in &mut m.clauses {
                    match &mut clause.action {
                        MergeAction::Update(u) => {
                            for a in &mut u.assignments {
                                if let AssignmentTarget::ColumnName(n) = &mut a.target {
                                    normalize_object_name(n);
                                }
                            }
                        }
                        MergeAction::Insert(i) => {
                            i.columns.iter_mut().for_each(normalize_object_name)
                        }
                        MergeAction::Delete { .. } => {}
                    }
                }
            }
            Statement::Update(u) => {
                for a in &mut u.assignments {
                    match &mut a.target {
                        AssignmentTarget::ColumnName(n) => normalize_object_name(n),
                        AssignmentTarget::Tuple(ns) => {
                            for n in ns {
                                normalize_object_name(n);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }
}
