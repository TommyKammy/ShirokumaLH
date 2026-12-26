//! Catalog expressions are resolved by the control plane, never by parsing user text in the engine.
use crate::classify::{normalize_ident, normalize_name};
use shirokuma_contracts::result::{ColumnType::Text, ResultSet, Value};
use shirokuma_contracts::scope::ViewBinding;
use shirokuma_core::catalog::{Catalog, Detail, KeyKind, NameContext, Principal, RoleSet};
use shirokuma_core::error::{Error, ErrorCode, Result};
use shirokuma_core::id::ObjectId;
use shirokuma_core::ident::ObjectName;
use shirokuma_core::kind::ObjectKind;
use shirokuma_core::param::Param;
use shirokuma_core::privilege::Privilege;
use sqlparser::ast::{
    Expr, Function, FunctionArg, FunctionArgExpr, FunctionArgOperator, Value as Literal,
};

fn invalid() -> Error {
    Error::new(
        ErrorCode::InvalidParameterValue,
        "Invalid metadata function arguments.",
    )
}
fn unsupported() -> Error {
    Error::new(
        ErrorCode::FeatureNotSupported,
        "This definition cannot be reproduced as a single safe CREATE statement.",
    )
}
fn literal(arg: &FunctionArgExpr) -> Result<&str> {
    if let FunctionArgExpr::Expr(Expr::Value(v)) = arg
        && let Literal::SingleQuotedString(s) = &v.value
    {
        return Ok(s);
    }
    Err(invalid())
}
fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\\', "\\\\").replace('\'', "''"))
}
fn comment(value: &Option<String>) -> String {
    value
        .as_ref()
        .map(|v| format!(" COMMENT = {}", quote(v)))
        .unwrap_or_default()
}
fn options(values: &std::collections::BTreeMap<String, String>) -> String {
    values
        .iter()
        .map(|(k, v)| {
            let v = match k.as_str() {
                "NULL_IF" | "SKIP_HEADER" => v.clone(),
                "FIELD_DELIMITER"
                | "RECORD_DELIMITER"
                | "FIELD_OPTIONALLY_ENCLOSED_BY"
                | "ESCAPE"
                | "ESCAPE_UNENCLOSED_FIELD"
                | "DATE_FORMAT"
                | "TIME_FORMAT"
                | "TIMESTAMP_FORMAT"
                | "ENCODING"
                | "BINARY_FORMAT" => quote(v),
                _ => v.clone(),
            };
            format!("{k}={v}")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub(super) fn ddl(c: &Catalog, p: &Principal, ctx: NameContext, f: &Function) -> Result<String> {
    use ObjectKind as K;
    let [FunctionArg::Unnamed(a), FunctionArg::Unnamed(b)] =
        crate::query::arguments(f).ok_or_else(invalid)?
    else {
        return Err(invalid());
    };
    let kind = match literal(a)?.replace('_', " ").to_ascii_uppercase().as_str() {
        "DATABASE" => K::Database,
        "SCHEMA" => K::Schema,
        "TABLE" => K::Table,
        "VIEW" => K::View,
        "FUNCTION" => K::Function,
        "SEQUENCE" => K::Sequence,
        "MASKING POLICY" => K::MaskingPolicy,
        "ROW ACCESS POLICY" => K::RowAccessPolicy,
        "FILE FORMAT" => K::FileFormat,
        "STAGE" => K::Stage,
        "WAREHOUSE" => K::Warehouse,
        "ROLE" => K::Role,
        _ => return Err(invalid()),
    };
    let raw = literal(b)?;
    let (name, types) = if kind == K::Function && raw.ends_with(')') {
        let shirokuma_contracts::command::Command::Describe {
            name, signature, ..
        } = crate::parser::parse_command(&format!("DESCRIBE FUNCTION {raw}"))?
        else {
            return Err(invalid());
        };
        (crate::names::object_name(&name)?, signature)
    } else {
        (ObjectName::parse(raw, false)?, None)
    };
    let id = c.resolve(p, kind, ctx, &name)?;
    let o = c.object(id).ok_or_else(crate::history::denied)?;
    let owner = c.role_set(p)?.contains(o.owner);
    if !owner
        && matches!(
            o.detail,
            Detail::View { secure: true, .. }
                | Detail::Function { secure: true, .. }
                | Detail::MaskingPolicy(_)
                | Detail::RowAccessPolicy(_)
        )
    {
        return Err(Error::not_found(raw));
    }
    let name = c.qualified_name(id);
    let note = comment(&o.comment);
    let head = format!("CREATE {} {name}", kind.keyword());
    let retention = o
        .params
        .get(&Param::DataRetentionTimeInDays)
        .map(|v| format!(" DATA_RETENTION_TIME_IN_DAYS = {}", v.display()))
        .unwrap_or_default();
    let assignments = c.assignments_on(id).collect::<Vec<_>>();
    let sql = match &o.detail {
        Detail::Role | Detail::Database => format!("{head}{retention}{note}"),
        Detail::Schema { managed_access } => format!(
            "{head}{}{retention}{note}",
            if *managed_access {
                " WITH MANAGED ACCESS"
            } else {
                ""
            }
        ),
        Detail::Warehouse(w) => format!(
            "{head} WAREHOUSE_SIZE={} AUTO_SUSPEND={} AUTO_RESUME={} INITIALLY_SUSPENDED={} MAX_CONCURRENCY_LEVEL={}{note}",
            w.size.name(),
            w.auto_suspend.unwrap_or(0),
            w.auto_resume,
            w.initially_suspended,
            w.max_concurrency_level
        ),
        Detail::Sequence {
            start, increment, ..
        } => format!("{head} START = {start} INCREMENT = {increment}{note}"),
        Detail::Function {
            args,
            return_type,
            body,
            secure,
            ..
        } => {
            if types.is_some_and(|ts| !args.iter().map(|(_, t)| t).eq(&ts)) {
                return Err(Error::not_found(raw));
            }
            let args = args
                .iter()
                .map(|(n, t)| Ok(format!("{} {t}", crate::names::ident(n)?.to_sql())))
                .collect::<Result<Vec<_>>>()?
                .join(", ");
            format!(
                "CREATE {}FUNCTION {name}({args}) RETURNS {return_type} LANGUAGE SQL{note} AS {}",
                if *secure { "SECURE " } else { "" },
                quote(body)
            )
        }
        Detail::View {
            definition,
            columns,
            secure,
            ..
        } if assignments.is_empty() => {
            let cols = if columns.iter().any(|col| col.comment.is_some()) {
                format!(
                    " ({})",
                    columns
                        .iter()
                        .map(|col| format!("{}{}", col.name.to_sql(), comment(&col.comment)))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            } else {
                String::new()
            };
            format!(
                "CREATE {}VIEW {name}{cols}{note} AS {definition}",
                if *secure { "SECURE " } else { "" }
            )
        }
        Detail::Table { columns, keys } if retention.is_empty() => {
            let fields = |ids: &[u32]| {
                ids.iter()
                    .map(|id| {
                        columns
                            .iter()
                            .find(|col| col.field_id == *id)
                            .map(|col| col.name.to_sql())
                            .ok_or_else(unsupported)
                    })
                    .collect::<Result<Vec<_>>>()
                    .map(|v| v.join(", "))
            };
            let mut defs = Vec::new();
            for col in columns {
                let mut def = format!(
                    "{} {}{}{}",
                    col.name.to_sql(),
                    col.logical_type,
                    if col.nullable { "" } else { " NOT NULL" },
                    comment(&col.comment)
                );
                for m in assignments
                    .iter()
                    .filter(|m| m.columns.first() == Some(&col.field_id))
                {
                    if !owner
                        || !c
                            .object(m.policy)
                            .is_some_and(|p| p.kind == K::MaskingPolicy)
                    {
                        return Err(unsupported());
                    }
                    def.push_str(&format!(
                        " MASKING POLICY {} USING ({})",
                        c.qualified_name(m.policy),
                        fields(&m.columns)?
                    ));
                }
                defs.push(def);
            }
            for k in keys {
                let label = k
                    .definition
                    .name
                    .as_ref()
                    .map(|n| format!("CONSTRAINT {} ", n.to_sql()))
                    .unwrap_or_default();
                let cols = fields(&k.fields)?;
                let key = match &k.definition.kind {
                    KeyKind::Primary => format!("PRIMARY KEY ({cols})"),
                    KeyKind::Unique => format!("UNIQUE ({cols})"),
                    KeyKind::Foreign { table, columns } => {
                        let refs = if columns.is_empty() {
                            String::new()
                        } else {
                            format!(
                                " ({})",
                                columns
                                    .iter()
                                    .map(|n| n.to_sql())
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            )
                        };
                        format!("FOREIGN KEY ({cols}) REFERENCES {}{refs}", table.to_sql())
                    }
                };
                defs.push(format!("{label}{key}"));
            }
            format!("{head} ({}){note}", defs.join(", "))
        }
        Detail::MaskingPolicy(d) | Detail::RowAccessPolicy(d) => format!(
            "{head} AS ({}) RETURNS {} -> {}{note}",
            d.signature, d.return_type, d.body
        ),
        Detail::FileFormat { options: values } => format!("{head} {}{note}", options(values)),
        Detail::Stage {
            external: false,
            options: values,
            format,
            ..
        } if owner => {
            let fmt = if let Some(id) = format {
                format!(
                    " FILE_FORMAT = (FORMAT_NAME = {})",
                    quote(&c.qualified_name(*id))
                )
            } else if values.is_empty() {
                String::new()
            } else {
                format!(" FILE_FORMAT = ({})", options(values))
            };
            format!("{head}{fmt}{note}")
        }
        _ => return Err(unsupported()),
    };
    crate::parser::parse_command(&sql).map_err(|_| unsupported())?;
    Ok(sql)
}

pub(super) fn table(name: String, rows: ResultSet) -> ViewBinding {
    ViewBinding {
        name,
        metadata: Some(rows),
        sql: String::new(),
        secure: false,
        visible: true,
        bindings: vec![],
        views: vec![],
        column_types: vec![],
        row_access: None,
        row_access_mapping: vec![],
    }
}

pub(super) fn saved(f: &Function, kind: &str, roles: &RoleSet, c: &Catalog) -> Result<ViewBinding> {
    let args = crate::query::arguments(f).ok_or_else(invalid)?;
    let key = match args {
        [] if kind == "LAST_QUERY_ID" => "LAST".to_string(),
        [FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::Function(last)))]
            if normalize_name(&last.name) == Some(vec!["LAST_QUERY_ID".into()])
                && crate::query::arguments(last) == Some(&[]) =>
        {
            "LAST".to_string()
        }
        [FunctionArg::Unnamed(a)] if kind != "LAST_QUERY_ID" => {
            let id = literal(a)?;
            if id.len() != 36
                || !id.bytes().enumerate().all(|(i, b)| {
                    if matches!(i, 8 | 13 | 18 | 23) {
                        b == b'-'
                    } else {
                        b.is_ascii_hexdigit()
                    }
                })
            {
                return Err(invalid());
            }
            id.replace('-', "").to_uppercase()
        }
        _ => return Err(invalid()),
    };
    let mut rows = ResultSet::new(&[("QUERY_ID", Text)]);
    if kind == "GET_QUERY_OPERATOR_STATS" {
        for o in c.objects().filter(|o| {
            roles.contains(o.owner)
                && c.is_live(o.id)
                && matches!(
                    o.kind,
                    ObjectKind::View | ObjectKind::RowAccessPolicy | ObjectKind::MaskingPolicy
                )
        }) {
            rows.push(vec![crate::history::ownership(o).into()]);
        }
    }
    Ok(table(
        format!("SHIROKUMA.HISTORY_INTERNAL.{kind}_{key}"),
        rows,
    ))
}

/// Only the binder may issue this marker. The journal is keyed by the stable
/// object ID, so a DROP/recreate cannot inherit another table's history.
pub(super) fn snapshots(
    c: &Catalog,
    p: &Principal,
    ctx: NameContext,
    f: &Function,
) -> Result<ViewBinding> {
    let [FunctionArg::Unnamed(arg)] = crate::query::arguments(f).ok_or_else(invalid)? else {
        return Err(invalid());
    };
    let name = ObjectName::parse(literal(arg)?, false)?;
    let id = c.resolve(p, ObjectKind::Table, ctx, &name)?;
    c.check_privilege(p, id, Privilege::Select)?;
    Ok(table(
        format!("SHIROKUMA.HISTORY_INTERNAL.SNAPSHOTS_{:032X}", id.0),
        ResultSet::default(),
    ))
}

fn split_name(raw: &str) -> Result<Vec<shirokuma_core::ident::Ident>> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    for c in raw.chars() {
        match c {
            '"' => {
                in_quotes = !in_quotes;
                current.push(c);
            }
            '.' if !in_quotes => {
                parts.push(crate::names::ident(&current)?);
                current.clear();
            }
            _ => current.push(c),
        }
    }
    if in_quotes {
        return Err(Error::new(
            ErrorCode::SyntaxError,
            "unterminated quoted identifier",
        ));
    }
    parts.push(crate::names::ident(&current)?);
    Ok(parts)
}

fn display_parts(c: &Catalog, id: ObjectId) -> (Value, Value, Value) {
    let Some(o) = c.object(id) else {
        return (Value::Null, Value::Null, Value::Null);
    };
    let schema = o.parent.and_then(|s| c.object(s));
    let db = schema.and_then(|s| s.parent).and_then(|d| c.object(d));
    (
        db.map_or(Value::Null, |d| Value::from(d.name.as_str())),
        schema.map_or(Value::Null, |s| Value::from(s.name.as_str())),
        Value::from(o.name.as_str()),
    )
}

/// `TABLE(INFORMATION_SCHEMA.TAG_REFERENCES('<対象名>', 'TABLE' | 'COLUMN'))`。
pub(super) fn tag_references(
    c: &Catalog,
    p: &Principal,
    ctx: NameContext,
    f: &Function,
    index: usize,
) -> Result<ViewBinding> {
    let args = crate::query::arguments(f).ok_or_else(invalid)?;
    let (name, domain) = match args {
        [FunctionArg::Unnamed(a), FunctionArg::Unnamed(b)] => (literal(a)?, literal(b)?),
        _ if args.iter().all(|a| {
            matches!(
                a,
                FunctionArg::Named {
                    operator: FunctionArgOperator::RightArrow,
                    ..
                }
            )
        }) =>
        {
            let mut map = std::collections::BTreeMap::new();
            for arg in args {
                let FunctionArg::Named {
                    name,
                    arg,
                    operator: FunctionArgOperator::RightArrow,
                } = arg
                else {
                    return Err(invalid());
                };
                if map.insert(normalize_ident(name), literal(arg)?).is_some() {
                    return Err(invalid());
                }
            }
            let object = map.remove("OBJECT_NAME").ok_or_else(invalid)?;
            let domain = map.remove("OBJECT_DOMAIN").ok_or_else(invalid)?;
            if !map.is_empty() {
                return Err(invalid());
            }
            (object, domain)
        }
        _ => return Err(invalid()),
    };
    let roles = c.role_set(p)?;
    let visible = |id: ObjectId| c.is_visible(roles.all(), id);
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
    let domain = domain.trim().to_ascii_uppercase();
    match domain.as_str() {
        "TABLE" => {
            let object_name = ObjectName::parse(name, false)?;
            let id = c.resolve(p, ObjectKind::Table, ctx, &object_name)?;
            c.check_privilege(p, id, Privilege::Ownership)?;
            let (od, os, on) = display_parts(c, id);
            let mut assignments = c
                .tag_assignments_on(id)
                .into_iter()
                .filter(|a| a.column.is_none() && visible(a.tag))
                .collect::<Vec<_>>();
            assignments.sort_by_key(|a| c.qualified_name(a.tag));
            for a in assignments {
                let (td, ts, tn) = display_parts(c, a.tag);
                rows.push(vec![
                    td,
                    ts,
                    tn,
                    Value::from(a.value.clone()),
                    od.clone(),
                    os.clone(),
                    on.clone(),
                    Value::from("TABLE"),
                    Value::Null,
                ]);
            }
        }
        "COLUMN" => {
            let parts = split_name(name)?;
            if parts.len() < 2 {
                return Err(invalid());
            }
            let (table_parts, column) = parts.split_at(parts.len() - 1);
            let table_name = ObjectName::new(table_parts.to_vec())?;
            let column = column[0].clone();
            let id = c.resolve(p, ObjectKind::Table, ctx, &table_name)?;
            c.check_privilege(p, id, Privilege::Ownership)?;
            let Some(field) = c
                .object(id)
                .and_then(|o| o.detail.columns())
                .and_then(|cols| cols.iter().find(|col| col.name == column))
                .map(|col| col.field_id)
            else {
                return Err(Error::new(
                    ErrorCode::ObjectNotFound,
                    format!("Column '{}' does not exist.", column.to_sql()),
                ));
            };
            let (od, os, on) = display_parts(c, id);
            let assignments = c.tag_assignments_on(id);
            let mut tags: std::collections::BTreeMap<ObjectId, String> =
                std::collections::BTreeMap::new();
            for a in &assignments {
                if a.column.is_none() {
                    tags.insert(a.tag, a.value.clone());
                }
            }
            for a in &assignments {
                if a.column == Some(field) {
                    tags.insert(a.tag, a.value.clone());
                }
            }
            let mut ordered = tags.into_iter().collect::<Vec<_>>();
            ordered.sort_by_key(|(tag, _)| c.qualified_name(*tag));
            for (tag, value) in ordered {
                if !visible(tag) {
                    continue;
                }
                let (td, ts, tn) = display_parts(c, tag);
                rows.push(vec![
                    td,
                    ts,
                    tn,
                    Value::from(value),
                    od.clone(),
                    os.clone(),
                    on.clone(),
                    Value::from("COLUMN"),
                    Value::from(column.as_str()),
                ]);
            }
        }
        _ => return Err(invalid()),
    }
    Ok(table(
        format!("SHIROKUMA.HISTORY_INTERNAL.TAG_REFERENCES_{index}"),
        rows,
    ))
}

/// `TABLE(INFORMATION_SCHEMA.TASK_HISTORY())`。見せてよい実行だけを、本文・結果を含めずに返す
/// （仕様書 §9.13.2）。呼び出し側の権限では、Task の実行権限を付加しない。
pub(super) fn task_history(
    c: &Catalog,
    roles: &RoleSet,
    f: &Function,
    index: usize,
) -> Result<ViewBinding> {
    if !crate::query::arguments(f).ok_or_else(invalid)?.is_empty() {
        return Err(invalid());
    }
    use shirokuma_contracts::result::ColumnType::{Text, Timestamp};
    let mut rows = ResultSet::new(&[
        ("NAME", Text),
        ("DATABASE_NAME", Text),
        ("SCHEMA_NAME", Text),
        ("RUN_ID", Text),
        ("SCHEDULED_TIME", Timestamp),
        ("STATE", Text),
        ("ERROR_CODE", Text),
        ("TASK_ID", Text),
    ]);
    let mut runs: Vec<_> = c
        .task_runs()
        .filter(|run| c.task_run_visible(run, roles))
        .collect();
    runs.sort_by_key(|run| (run.scheduled_at.0, run.run_id.0));
    for run in runs {
        rows.push(vec![
            Value::Text(run.name.clone()),
            Value::Text(run.database_name.clone()),
            Value::Text(run.schema_name.clone()),
            Value::Text(crate::operations::format_operation_id(run.run_id)),
            Value::Int(run.scheduled_at.0),
            Value::Text(run.state.name().to_string()),
            run.error_code.clone().into(),
            Value::Text(format!("{:032x}", run.task.0)),
        ]);
    }
    Ok(table(
        format!("SHIROKUMA.HISTORY_INTERNAL.TASK_HISTORY_{index}"),
        rows,
    ))
}

pub(super) fn policies(
    c: &Catalog,
    p: &Principal,
    ctx: NameContext,
    f: &Function,
    index: usize,
) -> Result<ViewBinding> {
    use ObjectKind as K;
    let mut args = std::collections::BTreeMap::new();
    for arg in crate::query::arguments(f).ok_or_else(invalid)? {
        let FunctionArg::Named {
            name,
            arg,
            operator: FunctionArgOperator::RightArrow,
        } = arg
        else {
            return Err(invalid());
        };
        if args.insert(normalize_ident(name), literal(arg)?).is_some() {
            return Err(invalid());
        }
    }
    let roles = c.role_set(p)?;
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
    ]);
    let mut pairs = Vec::new();
    if let Some(pol) = args.remove("POLICY_NAME") {
        let name = ObjectName::parse(pol, false)?;
        let mut found = false;
        for kind in [K::MaskingPolicy, K::RowAccessPolicy] {
            let id = match c.resolve(p, kind, ctx, &name) {
                Ok(id) => id,
                Err(e) if e.code == ErrorCode::ObjectNotFound => continue,
                Err(e) => return Err(e),
            };
            c.check_privilege(p, id, Privilege::Ownership)?;
            found = true;
            for o in c
                .objects()
                .filter(|o| c.is_live(o.id) && c.is_visible(roles.all(), o.id))
            {
                pairs.extend(c.assignments_on(o.id).filter(|a| a.policy == id));
            }
        }
        if !found {
            return Err(Error::not_found(pol));
        }
    } else {
        let name = ObjectName::parse(args.remove("REF_ENTITY_NAME").ok_or_else(invalid)?, false)?;
        let kind = match args
            .remove("REF_ENTITY_DOMAIN")
            .ok_or_else(invalid)?
            .to_ascii_uppercase()
            .as_str()
        {
            "TABLE" => K::Table,
            "VIEW" => K::View,
            _ => return Err(invalid()),
        };
        let id = c.resolve(p, kind, ctx, &name)?;
        c.check_privilege(p, id, Privilege::Ownership)?;
        pairs.extend(
            c.assignments_on(id)
                .filter(|a| c.is_visible(roles.all(), a.policy)),
        );
    }
    if !args.is_empty() {
        return Err(invalid());
    }
    let parents = |o: &shirokuma_core::catalog::Object| {
        let s = o.parent.and_then(|id| c.object(id)).ok_or_else(invalid)?;
        let d = s.parent.and_then(|id| c.object(id)).ok_or_else(invalid)?;
        Ok::<_, Error>((Value::from(d.name.as_str()), Value::from(s.name.as_str())))
    };
    for a in pairs {
        let pol = c.object(a.policy).ok_or_else(invalid)?;
        let target = c.object(a.target).ok_or_else(invalid)?;
        let (pd, ps) = parents(pol)?;
        let (td, ts) = parents(target)?;
        let mut cols = a.columns.iter().filter_map(|id| {
            target
                .detail
                .columns()?
                .iter()
                .find(|col| col.field_id == *id)
                .map(|col| col.name.as_str())
        });
        let column = if pol.kind == K::MaskingPolicy {
            cols.next().map_or(Value::Null, Value::from)
        } else {
            Value::Null
        };
        let rest = cols.collect::<Vec<_>>().join(",");
        rows.push(vec![
            pd,
            ps,
            pol.name.as_str().into(),
            pol.kind.keyword().replace(' ', "_").into(),
            td,
            ts,
            target.name.as_str().into(),
            target.kind.keyword().into(),
            column,
            if rest.is_empty() {
                Value::Null
            } else {
                rest.into()
            },
            "ACTIVE".into(),
        ]);
    }
    Ok(table(
        format!("SHIROKUMA.HISTORY_INTERNAL.POLICIES_{index}"),
        rows,
    ))
}

#[cfg(test)]
mod tests {
    use crate::lexer::{Kind, tokenize};

    #[test]
    fn ddl_literals_round_trip_through_the_command_lexer() {
        for value in [r"C:\temp\new", r"it's a \", r"CONCAT('a', '\t')"] {
            let tokens = tokenize(&super::quote(value)).unwrap();
            assert_eq!(tokens.len(), 1);
            assert_eq!(tokens[0].kind, Kind::Str(value.into()));
        }
    }
}
