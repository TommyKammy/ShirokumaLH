//! 仕様書 §4.3 の判定の規則1〜15の単体テスト（I/Oなし）。
mod common;

use common::*;
use shirokuma_core::catalog::{
    CreateMode, CreateOutcome, CurrentGrants, Detail, DropOutcome, FutureScope, GrantTarget,
    GranteeName, NewObject, PrivilegeSet, PublishOutcome, TargetName,
};
use shirokuma_core::error::ErrorCode;
use shirokuma_core::id::OperationId;
use shirokuma_core::kind::ObjectKind;
use shirokuma_core::privilege::Privilege;

// ---- 規則1: アクセスの前提 ----

#[test]
fn rule_01_schema_objects_need_database_and_schema_usage() {
    let mut g = governed();
    let analyst = g.fx.p("ANALYST_U", "ANALYST");
    g.fx.can(&analyst, g.orders, Privilege::Select).unwrap();

    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    g.fx.cat
        .revoke(
            &owner,
            ctx(),
            &privs(&[Privilege::Usage]),
            &on(ObjectKind::Schema, "SALES.CORE"),
            &n("ANALYST"),
            false,
            false,
        )
        .unwrap();
    let err = g.fx.can(&analyst, g.orders, Privilege::Select).unwrap_err();
    assert_eq!(
        err.code,
        ErrorCode::ObjectNotFound,
        "SELECTはあるがスキーマのUSAGEがない"
    );

    g.fx.grant(
        &owner,
        &[Privilege::Usage],
        ObjectKind::Schema,
        "SALES.CORE",
        "ANALYST",
    )
    .unwrap();
    g.fx.cat
        .revoke(
            &owner,
            ctx(),
            &privs(&[Privilege::Usage]),
            &on(ObjectKind::Database, "SALES"),
            &n("ANALYST"),
            false,
            false,
        )
        .unwrap();
    assert_eq!(
        code(g.fx.can(&analyst, g.orders, Privilege::Select)),
        ErrorCode::ObjectNotFound
    );
}

// ---- 規則2: 継承と循環 ----

#[test]
fn rule_02_roles_inherit_and_cycles_are_rejected() {
    let mut g = governed();
    g.fx.role_new("LEAD");
    g.fx.grant_role("ANALYST", "LEAD");
    g.fx.user_new("LEAD_U", &["LEAD"]);
    let lead = g.fx.p("LEAD_U", "LEAD");
    g.fx.can(&lead, g.orders, Privilege::Select).unwrap();

    let sa = g.fx.admin("SECURITYADMIN");
    let err =
        g.fx.cat
            .grant_role(&sa, &n("LEAD"), &GranteeName::Role(n("ANALYST")))
            .unwrap_err();
    assert_eq!(err.code, ErrorCode::RoleGrantCycle);
    let err =
        g.fx.cat
            .grant_role(&sa, &n("LEAD"), &GranteeName::Role(n("LEAD")))
            .unwrap_err();
    assert_eq!(err.code, ErrorCode::RoleGrantCycle);

    g.fx.cat
        .revoke_role(&sa, &n("ANALYST"), &GranteeName::Role(n("LEAD")))
        .unwrap();
    assert_eq!(
        code(g.fx.can(&lead, g.orders, Privilege::Select)),
        ErrorCode::ObjectNotFound
    );
}

#[test]
fn rule_02_every_role_inherits_public() {
    let mut g = governed();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    g.fx.grant(
        &owner,
        &[Privilege::Usage],
        ObjectKind::Database,
        "SALES",
        "PUBLIC",
    )
    .unwrap();
    g.fx.role_new("NOBODY");
    g.fx.user_new("NOBODY_U", &["NOBODY"]);
    let nobody = g.fx.p("NOBODY_U", "NOBODY");
    g.fx.can(&nobody, g.db, Privilege::Usage).unwrap();
}

// ---- 規則3: 所有権 ----

#[test]
fn rule_03_owner_and_its_inheritors_hold_every_privilege() {
    let mut g = governed();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    for p in [
        Privilege::Select,
        Privilege::Insert,
        Privilege::Delete,
        Privilege::Truncate,
        Privilege::Ownership,
    ] {
        g.fx.can(&owner, g.orders, p).unwrap();
    }
    // SYSADMINはOWNER_ROLEを継承するので、所有者と同じ権限を持つ。
    let sysadmin = g.fx.admin("SYSADMIN");
    g.fx.can(&sysadmin, g.orders, Privilege::Update).unwrap();
    // 所有者は付与できる。
    g.fx.grant(
        &owner,
        &[Privilege::Insert],
        ObjectKind::Table,
        "SALES.CORE.ORDERS",
        "ANALYST",
    )
    .unwrap();
}

#[test]
fn rule_03_accountadmin_has_no_implicit_privileges_outside_its_hierarchy() {
    let mut fx = Fx::new();
    fx.role_new("ISLAND");
    fx.grant_account(&[Privilege::CreateDatabase], "ISLAND");
    fx.user_new("ISLANDER", &["ISLAND"]);
    let island = fx.p("ISLANDER", "ISLAND");
    let db = fx.database(&island, "PRIVATE_DB");
    let aa = fx.admin("ACCOUNTADMIN");
    assert_eq!(
        code(fx.can(&aa, db, Privilege::Usage)),
        ErrorCode::ObjectNotFound
    );
    // MANAGE GRANTS（SECURITYADMIN経由）で自分の階層のロールへ付与すれば読める。
    let sa = fx.admin("SECURITYADMIN");
    fx.grant(
        &sa,
        &[Privilege::Usage],
        ObjectKind::Database,
        "PRIVATE_DB",
        "SYSADMIN",
    )
    .unwrap();
    fx.can(&aa, db, Privilege::Usage).unwrap();
}

// ---- 規則4: 付与できる主体 ----

#[test]
fn rule_04_only_owner_grant_option_or_manage_grants_can_grant() {
    let mut g = governed();
    let analyst = g.fx.p("ANALYST_U", "ANALYST");
    let err =
        g.fx.grant(
            &analyst,
            &[Privilege::Select],
            ObjectKind::Table,
            "SALES.CORE.ORDERS",
            "RESTRICTED",
        )
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InsufficientPrivileges);

    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    g.fx.cat
        .grant(
            &owner,
            ctx(),
            &privs(&[Privilege::Select]),
            &on(ObjectKind::Table, "SALES.CORE.ORDERS"),
            &n("ANALYST"),
            true,
        )
        .unwrap();
    g.fx.grant(
        &analyst,
        &[Privilege::Select],
        ObjectKind::Table,
        "SALES.CORE.ORDERS",
        "RESTRICTED",
    )
    .unwrap();
    let analyst_role = g.fx.role("ANALYST");
    let restricted_role = g.fx.role("RESTRICTED");
    assert!(
        g.fx.cat
            .privilege_grants()
            .any(|(k, _)| k.target == GrantTarget::Object(g.orders)
                && k.grantee == restricted_role
                && k.grantor == analyst_role)
    );

    // MANAGE GRANTSは所有していないオブジェクトにも付与できる。
    let sa = g.fx.admin("SECURITYADMIN");
    g.fx.grant(
        &sa,
        &[Privilege::Insert],
        ObjectKind::Table,
        "SALES.CORE.ORDERS",
        "ANALYST",
    )
    .unwrap();
}

#[test]
fn rule_04_invalid_privileges_are_rejected() {
    let mut g = governed();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    let err =
        g.fx.grant(
            &owner,
            &[Privilege::Ownership],
            ObjectKind::Table,
            "SALES.CORE.ORDERS",
            "ANALYST",
        )
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidPrivilege);
    let err =
        g.fx.grant(
            &owner,
            &[Privilege::Apply],
            ObjectKind::Table,
            "SALES.CORE.ORDERS",
            "ANALYST",
        )
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidPrivilege);
}

// ---- 規則5: 管理アクセススキーマ ----

