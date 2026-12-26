//! 監査用 Iceberg 表は利用者の名前空間に登録しない。認可条件を含む
//! Secure View を文ごとに作り、外側の述語・LIMIT より先に適用する。
use std::fmt::Write;

use shirokuma_contracts::scope::{TableBinding, ViewBinding};
use shirokuma_core::catalog::{Catalog, NameContext, Principal, RoleSet};
use shirokuma_core::error::{Error, ErrorCode, Result};
use shirokuma_core::ident::ObjectName;
use shirokuma_core::kind::ObjectKind;
use shirokuma_core::privilege::Privilege;
use sqlparser::ast::{
    Expr, Function, FunctionArg, FunctionArgExpr, FunctionArgOperator, FunctionArguments, Value,
};

use crate::classify::normalize_ident;
use crate::names::ident;

pub fn is_function(parts: &[String]) -> bool {
    matches!(parts,[name] if matches!(name.as_str(),"RESULT_SCAN"|"GET_QUERY_OPERATOR_STATS"|"POLICY_REFERENCES"))
        || matches!(parts, [schema, name] | [_, schema, name] if schema=="INFORMATION_SCHEMA" &&
        matches!(name.as_str(),"TABLE_SNAPSHOTS"|"POLICY_REFERENCES"|"TAG_REFERENCES"|"QUERY_HISTORY"|"QUERY_HISTORY_BY_USER"|"QUERY_HISTORY_BY_WAREHOUSE"|"TASK_HISTORY"))
}

pub fn denied() -> Error {
    Error::new(
        ErrorCode::ObjectNotFound,
        "History does not exist or not authorized.",
    )
}

/// 実行時・閲覧時の両方で同じ境界と所有者であることを確認する。名前の再利用も区別する。
pub fn ownership(object: &shirokuma_core::catalog::Object) -> String {
    format!("{:032x}{:032x}", object.id.0, object.owner.0)
}

fn view(name: String, filter: &str, tail: &str, catalog: &Catalog, roles: &RoleSet) -> ViewBinding {
    let ids = catalog
        .objects()
        .filter(|o| {
            matches!(
                o.kind,
                ObjectKind::View | ObjectKind::RowAccessPolicy | ObjectKind::MaskingPolicy
            ) && roles.contains(o.owner)
                && catalog.is_live(o.id)
        })
        .map(ownership)
        .collect::<Vec<_>>()
        .join(",");
    // 同一イベントの再配信と、受付だけが先に配信された場合の遅い終端を統合する。
    // 表示範囲、個別の検索条件、LIMIT を適用する前に、終端を優先して1件にする。
    let sql = format!(
        r#"SELECT
        "event_id" AS "EVENT_ID", "event_type" AS "EVENT_TYPE", "route" AS "ROUTE",
        CASE WHEN "error_code" = 'AUDIT_RESULT_PENDING' THEN NULL ELSE NULLIF("query_id",'') END AS "QUERY_ID",
        NULLIF("operation_id",'') AS "OPERATION_ID",
        NULLIF("user_name",'') AS "USER_NAME", NULLIF("role_name",'') AS "ROLE_NAME",
        NULLIF("warehouse_name",'') AS "WAREHOUSE_NAME", NULLIF("query_tag",'') AS "QUERY_TAG",
        NULLIF("query_text",'') AS "QUERY_TEXT", "execution_status" AS "EXECUTION_STATUS",
        NULLIF("error_code",'') AS "ERROR_CODE", NULLIF("object_name",'') AS "OBJECT_NAME",
        NULLIF("grantee_name",'') AS "GRANTEE_NAME", NULLIF("privilege",'') AS "PRIVILEGE",
        __shirokuma_profile("profile",'{ids}') AS "PROFILE",
        __shirokuma_plan("profile",'{ids}') AS "QUERY_PLAN",
        __shirokuma_bytes("profile",'{ids}') AS "BYTES_SCANNED",
        COALESCE(__shirokuma_error("profile",'{ids}'), NULLIF("error_code",'')) AS "ERROR_MESSAGE",
        to_timestamp_millis("start_time") AS "START_TIME", CASE WHEN "error_code" = 'AUDIT_RESULT_PENDING' THEN NULL ELSE to_timestamp_millis("end_time") END AS "END_TIME"
        FROM (
            SELECT *, ROW_NUMBER() OVER (
                PARTITION BY "event_id"
                ORDER BY CASE WHEN "error_code" = 'AUDIT_RESULT_PENDING' THEN 1 ELSE 0 END, "end_time" DESC
            ) AS "delivery_rank" FROM "AUDIT_EVENTS"
        ) AS "delivery" WHERE "delivery_rank" = 1 AND {filter} {tail}"#
    );
    ViewBinding {
        name,
        sql,
        secure: true,
        visible: false,
        metadata: None,
        bindings: vec![TableBinding {
            history: None,
            name: "AUDIT_EVENTS".into(),
            namespace: "__audit__".into(),
            table: "events".into(),
            policies: None,
            snapshot_id: None,
            schema_id: None,
            string_limits: vec![],
            timestamp_zones: vec![],
            variant_columns: vec![],
            column_types: vec![],
        }],
        views: vec![],
        column_types: vec![],
        row_access: None,
        row_access_mapping: vec![],
    }
}

