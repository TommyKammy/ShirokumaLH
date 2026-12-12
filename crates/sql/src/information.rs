//! INFORMATION_SCHEMA の読み取り専用ビュー（仕様書 §9.12）。
//!
//! 権限を検査する場所は制御プレーンだけにし、見える行だけを型付きでウェアハウスに渡す。
//! したがって条件・結合・集約の前から非公開の行や Secure View の定義は存在しない。

use shirokuma_contracts::result::{
    ColumnType::{Int, Text, Timestamp},
    ResultSet, Value,
};
use shirokuma_core::catalog::{
    Catalog, Detail, GrantTarget, Grantee, NameContext, Object, Principal, RoleSet,
};
use shirokuma_core::error::{Error, ErrorCode, Result};
use shirokuma_core::id::ObjectId;
use shirokuma_core::ident::ObjectName;
use shirokuma_core::kind::ObjectKind;
use shirokuma_core::param::{Param, ParamValue};
use shirokuma_core::privilege::Privilege;

use crate::control::{TypeClass, type_class};
use crate::names::ident;

pub(super) enum View {
    Databases,
    Schemata,
    Tables,
    Columns,
    Views,
    TablePrivileges,
    ApplicableRoles,
    EnabledRoles,
}

impl View {
    pub(super) fn parse(parts: &[String]) -> Option<Self> {
        let ([schema, name] | [_, schema, name]) = parts else {
            return None;
        };
        if schema != "INFORMATION_SCHEMA" {
            return None;
        }
        Some(match name.as_str() {
            "DATABASES" => Self::Databases,
            "SCHEMATA" => Self::Schemata,
            "TABLES" => Self::Tables,
            "COLUMNS" => Self::Columns,
            "VIEWS" => Self::Views,
            "TABLE_PRIVILEGES" => Self::TablePrivileges,
            "APPLICABLE_ROLES" => Self::ApplicableRoles,
            "ENABLED_ROLES" => Self::EnabledRoles,
            _ => return None,
        })
    }
}

pub(super) struct Information<'a> {
    catalog: &'a Catalog,
    roles: &'a RoleSet,
    database: &'a Object,
    user: ObjectId,
}

fn yes_no(b: bool) -> Value {
    if b { "YES" } else { "NO" }.into()
}

impl<'a> Information<'a> {
    pub(super) fn resolve(
        catalog: &'a Catalog,
        roles: &'a RoleSet,
        principal: &Principal,
        ctx: NameContext,
        parts: &[String],
    ) -> Result<Self> {
        let db = if let [db, _, _] = parts {
            catalog.resolve(
                principal,
                ObjectKind::Database,
                ctx,
                &ObjectName::simple(ident(db)?),
            )?
        } else {
            ctx.database
                .ok_or_else(|| Error::new(ErrorCode::NoCurrentDatabase, "No current database."))?
        };
        catalog.check_privilege_with(roles, db, Privilege::Usage)?;
        let database = catalog
            .object(db)
            .ok_or_else(|| Error::internal("Database missing"))?;
        if database.name.as_str().contains('.') {
            return Err(Error::new(
                ErrorCode::FeatureNotSupported,
                "Names containing '.' are not supported in queries yet.",
            ));
        }
        let user = principal
            .user
            .ok_or_else(|| Error::internal("System view requires a user"))?;
        Ok(Self {
            catalog,
            roles,
            database,
            user,
        })
    }

    pub(super) fn name(&self, view: &str) -> String {
        format!("{}.INFORMATION_SCHEMA.{view}", self.database.name.as_str())
    }

    pub(super) fn rows(&self, view: View) -> ResultSet {
        match view {
            View::Databases => self.databases(),
            View::Schemata => self.schemata(),
            View::Tables => self.tables(),
            View::Columns => self.columns(),
            View::Views => self.views(),
            View::TablePrivileges => self.table_privileges(),
            View::ApplicableRoles => self.applicable_roles(),
            View::EnabledRoles => self.enabled_roles(),
        }
    }

    fn object_name(&self, id: ObjectId) -> Value {
        self.catalog
            .object(id)
            .map_or(Value::Null, |o| o.name.as_str().into())
    }

    fn retention(&self, id: ObjectId) -> Value {
        match self
            .catalog
            .object_param(id, Param::DataRetentionTimeInDays)
        {
            ParamValue::Int(n) => n.into(),
            _ => Value::Null,
        }
    }