#[test]
fn rule_05_managed_access_schema_restricts_granting_to_schema_owner_and_manage_grants() {
    let mut g = governed();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    g.fx.schema(&owner, "SALES.LOCKED", true);
    g.fx.grant(
        &owner,
        &[Privilege::Usage, Privilege::CreateTable],
        ObjectKind::Schema,
        "SALES.LOCKED",
        "ANALYST",
    )
    .unwrap();
    let analyst = g.fx.p("ANALYST_U", "ANALYST");
    g.fx.table(&analyst, "SALES.LOCKED.MINE", &["A"]);

    // オブジェクトの所有者でも付与できない。
    let err =
        g.fx.grant(
            &analyst,
            &[Privilege::Select],
            ObjectKind::Table,
            "SALES.LOCKED.MINE",
            "RESTRICTED",
        )
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InsufficientPrivileges);
    // スキーマの所有者は付与できる。
    g.fx.grant(
        &owner,
        &[Privilege::Select],
        ObjectKind::Table,
        "SALES.LOCKED.MINE",
        "RESTRICTED",
    )
    .unwrap();
    // MANAGE GRANTSも付与できる。
    let sa = g.fx.admin("SECURITYADMIN");
    g.fx.grant(
        &sa,
        &[Privilege::Insert],
        ObjectKind::Table,
        "SALES.LOCKED.MINE",
        "RESTRICTED",
    )
    .unwrap();
    // オブジェクトの所有者は取り消しもできない。
    let err =
        g.fx.cat
            .revoke(
                &analyst,
                ctx(),
                &privs(&[Privilege::Select]),
                &on(ObjectKind::Table, "SALES.LOCKED.MINE"),
                &n("RESTRICTED"),
                false,
                false,
            )
            .unwrap_err();
    assert_eq!(err.code, ErrorCode::InsufficientPrivileges);
}

// ---- 規則6: 取り消し ----

#[test]
fn rule_06_revoker_can_only_revoke_own_grants_unless_owner() {
    let mut g = governed();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    g.fx.cat
        .grant(
            &owner,
            ctx(),
            &privs(&[Privilege::Select]),
            &on(ObjectKind::Table, "SALES.CORE.ORDERS"),
            &n("ANALYST"),
            true,
        )
        .unwrap();
    let analyst = g.fx.p("ANALYST_U", "ANALYST");
    g.fx.grant(
        &analyst,
        &[Privilege::Select],
        ObjectKind::Table,
        "SALES.CORE.ORDERS",
        "RESTRICTED",
    )
    .unwrap();

    // RESTRICTEDへの付与はANALYSTが付与者なので、別の付与者のもの（OWNER_ROLE→ANALYST）はANALYSTには取り消せない。
    let err =
        g.fx.cat
            .revoke(
                &analyst,
                ctx(),
                &privs(&[Privilege::Select]),
                &on(ObjectKind::Table, "SALES.CORE.ORDERS"),
                &n("ANALYST"),
                false,
                false,
            )
            .unwrap_err();
    assert_eq!(err.code, ErrorCode::InsufficientPrivileges);
    // 自分の付与は取り消せる。
    g.fx.cat
        .revoke(
            &analyst,
            ctx(),
            &privs(&[Privilege::Select]),
            &on(ObjectKind::Table, "SALES.CORE.ORDERS"),
            &n("RESTRICTED"),
            false,
            false,
        )
        .unwrap();
}

#[test]
fn rule_06_restrict_and_cascade() {
    let mut g = governed();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    g.fx.cat
        .grant(
            &owner,
            ctx(),
            &privs(&[Privilege::Select]),
            &on(ObjectKind::Table, "SALES.CORE.ORDERS"),
            &n("ANALYST"),
            true,
        )
        .unwrap();
    let analyst = g.fx.p("ANALYST_U", "ANALYST");
    g.fx.grant(
        &analyst,
        &[Privilege::Select],
        ObjectKind::Table,
        "SALES.CORE.ORDERS",
        "RESTRICTED",
    )
    .unwrap();
    let restricted = g.fx.p("RESTRICTED_U", "RESTRICTED");
    g.fx.can(&restricted, g.orders, Privilege::Select).unwrap();

    let revoke = |fx: &mut Fx, grant_option_only: bool, cascade: bool| {
        let owner = fx.p("OWNER", "OWNER_ROLE");
        fx.cat.revoke(
            &owner,
            ctx(),
            &privs(&[Privilege::Select]),
            &on(ObjectKind::Table, "SALES.CORE.ORDERS"),
            &n("ANALYST"),
            grant_option_only,
            cascade,
        )
    };
    assert_eq!(
        code(revoke(&mut g.fx, false, false)),
        ErrorCode::DependentGrantsExist
    );
    assert_eq!(
        code(revoke(&mut g.fx, true, false)),
        ErrorCode::DependentGrantsExist,
        "GRANT OPTION FOR も再付与に及ぶ"
    );
    g.fx.can(&restricted, g.orders, Privilege::Select).unwrap();

    revoke(&mut g.fx, false, true).unwrap();
    assert_eq!(
        code(g.fx.can(&restricted, g.orders, Privilege::Select)),
        ErrorCode::ObjectNotFound
    );
    assert_eq!(
        code(g.fx.can(&analyst, g.orders, Privilege::Select)),
        ErrorCode::ObjectNotFound
    );
}

#[test]
fn rule_06_new_owner_can_revoke_previous_owner_grants() {
    let mut g = governed();
    g.fx.role_new("NEW_OWNER");
    g.fx.grant_role("NEW_OWNER", "SYSADMIN");
    g.fx.user_new("NEW_OWNER_U", &["NEW_OWNER"]);
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    g.fx.grant(
        &owner,
        &[Privilege::Usage],
        ObjectKind::Database,
        "SALES",
        "NEW_OWNER",
    )
    .unwrap();
    g.fx.grant(
        &owner,
        &[Privilege::Usage],
        ObjectKind::Schema,
        "SALES.CORE",
        "NEW_OWNER",
    )
    .unwrap();
    g.fx.cat
        .grant_ownership(
            &owner,
            ctx(),
            ObjectKind::Table,
            &name("SALES.CORE.ORDERS"),
            &n("NEW_OWNER"),
            Some(CurrentGrants::Copy),
        )
        .unwrap();
    let new_owner = g.fx.p("NEW_OWNER_U", "NEW_OWNER");
    g.fx.cat
        .revoke(
            &new_owner,
            ctx(),
            &privs(&[Privilege::Select]),
            &on(ObjectKind::Table, "SALES.CORE.ORDERS"),
            &n("ANALYST"),
            false,
            false,
        )
        .unwrap();
}

// ---- 規則7: 所有権の移転 ----

#[test]
fn rule_07_ownership_transfer_requires_explicit_choice_for_current_grants() {
    let mut g = governed();
    g.fx.role_new("NEW_OWNER");
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    let err =
        g.fx.cat
            .grant_ownership(
                &owner,
                ctx(),
                ObjectKind::Table,
                &name("SALES.CORE.ORDERS"),
                &n("NEW_OWNER"),
                None,
            )
            .unwrap_err();
    assert_eq!(err.code, ErrorCode::CurrentGrantsExist);

    g.fx.cat
        .grant_ownership(
            &owner,
            ctx(),
            ObjectKind::Table,
            &name("SALES.CORE.ORDERS"),
            &n("NEW_OWNER"),
            Some(CurrentGrants::Revoke),
        )
        .unwrap();
    assert_eq!(
        g.fx.cat.object(g.orders).unwrap().owner,
        g.fx.role("NEW_OWNER")
    );
    let analyst = g.fx.p("ANALYST_U", "ANALYST");
    assert_eq!(
        code(g.fx.can(&analyst, g.orders, Privilege::Select)),
        ErrorCode::ObjectNotFound
    );
    // 旧所有者はもう所有者ではない（NEW_OWNERはSYSADMINの下にないので、SYSADMINも読めない）。
    assert_eq!(
        code(g.fx.can(&owner, g.orders, Privilege::Select)),
        ErrorCode::ObjectNotFound
    );
}

#[test]
fn rule_07_copy_current_grants_keeps_existing_grants() {
    let mut g = governed();
    g.fx.role_new("NEW_OWNER");
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    g.fx.cat
        .grant_ownership(
            &owner,
            ctx(),
            ObjectKind::Table,
            &name("SALES.CORE.ORDERS"),
            &n("NEW_OWNER"),
            Some(CurrentGrants::Copy),
        )
        .unwrap();
    let analyst = g.fx.p("ANALYST_U", "ANALYST");
    g.fx.can(&analyst, g.orders, Privilege::Select).unwrap();
}

// ---- 規則8: 将来の付与 ----

