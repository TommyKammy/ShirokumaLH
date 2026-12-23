//! INFORMATION_SCHEMA の読み取り専用ビュー（仕様書 §9.12）。
//!
//! 権限を検査する場所は制御プレーンだけにし、見える行だけを型付きでウェアハウスに渡す。
//! したがって条件・結合・集約の前から非公開の行や Secure View の定義は存在しない。

use shirokuma_contracts::result::{
    ColumnType::{Int, Text, Timestamp},
    ResultSet, Value,
};
use shirokuma_core::catalog::{
    Catalog, Detail, GrantTarget, Grantee, KeyKind, NameContext, Object, ObjectState, Principal,
    RoleSet, tag_type_family,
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
    Functions,
    Sequences,
    Stages,
    FileFormats,
    ObjectPrivileges,
    UsagePrivileges,
    TableConstraints,
    LoadHistory,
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
            "FUNCTIONS" => Self::Functions,
            "SEQUENCES" => Self::Sequences,
            "STAGES" => Self::Stages,
            "FILE_FORMATS" => Self::FileFormats,
            "OBJECT_PRIVILEGES" => Self::ObjectPrivileges,
            "USAGE_PRIVILEGES" => Self::UsagePrivileges,
            "TABLE_CONSTRAINTS" => Self::TableConstraints,
            "LOAD_HISTORY" => Self::LoadHistory,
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
    database: Option<&'a Object>,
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
            database: Some(database),
            user,
        })
    }

    fn database_name(&self) -> &str {
        self.database.map_or("SHIROKUMA", |db| db.name.as_str())
    }

    pub(super) fn name(&self, view: &str) -> String {
        format!("{}.INFORMATION_SCHEMA.{view}", self.database_name())
    }

    pub(super) fn rows(&self, view: View, started_ms: Option<i64>) -> ResultSet {
        match view {
            View::Functions => self.functions(),
            View::Sequences => self.sequences(),
            View::Stages => self.stages(),
            View::FileFormats => self.formats(),
            View::TableConstraints => self.constraints(),
            View::ObjectPrivileges => self.privileges(false),
            View::UsagePrivileges => self.privileges(true),
            View::LoadHistory => self.load_history(started_ms),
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

    fn visible(&self, o: &Object) -> bool {
        if self.database.is_none() {
            !matches!(o.state, ObjectState::Pending(_))
        } else {
            self.catalog.is_visible(self.roles.all(), o.id)
        }
    }

    fn push(&self, rows: &mut ResultSet, o: &Object, mut row: Vec<Value>) {
        if self.database.is_none() {
            let mut deleted = None;
            let mut ancestor = Some(o);
            while let Some(a) = ancestor {
                if let ObjectState::Dropped { at, .. } = a.state {
                    deleted = Some(deleted.map_or(at.0, |time: i64| time.min(at.0)));
                }
                ancestor = a.parent.and_then(|id| self.catalog.object(id));
            }
            row.push(deleted.map_or(Value::Null, Value::from));
        }
        rows.push(row);
    }

    fn object_rows(&self, fields: &[(&str, shirokuma_contracts::result::ColumnType)]) -> ResultSet {
        let mut rows = ResultSet::new(fields);
        if self.database.is_none() {
            rows.columns
                .push(shirokuma_contracts::result::ResultColumn {
                    name: "DELETED".into(),
                    column_type: Timestamp,
                });
        }
        rows
    }

    fn databases(&self) -> ResultSet {
        let mut rows = self.object_rows(&[
            ("DATABASE_NAME", Text),
            ("DATABASE_OWNER", Text),
            ("IS_TRANSIENT", Text),
            ("RETENTION_TIME", Int),
            ("CREATED", Timestamp),
            ("COMMENT", Text),
        ]);
        for db in self
            .catalog
            .objects()
            .filter(|o| o.kind == ObjectKind::Database && self.visible(o))
        {
            self.push(
                &mut rows,
                db,
                vec![
                    db.name.as_str().into(),
                    self.object_name(db.owner),
                    yes_no(false),
                    self.retention(db.id),
                    db.created_at.0.into(),
                    db.comment.clone().into(),
                ],
            );
        }
        rows
    }

    fn schemata(&self) -> ResultSet {
        let mut rows = self.object_rows(&[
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
                && (self.database.is_none_or(|db| o.parent == Some(db.id)))
                && self.visible(o)
        }) {
            self.push(
                &mut rows,
                schema,
                vec![
                    schema.parent.map_or(Value::Null, |db| self.object_name(db)),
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
                ],
            );
        }
        rows
    }

    /// テーブルとビューを同じデータベース・親の USAGE・オブジェクトの権限で絞る。
    fn relations(&self) -> impl Iterator<Item = (&Object, &Object)> {
        self.catalog
            .objects()
            .chain(
                self.catalog
                    .deleted_views()
                    .filter(|_| self.database.is_none()),
            )
            .filter_map(|o| {
                if !matches!(o.kind, ObjectKind::Table | ObjectKind::View) {
                    return None;
                }
                let schema = self.catalog.object(o.parent?)?;
                ((self.database.is_none_or(|db| schema.parent == Some(db.id))) && self.visible(o))
                    .then_some((schema, o))
            })
    }

    fn load_history(&self, started_ms: Option<i64>) -> ResultSet {
        let mut rows = ResultSet::new(&[
            ("CATALOG_NAME", Text),
            ("SCHEMA_NAME", Text),
            ("TABLE_NAME", Text),
            ("FILE_NAME", Text),
            ("LAST_LOAD_TIME", Timestamp),
            ("STATUS", Text),
            ("ROW_COUNT", Int),
            ("ROW_PARSED", Int),
            ("ERROR_COUNT", Int),
            ("QUERY_ID", Text),
        ]);
        let Some(ms) = started_ms else { return rows };
        for (schema, t) in self.relations() {
            if t.kind != ObjectKind::Table
                || self
                    .catalog
                    .check_privilege_with(self.roles, t.id, Privilege::Insert)
                    .is_err()
            {
                continue;
            }
            for r in self.catalog.loads(t.id).iter().filter(|r| r.retained(ms)) {
                rows.push(vec![
                    self.database_name().into(),
                    schema.name.as_str().into(),
                    t.name.as_str().into(),
                    r.name.clone().into(),
                    r.at_ms.saturating_mul(1000).into(),
                    r.status.clone().into(),
                    r.loaded.into(),
                    r.parsed.into(),
                    r.errors.into(),
                    r.query_id.clone().into(),
                ]);
            }
        }
        rows
    }

    fn tables(&self) -> ResultSet {
        let mut rows = self.object_rows(&[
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
            self.push(
                &mut rows,
                table,
                vec![
                    schema.parent.map_or(Value::Null, |db| self.object_name(db)),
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
                ],
            );
        }
        rows
    }

    fn columns(&self) -> ResultSet {
        let mut rows = self.object_rows(&[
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
                self.push(
                    &mut rows,
                    table,
                    vec![
                        schema.parent.map_or(Value::Null, |db| self.object_name(db)),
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
                    ],
                );
            }
        }
        rows
    }

    fn views(&self) -> ResultSet {
        let mut rows = self.object_rows(&[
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
                self.push(
                    &mut rows,
                    view,
                    vec![
                        schema.parent.map_or(Value::Null, |db| self.object_name(db)),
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
                    ],
                );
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
                self.database_name().into(),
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

fn object_parts(catalog: &Catalog, id: ObjectId) -> (Value, Value, Value) {
    let Some(o) = catalog.object(id) else {
        return (Value::Null, Value::Null, Value::Null);
    };
    let schema = o.parent.and_then(|s| catalog.object(s));
    let db = schema
        .and_then(|s| s.parent)
        .and_then(|d| catalog.object(d));
    (
        db.map_or(Value::Null, |d| Value::from(d.name.as_str())),
        schema.map_or(Value::Null, |s| Value::from(s.name.as_str())),
        Value::from(o.name.as_str()),
    )
}

fn tag_reference_rows(catalog: &Catalog) -> ResultSet {
    let mut rows = ResultSet::new(&[
        ("TAG_DATABASE", Text),
        ("TAG_SCHEMA", Text),
        ("TAG_NAME", Text),
        ("TAG_VALUE", Text),
        ("OBJECT_DATABASE", Text),
        ("OBJECT_SCHEMA", Text),
        ("OBJECT_NAME", Text),
        ("OBJECT_DOMAIN", Text),
        ("COLUMN_NAME", Text),
    ]);
    let mut assignments = catalog.tag_assignments_all();
    assignments.sort_by(|a, b| {
        (
            catalog.qualified_name(a.tag),
            catalog.qualified_name(a.target),
            a.column,
        )
            .cmp(&(
                catalog.qualified_name(b.tag),
                catalog.qualified_name(b.target),
                b.column,
            ))
    });
    for a in assignments {
        let Some(target) = catalog.object(a.target) else {
            continue;
        };
        let Some(tag) = catalog.object(a.tag) else {
            continue;
        };
        if !matches!(target.kind, ObjectKind::Table | ObjectKind::View)
            || tag.kind != ObjectKind::Tag
            || !catalog.is_live(a.target)
            || !catalog.is_live(a.tag)
        {
            continue;
        }
        let (td, ts, tn) = object_parts(catalog, a.tag);
        let (od, os, on) = object_parts(catalog, a.target);
        let column = a.column.and_then(|field| {
            target
                .detail
                .columns()?
                .iter()
                .find(|c| c.field_id == field)
                .map(|c| Value::from(c.name.as_str()))
        });
        rows.push(vec![
            td,
            ts,
            tn,
            Value::from(a.value),
            od,
            os,
            on,
            Value::from(if a.column.is_some() {
                "COLUMN"
            } else {
                "TABLE"
            }),
            column.unwrap_or(Value::Null),
        ]);
    }
    rows
}

fn policy_reference_rows(catalog: &Catalog) -> ResultSet {
    let mut rows = ResultSet::new(&[
        ("POLICY_DB", Text),
        ("POLICY_SCHEMA", Text),
        ("POLICY_NAME", Text),
        ("POLICY_KIND", Text),
        ("REF_DATABASE_NAME", Text),
        ("REF_SCHEMA_NAME", Text),
        ("REF_ENTITY_NAME", Text),
        ("REF_ENTITY_DOMAIN", Text),
        ("REF_COLUMN_NAME", Text),
        ("REF_ARG_COLUMN_NAMES", Text),
        ("POLICY_STATUS", Text),
        ("REF_TAG_NAME", Text),
        ("TAG_NAME", Text),
        ("ASSIGNMENT_TYPE", Text),
    ]);
    let column_names = |target: &Object, field: &u32| {
        target
            .detail
            .columns()
            .and_then(|cs| cs.iter().find(|c| c.field_id == *field))
            .map(|c| c.name.as_str().to_string())
    };
    let push = |rows: &mut ResultSet,
                policy: ObjectId,
                target: ObjectId,
                column: Option<&str>,
                args: Option<&str>,
                tag: Option<ObjectId>,
                kind: &str| {
        let Some(pol) = catalog.object(policy) else {
            return;
        };
        let Some(t) = catalog.object(target) else {
            return;
        };
        if !matches!(
            pol.kind,
            ObjectKind::MaskingPolicy | ObjectKind::RowAccessPolicy
        ) || !matches!(t.kind, ObjectKind::Table | ObjectKind::View)
            || !catalog.is_live(policy)
            || !catalog.is_live(target)
            || tag.is_some_and(|tag| !catalog.is_live(tag))
        {
            return;
        }
        let (pd, ps, pn) = object_parts(catalog, policy);
        let (td, ts, tn) = object_parts(catalog, target);
        let tag_name = tag.map_or(Value::Null, |t| Value::from(catalog.qualified_name(t)));
        rows.push(vec![
            pd,
            ps,
            pn,
            Value::from(pol.kind.keyword().replace(' ', "_")),
            td,
            ts,
            tn,
            Value::from(t.kind.keyword()),
            column.map_or(Value::Null, Value::from),
            args.map_or(Value::Null, Value::from),
            Value::from("ACTIVE"),
            tag_name.clone(),
            tag_name,
            Value::from(kind),
        ]);
    };
    let mut objects: Vec<&Object> = catalog.objects().collect();
    objects.sort_by_key(|o| catalog.qualified_name(o.id));
    for target in &objects {
        if !matches!(target.kind, ObjectKind::Table | ObjectKind::View)
            || !catalog.is_live(target.id)
        {
            continue;
        }
        let Some(columns) = target.detail.columns() else {
            continue;
        };
        let mut assignments: Vec<_> = catalog.assignments_on(target.id).collect();
        assignments.sort_by_key(|a| a.policy);
        for a in assignments {
            if !catalog.is_live(a.policy) {
                continue;
            }
            let Some(pol) = catalog.object(a.policy) else {
                continue;
            };
            if pol.kind == ObjectKind::MaskingPolicy {
                let masked = a.columns.first().and_then(|f| column_names(target, f));
                let rest = a
                    .columns
                    .iter()
                    .skip(1)
                    .filter_map(|f| column_names(target, f))
                    .collect::<Vec<_>>()
                    .join(",");
                push(
                    &mut rows,
                    a.policy,
                    target.id,
                    masked.as_deref(),
                    (!rest.is_empty()).then_some(rest.as_str()),
                    None,
                    "DIRECT_MASKING_POLICY",
                );
            } else {
                let args = a
                    .columns
                    .iter()
                    .filter_map(|f| column_names(target, f))
                    .collect::<Vec<_>>()
                    .join(",");
                push(
                    &mut rows,
                    a.policy,
                    target.id,
                    None,
                    (!args.is_empty()).then_some(args.as_str()),
                    None,
                    "ROW_ACCESS_POLICY",
                );
            }
        }
        if target.kind != ObjectKind::Table {
            continue;
        }
        let tag_assignments = catalog.tag_assignments_on(target.id);
        let mut seen = std::collections::BTreeSet::new();
        for col in columns {
            let Some(key) = tag_type_family(&col.logical_type) else {
                continue;
            };
            let mut tags = std::collections::BTreeSet::new();
            for a in &tag_assignments {
                if !catalog.is_live(a.tag)
                    || !catalog
                        .object(a.tag)
                        .is_some_and(|tag| tag.kind == ObjectKind::Tag)
                {
                    continue;
                }
                if a.column.is_none() || a.column == Some(col.field_id) {
                    tags.insert(a.tag);
                }
            }
            for tag in tags {
                if let Some(pol) = catalog.tag_masking_policy(tag, key)
                    && seen.insert((pol, target.id, col.field_id, tag))
                {
                    push(
                        &mut rows,
                        pol,
                        target.id,
                        Some(col.name.as_str()),
                        None,
                        Some(tag),
                        "TAG_MASKING_POLICY",
                    );
                }
            }
        }
    }
    rows
}

// Called only after the ACCOUNTADMIN check. The database filter is disabled in this mode.
pub(super) fn account_usage(name: &str, catalog: &Catalog, roles: &RoleSet) -> Option<ResultSet> {
    let view = match name {
        "DATABASES" => View::Databases,
        "SCHEMATA" => View::Schemata,
        "TABLES" => View::Tables,
        "COLUMNS" => View::Columns,
        "VIEWS" => View::Views,
        "TAG_REFERENCES" => return Some(tag_reference_rows(catalog)),
        "POLICY_REFERENCES" => return Some(policy_reference_rows(catalog)),
        // The account journal supplies the measurements at bind time.
        "WAREHOUSE_EVENTS_HISTORY" | "WAREHOUSE_METERING_HISTORY" => {
            return Some(ResultSet::default());
        }
        _ => return None,
    };
    let source = Information {
        catalog,
        roles,
        user: roles.primary(),
        database: None,
    };
    Some(source.rows(view, None))
}

impl Information<'_> {
    fn scoped(&self, kind: ObjectKind) -> impl Iterator<Item = (&Object, &Object)> {
        self.catalog.objects().filter_map(move |o| {
            if o.kind != kind || !self.visible(o) {
                return None;
            }
            let s = self.catalog.object(o.parent?)?;
            (s.parent == self.database.map(|db| db.id)).then_some((s, o))
        })
    }

    fn functions(&self) -> ResultSet {
        let mut rows = ResultSet::new(&[
            ("FUNCTION_CATALOG", Text),
            ("FUNCTION_SCHEMA", Text),
            ("FUNCTION_NAME", Text),
            ("FUNCTION_OWNER", Text),
            ("ARGUMENT_SIGNATURE", Text),
            ("DATA_TYPE", Text),
            ("FUNCTION_LANGUAGE", Text),
            ("FUNCTION_DEFINITION", Text),
            ("IS_SECURE", Text),
            ("CREATED", Timestamp),
            ("COMMENT", Text),
        ]);
        for (s, o) in self.scoped(ObjectKind::Function) {
            if let Detail::Function {
                args,
                return_type,
                body,
                secure,
                ..
            } = Catalog::redact(self.roles.all(), o).detail
            {
                let sig = args
                    .iter()
                    .map(|(n, t)| format!("{n} {t}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                rows.push(vec![
                    self.database_name().into(),
                    s.name.as_str().into(),
                    o.name.as_str().into(),
                    self.object_name(o.owner),
                    format!("({sig})").into(),
                    return_type.into(),
                    "SQL".into(),
                    if body.is_empty() {
                        Value::Null
                    } else {
                        body.into()
                    },
                    yes_no(secure),
                    o.created_at.0.into(),
                    o.comment.clone().into(),
                ]);
            }
        }
        rows
    }

    fn sequences(&self) -> ResultSet {
        // The JS hop between the binder and Arrow can only carry 53-bit
        // JSON integers exactly. Keep the logical column type as Int64.
        let exact = |n: i64| {
            if n.unsigned_abs() >= (1 << 53) {
                Value::Text(n.to_string())
            } else {
                Value::Int(n)
            }
        };
        let mut rows = ResultSet::new(&[
            ("SEQUENCE_CATALOG", Text),
            ("SEQUENCE_SCHEMA", Text),
            ("SEQUENCE_NAME", Text),
            ("SEQUENCE_OWNER", Text),
            ("DATA_TYPE", Text),
            ("START_VALUE", Int),
            ("INCREMENT", Int),
            ("NEXT_VALUE", Int),
            ("CREATED", Timestamp),
            ("COMMENT", Text),
        ]);
        for (s, o) in self.scoped(ObjectKind::Sequence) {
            if let Detail::Sequence {
                start,
                next,
                increment,
            } = o.detail
            {
                rows.push(vec![
                    self.database_name().into(),
                    s.name.as_str().into(),
                    o.name.as_str().into(),
                    self.object_name(o.owner),
                    "BIGINT".into(),
                    exact(start),
                    exact(increment),
                    next.map_or(Value::Null, exact),
                    o.created_at.0.into(),
                    o.comment.clone().into(),
                ]);
            }
        }
        rows
    }

    fn stages(&self) -> ResultSet {
        let mut rows = ResultSet::new(&[
            ("STAGE_CATALOG", Text),
            ("STAGE_SCHEMA", Text),
            ("STAGE_NAME", Text),
            ("STAGE_OWNER", Text),
            ("STAGE_TYPE", Text),
            ("STAGE_URL", Text),
            ("CREATED", Timestamp),
            ("COMMENT", Text),
        ]);
        for (s, o) in self.scoped(ObjectKind::Stage) {
            if let Detail::Stage { external, url, .. } = &o.detail {
                rows.push(vec![
                    self.database_name().into(),
                    s.name.as_str().into(),
                    o.name.as_str().into(),
                    self.object_name(o.owner),
                    if *external { "EXTERNAL" } else { "INTERNAL" }.into(),
                    if self.roles.contains(o.owner) {
                        url.clone().into()
                    } else {
                        Value::Null
                    },
                    o.created_at.0.into(),
                    o.comment.clone().into(),
                ]);
            }
        }
        rows
    }

    fn formats(&self) -> ResultSet {
        let mut rows = ResultSet::new(&[
            ("FILE_FORMAT_CATALOG", Text),
            ("FILE_FORMAT_SCHEMA", Text),
            ("FILE_FORMAT_NAME", Text),
            ("FILE_FORMAT_OWNER", Text),
            ("FILE_FORMAT_TYPE", Text),
            ("FIELD_DELIMITER", Text),
            ("COMPRESSION", Text),
            ("CREATED", Timestamp),
            ("COMMENT", Text),
        ]);
        for (s, o) in self.scoped(ObjectKind::FileFormat) {
            if let Detail::FileFormat { options } = &o.detail {
                rows.push(vec![
                    self.database_name().into(),
                    s.name.as_str().into(),
                    o.name.as_str().into(),
                    self.object_name(o.owner),
                    options.get("TYPE").cloned().into(),
                    options.get("FIELD_DELIMITER").cloned().into(),
                    options.get("COMPRESSION").cloned().into(),
                    o.created_at.0.into(),
                    o.comment.clone().into(),
                ]);
            }
        }
        rows
    }

    fn constraints(&self) -> ResultSet {
        let mut rows = ResultSet::new(&[
            ("CONSTRAINT_CATALOG", Text),
            ("CONSTRAINT_SCHEMA", Text),
            ("CONSTRAINT_NAME", Text),
            ("TABLE_CATALOG", Text),
            ("TABLE_SCHEMA", Text),
            ("TABLE_NAME", Text),
            ("CONSTRAINT_TYPE", Text),
            ("IS_DEFERRABLE", Text),
            ("INITIALLY_DEFERRED", Text),
            ("ENFORCED", Text),
        ]);
        for (s, o) in self.scoped(ObjectKind::Table) {
            if let Detail::Table { keys, .. } = &o.detail {
                for k in keys {
                    let kind = match k.definition.kind {
                        KeyKind::Primary => "PRIMARY KEY",
                        KeyKind::Unique => "UNIQUE",
                        KeyKind::Foreign { .. } => "FOREIGN KEY",
                    };
                    rows.push(vec![
                        self.database_name().into(),
                        s.name.as_str().into(),
                        k.definition
                            .name
                            .as_ref()
                            .map_or(Value::Null, |n| n.as_str().into()),
                        self.database_name().into(),
                        s.name.as_str().into(),
                        o.name.as_str().into(),
                        kind.into(),
                        yes_no(false),
                        yes_no(false),
                        yes_no(false),
                    ]);
                }
            }
        }
        rows
    }

    fn privileges(&self, usage_only: bool) -> ResultSet {
        let mut rows = ResultSet::new(&[
            ("GRANTOR", Text),
            ("GRANTEE", Text),
            ("OBJECT_CATALOG", Text),
            ("OBJECT_SCHEMA", Text),
            ("OBJECT_NAME", Text),
            ("OBJECT_TYPE", Text),
            ("PRIVILEGE_TYPE", Text),
            ("IS_GRANTABLE", Text),
        ]);
        let mut push = |o: &Object, grantor, grantee, privilege: Privilege, option| {
            if usage_only && privilege != Privilege::Usage {
                return;
            }
            let schema = if Some(o.id) == self.database.map(|db| db.id) {
                Value::Null
            } else if o.parent == self.database.map(|db| db.id) {
                o.name.as_str().into()
            } else if let Some(s) = o
                .parent
                .and_then(|id| self.catalog.object(id))
                .filter(|s| s.parent == self.database.map(|db| db.id))
            {
                s.name.as_str().into()
            } else {
                return;
            };
            if !self.visible(o) {
                return;
            }
            rows.push(vec![
                grantor,
                self.object_name(grantee),
                self.database_name().into(),
                schema,
                o.name.as_str().into(),
                o.kind.keyword().into(),
                privilege.name().into(),
                yes_no(option),
            ]);
        };
        if !usage_only {
            for o in self.catalog.objects() {
                push(o, Value::Null, o.owner, Privilege::Ownership, true);
            }
        }
        for (g, option) in self.catalog.privilege_grants() {
            if let GrantTarget::Object(id) = g.target
                && let Some(o) = self.catalog.object(id)
            {
                push(
                    o,
                    self.object_name(g.grantor),
                    g.grantee,
                    g.privilege,
                    option,
                );
            }
        }
        rows
    }
}