    fn databases(&self) -> ResultSet {
        let mut rows = ResultSet::new(&[
            ("DATABASE_NAME", Text),
            ("DATABASE_OWNER", Text),
            ("IS_TRANSIENT", Text),
            ("RETENTION_TIME", Int),
            ("CREATED", Timestamp),
            ("COMMENT", Text),
        ]);
        for db in self.catalog.objects().filter(|o| {
            o.kind == ObjectKind::Database && self.catalog.is_visible(self.roles.all(), o.id)
        }) {
            rows.push(vec![
                db.name.as_str().into(),
                self.object_name(db.owner),
                yes_no(false),
                self.retention(db.id),
                db.created_at.0.into(),
                db.comment.clone().into(),
            ]);
        }
        rows
    }

    fn schemata(&self) -> ResultSet {
        let mut rows = ResultSet::new(&[
            ("CATALOG_NAME", Text),
            ("SCHEMA_NAME", Text),
            ("SCHEMA_OWNER", Text),
            ("IS_TRANSIENT", Text),
            ("IS_MANAGED_ACCESS", Text),
            ("RETENTION_TIME", Int),
            ("CREATED", Timestamp),
            ("COMMENT", Text),
        ]);
        for schema in self.catalog.objects().filter(|o| {
            o.kind == ObjectKind::Schema
                && o.parent == Some(self.database.id)
                && self.catalog.is_visible(self.roles.all(), o.id)
        }) {
            rows.push(vec![
                self.database.name.as_str().into(),
                schema.name.as_str().into(),
                self.object_name(schema.owner),
                yes_no(false),
                yes_no(matches!(
                    schema.detail,
                    Detail::Schema {
                        managed_access: true
                    }
                )),
                self.retention(schema.id),
                schema.created_at.0.into(),
                schema.comment.clone().into(),
            ]);
        }
        rows
    }

    /// テーブルとビューを同じデータベース・親の USAGE・オブジェクトの権限で絞る。
    fn relations(&self) -> impl Iterator<Item = (&Object, &Object)> {
        self.catalog.objects().filter_map(|o| {
            if !matches!(o.kind, ObjectKind::Table | ObjectKind::View) {
                return None;
            }
            let schema = self.catalog.object(o.parent?)?;
            (schema.parent == Some(self.database.id)
                && self.catalog.is_visible(self.roles.all(), o.id))
            .then_some((schema, o))
        })
    }

    fn tables(&self) -> ResultSet {
        let mut rows = ResultSet::new(&[
            ("TABLE_CATALOG", Text),
            ("TABLE_SCHEMA", Text),
            ("TABLE_NAME", Text),
            ("TABLE_OWNER", Text),
            ("TABLE_TYPE", Text),
            ("IS_TRANSIENT", Text),
            ("RETENTION_TIME", Int),
            ("CREATED", Timestamp),
            ("COMMENT", Text),
        ]);
        for (schema, table) in self.relations() {
            let view = table.kind == ObjectKind::View;
            rows.push(vec![
                self.database.name.as_str().into(),
                schema.name.as_str().into(),
                table.name.as_str().into(),
                self.object_name(table.owner),
                if view { "VIEW" } else { "BASE TABLE" }.into(),
                yes_no(false),
                if view {
                    Value::Null
                } else {
                    self.retention(table.id)
                },
                table.created_at.0.into(),
                table.comment.clone().into(),
            ]);
        }
        rows
    }

    fn columns(&self) -> ResultSet {
        let mut rows = ResultSet::new(&[
            ("TABLE_CATALOG", Text),
            ("TABLE_SCHEMA", Text),
            ("TABLE_NAME", Text),
            ("COLUMN_NAME", Text),
            ("ORDINAL_POSITION", Int),
            ("COLUMN_DEFAULT", Text),
            ("IS_NULLABLE", Text),
            ("DATA_TYPE", Text),
            ("CHARACTER_MAXIMUM_LENGTH", Int),
            ("NUMERIC_PRECISION", Int),
            ("NUMERIC_SCALE", Int),
            ("COMMENT", Text),
        ]);
        for (schema, table) in self.relations() {
            // 公開済みの論理列だけを順に返す。Iceberg の内部列や field ID は見せない。
            for (index, column) in table
                .detail
                .columns()
                .unwrap_or_default()
                .iter()
                .enumerate()
            {
                let mut length = Value::Null;
                let mut precision = Value::Null;
                let mut scale = Value::Null;
                match type_class(&column.logical_type) {
                    TypeClass::Decimal {
                        precision: p,
                        scale: s,
                    } => {
                        precision = i64::from(p).into();
                        scale = i64::from(s).into();
                    }
                    TypeClass::Text(Some(n)) => length = i64::from(n).into(),
                    _ => {}
                }
                let data_type = column
                    .logical_type
                    .split('(')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_uppercase();
                rows.push(vec![
                    self.database.name.as_str().into(),
                    schema.name.as_str().into(),
                    table.name.as_str().into(),
                    column.name.as_str().into(),
                    (index as i64 + 1).into(),
                    Value::Null,
                    yes_no(column.nullable),
                    data_type.into(),
                    length,
                    precision,
                    scale,
                    column.comment.clone().into(),
                ]);
            }
        }
        rows
    }