#[test]
fn rule_08_future_grants_apply_to_new_objects_only_and_schema_wins() {
    let mut g = governed();
    let sa = g.fx.admin("SECURITYADMIN");
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    g.fx.table(&owner, "SALES.CORE.BEFORE_FUTURE", &["A"]);
    g.fx.cat
        .grant_future(
            &sa,
            ctx(),
            &privs(&[Privilege::Select]),
            ObjectKind::Table,
            &FutureScope::Database(name("SALES")),
            &n("RESTRICTED"),
            false,
        )
        .unwrap();
    let after = g.fx.table(&owner, "SALES.CORE.AFTER_FUTURE", &["A"]);
    let before =
        g.fx.cat
            .lookup(ObjectKind::Table, Some(g.core), &n("BEFORE_FUTURE"))
            .unwrap();
    let restricted = g.fx.p("RESTRICTED_U", "RESTRICTED");
    g.fx.can(&restricted, after, Privilege::Select).unwrap();
    assert_eq!(
        code(g.fx.can(&restricted, before, Privilege::Select)),
        ErrorCode::ObjectNotFound
    );

    // スキーマにも同じ種類の指定があれば、スキーマの指定だけを使う。
    g.fx.cat
        .grant_future(
            &sa,
            ctx(),
            &privs(&[Privilege::Insert]),
            ObjectKind::Table,
            &FutureScope::Schema(name("SALES.CORE")),
            &n("ANALYST"),
            false,
        )
        .unwrap();
    let third = g.fx.table(&owner, "SALES.CORE.THIRD", &["A"]);
    assert_eq!(
        code(g.fx.can(&restricted, third, Privilege::Select)),
        ErrorCode::ObjectNotFound
    );
    let analyst = g.fx.p("ANALYST_U", "ANALYST");
    g.fx.can(&analyst, third, Privilege::Insert).unwrap();

    // ON ALL は既存のものに付与する。
    g.fx.cat
        .grant_on_all(
            &owner,
            ctx(),
            &privs(&[Privilege::Select]),
            ObjectKind::Table,
            &FutureScope::Schema(name("SALES.CORE")),
            &n("RESTRICTED"),
            false,
        )
        .unwrap();
    g.fx.can(&restricted, before, Privilege::Select).unwrap();
}

#[test]
fn rule_08_defining_future_grants_needs_manage_grants_or_managed_schema_owner() {
    let mut g = governed();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    let err =
        g.fx.cat
            .grant_future(
                &owner,
                ctx(),
                &privs(&[Privilege::Select]),
                ObjectKind::Table,
                &FutureScope::Schema(name("SALES.CORE")),
                &n("ANALYST"),
                false,
            )
            .unwrap_err();
    assert_eq!(err.code, ErrorCode::InsufficientPrivileges);
    g.fx.schema(&owner, "SALES.MANAGED", true);
    g.fx.cat
        .grant_future(
            &owner,
            ctx(),
            &privs(&[Privilege::Select]),
            ObjectKind::Table,
            &FutureScope::Schema(name("SALES.MANAGED")),
            &n("ANALYST"),
            false,
        )
        .unwrap();
}

// ---- 規則9: セカンダリロール ----

#[test]
fn rule_09_creation_uses_primary_role_only() {
    let mut g = governed();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    g.fx.grant(
        &owner,
        &[Privilege::CreateTable],
        ObjectKind::Schema,
        "SALES.CORE",
        "ANALYST",
    )
    .unwrap();
    g.fx.grant_role_to_user("RESTRICTED", "ANALYST_U");
    // 主ロールRESTRICTEDにはCREATE TABLEがなく、セカンダリロールANALYSTにはある。
    let p = g.fx.p2("ANALYST_U", "RESTRICTED", &["ANALYST"]);
    let err =
        g.fx.create(
            &p,
            ObjectKind::Table,
            "SALES.CORE.NEW_T",
            Detail::Table {
                keys: Vec::new(),
                columns: cols(&["A"]),
            },
        )
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InsufficientPrivileges);
    // 主ロールをANALYSTにすれば作れて、所有者は主ロールになる。
    let p = g.fx.p2("ANALYST_U", "ANALYST", &["RESTRICTED"]);
    let t = g.fx.table(&p, "SALES.CORE.NEW_T", &["A"]);
    assert_eq!(g.fx.cat.object(t).unwrap().owner, g.fx.role("ANALYST"));
}

#[test]
fn rule_09_other_statements_use_all_activated_roles_and_record_basis_role() {
    let mut g = governed();
    g.fx.grant_role_to_user("RESTRICTED", "ANALYST_U");
    // 読み取りはセカンダリロールの権限でも通る。
    let p = g.fx.p2("ANALYST_U", "RESTRICTED", &["ANALYST"]);
    g.fx.can(&p, g.orders, Privilege::Select).unwrap();

    // 付与者は根拠になったロール: 主ロールが根拠にならないので、根拠になるセカンダリロールのうち名前順で最初のもの。
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    g.fx.cat
        .grant(
            &owner,
            ctx(),
            &privs(&[Privilege::Insert]),
            &on(ObjectKind::Table, "SALES.CORE.ORDERS"),
            &n("ANALYST"),
            true,
        )
        .unwrap();
    g.fx.role_new("AAA_HELPER");
    g.fx.grant_role_to_user("AAA_HELPER", "ANALYST_U");
    let p =
        g.fx.p2("ANALYST_U", "RESTRICTED", &["ANALYST", "AAA_HELPER"]);
    g.fx.grant(
        &p,
        &[Privilege::Insert],
        ObjectKind::Table,
        "SALES.CORE.ORDERS",
        "AAA_HELPER",
    )
    .unwrap();
    let analyst = g.fx.role("ANALYST");
    let helper = g.fx.role("AAA_HELPER");
    assert!(
        g.fx.cat
            .privilege_grants()
            .any(|(k, _)| k.grantee == helper && k.grantor == analyst)
    );
}

#[test]
fn rule_09_revoked_secondary_roles_drop_out_of_the_session() {
    let mut g = governed();
    g.fx.grant_role_to_user("RESTRICTED", "ANALYST_U");
    let p = g.fx.p2("ANALYST_U", "RESTRICTED", &["ANALYST"]);
    let sa = g.fx.admin("SECURITYADMIN");
    g.fx.cat
        .revoke_role(&sa, &n("ANALYST"), &GranteeName::User(n("ANALYST_U")))
        .unwrap();
    assert_eq!(
        code(g.fx.can(&p, g.orders, Privilege::Select)),
        ErrorCode::ObjectNotFound
    );
    // 主ロールが取り消されれば、文そのものを拒否する。
    g.fx.cat
        .revoke_role(&sa, &n("RESTRICTED"), &GranteeName::User(n("ANALYST_U")))
        .unwrap();
    assert_eq!(
        code(g.fx.can(&p, g.v_orders, Privilege::Select)),
        ErrorCode::ObjectNotFound
    );
}

// ---- 規則10: ロールの削除 ----

#[test]
fn rule_10_drop_role_moves_ownership_and_grantor_to_dropper_primary_role() {
    let mut g = governed();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    g.fx.cat
        .grant(
            &owner,
            ctx(),
            &privs(&[Privilege::Select]),
            &on(ObjectKind::Table, "SALES.CORE.ORDERS"),
            &n("ANALYST"),
            true,
        )
        .unwrap();
    let analyst = g.fx.p("ANALYST_U", "ANALYST");
    g.fx.grant(
        &analyst,
        &[Privilege::Select],
        ObjectKind::Table,
        "SALES.CORE.ORDERS",
        "RESTRICTED",
    )
    .unwrap();
    // ANALYSTが所有する削除済みのテーブルも移る。
    g.fx.grant(
        &owner,
        &[Privilege::CreateTable],
        ObjectKind::Schema,
        "SALES.CORE",
        "ANALYST",
    )
    .unwrap();
    let t = g.fx.table(&analyst, "SALES.CORE.ANALYST_T", &["A"]);
    let now = g.fx.now;
    g.fx.cat
        .drop(
            &analyst,
            ctx(),
            ObjectKind::Table,
            &name("SALES.CORE.ANALYST_T"),
            false,
            now,
        )
        .unwrap();

    let ua = g.fx.admin("USERADMIN");
    // USERADMINはANALYSTを作ったので所有者。
    g.fx.cat.drop_role(&ua, &n("ANALYST"), false).unwrap();
    let useradmin = g.fx.role("USERADMIN");
    assert_eq!(g.fx.cat.object(t).unwrap().owner, useradmin);
    let restricted = g.fx.role("RESTRICTED");
    assert!(
        g.fx.cat
            .privilege_grants()
            .any(|(k, _)| k.grantee == restricted
                && k.target == GrantTarget::Object(g.orders)
                && k.grantor == useradmin)
    );
    assert!(
        g.fx.cat
            .role_grants()
            .all(|(_, r, _)| g.fx.cat.object(r).is_some())
    );
    assert_eq!(code(g.fx.cat.role_set(&analyst)), ErrorCode::ObjectNotFound);
    g.fx.invariants();
}

#[test]
fn rule_10_system_roles_cannot_be_dropped() {
    let mut fx = Fx::new();
    let aa = fx.admin("ACCOUNTADMIN");
    let err = fx.cat.drop_role(&aa, &n("SYSADMIN"), false).unwrap_err();
    assert_eq!(err.code, ErrorCode::SystemObjectProtected);
    let sa = fx.admin("SECURITYADMIN");
    let err = fx
        .cat
        .revoke_role(&sa, &n("SYSADMIN"), &GranteeName::Role(n("ACCOUNTADMIN")))
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::SystemObjectProtected);
}

