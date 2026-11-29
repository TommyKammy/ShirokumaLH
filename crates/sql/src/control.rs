//! 制御プレーンの文をコアで実行する（仕様書 §9「制御」）。
//!
//! 文の結果は [`ResultSet`]（`SHOW` はSnowflakeの主要な列と同じ列名）。テーブルを作る文は、
//! Iceberg側のテーブルを先に作ってから公開する（仕様書 §3.3）ので、[`Outcome::CreateTable`] を返し、
//! 呼び出し側が物理的なテーブルを作った後で [`Control::publish_table`]（失敗したら
//! [`Control::abandon_table`]）を呼ぶ。

use std::collections::BTreeSet;
use std::ops::ControlFlow;

use shirokuma_contracts::command::{
    AddOrDrop, Command, Container, GrantOn, Name, ObjectType, PolicyType, ShowGrants, ShowIn,
    ShowKind, WarehouseOptions,
};
use shirokuma_contracts::result::{ColumnType, ResultSet, Value};
use shirokuma_core::catalog::{
    Catalog, Column, CreateOutcome, Detail, DropOutcome, GrantInfo, GrantTarget, Grantee,
    NameContext, NewObject, Object, PolicyDetail, Principal, PublishOutcome, TargetName,
};
use shirokuma_core::error::{Error, ErrorCode, Result};
use shirokuma_core::id::{IdAllocator, ObjectId, OperationId, Timestamp};
use shirokuma_core::ident::{Ident, ObjectName};
use shirokuma_core::kind::ObjectKind;
use shirokuma_core::param::{Param, ParamValue, Params};
use shirokuma_core::privilege::Privilege;
use shirokuma_core::session::Session;
use shirokuma_core::warehouse::{self, Warehouse, WarehouseSize};
use sqlparser::ast::{
    Expr, ObjectName as SqlObjectName, Query, SelectItem, SetExpr, Visit, Visitor,
};

use crate::classify::normalize_name;
use crate::names::{self, ident, object_kind, object_name};
use crate::query;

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
}

/// 文の結果。
#[derive(Clone, PartialEq, Debug)]
pub enum Outcome {
    Done(ResultSet),
    CreateTable(PendingTable),
}

