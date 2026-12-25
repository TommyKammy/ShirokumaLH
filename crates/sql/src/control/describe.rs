use super::*;

impl Control<'_> {
    pub(super) fn describe(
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