// ---- 規則11: ビューはdefiner ----

#[test]
fn rule_11_views_are_checked_with_the_view_owner_role() {
    let g = governed();
    let restricted = g.fx.p("RESTRICTED_U", "RESTRICTED");
    g.fx.can(&restricted, g.v_orders, Privilege::Select)
        .unwrap();
    assert_eq!(
        code(g.fx.can(&restricted, g.orders, Privilege::Select)),
        ErrorCode::ObjectNotFound
    );
    // ビューが参照するテーブルは、ビューの所有ロールで判定する。
    let view_owner = g.fx.cat.object(g.v_orders).unwrap().owner;
    let definer = g.fx.cat.role_set_for_role(view_owner).unwrap();
    g.fx.cat
        .check_privilege_with(&definer, g.orders, Privilege::Select)
        .unwrap();
    // ポリシーの割り当ては、ビュー越しでも元のテーブルに付いたまま（評価は実行者。計画04）。
    assert_eq!(g.fx.cat.assignments_on(g.orders).count(), 3);
}

#[test]
fn rule_11_creating_a_view_needs_select_on_referenced_objects() {
    let mut g = governed();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    g.fx.grant(
        &owner,
        &[Privilege::CreateView],
        ObjectKind::Schema,
        "SALES.CORE",
        "RESTRICTED",
    )
    .unwrap();
    let restricted = g.fx.p("RESTRICTED_U", "RESTRICTED");
    let err =
        g.fx.create(
            &restricted,
            ObjectKind::View,
            "SALES.CORE.SNEAKY",
            Detail::View {
                secure: true,
                definition: "SELECT * FROM SALES.CORE.ORDERS".into(),
                columns: cols(&["ID"]),
                referenced: vec![g.orders],
            },
        )
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::ObjectNotFound);
}

// ---- 規則12: ポリシーの参照先は所有ロールで ----

#[test]
fn rule_12_mapping_tables_are_checked_with_the_policy_owner_role() {
    let g = governed();
    let analyst = g.fx.p("ANALYST_U", "ANALYST");
    assert_eq!(
        code(g.fx.can(&analyst, g.region_map, Privilege::Select)),
        ErrorCode::ObjectNotFound
    );
    let policy_owner = g.fx.cat.object(g.region_policy).unwrap().owner;
    let rs = g.fx.cat.role_set_for_role(policy_owner).unwrap();
    g.fx.cat
        .check_privilege_with(&rs, g.region_map, Privilege::Select)
        .unwrap();
}

// ---- 規則13: 文の開始時に固定するもの（版） ----

#[test]
fn rule_13_versions_move_with_the_privilege_graph_and_definitions() {
    let mut g = governed();
    let v0 = g.fx.cat.version();
    let gv0 = g.fx.cat.grants_version();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    g.fx.grant(
        &owner,
        &[Privilege::Insert],
        ObjectKind::Table,
        "SALES.CORE.ORDERS",
        "ANALYST",
    )
    .unwrap();
    assert!(g.fx.cat.version() > v0);
    assert!(g.fx.cat.grants_version() > gv0);

    // 同じ付与をもう一度しても何も変わらない（版も進まない）。
    let (v1, gv1) = (g.fx.cat.version(), g.fx.cat.grants_version());
    g.fx.grant(
        &owner,
        &[Privilege::Insert],
        ObjectKind::Table,
        "SALES.CORE.ORDERS",
        "ANALYST",
    )
    .unwrap();
    assert_eq!((g.fx.cat.version(), g.fx.cat.grants_version()), (v1, gv1));

    // ポリシー本体の変更は、ポリシーの定義の版を進め、権限グラフの版は進めない。
    let pv = g.fx.cat.object(g.region_policy).unwrap().version;
    g.fx.cat
        .set_policy_body(
            &owner,
            ctx(),
            ObjectKind::RowAccessPolicy,
            &name("SALES.SEC.REGION_POLICY"),
            "FALSE".into(),
            vec![],
        )
        .unwrap();
    assert!(g.fx.cat.object(g.region_policy).unwrap().version > pv);
    assert_eq!(g.fx.cat.grants_version(), gv1);
}

#[test]
fn rule_13_publish_rechecks_authorization() {
    let mut g = governed();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    g.fx.grant(
        &owner,
        &[Privilege::CreateTable],
        ObjectKind::Schema,
        "SALES.CORE",
        "ANALYST",
    )
    .unwrap();
    let analyst = g.fx.p("ANALYST_U", "ANALYST");
    let op = OperationId(0x0190_0000_0000_7000_8000_0000_0000_0001);
    let id = g.fx.id();
    let now = g.fx.now;
    let out =
        g.fx.cat
            .prepare_create(
                &analyst,
                ctx(),
                op,
                id,
                NewObject::new(
                    ObjectKind::Table,
                    name("SALES.CORE.LATE"),
                    Detail::Table {
                        keys: Vec::new(),
                        columns: cols(&["A"]),
                    },
                ),
                now,
            )
            .unwrap();
    assert_eq!(out, CreateOutcome::Pending(id));
    // 公開前は名前が見えない。
    assert!(
        g.fx.cat
            .lookup(ObjectKind::Table, Some(g.core), &n("LATE"))
            .is_none()
    );
    assert_eq!(
        code(g.fx.can(&analyst, id, Privilege::Select)),
        ErrorCode::ObjectNotFound
    );

    g.fx.cat
        .revoke(
            &owner,
            ctx(),
            &privs(&[Privilege::CreateTable]),
            &on(ObjectKind::Schema, "SALES.CORE"),
            &n("ANALYST"),
            false,
            false,
        )
        .unwrap();
    assert_eq!(
        code(g.fx.cat.publish(op, now)),
        ErrorCode::InsufficientPrivileges
    );
    // 公開しなかったものは捨てて、Iceberg側の回収に回す。
    assert_eq!(g.fx.cat.abandon(op).unwrap(), vec![id]);
    assert!(g.fx.cat.object(id).is_none());
    g.fx.invariants();
}

#[test]
fn rule_13_publish_succeeds_when_nothing_changed() {
    let mut g = governed();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    let op = OperationId(0x0190_0000_0000_7000_8000_0000_0000_0002);
    let id = g.fx.id();
    let now = g.fx.now;
    g.fx.cat
        .prepare_create(
            &owner,
            ctx(),
            op,
            id,
            NewObject::new(
                ObjectKind::Table,
                name("SALES.CORE.FRESH"),
                Detail::Table {
                    keys: Vec::new(),
                    columns: cols(&["A"]),
                },
            ),
            now,
        )
        .unwrap();
    assert_eq!(
        g.fx.cat.pending_operations().collect::<Vec<_>>(),
        vec![(op, id)]
    );
    assert_eq!(
        g.fx.cat.publish(op, now).unwrap(),
        PublishOutcome::Published {
            root: id,
            replaced: None
        }
    );
    g.fx.can(&owner, id, Privilege::Select).unwrap();
    assert_eq!(g.fx.cat.pending_operations().count(), 0);
}

// ---- 規則14: 作成と置き換えの区別 ----

#[test]
fn rule_14_create_needs_only_create_privilege_but_replace_needs_ownership() {
    let mut g = governed();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    g.fx.grant(
        &owner,
        &[Privilege::CreateTable],
        ObjectKind::Schema,
        "SALES.CORE",
        "ANALYST",
    )
    .unwrap();
    let analyst = g.fx.p("ANALYST_U", "ANALYST");
    g.fx.table(&analyst, "SALES.CORE.ANALYST_T", &["A"]);
    // ORDERSはANALYSTから見えるが、所有していないので置き換えられない。
    let err =
        g.fx.create_mode(
            &analyst,
            ObjectKind::Table,
            "SALES.CORE.ORDERS",
            Detail::Table {
                keys: Vec::new(),
                columns: cols(&["A"]),
            },
            CreateMode::OrReplace,
        )
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InsufficientPrivileges);
    // 自分のものは置き換えられ、古いものは削除済みになる。
    let out =
        g.fx.create_mode(
            &analyst,
            ObjectKind::Table,
            "SALES.CORE.ANALYST_T",
            Detail::Table {
                keys: Vec::new(),
                columns: cols(&["B"]),
            },
            CreateMode::OrReplace,
        )
        .unwrap();
    let CreateOutcome::Replaced { replaced, .. } = out else {
        panic!("{out:?}")
    };
    assert!(g.fx.cat.object(replaced).unwrap().is_dropped());
}