/// 制御プレーンの文の実行。カタログとセッションは呼び出し側が持ち、時刻とIDは外から渡す。
pub struct Control<'a> {
    pub catalog: &'a mut Catalog,
    pub session: &'a mut Session,
    pub now: Timestamp,
    pub ids: &'a mut dyn IdAllocator,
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
        ctes: BTreeSet<String>,
        scopes: Vec<BTreeSet<String>>,
        out: Vec<Vec<String>>,
    }
    impl Visitor for C {
        type Break = ();
        fn post_visit_query(&mut self, _q: &Query) -> ControlFlow<()> {
            if let Some(outer) = self.scopes.pop() {
                self.ctes = outer;
            }
            ControlFlow::Continue(())
        }
        fn pre_visit_query(&mut self, q: &Query) -> ControlFlow<()> {
            self.scopes.push(self.ctes.clone());
            if let Some(with) = &q.with {
                for cte in &with.cte_tables {
                    self.ctes
                        .insert(crate::classify::normalize_ident(&cte.alias.name));
                }
            }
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
        ctes: BTreeSet::new(),
        scopes: Vec::new(),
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
        match cmd {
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
                for (i, c) in columns.iter().enumerate() {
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
                    });
                }
                let id = self.ids.allocate();
                let mut new = NewObject::new(
                    ObjectKind::Table,
                    object_name(name)?,
                    Detail::Table {
                        columns: cols.clone(),
                    },
                )
                .mode(names::create_mode(*mode));
                new.comment = comment.clone();
                match self
                    .catalog
                    .prepare_create(&p, ctx, op, id, new, self.now)?
                {
                    CreateOutcome::Pending(id) => {
                        let database = self
                            .catalog
                            .object(id)
                            .and_then(|t| t.parent)
                            .and_then(|s| self.catalog.object(s))
                            .and_then(|s| s.parent)
                            .ok_or_else(|| Error::internal("table without a database"))?;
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
                        }))
                    }
                    CreateOutcome::Existing(_) => done(ResultSet::status(format!(
                        "{} already exists, statement succeeded.",
                        name.last()
                    ))),
                    other => Err(Error::internal(format!(
                        "unexpected outcome of prepare_create: {other:?}"
                    ))),
                }
            }
            Command::CreateView {
                mode,
                secure,
                name,
                columns,
                query: text,
                comment,
            } => {
                let target = object_name(name)?;
                let vctx = self.object_context(ObjectKind::View, &target)?;
                let stmt = query::parse_statement(text)?;
                let referenced = self.resolve_references(&p, vctx, &stmt)?;
                if !columns.is_empty() {
                    // 列の数と形を作成時に確かめる。
                    rename_projection(stmt.clone(), columns)?;
                }
                let cols = self.view_columns(&p, vctx, &stmt, columns)?;
                // 列の名前を宣言した場合は、定義の射影に別名として書き込み、実行する定義の出力の名前を合わせる。
                let definition = if columns.is_empty() {
                    text.clone()
                } else {
                    rename_projection(stmt, columns)?.to_string()
                };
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
                let pctx = self.object_context(kind, &target)?;
                let expr = query::parse_expr(body)?;
                let referenced_tables = self.resolve_references(&p, pctx, &expr)?;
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
            Command::AlterPolicyBody {
                policy_type,
                name,
                body,
            } => {
                let kind = object_kind(policy_type.object_type());
                let target = object_name(name)?;
                let id = self.catalog.resolve(&p, kind, ctx, &target)?;
                let pctx = self.context_of(id);
                let expr = query::parse_expr(body)?;
                let referenced = self.resolve_references(&p, pctx, &expr)?;
                self.catalog
                    .set_policy_body(&p, ctx, kind, &target, body.clone(), referenced)?;
                done(ok())
            }
            Command::AlterColumnMasking {
                table,
                column,
                policy,
                using,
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
                        self.catalog.set_masking_policy(
                            &p,
                            ctx,
                            &table,
                            &column,
                            &object_name(policy)?,
                            &using,
                        )?;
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
                        self.catalog
                            .add_row_access_policy(&p, ctx, kind, &target, &policy, &cols)?;
                    }
                    AddOrDrop::Drop => self
                        .catalog
                        .drop_row_access_policy(&p, ctx, kind, &target, &policy)?,
                }
                done(ok())
            }
            Command::Drop {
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
                    GrantOn::All { .. } => {
                        return Err(unsupported(
                            "REVOKE ... ON ALL is not supported yet (planned for stage 1A).",
                        ));
                    }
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
                    GrantOn::Object { object_type, name } => self.catalog.grant_ownership(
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
            Command::ShowGrants { target } => done(self.show_grants(&p, ctx, target)?),
            Command::Show { kind, like, scope } => {
                done(self.show(&p, *kind, like.as_deref(), scope)?)
            }
            Command::Describe { object_type, name } => {
                done(self.describe(&p, ctx, *object_type, name)?)
            }
            Command::Truncate { .. } => Err(Error::internal(
                "TRUNCATE is routed to the warehouse, not the control plane",
            )),
            Command::Begin => Err(unsupported(
                "Multi-statement transactions are not supported (every statement is auto-committed).",
            )),
            Command::Commit | Command::Rollback => done(ok()),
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

    /// Iceberg側のテーブルを作った後で公開する。
    pub fn publish_table(&mut self, pending: &PendingTable) -> Result<ResultSet> {
        match self.catalog.publish(pending.operation, self.now)? {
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
                    self.catalog.resolve(p, ObjectKind::View, ctx, &name)?
                }
                Err(e) => return Err(e),
            };
            if !out.contains(&id) {
                out.push(id);
            }
        }
        Ok(out)
    }

    /// ビューの列（名前を明示したもの、または射影から分かるもの）。
    fn view_columns(
        &self,
        p: &Principal,
        ctx: NameContext,
        stmt: &sqlparser::ast::Statement,
        explicit: &[String],
    ) -> Result<Vec<Column>> {
        // 最も外側のSELECTのFROMにあるテーブル・ビュー（別名か名前の最後の部分と、列）。
        let mut from: Vec<(String, Vec<Column>)> = Vec::new();
        let leftmost = leftmost_select(stmt);
        if let Some(select) = leftmost {
            for t in &select.from {
                for factor in
                    std::iter::once(&t.relation).chain(t.joins.iter().map(|j| &j.relation))
                {
                    let sqlparser::ast::TableFactor::Table { name, alias, .. } = factor else {
                        continue;
                    };
                    let Some(parts) = normalize_name(name) else {
                        continue;
                    };
                    let oname =
                        ObjectName::new(parts.iter().map(|s| ident(s)).collect::<Result<_>>()?)?;
                    let id = match self.catalog.resolve(p, ObjectKind::Table, ctx, &oname) {
                        Ok(id) => id,
                        Err(_) => match self.catalog.resolve(p, ObjectKind::View, ctx, &oname) {
                            Ok(id) => id,
                            Err(_) => continue,
                        },
                    };
                    let qualifier = alias
                        .as_ref()
                        .map(|a| crate::classify::normalize_ident(&a.name))
                        .unwrap_or_else(|| parts.last().cloned().unwrap_or_default());
                    let cols = self
                        .catalog
                        .object(id)
                        .and_then(|o| o.detail.columns())
                        .map(<[Column]>::to_vec)
                        .unwrap_or_default();
                    from.push((qualifier, cols));
                }
            }
        }
        let source_columns: Vec<&Column> = from.iter().flat_map(|(_, c)| c.iter()).collect();
        let find = |n: &str| source_columns.iter().find(|c| c.name.as_str() == n);
        let mut derived: Vec<(String, String, bool)> = Vec::new();
        if let Some(select) = leftmost {
            for item in &select.projection {
                match item {
                    SelectItem::ExprWithAlias { alias, expr } => {
                        let n = crate::classify::normalize_ident(alias);
                        let (t, nullable) = expr_type(expr, &find);
                        derived.push((n, t, nullable));
                    }
                    SelectItem::UnnamedExpr(expr) => {
                        let n = match expr {
                            Expr::Identifier(i) => crate::classify::normalize_ident(i),
                            Expr::CompoundIdentifier(parts) => parts
                                .last()
                                .map(crate::classify::normalize_ident)
                                .unwrap_or_default(),
                            other => other.to_string().to_ascii_uppercase(),
                        };
                        let (t, nullable) = expr_type(expr, &find);
                        derived.push((n, t, nullable));
                    }
                    SelectItem::ExprWithAliases { .. } => {
                        return Err(unsupported("Multiple aliases in a view are not supported."));
                    }
                    SelectItem::QualifiedWildcard(kind, _) => {
                        // `t.*` は、その別名（または名前）のテーブル・ビューの列だけ。
                        let qualifier = match kind {
                            sqlparser::ast::SelectItemQualifiedWildcardKind::ObjectName(n) => {
                                normalize_name(n).and_then(|p| p.last().cloned())
                            }
                            _ => None,
                        };
                        let cols = from
                            .iter()
                            .filter(|(q, _)| Some(q) == qualifier.as_ref())
                            .flat_map(|(_, c)| c.iter());
                        for c in cols {
                            derived.push((
                                c.name.as_str().to_string(),
                                c.logical_type.clone(),
                                c.nullable,
                            ));
                        }
                    }
                    SelectItem::Wildcard(_) => {
                        for c in &source_columns {
                            derived.push((
                                c.name.as_str().to_string(),
                                c.logical_type.clone(),
                                c.nullable,
                            ));
                        }
                    }
                }
            }
        }
        if !explicit.is_empty() {
            if !derived.is_empty() && derived.len() != explicit.len() {
                return Err(Error::new(
                    ErrorCode::SyntaxError,
                    "SQL compilation error: the number of view columns does not match the query",
                ));
            }
            return explicit
                .iter()
                .enumerate()
                .map(|(i, n)| {
                    let (t, nullable) = derived
                        .get(i)
                        .map(|(_, t, nl)| (t.clone(), *nl))
                        .unwrap_or_else(|| ("UNKNOWN".into(), true));
                    Ok(Column {
                        field_id: u32::try_from(i + 1).unwrap_or(u32::MAX),
                        name: ident(n)?,
                        logical_type: t,
                        nullable,
                    })
                })
                .collect();
        }
        derived
            .into_iter()
            .enumerate()
            .map(|(i, (n, t, nullable))| {
                Ok(Column {
                    field_id: u32::try_from(i + 1).unwrap_or(u32::MAX),
                    name: ident(&n)?,
                    logical_type: t,
                    nullable,
                })
            })
            .collect()
    }

    fn grant_row(&self, r: &mut ResultSet, g: &GrantInfo) {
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
        r.push(vec![
            Value::Null,
            Value::Text(g.privilege.name().to_string()),
            Value::Text(granted_on),
            Value::Text(name),
            Value::Text(granted_to.into()),
            Value::Text(grantee_name),
            Value::Bool(g.grant_option),
            Value::Text(g.grantor.map(|id| self.name_of(id)).unwrap_or_default()),
        ]);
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
        };
        let mut r = ResultSet::new(&[
            ("created_on", ColumnType::Timestamp),
            ("privilege", ColumnType::Text),
            ("granted_on", ColumnType::Text),
            ("name", ColumnType::Text),
            ("granted_to", ColumnType::Text),
            ("grantee_name", ColumnType::Text),
            ("grant_option", ColumnType::Bool),
            ("granted_by", ColumnType::Text),
        ]);
        for g in &grants {
            self.grant_row(&mut r, g);
        }
        Ok(r)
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
    ) -> Result<ResultSet> {
        let keep = |o: &Object| pattern.is_none_or(|pat| like(pat, o.name.as_str()));
        match kind {
            ShowKind::Warehouses => {
                let mut r = ResultSet::new(&[
                    ("name", ColumnType::Text),
                    ("state", ColumnType::Text),
                    ("type", ColumnType::Text),
                    ("size", ColumnType::Text),
                    ("auto_suspend", ColumnType::Int),
                    ("auto_resume", ColumnType::Bool),
                    ("max_concurrency_level", ColumnType::Int),
                    ("is_current", ColumnType::Text),
                    ("created_on", ColumnType::Timestamp),
                    ("owner", ColumnType::Text),
                    ("comment", ColumnType::Text),
                ]);
                for o in self.visible(p, ObjectKind::Warehouse, None)? {
                    let Detail::Warehouse(w) = &o.detail else {
                        continue;
                    };
                    if !keep(&o) {
                        continue;
                    }
                    r.push(vec![
                        Value::Text(o.name.as_str().into()),
                        Value::Text(warehouse_state(w).into()),
                        Value::Text("STANDARD".into()),
                        Value::Text(warehouse_size_name(w.size).into()),
                        w.auto_suspend
                            .map_or(Value::Null, |s| Value::Int(i64::from(s))),
                        Value::Bool(w.auto_resume),
                        Value::Int(i64::from(w.max_concurrency_level)),
                        yn(self.session.warehouse == Some(o.id)),
                        ts(o.created_at),
                        self.owner_name(&o),
                        o.comment.clone().into(),
                    ]);
                }
                Ok(r)
            }
            ShowKind::Databases => {
                let mut r = ResultSet::new(&[
                    ("created_on", ColumnType::Timestamp),
                    ("name", ColumnType::Text),
                    ("is_current", ColumnType::Text),
                    ("owner", ColumnType::Text),
                    ("comment", ColumnType::Text),
                    ("retention_time", ColumnType::Int),
                ]);
                for o in self.visible(p, ObjectKind::Database, None)? {
                    if !keep(&o) {
                        continue;
                    }
                    r.push(vec![
                        ts(o.created_at),
                        Value::Text(o.name.as_str().into()),
                        yn(self.session.database == Some(o.id)),
                        self.owner_name(&o),
                        o.comment.clone().into(),
                        self.retention(o.id),
                    ]);
                }
                Ok(r)
            }
            ShowKind::Schemas => {
                let mut r = ResultSet::new(&[
                    ("created_on", ColumnType::Timestamp),
                    ("name", ColumnType::Text),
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
                for d in databases {
                    for o in self.visible(p, ObjectKind::Schema, Some(d))? {
                        if !keep(&o) {
                            continue;
                        }
                        let managed = matches!(
                            o.detail,
                            Detail::Schema {
                                managed_access: true
                            }
                        );
                        r.push(vec![
                            ts(o.created_at),
                            Value::Text(o.name.as_str().into()),
                            yn(self.session.schema == Some(o.id)),
                            Value::Text(self.name_of(d)),
                            self.owner_name(&o),
                            o.comment.clone().into(),
                            Value::Text(if managed { "MANAGED ACCESS" } else { "" }.into()),
                            self.retention(o.id),
                        ]);
                    }
                }
                Ok(r)
            }
            ShowKind::Tables
            | ShowKind::Views
            | ShowKind::MaskingPolicies
            | ShowKind::RowAccessPolicies => {
                let (okind, label) = match kind {
                    ShowKind::Tables => (ObjectKind::Table, "TABLE"),
                    ShowKind::Views => (ObjectKind::View, "VIEW"),
                    ShowKind::MaskingPolicies => (ObjectKind::MaskingPolicy, "MASKING_POLICY"),
                    _ => (ObjectKind::RowAccessPolicy, "ROW_ACCESS_POLICY"),
                };
                let mut cols = vec![
                    ("created_on", ColumnType::Timestamp),
                    ("name", ColumnType::Text),
                    ("database_name", ColumnType::Text),
                    ("schema_name", ColumnType::Text),
                    ("kind", ColumnType::Text),
                    ("owner", ColumnType::Text),
                    ("comment", ColumnType::Text),
                ];
                match kind {
                    ShowKind::Tables => cols.push(("retention_time", ColumnType::Int)),
                    ShowKind::Views => {
                        cols.push(("text", ColumnType::Text));
                        cols.push(("is_secure", ColumnType::Bool));
                    }
                    _ => {}
                }
                let mut r = ResultSet::new(&cols);
                for s in self.schemas_in(p, scope)? {
                    let db = self.catalog.object(s).and_then(|o| o.parent);
                    for o in self.visible(p, okind, Some(s))? {
                        if !keep(&o) {
                            continue;
                        }
                        let mut row = vec![
                            ts(o.created_at),
                            Value::Text(o.name.as_str().into()),
                            Value::Text(db.map(|d| self.name_of(d)).unwrap_or_default()),
                            Value::Text(self.name_of(s)),
                            Value::Text(label.into()),
                            self.owner_name(&o),
                            o.comment.clone().into(),
                        ];
                        match (&o.detail, kind) {
                            (_, ShowKind::Tables) => row.push(self.retention(o.id)),
                            (
                                Detail::View {
                                    secure, definition, ..
                                },
                                ShowKind::Views,
                            ) => {
                                row.push(if definition.is_empty() {
                                    Value::Null
                                } else {
                                    Value::Text(definition.clone())
                                });
                                row.push(Value::Bool(*secure));
                            }
                            _ => {}
                        }
                        r.push(row);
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
            Detail::Table { columns } | Detail::View { columns, .. } => {
                let mut r = ResultSet::new(&[
                    ("name", ColumnType::Text),
                    ("type", ColumnType::Text),
                    ("kind", ColumnType::Text),
                    ("null?", ColumnType::Text),
                    ("default", ColumnType::Text),
                    ("primary key", ColumnType::Text),
                    ("unique key", ColumnType::Text),
                    ("comment", ColumnType::Text),
                    ("policy name", ColumnType::Text),
                ]);
                let masks: Vec<_> = self.catalog.assignments_on(id).collect();
                for c in columns {
                    let policy = masks
                        .iter()
                        .find(|a| {
                            a.columns.first() == Some(&c.field_id)
                                && self
                                    .catalog
                                    .object(a.policy)
                                    .is_some_and(|po| po.kind == ObjectKind::MaskingPolicy)
                        })
                        .map(|a| self.catalog.qualified_name(a.policy));
                    r.push(vec![
                        Value::Text(c.name.as_str().into()),
                        Value::Text(c.logical_type.clone()),
                        Value::Text("COLUMN".into()),
                        yn(c.nullable),
                        Value::Null,
                        Value::Text("N".into()),
                        Value::Text("N".into()),
                        Value::Null,
                        policy.into(),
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

/// 定義の出力の名前を決める、最も左のSELECT（`UNION` などでは先頭の枝）。
fn leftmost_select(stmt: &sqlparser::ast::Statement) -> Option<&sqlparser::ast::Select> {
    let sqlparser::ast::Statement::Query(q) = stmt else {
        return None;
    };
    let mut body = q.body.as_ref();
    loop {
        match body {
            SetExpr::Select(s) => return Some(s),
            SetExpr::SetOperation { left, .. } => body = left.as_ref(),
            SetExpr::Query(inner) => body = inner.body.as_ref(),
            _ => return None,
        }
    }
}

/// ビューの宣言した列の名前を、定義の（最も左の）SELECTの射影に別名として書き込む。
fn rename_projection(
    mut stmt: sqlparser::ast::Statement,
    columns: &[String],
) -> Result<sqlparser::ast::Statement> {
    let sqlparser::ast::Statement::Query(q) = &mut stmt else {
        return Err(Error::new(ErrorCode::SyntaxError, "a query is expected"));
    };
    let mut body = q.body.as_mut();
    let select = loop {
        match body {
            SetExpr::Select(s) => break s,
            SetExpr::SetOperation { left, .. } => body = left.as_mut(),
            SetExpr::Query(inner) => body = inner.body.as_mut(),
            _ => {
                return Err(unsupported(
                    "Column lists are supported only for views defined by SELECT.",
                ));
            }
        }
    };
    if select.projection.iter().any(|i| {
        !matches!(
            i,
            SelectItem::UnnamedExpr(_) | SelectItem::ExprWithAlias { .. }
        )
    }) {
        return Err(unsupported(
            "Column lists with * in a view are not supported yet.",
        ));
    }
    if select.projection.len() != columns.len() {
        return Err(Error::new(
            ErrorCode::SyntaxError,
            "SQL compilation error: the number of view columns does not match the query",
        ));
    }
    for (item, name) in select.projection.iter_mut().zip(columns) {
        let alias = sqlparser::ast::Ident::with_quote('"', name);
        let expr = match std::mem::replace(item, SelectItem::Wildcard(Default::default())) {
            SelectItem::UnnamedExpr(e) | SelectItem::ExprWithAlias { expr: e, .. } => e,
            _ => {
                return Err(unsupported(
                    "Column lists with * in a view are not supported yet.",
                ));
            }
        };
        *item = SelectItem::ExprWithAlias { expr, alias };
    }
    Ok(stmt)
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
        GrantOn::Object { object_type, name } => Ok(TargetName::Object {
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

fn warehouse_size_name(size: WarehouseSize) -> &'static str {
    size.name()
}

fn warehouse_state(w: &Warehouse) -> &'static str {
    w.state.name()
}

/// 射影の式の型（列をそのまま出すものだけ分かる）。
fn expr_type<'c>(expr: &Expr, find: &impl Fn(&str) -> Option<&'c &'c Column>) -> (String, bool) {
    let col = match expr {
        Expr::Identifier(i) => find(&crate::classify::normalize_ident(i)),
        Expr::CompoundIdentifier(parts) => parts
            .last()
            .and_then(|p| find(&crate::classify::normalize_ident(p))),
        _ => None,
    };
    match col {
        Some(c) => (c.logical_type.clone(), c.nullable),
        None => ("UNKNOWN".into(), true),
    }
}

/// 権限の名前（テストと表示用）。
pub fn privilege_name(p: Privilege) -> &'static str {
    p.name()
}