fn access_history_view(name: String, _catalog: &Catalog, _roles: &RoleSet) -> ViewBinding {
    let sql = r#"SELECT
        "query_id" AS "QUERY_ID",
        to_timestamp_millis("start_time") AS "QUERY_START_TIME",
        "user_name" AS "USER_NAME",
        __shirokuma_access("profile",'direct') AS "DIRECT_OBJECTS_ACCESSED",
        __shirokuma_access("profile",'base') AS "BASE_OBJECTS_ACCESSED",
        __shirokuma_access("profile",'modified') AS "OBJECTS_MODIFIED"
        FROM (
            SELECT *, ROW_NUMBER() OVER (
                PARTITION BY "event_id"
                ORDER BY CASE WHEN "error_code" = 'AUDIT_RESULT_PENDING' THEN 1 ELSE 0 END, "end_time" DESC
            ) AS "delivery_rank" FROM "AUDIT_EVENTS"
        ) AS "delivery"
        WHERE "delivery_rank" = 1 AND "query_id" <> '' AND "execution_status" = 'SUCCESS'
          AND __shirokuma_access("profile",'has') = '1'"#
        .to_string();
    ViewBinding {
        name,
        sql,
        secure: true,
        visible: false,
        metadata: None,
        bindings: vec![TableBinding {
            history: None,
            name: "AUDIT_EVENTS".into(),
            namespace: "__audit__".into(),
            table: "events".into(),
            policies: None,
            snapshot_id: None,
            schema_id: None,
            string_limits: vec![],
            timestamp_zones: vec![],
            variant_columns: vec![],
            column_types: vec![],
        }],
        views: vec![],
        column_types: vec![],
        row_access: None,
        row_access_mapping: vec![],
    }
}

pub fn usage(
    parts: &[String],
    catalog: &Catalog,
    roles: &RoleSet,
    system_read: bool,
) -> Result<Option<ViewBinding>> {
    let [db, schema, name] = parts else {
        return Ok(None);
    };
    if db != "SHIROKUMA" || schema != "ACCOUNT_USAGE" {
        return Ok(None);
    }
    if !system_read || !roles.contains(catalog.system_roles().accountadmin) {
        return Err(denied());
    }
    if let Some(rows) = crate::information::account_usage(name, catalog, roles) {
        return Ok(Some(crate::metadata::table(parts.join("."), rows)));
    }
    if name == "ACCESS_HISTORY" {
        return Ok(Some(access_history_view(parts.join("."), catalog, roles)));
    }
    let filter = match name.as_str() {
        "QUERY_HISTORY" => r#""query_id" <> ''"#,
        "LOGIN_HISTORY" => r#""event_type" IN ('LOGIN','SETUP','ADMIN_RECOVERED')"#,
        "GRANTS_TO_ROLES" => r#""event_type" IN ('GRANT_ROLE','REVOKE_ROLE')"#,
        "GRANTS_TO_USERS" => r#""event_type" IN ('GRANT_USER','REVOKE_USER')"#,
        _ => return Err(denied()),
    };
    Ok(Some(view(parts.join("."), filter, "", catalog, roles)))
}

fn invalid() -> Error {
    Error::new(
        ErrorCode::InvalidParameterValue,
        "Invalid query history arguments.",
    )
}