#[test]
fn rule_14_system_roles_cannot_be_replaced() {
    let mut fx = Fx::new();
    let ua = fx.admin("ACCOUNTADMIN");
    let err = fx
        .create_mode(
            &ua,
            ObjectKind::Role,
            "SYSADMIN",
            Detail::Role,
            CreateMode::OrReplace,
        )
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::SystemObjectProtected);
}

#[test]
fn rule_14_clone_of_a_container_needs_read_on_every_child() {
    let mut g = governed();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    g.fx.grant(
        &owner,
        &[Privilege::CreateSchema],
        ObjectKind::Database,
        "SALES",
        "ANALYST",
    )
    .unwrap();
    // ANALYSTは CORE の ORDERS と V_ORDERS は読めるが、BEFORE を読めない。
    g.fx.table(&owner, "SALES.CORE.HIDDEN", &["A"]);
    let analyst = g.fx.p("ANALYST_U", "ANALYST");
    let mut ids = Ids(50_000);
    let now = g.fx.now;
    let err =
        g.fx.cat
            .clone_object(
                &analyst,
                ctx(),
                None,
                &Fx::clone_spec(ObjectKind::Schema, "SALES.CORE", "SALES.CORE_COPY"),
                &mut ids,
                now,
            )
            .unwrap_err();
    assert_eq!(err.code, ErrorCode::InsufficientPrivileges);
    // 読めるようになれば複製できる。
    g.fx.grant(
        &owner,
        &[Privilege::Select],
        ObjectKind::Table,
        "SALES.CORE.HIDDEN",
        "ANALYST",
    )
    .unwrap();
    g.fx.cat
        .clone_object(
            &analyst,
            ctx(),
            None,
            &Fx::clone_spec(ObjectKind::Schema, "SALES.CORE", "SALES.CORE_COPY"),
            &mut ids,
            now,
        )
        .unwrap();
    g.fx.invariants();
}

#[test]
fn rule_14_policy_assignment_needs_apply_and_target_ownership() {
    let mut g = governed();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    g.fx.grant(
        &owner,
        &[Privilege::CreateTable],
        ObjectKind::Schema,
        "SALES.CORE",
        "ANALYST",
    )
    .unwrap();
    let analyst = g.fx.p("ANALYST_U", "ANALYST");
    g.fx.table(&analyst, "SALES.CORE.MINE", &["EMAIL"]);
    // ポリシーが見えない（APPLYがない）。
    let err =
        g.fx.cat
            .set_masking_policy(
                &analyst,
                ctx(),
                &name("SALES.CORE.MINE"),
                &n("EMAIL"),
                &name("SALES.SEC.EMAIL_MASK"),
                &[],
            )
            .unwrap_err();
    assert_eq!(err.code, ErrorCode::ObjectNotFound);
    g.fx.grant(
        &owner,
        &[Privilege::Usage],
        ObjectKind::Schema,
        "SALES.SEC",
        "ANALYST",
    )
    .unwrap();
    g.fx.grant(
        &owner,
        &[Privilege::Apply],
        ObjectKind::MaskingPolicy,
        "SALES.SEC.EMAIL_MASK",
        "ANALYST",
    )
    .unwrap();
    g.fx.cat
        .set_masking_policy(
            &analyst,
            ctx(),
            &name("SALES.CORE.MINE"),
            &n("EMAIL"),
            &name("SALES.SEC.EMAIL_MASK"),
            &[],
        )
        .unwrap();
    // 所有していないテーブルには割り当てられない。
    let err =
        g.fx.cat
            .set_masking_policy(
                &analyst,
                ctx(),
                &name("SALES.CORE.ORDERS"),
                &n("ID"),
                &name("SALES.SEC.EMAIL_MASK"),
                &[],
            )
            .unwrap_err();
    assert_eq!(err.code, ErrorCode::InsufficientPrivileges);
}

#[test]
fn rule_14_removing_a_clone_inherited_assignment_needs_policy_ownership() {
    let mut g = governed();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    g.fx.grant(
        &owner,
        &[Privilege::CreateTable],
        ObjectKind::Schema,
        "SALES.CORE",
        "ANALYST",
    )
    .unwrap();
    g.fx.grant(
        &owner,
        &[Privilege::Usage],
        ObjectKind::Schema,
        "SALES.SEC",
        "ANALYST",
    )
    .unwrap();
    g.fx.grant(
        &owner,
        &[Privilege::Apply],
        ObjectKind::RowAccessPolicy,
        "SALES.SEC.REGION_POLICY",
        "ANALYST",
    )
    .unwrap();
    let analyst = g.fx.p("ANALYST_U", "ANALYST");
    let mut ids = Ids(60_000);
    let now = g.fx.now;
    let out =
        g.fx.cat
            .clone_object(
                &analyst,
                ctx(),
                None,
                &Fx::clone_spec(
                    ObjectKind::Table,
                    "SALES.CORE.ORDERS",
                    "SALES.CORE.MY_ORDERS",
                ),
                &mut ids,
                now,
            )
            .unwrap();
    let CreateOutcome::Created(copy) = out else {
        panic!("{out:?}")
    };
    assert_eq!(g.fx.cat.object(copy).unwrap().owner, g.fx.role("ANALYST"));
    let inherited: Vec<_> = g.fx.cat.assignments_on(copy).collect();
    assert_eq!(inherited.len(), 3);
    assert!(inherited.iter().all(|a| a.inherited_from_clone));
    assert!(inherited.iter().any(|a| a.policy == g.region_policy));

    // 複製先の所有者で、ポリシーのAPPLYがあっても、引き継いだ割り当ては外せない。
    let err =
        g.fx.cat
            .drop_row_access_policy(
                &analyst,
                ctx(),
                ObjectKind::Table,
                &name("SALES.CORE.MY_ORDERS"),
                &name("SALES.SEC.REGION_POLICY"),
            )
            .unwrap_err();
    assert_eq!(err.code, ErrorCode::InsufficientPrivileges);
    // ポリシーの所有者を主体に含めれば外せる（MANAGE GRANTSでも可）。
    let sa_and_owner = g.fx.admin("ACCOUNTADMIN");
    g.fx.cat
        .grant_ownership(
            &sa_and_owner,
            ctx(),
            ObjectKind::Table,
            &name("SALES.CORE.MY_ORDERS"),
            &n("OWNER_ROLE"),
            Some(CurrentGrants::Copy),
        )
        .unwrap();
    g.fx.cat
        .drop_row_access_policy(
            &owner,
            ctx(),
            ObjectKind::Table,
            &name("SALES.CORE.MY_ORDERS"),
            &name("SALES.SEC.REGION_POLICY"),
        )
        .unwrap();
}

// ---- 規則15: 名前の衝突 ----

#[test]
fn rule_15_invisible_names_collide_but_do_not_count_as_existing() {
    let mut g = governed();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    g.fx.table(&owner, "SALES.CORE.SECRET", &["A"]);
    g.fx.grant(
        &owner,
        &[Privilege::CreateTable],
        ObjectKind::Schema,
        "SALES.CORE",
        "RESTRICTED",
    )
    .unwrap();
    let restricted = g.fx.p("RESTRICTED_U", "RESTRICTED");

    let detail = || Detail::Table {
        keys: Vec::new(),
        columns: cols(&["A"]),
    };
    let err =
        g.fx.create(
            &restricted,
            ObjectKind::Table,
            "SALES.CORE.SECRET",
            detail(),
        )
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::ObjectAlreadyExists);
    let err =
        g.fx.create_mode(
            &restricted,
            ObjectKind::Table,
            "SALES.CORE.SECRET",
            detail(),
            CreateMode::IfNotExists,
        )
        .unwrap_err();
    assert_eq!(
        err.code,
        ErrorCode::ObjectAlreadyExists,
        "見えないものがあっても成功扱いにしない"
    );
    let err =
        g.fx.create_mode(
            &restricted,
            ObjectKind::Table,
            "SALES.CORE.SECRET",
            detail(),
            CreateMode::OrReplace,
        )
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::ObjectAlreadyExists);

    let now = g.fx.now;
    assert_eq!(
        g.fx.cat
            .drop(
                &restricted,
                ctx(),
                ObjectKind::Table,
                &name("SALES.CORE.SECRET"),
                true,
                now
            )
            .unwrap(),
        DropOutcome::NotFound
    );
    assert!(
        g.fx.cat
            .lookup(ObjectKind::Table, Some(g.core), &n("SECRET"))
            .is_some()
    );
    let missing =
        g.fx.cat
            .drop(
                &restricted,
                ctx(),
                ObjectKind::Table,
                &name("SALES.CORE.NO_SUCH"),
                false,
                now,
            )
            .unwrap_err();
    let hidden =
        g.fx.cat
            .drop(
                &restricted,
                ctx(),
                ObjectKind::Table,
                &name("SALES.CORE.SECRET"),
                false,
                now,
            )
            .unwrap_err();
    assert_eq!(missing.code, ErrorCode::ObjectNotFound);
    assert_eq!(hidden.code, ErrorCode::ObjectNotFound);
    assert_eq!(
        missing.message.replace("NO_SUCH", "X"),
        hidden.message.replace("SECRET", "X"),
        "存在しない場合と同じメッセージ"
    );
    assert_eq!(
        g.fx.cat
            .rename(
                &restricted,
                ctx(),
                ObjectKind::Table,
                &name("SALES.CORE.SECRET"),
                &name("SALES.CORE.MINE"),
                true
            )
            .unwrap(),
        None
    );

    // 見えるものは IF NOT EXISTS で成功扱い。
    let out =
        g.fx.create_mode(
            &owner,
            ObjectKind::Table,
            "SALES.CORE.SECRET",
            detail(),
            CreateMode::IfNotExists,
        )
        .unwrap();
    assert!(matches!(out, CreateOutcome::Existing(_)));
    // テーブルとビューは名前を共有する。
    let err =
        g.fx.create(
            &owner,
            ObjectKind::View,
            "SALES.CORE.SECRET",
            Detail::View {
                secure: false,
                definition: "SELECT 1".into(),
                columns: cols(&["A"]),
                referenced: vec![],
            },
        )
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::ObjectAlreadyExists);
}

