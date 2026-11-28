//! セッションの文脈とパラメータ（仕様書 §3.4、§5）。
mod common;

use common::*;
use shirokuma_core::catalog::{Detail, UserChange};
use shirokuma_core::error::ErrorCode;
use shirokuma_core::ident::ObjectName;
use shirokuma_core::kind::ObjectKind;
use shirokuma_core::param::{Param, ParamValue};
use shirokuma_core::privilege::Privilege;
use shirokuma_core::session::{SecondaryRoles, SecondaryRolesSpec};

#[test]
fn login_uses_defaults_and_empties_unusable_ones() {
    let mut g = governed();
    let sysadmin = g.fx.admin("SYSADMIN");
    g.fx.warehouse(&sysadmin, "WH");
    let ua = g.fx.admin("USERADMIN");
    for change in [
        UserChange::DefaultWarehouse(Some(n("WH"))),
        UserChange::DefaultNamespace(Some(name("SALES.CORE"))),
        UserChange::DefaultRole(Some(n("OWNER_ROLE"))),
    ] {
        g.fx.cat.alter_user(&ua, &n("ANALYST_U"), change).unwrap();
    }
    // OWNER_ROLEは付与されていない、WHのUSAGEもない: どちらも使えないのでPUBLICと空。ログインは成功する。
    let s = g.fx.cat.open_session(g.fx.user("ANALYST_U")).unwrap();
    assert_eq!(s.primary_role, g.fx.sys().public);
    assert_eq!(s.warehouse, None);
    assert_eq!(s.secondary_roles, SecondaryRoles::All);
    // SALES.COREはANALYSTのセカンダリロール（ALL）で使える。
    assert_eq!(s.database, Some(g.db));
    assert_eq!(s.schema, Some(g.core));

    let sa = g.fx.admin("SECURITYADMIN");
    g.fx.grant(
        &sa,
        &[Privilege::Usage],
        ObjectKind::Warehouse,
        "WH",
        "ANALYST",
    )
    .unwrap();
    g.fx.cat
        .alter_user(
            &ua,
            &n("ANALYST_U"),
            UserChange::DefaultRole(Some(n("ANALYST"))),
        )
        .unwrap();
    let s = g.fx.cat.open_session(g.fx.user("ANALYST_U")).unwrap();
    assert_eq!(s.primary_role, g.fx.role("ANALYST"));
    assert!(s.warehouse.is_some());
}

#[test]
fn use_statements_check_grants_and_usage() {
    let mut g = governed();
    let mut s = g.fx.cat.open_session(g.fx.user("RESTRICTED_U")).unwrap();
    assert_eq!(
        code(g.fx.cat.use_role(&mut s, &n("ANALYST"))),
        ErrorCode::ObjectNotFound
    );
    g.fx.cat.use_role(&mut s, &n("RESTRICTED")).unwrap();
    assert_eq!(
        code(g.fx.cat.use_database(&mut s, &n("NO_SUCH"))),
        ErrorCode::ObjectNotFound
    );
    g.fx.cat.use_database(&mut s, &n("SALES")).unwrap();
    assert_eq!(s.schema, None);
    assert_eq!(
        code(g.fx.cat.use_schema(&mut s, &name("SEC"))),
        ErrorCode::ObjectNotFound
    );
    g.fx.cat.use_schema(&mut s, &name("CORE")).unwrap();
    assert_eq!(s.schema, Some(g.core));
    let sysadmin = g.fx.admin("SYSADMIN");
    g.fx.warehouse(&sysadmin, "WH");
    assert_eq!(
        code(g.fx.cat.use_warehouse(&mut s, &n("WH"))),
        ErrorCode::ObjectNotFound
    );
    // 現在のスキーマで1部分の名前を解決する。
    let p = g.fx.cat.principal(&s);
    assert_eq!(
        g.fx.cat
            .resolve(&p, ObjectKind::View, s.name_context(), &name("V_ORDERS"))
            .unwrap(),
        g.v_orders
    );
}

#[test]
fn unqualified_names_need_a_current_database_and_schema() {
    let mut g = governed();
    let mut s = g.fx.cat.open_session(g.fx.user("OWNER")).unwrap();
    s.database = None;
    s.schema = None;
    let p = g.fx.cat.principal(&s);
    assert_eq!(
        code(
            g.fx.cat
                .resolve(&p, ObjectKind::Table, s.name_context(), &name("ORDERS"))
        ),
        ErrorCode::NoCurrentDatabase
    );
    g.fx.cat.use_database(&mut s, &n("SALES")).unwrap();
    assert_eq!(
        code(
            g.fx.cat
                .resolve(&p, ObjectKind::Table, s.name_context(), &name("ORDERS"))
        ),
        ErrorCode::NoCurrentSchema
    );
    assert_eq!(
        g.fx.cat
            .resolve(
                &p,
                ObjectKind::Table,
                s.name_context(),
                &name("CORE.ORDERS")
            )
            .unwrap(),
        g.orders
    );
    // アカウント直下のオブジェクトに修飾名は使えない。
    let err =
        g.fx.create(&p, ObjectKind::Database, "A.B", Detail::Database)
            .unwrap_err();
    assert_eq!(err.code, ErrorCode::SyntaxError);
    // 現在のデータベースが後から削除されていれば、存在しないものと同じ扱い。
    let now = g.fx.now;
    g.fx.cat
        .drop(
            &p,
            s.name_context(),
            ObjectKind::Database,
            &name("SALES"),
            false,
            now,
        )
        .unwrap();
    assert_eq!(
        code(g.fx.cat.resolve(
            &p,
            ObjectKind::Table,
            s.name_context(),
            &name("CORE.ORDERS")
        )),
        ErrorCode::ObjectNotFound
    );
}