fn arguments(f: &Function, kind: &str) -> Result<(u32, String)> {
    let FunctionArguments::List(list) = &f.args else {
        return Err(invalid());
    };
    if list.duplicate_treatment.is_some()
        || !list.clauses.is_empty()
        || f.filter.is_some()
        || f.over.is_some()
        || !f.within_group.is_empty()
        || f.null_treatment.is_some()
        || !matches!(f.parameters, FunctionArguments::None)
    {
        return Err(invalid());
    }
    let mut limit = None;
    let mut filter = String::new();
    let mut filtered_columns = std::collections::BTreeSet::new();
    for arg in &list.args {
        let FunctionArg::Named {
            name,
            arg: FunctionArgExpr::Expr(Expr::Value(v)),
            operator: FunctionArgOperator::RightArrow,
        } = arg
        else {
            return Err(invalid());
        };
        let key = normalize_ident(name);
        match (key.as_str(), &v.value) {
            ("RESULT_LIMIT", Value::Number(n, false)) if limit.is_none() => {
                limit = Some(
                    n.parse::<u32>()
                        .ok()
                        .filter(|n| (1..=10000).contains(n))
                        .ok_or_else(invalid)?,
                );
            }
            (_, Value::SingleQuotedString(s)) if !s.contains('\0') => {
                let column = match (kind, key.as_str()) {
                    ("QUERY_HISTORY_BY_USER", "USER_NAME") => "user_name",
                    ("QUERY_HISTORY_BY_USER", "QUERY_ID") => "query_id",
                    ("QUERY_HISTORY_BY_WAREHOUSE", "WAREHOUSE_NAME") => "warehouse_name",
                    _ => return Err(invalid()),
                };
                if !filtered_columns.insert(column) {
                    return Err(invalid());
                }
                // 生成したビューはエンジンでも再パースされる。引用符とバックスラッシュが
                // 再解釈されないよう、これらを含む名前は UTF-8 のバイト列から復元する。
                let value = if s.contains(['\'', '\\']) {
                    let mut hex = String::with_capacity(s.len() * 2);
                    for byte in s.bytes() {
                        write!(hex, "{byte:02x}").expect("writing to a String cannot fail");
                    }
                    format!("CAST(__lh_text_from_hex('{hex}') AS VARCHAR)")
                } else {
                    format!("'{s}'")
                };
                filter.push_str(&format!(r#" AND "{column}" = {value}"#));
            }
            _ => return Err(invalid()),
        }
    }
    Ok((limit.unwrap_or(100), filter))
}

pub fn history(
    catalog: &Catalog,
    principal: &Principal,
    ctx: NameContext,
    roles: &RoleSet,
    parts: &[String],
    f: &Function,
    index: usize,
) -> Result<ViewBinding> {
    if let [db, _, _] = parts {
        let db = catalog.resolve(
            principal,
            ObjectKind::Database,
            ctx,
            &ObjectName::new(vec![ident(db)?])?,
        )?;
        catalog.check_privilege_with(roles, db, Privilege::Usage)?;
    }
    match parts.last().map(String::as_str) {
        Some("TABLE_SNAPSHOTS") => {
            return crate::metadata::snapshots(catalog, principal, ctx, f);
        }
        Some("POLICY_REFERENCES") => {
            return crate::metadata::policies(catalog, principal, ctx, f, index);
        }
        Some("TAG_REFERENCES") => {
            return crate::metadata::tag_references(catalog, principal, ctx, f, index);
        }
        Some("TASK_HISTORY") => {
            return crate::metadata::task_history(catalog, roles, f, index);
        }
        Some(kind @ ("RESULT_SCAN" | "GET_QUERY_OPERATOR_STATS")) => {
            return crate::metadata::saved(f, kind, roles, catalog);
        }
        _ => {}
    }
    let (limit, extra) = arguments(f, parts.last().ok_or_else(invalid)?)?;
    let mut filter =
        r#""query_id" <> '' AND "end_time" >= (to_unixtime(now()) - 604800) * 1000"#.to_owned();
    if !roles.contains(catalog.system_roles().accountadmin)
        && !catalog.has_account_privilege(roles, Privilege::MonitorExecution)
    {
        let user = principal.user.ok_or_else(denied)?;
        filter.push_str(&format!(r#" AND ("user_id" = '{:032x}'"#, user.0));
        for wh in catalog.objects().filter(|o| {
            o.kind == ObjectKind::Warehouse
                && catalog.is_live(o.id)
                && catalog
                    .check_privilege_with(roles, o.id, Privilege::Monitor)
                    .is_ok()
        }) {
            filter.push_str(&format!(r#" OR "warehouse_id" = '{:032x}'"#, wh.id.0));
        }
        filter.push(')');
    }
    filter.push_str(&extra);
    Ok(view(
        format!("SHIROKUMA.HISTORY_INTERNAL.QUERY_{index}"),
        &filter,
        &format!(
            r#"QUALIFY ROW_NUMBER() OVER (ORDER BY "end_time" DESC,"event_id" DESC) <= {limit} ORDER BY "end_time" DESC,"EVENT_ID" DESC LIMIT {limit}"#
        ),
        catalog,
        roles,
    ))
}