// ---- UNDROP・CLONE後の権限 ----

#[test]
fn undrop_restores_grants_and_policy_assignments() {
    let mut g = governed();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    let now = g.fx.now;
    g.fx.cat
        .drop(
            &owner,
            ctx(),
            ObjectKind::Table,
            &name("SALES.CORE.ORDERS"),
            false,
            now,
        )
        .unwrap();
    let analyst = g.fx.p("ANALYST_U", "ANALYST");
    assert_eq!(
        code(g.fx.can(&analyst, g.orders, Privilege::Select)),
        ErrorCode::ObjectNotFound
    );
    let back =
        g.fx.cat
            .undrop(
                &owner,
                ctx(),
                ObjectKind::Table,
                &name("SALES.CORE.ORDERS"),
                now,
            )
            .unwrap();
    assert_eq!(back, g.orders, "UNDROPはIDを変えない");
    g.fx.can(&analyst, g.orders, Privilege::Select).unwrap();
    assert_eq!(g.fx.cat.assignments_on(g.orders).count(), 3);
}

#[test]
fn clone_grants_follow_the_spec() {
    let mut g = governed();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    let mut ids = Ids(70_000);
    let now = g.fx.now;
    g.fx.grant(
        &owner,
        &[Privilege::Usage],
        ObjectKind::Schema,
        "SALES.CORE",
        "OWNER_ROLE",
    )
    .unwrap();
    // スキーマのCLONE: 子は元の子への付与を引き継ぐ。CLONE元そのものへの付与は引き継がない。
    let out =
        g.fx.cat
            .clone_object(
                &owner,
                ctx(),
                None,
                &Fx::clone_spec(ObjectKind::Schema, "SALES.CORE", "SALES.CORE2"),
                &mut ids,
                now,
            )
            .unwrap();
    let CreateOutcome::Created(core2) = out else {
        panic!("{out:?}")
    };
    let orders2 =
        g.fx.cat
            .lookup(ObjectKind::Table, Some(core2), &n("ORDERS"))
            .unwrap();
    assert_ne!(orders2, g.orders);
    assert_eq!(
        g.fx.cat.object(orders2).unwrap().cloned_from,
        Some(g.orders)
    );
    let analyst = g.fx.role("ANALYST");
    assert!(
        g.fx.cat
            .privilege_grants()
            .any(|(k, _)| k.target == GrantTarget::Object(orders2) && k.grantee == analyst)
    );
    assert!(
        !g.fx
            .cat
            .privilege_grants()
            .any(|(k, _)| k.target == GrantTarget::Object(core2) && k.grantee == analyst)
    );
    // 子の割り当ては元のポリシーを指したまま。
    assert!(
        g.fx.cat
            .assignments_on(orders2)
            .all(|a| a.inherited_from_clone)
    );
    assert!(
        g.fx.cat
            .assignments_on(orders2)
            .any(|a| a.policy == g.region_policy)
    );

    // テーブル単体のCLONEは、COPY GRANTS のときだけ付与を引き継ぐ。
    let mut spec = Fx::clone_spec(
        ObjectKind::Table,
        "SALES.CORE.ORDERS",
        "SALES.CORE.ORDERS_NOGRANTS",
    );
    let CreateOutcome::Created(nog) =
        g.fx.cat
            .clone_object(&owner, ctx(), None, &spec, &mut ids, now)
            .unwrap()
    else {
        panic!()
    };
    assert_eq!(
        g.fx.cat
            .privilege_grants()
            .filter(|(k, _)| k.target == GrantTarget::Object(nog))
            .count(),
        0
    );
    spec.target = name("SALES.CORE.ORDERS_GRANTS");
    spec.copy_grants = true;
    let CreateOutcome::Created(with) =
        g.fx.cat
            .clone_object(&owner, ctx(), None, &spec, &mut ids, now)
            .unwrap()
    else {
        panic!()
    };
    assert!(
        g.fx.cat
            .privilege_grants()
            .any(|(k, _)| k.target == GrantTarget::Object(with) && k.grantee == analyst)
    );
    g.fx.invariants();
}

#[test]
fn clone_applies_destination_future_grants_not_source_ones() {
    let mut g = governed();
    let sa = g.fx.admin("SECURITYADMIN");
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    g.fx.schema(&owner, "SALES.DEST", false);
    g.fx.cat
        .grant_future(
            &sa,
            ctx(),
            &privs(&[Privilege::Insert]),
            ObjectKind::Table,
            &FutureScope::Schema(name("SALES.CORE")),
            &n("RESTRICTED"),
            false,
        )
        .unwrap();
    g.fx.cat
        .grant_future(
            &sa,
            ctx(),
            &privs(&[Privilege::Delete]),
            ObjectKind::Table,
            &FutureScope::Schema(name("SALES.DEST")),
            &n("RESTRICTED"),
            false,
        )
        .unwrap();
    let mut ids = Ids(80_000);
    let now = g.fx.now;
    let CreateOutcome::Created(copy) =
        g.fx.cat
            .clone_object(
                &owner,
                ctx(),
                None,
                &Fx::clone_spec(ObjectKind::Table, "SALES.CORE.ORDERS", "SALES.DEST.ORDERS"),
                &mut ids,
                now,
            )
            .unwrap()
    else {
        panic!()
    };
    let restricted = g.fx.role("RESTRICTED");
    let on_copy: Vec<Privilege> =
        g.fx.cat
            .privilege_grants()
            .filter(|(k, _)| k.target == GrantTarget::Object(copy) && k.grantee == restricted)
            .map(|(k, _)| k.privilege)
            .collect();
    assert_eq!(on_copy, vec![Privilege::Delete]);
}

#[test]
fn grant_set_all_excludes_ownership() {
    let mut g = governed();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    g.fx.cat
        .grant(
            &owner,
            ctx(),
            &PrivilegeSet::All,
            &TargetName::Object {
                kind: ObjectKind::Table,
                name: name("SALES.CORE.ORDERS"),
            },
            &n("RESTRICTED"),
            false,
        )
        .unwrap();
    let restricted = g.fx.role("RESTRICTED");
    let granted: Vec<Privilege> =
        g.fx.cat
            .privilege_grants()
            .filter(|(k, _)| k.target == GrantTarget::Object(g.orders) && k.grantee == restricted)
            .map(|(k, _)| k.privilege)
            .collect();
    assert_eq!(granted.len(), 6);
    assert!(!granted.contains(&Privilege::Ownership));
}

// ---- PR #3 のレビューで見つかった穴 ----