#[test]
fn context_functions_reflect_the_statement_time_role_set() {
    let mut g = governed();
    g.fx.grant_role_to_user("RESTRICTED", "ANALYST_U");
    let mut s = g.fx.cat.open_session(g.fx.user("ANALYST_U")).unwrap();
    let c = g.fx.cat.session_context(&s).unwrap();
    assert_eq!(c.account, n("ACME"));
    assert_eq!(c.user, n("ANALYST_U"));
    assert_eq!(c.role, n("ANALYST"));
    assert_eq!(c.secondary_roles, vec![n("RESTRICTED")]);
    assert_eq!(
        c.available_roles,
        vec![n("ANALYST"), n("PUBLIC"), n("RESTRICTED")]
    );
    assert!(g.fx.cat.is_role_in_session(&s, &n("RESTRICTED")).unwrap());
    g.fx.cat
        .use_secondary_roles(&mut s, &SecondaryRolesSpec::None)
        .unwrap();
    assert!(!g.fx.cat.is_role_in_session(&s, &n("RESTRICTED")).unwrap());
    assert!(g.fx.cat.is_role_in_session(&s, &n("PUBLIC")).unwrap());
    assert_eq!(
        code(
            g.fx.cat
                .use_secondary_roles(&mut s, &SecondaryRolesSpec::Names(vec![n("OWNER_ROLE")]))
        ),
        ErrorCode::ObjectNotFound
    );
}

#[test]
fn session_parameters_follow_session_user_account_default() {
    let mut fx = Fx::new();
    fx.role_new("WORKER");
    fx.user_new("ERIN", &["WORKER"]);
    let mut s = fx.cat.open_session(fx.user("ERIN")).unwrap();
    assert_eq!(
        fx.cat.session_param(&s, Param::Timezone),
        ParamValue::Str("UTC".into())
    );
    let aa = fx.admin("ACCOUNTADMIN");
    fx.cat
        .set_account_param(
            &aa,
            Param::Timezone,
            Some(ParamValue::Str("Asia/Tokyo".into())),
        )
        .unwrap();
    assert_eq!(
        fx.cat.session_param(&s, Param::Timezone),
        ParamValue::Str("Asia/Tokyo".into())
    );
    let erin = fx.p("ERIN", "WORKER");
    fx.cat
        .alter_user(
            &erin,
            &n("ERIN"),
            UserChange::Param(
                Param::Timezone,
                Some(ParamValue::Str("Europe/Paris".into())),
            ),
        )
        .unwrap();
    assert_eq!(
        fx.cat.session_param(&s, Param::Timezone),
        ParamValue::Str("Europe/Paris".into())
    );
    fx.cat
        .alter_session(
            &mut s,
            Param::Timezone,
            Some(ParamValue::Str("America/New_York".into())),
        )
        .unwrap();
    assert_eq!(
        fx.cat.session_param(&s, Param::Timezone),
        ParamValue::Str("America/New_York".into())
    );
    fx.cat.alter_session(&mut s, Param::Timezone, None).unwrap();
    assert_eq!(
        fx.cat.session_param(&s, Param::Timezone),
        ParamValue::Str("Europe/Paris".into())
    );

    // ACCOUNTADMIN以外はアカウントのパラメータを変えられない。
    assert_eq!(
        code(fx.cat.set_account_param(&erin, Param::Timezone, None)),
        ErrorCode::InsufficientPrivileges
    );
    // 種類と場所の検査。
    assert_eq!(
        code(fx.cat.alter_session(
            &mut s,
            Param::DataRetentionTimeInDays,
            Some(ParamValue::Int(1))
        )),
        ErrorCode::InvalidParameterValue
    );
    assert_eq!(
        code(
            fx.cat
                .alter_session(&mut s, Param::Timezone, Some(ParamValue::Int(1)))
        ),
        ErrorCode::InvalidParameterValue
    );
}