    fn views(&self) -> ResultSet {
        let mut rows = ResultSet::new(&[
            ("TABLE_CATALOG", Text),
            ("TABLE_SCHEMA", Text),
            ("TABLE_NAME", Text),
            ("TABLE_OWNER", Text),
            ("VIEW_DEFINITION", Text),
            ("IS_SECURE", Text),
            ("CREATED", Timestamp),
            ("COMMENT", Text),
        ]);
        for (schema, view) in self.relations().filter(|(_, o)| o.kind == ObjectKind::View) {
            if let Detail::View {
                secure, definition, ..
            } = Catalog::redact(self.roles.all(), view).detail
            {
                rows.push(vec![
                    self.database.name.as_str().into(),
                    schema.name.as_str().into(),
                    view.name.as_str().into(),
                    self.object_name(view.owner),
                    if definition.is_empty() {
                        Value::Null
                    } else {
                        definition.into()
                    },
                    yes_no(secure),
                    view.created_at.0.into(),
                    view.comment.clone().into(),
                ]);
            }
        }
        rows
    }

    fn table_privileges(&self) -> ResultSet {
        let mut rows = ResultSet::new(&[
            ("GRANTOR", Text),
            ("GRANTEE", Text),
            ("TABLE_CATALOG", Text),
            ("TABLE_SCHEMA", Text),
            ("TABLE_NAME", Text),
            ("PRIVILEGE_TYPE", Text),
            ("IS_GRANTABLE", Text),
            ("WITH_HIERARCHY", Text),
        ]);
        // SHOW GRANTS ON と同じく所有権も1行。オブジェクトを見られない場合は付与も隠す。
        let visible: std::collections::BTreeMap<_, _> =
            self.relations().map(|(s, t)| (t.id, (s, t))).collect();
        let mut push = |(schema, table): (&Object, &Object),
                        grantor,
                        grantee,
                        privilege: Privilege,
                        grantable| {
            rows.push(vec![
                grantor,
                self.object_name(grantee),
                self.database.name.as_str().into(),
                schema.name.as_str().into(),
                table.name.as_str().into(),
                privilege.name().into(),
                yes_no(grantable),
                yes_no(false),
            ]);
        };
        for &pair in visible.values() {
            push(pair, Value::Null, pair.1.owner, Privilege::Ownership, true);
        }
        for (grant, option) in self.catalog.privilege_grants() {
            if let GrantTarget::Object(id) = grant.target
                && let Some(&pair) = visible.get(&id)
            {
                push(
                    pair,
                    self.object_name(grant.grantor),
                    grant.grantee,
                    grant.privilege,
                    option,
                );
            }
        }
        rows
    }

    fn applicable_roles(&self) -> ResultSet {
        let mut rows = ResultSet::new(&[
            ("GRANTEE", Text),
            ("ROLE_NAME", Text),
            ("IS_GRANTABLE", Text),
            ("ROLE_OWNER", Text),
        ]);
        let available = self.catalog.available_roles(self.user);
        let manage = self
            .catalog
            .has_account_privilege(self.roles, Privilege::ManageGrants);
        for (grantee, role, _) in self.catalog.role_grants() {
            let grantee = match grantee {
                Grantee::User(u) if u == self.user => u,
                Grantee::Role(r) if available.contains(&r) => r,
                _ => continue,
            };
            if let Some(r) = self.catalog.object(role) {
                rows.push(vec![
                    self.object_name(grantee),
                    r.name.as_str().into(),
                    yes_no(manage || self.roles.contains(r.owner)),
                    self.object_name(r.owner),
                ]);
            }
        }
        rows
    }

    fn enabled_roles(&self) -> ResultSet {
        let mut rows = ResultSet::new(&[("ROLE_NAME", Text)]);
        for &id in self.roles.all() {
            rows.push(vec![self.object_name(id)]);
        }
        rows
    }
}