#[test]
fn rule_06_cascade_removes_mutually_supporting_downstream_grants() {
    let mut g = governed();
    g.fx.role_new("C_ROLE");
    g.fx.grant_role("C_ROLE", "SYSADMIN");
    g.fx.user_new("C_U", &["C_ROLE"]);
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    for kind_name in [
        (ObjectKind::Database, "SALES"),
        (ObjectKind::Schema, "SALES.CORE"),
    ] {
        g.fx.grant(
            &owner,
            &[Privilege::Usage],
            kind_name.0,
            kind_name.1,
            "C_ROLE",
        )
        .unwrap();
    }
    let grant_go = |fx: &mut Fx, p: &shirokuma_core::catalog::Principal, to: &str| {
        fx.cat
            .grant(
                p,
                ctx(),
                &privs(&[Privilege::Select]),
                &on(ObjectKind::Table, "SALES.CORE.ORDERS"),
                &n(to),
                true,
            )
            .unwrap();
    };
    // OWNER → ANALYST → RESTRICTED → C_ROLE、さらに C_ROLE → RESTRICTED（互いに支え合う）。
    grant_go(&mut g.fx, &owner, "ANALYST");
    let analyst = g.fx.p("ANALYST_U", "ANALYST");
    grant_go(&mut g.fx, &analyst, "RESTRICTED");
    let restricted = g.fx.p("RESTRICTED_U", "RESTRICTED");
    grant_go(&mut g.fx, &restricted, "C_ROLE");
    let c = g.fx.p("C_U", "C_ROLE");
    grant_go(&mut g.fx, &c, "RESTRICTED");

    g.fx.cat
        .revoke(
            &owner,
            ctx(),
            &privs(&[Privilege::Select]),
            &on(ObjectKind::Table, "SALES.CORE.ORDERS"),
            &n("ANALYST"),
            false,
            true,
        )
        .unwrap();
    for p in [&analyst, &restricted, &c] {
        assert_eq!(
            code(g.fx.can(p, g.orders, Privilege::Select)),
            ErrorCode::ObjectNotFound
        );
    }
    assert!(!g.fx.cat.privilege_grants().any(
        |(k, _)| k.target == GrantTarget::Object(g.orders) && k.privilege == Privilege::Select
    ));
}

#[test]
fn rule_06_deployment_privileges_of_system_roles_cannot_be_revoked() {
    let mut fx = Fx::new();
    let sa = fx.admin("SECURITYADMIN");
    let err = fx
        .cat
        .revoke(
            &sa,
            ctx(),
            &privs(&[Privilege::ManageGrants]),
            &TargetName::Account,
            &n("SECURITYADMIN"),
            false,
            false,
        )
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::SystemObjectProtected);
    let err = fx
        .cat
        .revoke(
            &sa,
            ctx(),
            &privs(&[Privilege::CreateDatabase]),
            &TargetName::Account,
            &n("SYSADMIN"),
            true,
            false,
        )
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::SystemObjectProtected);
    // MANAGE GRANTS は残っている。
    fx.grant_account(&[Privilege::CreateDatabase], "PUBLIC");
}

#[test]
fn rule_10_replacing_a_role_moves_its_ownership_like_drop_role() {
    let mut g = governed();
    let ua = g.fx.admin("USERADMIN");
    let out =
        g.fx.create_mode(
            &ua,
            ObjectKind::Role,
            "OWNER_ROLE",
            Detail::Role,
            CreateMode::OrReplace,
        )
        .unwrap();
    assert!(matches!(out, CreateOutcome::Replaced { .. }));
    let useradmin = g.fx.role("USERADMIN");
    assert_eq!(g.fx.cat.object(g.db).unwrap().owner, useradmin);
    assert_eq!(g.fx.cat.object(g.orders).unwrap().owner, useradmin);
    g.fx.invariants();
}

#[test]
fn rule_07_copied_grants_keep_their_chain_for_later_revocations() {
    let mut g = governed();
    g.fx.role_new("NEW_OWNER");
    g.fx.grant_role("NEW_OWNER", "SYSADMIN");
    g.fx.user_new("NEW_OWNER_U", &["NEW_OWNER"]);
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    for (kind, s) in [
        (ObjectKind::Database, "SALES"),
        (ObjectKind::Schema, "SALES.CORE"),
    ] {
        g.fx.grant(&owner, &[Privilege::Usage], kind, s, "NEW_OWNER")
            .unwrap();
    }
    g.fx.cat
        .grant(
            &owner,
            ctx(),
            &privs(&[Privilege::Select]),
            &on(ObjectKind::Table, "SALES.CORE.ORDERS"),
            &n("ANALYST"),
            true,
        )
        .unwrap();
    let analyst = g.fx.p("ANALYST_U", "ANALYST");
    g.fx.grant(
        &analyst,
        &[Privilege::Select],
        ObjectKind::Table,
        "SALES.CORE.ORDERS",
        "RESTRICTED",
    )
    .unwrap();
    g.fx.cat
        .grant_ownership(
            &owner,
            ctx(),
            ObjectKind::Table,
            &name("SALES.CORE.ORDERS"),
            &n("NEW_OWNER"),
            Some(CurrentGrants::Copy),
        )
        .unwrap();
    let new_owner = g.fx.p("NEW_OWNER_U", "NEW_OWNER");
    let revoke = |fx: &mut Fx, cascade: bool| {
        fx.cat.revoke(
            &new_owner,
            ctx(),
            &privs(&[Privilege::Select]),
            &on(ObjectKind::Table, "SALES.CORE.ORDERS"),
            &n("ANALYST"),
            false,
            cascade,
        )
    };
    assert_eq!(
        code(revoke(&mut g.fx, false)),
        ErrorCode::DependentGrantsExist
    );
    revoke(&mut g.fx, true).unwrap();
    let restricted = g.fx.p("RESTRICTED_U", "RESTRICTED");
    assert_eq!(
        code(g.fx.can(&restricted, g.orders, Privilege::Select)),
        ErrorCode::ObjectNotFound
    );
}

#[test]
fn rule_14_account_level_apply_is_enough_to_name_the_policy() {
    let mut g = governed();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    g.fx.grant(
        &owner,
        &[Privilege::CreateTable],
        ObjectKind::Schema,
        "SALES.CORE",
        "ANALYST",
    )
    .unwrap();
    g.fx.grant(
        &owner,
        &[Privilege::Usage],
        ObjectKind::Schema,
        "SALES.SEC",
        "ANALYST",
    )
    .unwrap();
    g.fx.grant_account(&[Privilege::ApplyMaskingPolicy], "ANALYST");
    let analyst = g.fx.p("ANALYST_U", "ANALYST");
    g.fx.table(&analyst, "SALES.CORE.MINE", &["EMAIL"]);
    g.fx.cat
        .set_masking_policy(
            &analyst,
            ctx(),
            &name("SALES.CORE.MINE"),
            &n("EMAIL"),
            &name("SALES.SEC.EMAIL_MASK"),
            &[],
        )
        .unwrap();
    // 行アクセスポリシーには及ばない（種類ごとのアカウント権限）。
    let err =
        g.fx.cat
            .add_row_access_policy(
                &analyst,
                ctx(),
                ObjectKind::Table,
                &name("SALES.CORE.MINE"),
                &name("SALES.SEC.REGION_POLICY"),
                &[n("EMAIL")],
            )
            .unwrap_err();
    assert_eq!(err.code, ErrorCode::ObjectNotFound);
}

#[test]
fn rule_07_clone_with_copy_grants_keeps_the_chain_under_the_new_owner() {
    let mut g = governed();
    g.fx.role_new("NEW_OWNER");
    g.fx.grant_role("NEW_OWNER", "SYSADMIN");
    g.fx.user_new("NEW_OWNER_U", &["NEW_OWNER"]);
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    for (kind, s) in [
        (ObjectKind::Database, "SALES"),
        (ObjectKind::Schema, "SALES.CORE"),
    ] {
        g.fx.grant(&owner, &[Privilege::Usage], kind, s, "NEW_OWNER")
            .unwrap();
    }
    g.fx.grant(
        &owner,
        &[Privilege::CreateTable],
        ObjectKind::Schema,
        "SALES.CORE",
        "NEW_OWNER",
    )
    .unwrap();
    g.fx.grant(
        &owner,
        &[Privilege::Select],
        ObjectKind::Table,
        "SALES.CORE.ORDERS",
        "NEW_OWNER",
    )
    .unwrap();
    g.fx.cat
        .grant(
            &owner,
            ctx(),
            &privs(&[Privilege::Select]),
            &on(ObjectKind::Table, "SALES.CORE.ORDERS"),
            &n("ANALYST"),
            true,
        )
        .unwrap();
    let analyst = g.fx.p("ANALYST_U", "ANALYST");
    g.fx.grant(
        &analyst,
        &[Privilege::Select],
        ObjectKind::Table,
        "SALES.CORE.ORDERS",
        "RESTRICTED",
    )
    .unwrap();
    let new_owner = g.fx.p("NEW_OWNER_U", "NEW_OWNER");
    let mut spec = Fx::clone_spec(
        ObjectKind::Table,
        "SALES.CORE.ORDERS",
        "SALES.CORE.ORDERS_COPY",
    );
    spec.copy_grants = true;
    let mut ids = Ids(95_000);
    let now = g.fx.now;
    let CreateOutcome::Created(copy) =
        g.fx.cat
            .clone_object(&new_owner, ctx(), None, &spec, &mut ids, now)
            .unwrap()
    else {
        panic!()
    };
    let revoke = |fx: &mut Fx, cascade: bool| {
        fx.cat.revoke(
            &new_owner,
            ctx(),
            &privs(&[Privilege::Select]),
            &on(ObjectKind::Table, "SALES.CORE.ORDERS_COPY"),
            &n("ANALYST"),
            false,
            cascade,
        )
    };
    assert_eq!(
        code(revoke(&mut g.fx, false)),
        ErrorCode::DependentGrantsExist
    );
    revoke(&mut g.fx, true).unwrap();
    let restricted = g.fx.p("RESTRICTED_U", "RESTRICTED");
    assert_eq!(
        code(g.fx.can(&restricted, copy, Privilege::Select)),
        ErrorCode::ObjectNotFound
    );
    // 元のテーブルの付与はそのまま。
    g.fx.can(&restricted, g.orders, Privilege::Select).unwrap();
}