#[test]
fn object_parameters_follow_table_schema_database_account_default() {
    let mut g = governed();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    let aa = g.fx.admin("ACCOUNTADMIN");
    let p = Param::DataRetentionTimeInDays;
    assert_eq!(g.fx.cat.object_param(g.orders, p), ParamValue::Int(1));
    g.fx.cat
        .set_account_param(&aa, p, Some(ParamValue::Int(5)))
        .unwrap();
    assert_eq!(g.fx.cat.object_param(g.orders, p), ParamValue::Int(5));
    g.fx.cat
        .set_object_param(
            &owner,
            ctx(),
            ObjectKind::Database,
            &name("SALES"),
            p,
            Some(ParamValue::Int(4)),
        )
        .unwrap();
    assert_eq!(g.fx.cat.object_param(g.orders, p), ParamValue::Int(4));
    g.fx.cat
        .set_object_param(
            &owner,
            ctx(),
            ObjectKind::Schema,
            &name("SALES.CORE"),
            p,
            Some(ParamValue::Int(3)),
        )
        .unwrap();
    g.fx.cat
        .set_object_param(
            &owner,
            ctx(),
            ObjectKind::Table,
            &name("SALES.CORE.ORDERS"),
            p,
            Some(ParamValue::Int(2)),
        )
        .unwrap();
    assert_eq!(g.fx.cat.object_param(g.orders, p), ParamValue::Int(2));
    assert_eq!(g.fx.cat.object_param(g.region_map, p), ParamValue::Int(4));
    let err =
        g.fx.cat
            .set_object_param(
                &owner,
                ctx(),
                ObjectKind::Table,
                &name("SALES.CORE.ORDERS"),
                p,
                Some(ParamValue::Int(91)),
            )
            .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidParameterValue);
    let analyst = g.fx.p("ANALYST_U", "ANALYST");
    let err =
        g.fx.cat
            .set_object_param(
                &analyst,
                ctx(),
                ObjectKind::Table,
                &name("SALES.CORE.ORDERS"),
                p,
                None,
            )
            .unwrap_err();
    assert_eq!(err.code, ErrorCode::InsufficientPrivileges);
}

#[test]
fn warehouse_and_session_timeouts_take_the_smaller_value() {
    let mut fx = Fx::new();
    let sysadmin = fx.admin("SYSADMIN");
    fx.warehouse(&sysadmin, "WH");
    fx.cat
        .set_object_param(
            &sysadmin,
            ctx(),
            ObjectKind::Warehouse,
            &name("WH"),
            Param::StatementTimeoutInSeconds,
            Some(ParamValue::Int(600)),
        )
        .unwrap();
    let mut s = fx.cat.open_session(fx.admin_user).unwrap();
    fx.cat.use_role(&mut s, &n("SYSADMIN")).unwrap();
    fx.cat.use_warehouse(&mut s, &n("WH")).unwrap();
    assert_eq!(
        fx.cat
            .effective_timeout(&s, Param::StatementTimeoutInSeconds),
        600
    );
    fx.cat
        .alter_session(
            &mut s,
            Param::StatementTimeoutInSeconds,
            Some(ParamValue::Int(30)),
        )
        .unwrap();
    assert_eq!(
        fx.cat
            .effective_timeout(&s, Param::StatementTimeoutInSeconds),
        30
    );
    // 0は無制限なので、もう一方の値を使う。
    assert_eq!(
        fx.cat
            .effective_timeout(&s, Param::StatementQueuedTimeoutInSeconds),
        0
    );
    fx.cat
        .set_object_param(
            &sysadmin,
            ctx(),
            ObjectKind::Warehouse,
            &name("WH"),
            Param::StatementQueuedTimeoutInSeconds,
            Some(ParamValue::Int(120)),
        )
        .unwrap();
    assert_eq!(
        fx.cat
            .effective_timeout(&s, Param::StatementQueuedTimeoutInSeconds),
        120
    );
}

#[test]
fn quoted_identifiers_keep_case() {
    let mut g = governed();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    let quoted = g.fx.table(&owner, "SALES.CORE.\"orders\"", &["A"]);
    assert_ne!(quoted, g.orders);
    let p = g.fx.p("OWNER", "OWNER_ROLE");
    assert_eq!(
        g.fx.cat
            .resolve(&p, ObjectKind::Table, ctx(), &name("sales.core.orders"))
            .unwrap(),
        g.orders
    );
    assert_eq!(
        g.fx.cat
            .resolve(&p, ObjectKind::Table, ctx(), &name("SALES.CORE.\"orders\""))
            .unwrap(),
        quoted
    );
    assert_eq!(g.fx.cat.qualified_name(quoted), "SALES.CORE.\"orders\"");
    let ignore_case = ObjectName::parse("SALES.CORE.\"orders\"", true).unwrap();
    assert_eq!(
        g.fx.cat
            .resolve(&p, ObjectKind::Table, ctx(), &ignore_case)
            .unwrap(),
        g.orders
    );
}