#[test]
fn rule_12_new_policy_body_references_must_be_readable_by_the_policy_owner() {
    let mut g = governed();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    g.fx.grant(
        &owner,
        &[Privilege::CreateTable, Privilege::CreateRowAccessPolicy],
        ObjectKind::Schema,
        "SALES.CORE",
        "ANALYST",
    )
    .unwrap();
    let analyst = g.fx.p("ANALYST_U", "ANALYST");
    g.fx.ok(
        &analyst,
        ObjectKind::RowAccessPolicy,
        "SALES.CORE.CONST",
        Detail::RowAccessPolicy(Fx::policy_detail("TRUE", vec![])),
    );
    // ANALYSTはORDERSにINSERTだけを持つ状態にする。
    g.fx.cat
        .revoke(
            &owner,
            ctx(),
            &privs(&[Privilege::Select]),
            &on(ObjectKind::Table, "SALES.CORE.ORDERS"),
            &n("ANALYST"),
            false,
            false,
        )
        .unwrap();
    g.fx.grant(
        &owner,
        &[Privilege::Insert],
        ObjectKind::Table,
        "SALES.CORE.ORDERS",
        "ANALYST",
    )
    .unwrap();
    let err =
        g.fx.cat
            .set_policy_body(
                &analyst,
                ctx(),
                ObjectKind::RowAccessPolicy,
                &name("SALES.CORE.CONST"),
                "EXISTS (SELECT 1 FROM SALES.CORE.ORDERS)".into(),
                vec![g.orders],
            )
            .unwrap_err();
    assert_eq!(err.code, ErrorCode::InsufficientPrivileges);
}

#[test]
fn rule_06_grant_option_revoke_with_cascade_reaches_onward_grants() {
    // MANAGE GRANTS が、所有者の付与した WITH GRANT OPTION だけを CASCADE で取り消すと、MID からの再付与分も消える。
    let mut g = governed();
    g.fx.role_new("MID");
    g.fx.grant_role("MID", "SYSADMIN");
    g.fx.user_new("MID_U", &["MID"]);
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    for (kind, s) in [
        (ObjectKind::Database, "SALES"),
        (ObjectKind::Schema, "SALES.CORE"),
    ] {
        g.fx.grant(&owner, &[Privilege::Usage], kind, s, "MID")
            .unwrap();
    }
    g.fx.cat
        .grant(
            &owner,
            ctx(),
            &privs(&[Privilege::Select]),
            &on(ObjectKind::Table, "SALES.CORE.ORDERS"),
            &n("MID"),
            true,
        )
        .unwrap();
    let mid = g.fx.p("MID_U", "MID");
    g.fx.grant(
        &mid,
        &[Privilege::Select],
        ObjectKind::Table,
        "SALES.CORE.ORDERS",
        "RESTRICTED",
    )
    .unwrap();
    let sa = g.fx.admin("SECURITYADMIN");
    g.fx.cat
        .revoke(
            &sa,
            ctx(),
            &privs(&[Privilege::Select]),
            &on(ObjectKind::Table, "SALES.CORE.ORDERS"),
            &n("MID"),
            true,
            true,
        )
        .unwrap();
    let restricted = g.fx.p("RESTRICTED_U", "RESTRICTED");
    assert_eq!(
        code(g.fx.can(&restricted, g.orders, Privilege::Select)),
        ErrorCode::ObjectNotFound
    );
}

#[test]
fn rule_06_revoking_manage_grants_reaches_object_grants_it_backed() {
    let mut g = governed();
    g.fx.grant_account(&[Privilege::ManageGrants], "ANALYST");
    let analyst = g.fx.p("ANALYST_U", "ANALYST");
    // ANALYST は MANAGE GRANTS だけを根拠に、REGION_MAP（ANALYST には権限がない）の SELECT を付与する。
    g.fx.grant(
        &analyst,
        &[Privilege::Select],
        ObjectKind::Table,
        "SALES.SEC.REGION_MAP",
        "RESTRICTED",
    )
    .unwrap();
    let revoke = |fx: &mut Fx, cascade: bool| {
        let sa = fx.admin("SECURITYADMIN");
        fx.cat.revoke(
            &sa,
            ctx(),
            &privs(&[Privilege::ManageGrants]),
            &TargetName::Account,
            &n("ANALYST"),
            false,
            cascade,
        )
    };
    assert_eq!(
        code(revoke(&mut g.fx, false)),
        ErrorCode::DependentGrantsExist
    );
    revoke(&mut g.fx, true).unwrap();
    let restricted = g.fx.role("RESTRICTED");
    assert!(
        !g.fx
            .cat
            .privilege_grants()
            .any(|(k, _)| k.target == GrantTarget::Object(g.region_map) && k.grantee == restricted)
    );
}

#[test]
fn rule_06_cascading_manage_grants_cannot_leave_write_without_read() {
    let mut g = governed();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    g.fx.ok(
        &owner,
        ObjectKind::Stage,
        "SALES.CORE.ST",
        Detail::Stage {
            external: false,
            url: None,
            sealed: None,
            format: None,
            options: Default::default(),
            integration: None,
        },
    );
    g.fx.grant_account(&[Privilege::ManageGrants], "ANALYST");
    let analyst = g.fx.p("ANALYST_U", "ANALYST");
    g.fx.grant(
        &analyst,
        &[Privilege::Read],
        ObjectKind::Stage,
        "SALES.CORE.ST",
        "RESTRICTED",
    )
    .unwrap();
    g.fx.grant(
        &owner,
        &[Privilege::Write],
        ObjectKind::Stage,
        "SALES.CORE.ST",
        "RESTRICTED",
    )
    .unwrap();
    let sa = g.fx.admin("SECURITYADMIN");
    let err =
        g.fx.cat
            .revoke(
                &sa,
                ctx(),
                &privs(&[Privilege::ManageGrants]),
                &TargetName::Account,
                &n("ANALYST"),
                false,
                true,
            )
            .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidPrivilege);
}

#[test]
fn rule_06_cascade_removes_mutually_granted_manage_grants() {
    let mut fx = Fx::new();
    for r in ["MA", "MB", "MC"] {
        fx.role_new(r);
        fx.user_new(&format!("{r}_U"), &[r]);
    }
    let sa = fx.admin("SECURITYADMIN");
    let mg = |fx: &mut Fx, p: &shirokuma_core::catalog::Principal, to: &str| {
        fx.cat
            .grant(
                p,
                ctx(),
                &privs(&[Privilege::ManageGrants]),
                &TargetName::Account,
                &n(to),
                false,
            )
            .unwrap();
    };
    mg(&mut fx, &sa, "MA");
    let a = fx.p("MA_U", "MA");
    mg(&mut fx, &a, "MB");
    let b = fx.p("MB_U", "MB");
    mg(&mut fx, &b, "MC");
    let c = fx.p("MC_U", "MC");
    mg(&mut fx, &c, "MB");
    fx.cat
        .revoke(
            &sa,
            ctx(),
            &privs(&[Privilege::ManageGrants]),
            &TargetName::Account,
            &n("MA"),
            false,
            true,
        )
        .unwrap();
    for role in ["MA", "MB", "MC"] {
        let id = fx.role(role);
        assert!(
            !fx.cat
                .privilege_grants()
                .any(|(k, _)| k.privilege == Privilege::ManageGrants && k.grantee == id),
            "{role} still holds MANAGE GRANTS"
        );
    }
    // デプロイ時の SECURITYADMIN の MANAGE GRANTS は残る。
    fx.grant_account(&[Privilege::CreateRole], "MA");
}
