//! 2-20 の AI・ML・ベクトル・パラメータ・権限のコア契約（仕様書 §3、§4.2、§5.3、§9.14、§10）。
mod common;

use std::collections::BTreeSet;

use common::*;
use shirokuma_core::ai::{
    AiCaller, AiFunction, AiFunctionResult, AiModelDetail, AiPurpose, AiUsageHistoryRow,
    AiUsageState, MICROS_PER_USD,
};
use shirokuma_core::catalog::{
    Catalog, CreateOutcome, Detail, FutureScope, NewObject, Principal, PrivilegeSet, TargetName,
};
use shirokuma_core::error::ErrorCode;
use shirokuma_core::id::{ObjectId, OperationId, Timestamp};
use shirokuma_core::kind::ObjectKind;
use shirokuma_core::ml::{
    MlFunction, MlModelDetail, MlModelKind, VisibilityScope, visibility_matches,
};
use shirokuma_core::param::{
    Param, ParamClass, ParamLevel, ParamValue, Params, resolve_object, resolve_session,
    resolve_session_entry,
};
use shirokuma_core::privilege::Privilege;
use shirokuma_core::vector::{
    VECTOR_MAX_DIMENSION, Vector, VectorFunction, VectorType, validate_finite,
};

fn id(n: u128) -> ObjectId {
    ObjectId(n)
}

fn scope(
    user: u128,
    primary: u128,
    roles: &[u128],
    session: &[(&str, &str)],
    deps: &[(u128, u64)],
) -> VisibilityScope {
    VisibilityScope::new(
        id(user),
        id(primary),
        roles.iter().copied().map(id).collect(),
        session
            .iter()
            .map(|(k, v)| ((*k).into(), (*v).into()))
            .collect(),
        deps.iter().copied().map(|(o, v)| (id(o), v)).collect(),
    )
}

fn actual_scope(
    catalog: &Catalog,
    p: &Principal,
    session: &[(&str, &str)],
    deps: &[(u128, u64)],
) -> VisibilityScope {
    let rs = catalog.role_set(p).unwrap();
    let mut values = BTreeSet::new();
    values.extend(rs.all().iter().copied());
    VisibilityScope::new(
        p.user.expect("test principal has a user"),
        rs.primary(),
        values,
        session
            .iter()
            .map(|(k, v)| ((*k).into(), (*v).into()))
            .collect(),
        deps.iter().copied().map(|(o, v)| (id(o), v)).collect(),
    )
}

// ---- §3.1・§4.2 オブジェクトと権限 ----

#[test]
fn ai_and_ml_objects_have_scope_names_and_stage2() {
    for (kind, keyword, scope) in [
        (
            ObjectKind::AiModel,
            "AI MODEL",
            shirokuma_core::kind::Scope::Account,
        ),
        (
            ObjectKind::MlModel,
            "ML MODEL",
            shirokuma_core::kind::Scope::Schema,
        ),
    ] {
        assert_eq!(kind.keyword(), keyword);
        assert_eq!(kind.scope(), scope);
        assert_eq!(
            kind.introduced_in(),
            shirokuma_core::kind::StageLevel::Stage2
        );
        assert_eq!(
            kind.create_privilege().unwrap().name(),
            format!("CREATE {keyword}")
        );
    }
    assert_eq!(
        shirokuma_core::privilege::object_privileges(ObjectKind::AiModel, false),
        &[Privilege::Ownership, Privilege::Usage]
    );
    assert_eq!(
        shirokuma_core::privilege::object_privileges(ObjectKind::MlModel, false),
        &[Privilege::Ownership, Privilege::Usage]
    );
    assert_eq!(
        Privilege::from_name("CREATE AI MODEL"),
        Some(Privilege::CreateAiModel)
    );
    assert_eq!(
        Privilege::from_name("create ml   model"),
        Some(Privilege::CreateMlModel)
    );
}

#[test]
fn grant_all_excludes_ai_and_ml_create_but_revoke_all_removes_explicit_grants() {
    let mut g = governed();
    let sa = g.fx.admin("SECURITYADMIN");
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    g.fx.role_new("AIROLE");
    let role = g.fx.role("AIROLE");

    // アカウントの ALL は CREATE AI MODEL を含まない。
    g.fx.cat
        .grant(
            &sa,
            ctx(),
            &PrivilegeSet::All,
            &TargetName::Account,
            &n("AIROLE"),
            false,
        )
        .unwrap();
    let account_privs: BTreeSet<Privilege> =
        g.fx.cat
            .privilege_grants()
            .filter(|(k, _)| {
                k.grantee == role && k.target == shirokuma_core::catalog::GrantTarget::Account
            })
            .map(|(k, _)| k.privilege)
            .collect();
    assert!(account_privs.contains(&Privilege::CreateUser));
    assert!(!account_privs.contains(&Privilege::CreateAiModel));

    // スキーマの ALL は CREATE ML MODEL を含まない。
    g.fx.cat
        .grant(
            &owner,
            ctx(),
            &PrivilegeSet::All,
            &TargetName::Object {
                kind: ObjectKind::Schema,
                name: name("SALES.CORE"),
            },
            &n("AIROLE"),
            false,
        )
        .unwrap();
    let schema_privs: BTreeSet<Privilege> = g
        .fx
        .cat
        .privilege_grants()
        .filter(|(k, _)| {
            k.grantee == role && k.target == shirokuma_core::catalog::GrantTarget::Object(g.core)
        })
        .map(|(k, _)| k.privilege)
        .collect();
    assert!(schema_privs.contains(&Privilege::CreateTable));
    assert!(!schema_privs.contains(&Privilege::CreateMlModel));

    // 将来のスキーマの ALL も CREATE ML MODEL を含まない。
    let future_scope = FutureScope::Database(name("SALES"));
    g.fx.cat
        .grant_future(
            &sa,
            ctx(),
            &PrivilegeSet::All,
            ObjectKind::Schema,
            &future_scope,
            &n("AIROLE"),
            false,
        )
        .unwrap();
    let db_id = g.db;
    let future_has = |catalog: &Catalog, privilege: Privilege| {
        catalog.future_grants().any(|(k, _)| {
            k.scope == db_id
                && k.kind == ObjectKind::Schema
                && k.privilege == privilege
                && k.grantee == role
        })
    };
    assert!(future_has(&g.fx.cat, Privilege::CreateTable));
    assert!(!future_has(&g.fx.cat, Privilege::CreateMlModel));

    // 明示付与はできる。
    g.fx.cat
        .grant(
            &sa,
            ctx(),
            &PrivilegeSet::List(vec![Privilege::CreateAiModel]),
            &TargetName::Account,
            &n("AIROLE"),
            false,
        )
        .unwrap();
    g.fx.cat
        .grant(
            &owner,
            ctx(),
            &PrivilegeSet::List(vec![Privilege::CreateMlModel]),
            &TargetName::Object {
                kind: ObjectKind::Schema,
                name: name("SALES.CORE"),
            },
            &n("AIROLE"),
            false,
        )
        .unwrap();
    g.fx.cat
        .grant_future(
            &sa,
            ctx(),
            &PrivilegeSet::List(vec![Privilege::CreateMlModel]),
            ObjectKind::Schema,
            &future_scope,
            &n("AIROLE"),
            false,
        )
        .unwrap();
    assert!(g.fx.cat.privilege_grants().any(|(k, _)| {
        k.grantee == role
            && k.target == shirokuma_core::catalog::GrantTarget::Account
            && k.privilege == Privilege::CreateAiModel
    }));
    assert!(g.fx.cat.privilege_grants().any(|(k, _)| {
        k.grantee == role
            && k.target == shirokuma_core::catalog::GrantTarget::Object(g.core)
            && k.privilege == Privilege::CreateMlModel
    }));
    assert!(future_has(&g.fx.cat, Privilege::CreateMlModel));

    // REVOKE ALL は明示付与分も取り消す。
    g.fx.cat
        .revoke(
            &sa,
            ctx(),
            &PrivilegeSet::All,
            &TargetName::Account,
            &n("AIROLE"),
            false,
            true,
        )
        .unwrap();
    assert!(!g.fx.cat.privilege_grants().any(|(k, _)| {
        k.grantee == role
            && k.target == shirokuma_core::catalog::GrantTarget::Account
            && k.privilege == Privilege::CreateAiModel
    }));
    g.fx.cat
        .revoke(
            &owner,
            ctx(),
            &PrivilegeSet::All,
            &TargetName::Object {
                kind: ObjectKind::Schema,
                name: name("SALES.CORE"),
            },
            &n("AIROLE"),
            false,
            true,
        )
        .unwrap();
    assert!(!g.fx.cat.privilege_grants().any(|(k, _)| {
        k.grantee == role
            && k.target == shirokuma_core::catalog::GrantTarget::Object(g.core)
            && k.privilege == Privilege::CreateMlModel
    }));
    g.fx.cat
        .revoke_future(
            &sa,
            ctx(),
            &PrivilegeSet::All,
            ObjectKind::Schema,
            &future_scope,
            &n("AIROLE"),
        )
        .unwrap();
    assert!(!future_has(&g.fx.cat, Privilege::CreateMlModel));
}

#[test]
fn ai_model_detail_validation_and_catalog_rbac() {
    let mut fx = Fx::new();
    let aa = fx.admin("ACCOUNTADMIN");
    fx.grant_account(&[Privilege::CreateAiModel], "ACCOUNTADMIN");
    let default = Detail::AiModel(AiModelDetail::default());
    assert_eq!(
        code(fx.create(&aa, ObjectKind::AiModel, "BAD_DEFAULT", default)),
        ErrorCode::InvalidParameterValue
    );
    for detail in [
        AiModelDetail {
            model_name: String::new(),
            purposes: vec![AiPurpose::Complete],
            dimension: None,
        },
        AiModelDetail {
            model_name: "https://example.test/model".into(),
            purposes: vec![AiPurpose::Complete],
            dimension: None,
        },
        AiModelDetail {
            model_name: "user:pass@model".into(),
            purposes: vec![AiPurpose::Complete],
            dimension: None,
        },
        AiModelDetail {
            model_name: "org//model".into(),
            purposes: vec![AiPurpose::Complete],
            dimension: None,
        },
        AiModelDetail {
            model_name: "org/../model".into(),
            purposes: vec![AiPurpose::Complete],
            dimension: None,
        },
        AiModelDetail {
            model_name: "gpt-4o".into(),
            purposes: vec![],
            dimension: None,
        },
        AiModelDetail {
            model_name: "gpt-4o".into(),
            purposes: vec![AiPurpose::Complete, AiPurpose::Complete],
            dimension: None,
        },
        // EMBED を含まないモデルには DIMENSION を指定できない。
        AiModelDetail {
            model_name: "gpt-4o".into(),
            purposes: vec![AiPurpose::Complete],
            dimension: Some(3),
        },
        AiModelDetail {
            model_name: "gpt-4o".into(),
            purposes: vec![AiPurpose::Embed],
            dimension: None,
        },
        AiModelDetail {
            model_name: "gpt-4o".into(),
            purposes: vec![AiPurpose::Embed],
            dimension: Some(0),
        },
        AiModelDetail {
            model_name: "gpt-4o".into(),
            purposes: vec![AiPurpose::Embed],
            dimension: Some(VECTOR_MAX_DIMENSION + 1),
        },
    ] {
        assert_eq!(
            code(fx.create(&aa, ObjectKind::AiModel, "BAD_AI", Detail::AiModel(detail))),
            ErrorCode::InvalidParameterValue
        );
    }
    let detail = AiModelDetail::new(
        "@cf/meta/llama-3.1-8b-instruct",
        vec![AiPurpose::Complete, AiPurpose::Embed],
        Some(1024),
    )
    .unwrap();
    let ai = fx.ok(&aa, ObjectKind::AiModel, "MY_AI", Detail::AiModel(detail));
    assert_eq!(fx.cat.ai_model_detail(ai).unwrap().dimension, Some(1024));
    fx.role_new("USERS");
    fx.user_new("USERS_U", &["USERS"]);
    fx.grant(
        &aa,
        &[Privilege::Usage],
        ObjectKind::AiModel,
        "MY_AI",
        "USERS",
    )
    .unwrap();
    // USAGE を得たロールだけが利用でき、所有者は削除できる。
    let users = fx.p("USERS_U", "USERS");
    fx.can(&users, ai, Privilege::Usage).unwrap();
    let err = fx.can(&users, ai, Privilege::Ownership).unwrap_err();
    assert_eq!(err.code, ErrorCode::InsufficientPrivileges);
    let aa_id = fx.role("ACCOUNTADMIN");
    assert_eq!(fx.cat.object(ai).unwrap().owner, aa_id);
    assert!(matches!(
        fx.cat
            .drop(&aa, ctx(), ObjectKind::AiModel, &name("MY_AI"), false, fx.now)
            .unwrap(),
        shirokuma_core::catalog::DropOutcome::Removed(id) if id == ai
    ));
    fx.invariants();
}

#[test]
fn ml_model_requires_actual_creator_identity_and_is_not_cloned() {
    let mut g = governed();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    let analyst = g.fx.p("ANALYST_U", "ANALYST");
    let analyst_scope = actual_scope(
        &g.fx.cat,
        &analyst,
        &[("TIMEZONE", "UTC")],
        &[(g.orders.0, 3)],
    );
    let detail = MlModelDetail::new(
        MlModelKind::Forecast,
        "SELECT ts, value FROM SALES.CORE.ORDERS",
        vec![g.orders],
        analyst_scope.clone(),
    )
    .unwrap();
    // ANALYST は CREATE ML MODEL を持たない。
    let err =
        g.fx.create(
            &analyst,
            ObjectKind::MlModel,
            "SALES.CORE.M",
            Detail::MlModel(detail.clone()),
        )
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InsufficientPrivileges);
    g.fx.grant(
        &owner,
        &[Privilege::CreateMlModel],
        ObjectKind::Schema,
        "SALES.CORE",
        "ANALYST",
    )
    .unwrap();

    // 偽造した利用者・主ロール・有効ロールの範囲は拒否する。
    let mut forged_user = analyst_scope.clone();
    forged_user.user = Some(g.fx.user("OWNER"));
    let mut swapped = analyst_scope.clone();
    swapped.primary_role = Some(g.fx.role("PUBLIC"));
    let mut stale = analyst_scope.clone();
    stale
        .active_roles
        .as_mut()
        .unwrap()
        .insert(g.fx.role("OWNER_ROLE"));
    for forged in [forged_user, swapped, stale] {
        let err =
            g.fx.create(
                &analyst,
                ObjectKind::MlModel,
                "SALES.CORE.FORGED",
                Detail::MlModel(MlModelDetail {
                    training_scope: forged,
                    ..detail.clone()
                }),
            )
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::ObjectNotFound);
    }

    let id = g.fx.ok(
        &analyst,
        ObjectKind::MlModel,
        "SALES.CORE.M",
        Detail::MlModel(detail.clone()),
    );
    assert_eq!(g.fx.cat.object(id).unwrap().owner, g.fx.role("ANALYST"));
    assert_eq!(
        g.fx.cat.ml_model_detail(id).unwrap().training_scope,
        detail.training_scope
    );

    // 参照先の SELECT がなければ拒否する。
    g.fx.role_new("TRAINER");
    g.fx.grant(
        &owner,
        &[Privilege::Usage],
        ObjectKind::Schema,
        "SALES.CORE",
        "TRAINER",
    )
    .unwrap();
    g.fx.grant(
        &owner,
        &[Privilege::Usage],
        ObjectKind::Database,
        "SALES",
        "TRAINER",
    )
    .unwrap();
    g.fx.grant(
        &owner,
        &[Privilege::CreateMlModel],
        ObjectKind::Schema,
        "SALES.CORE",
        "TRAINER",
    )
    .unwrap();
    g.fx.user_new("TRAINER_U", &["TRAINER"]);
    let trainer = g.fx.p("TRAINER_U", "TRAINER");
    g.fx.grant(
        &owner,
        &[Privilege::References],
        ObjectKind::Table,
        "SALES.CORE.ORDERS",
        "TRAINER",
    )
    .unwrap();
    let trainer_detail = MlModelDetail::new(
        MlModelKind::Forecast,
        "SELECT ts, value FROM SALES.CORE.ORDERS",
        vec![g.orders],
        actual_scope(
            &g.fx.cat,
            &trainer,
            &[("TIMEZONE", "UTC")],
            &[(g.orders.0, 3)],
        ),
    )
    .unwrap();
    let err =
        g.fx.create(
            &trainer,
            ObjectKind::MlModel,
            "SALES.CORE.M2",
            Detail::MlModel(trainer_detail),
        )
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InsufficientPrivileges);

    // 公開前に有効ロールが変わったら拒否する。
    g.fx.role_new("ML_EXTRA");
    let pending_principal = g.fx.p2("ANALYST_U", "ANALYST", &["ML_EXTRA"]);
    let pending_scope = actual_scope(
        &g.fx.cat,
        &pending_principal,
        &[("TIMEZONE", "UTC")],
        &[(g.orders.0, 3)],
    );
    let pending_detail = MlModelDetail::new(
        MlModelKind::Forecast,
        "SELECT ts, value FROM SALES.CORE.ORDERS",
        vec![g.orders],
        pending_scope,
    )
    .unwrap();
    let op = OperationId(0x0190_0000_0000_7000_8000_0000_0000_0100);
    let pending_id = g.fx.id();
    g.fx.cat
        .prepare_create(
            &pending_principal,
            ctx(),
            op,
            pending_id,
            NewObject::new(
                ObjectKind::MlModel,
                name("SALES.CORE.PENDING"),
                Detail::MlModel(pending_detail),
            ),
            g.fx.now,
        )
        .unwrap();
    g.fx.grant_role_to_user("ML_EXTRA", "ANALYST_U");
    assert_eq!(
        code(g.fx.cat.publish(op, g.fx.now)),
        ErrorCode::ObjectNotFound
    );
    g.fx.cat.abandon(op).unwrap();

    // スキーマの CLONE は ML モデルを複製しない。
    let mut ids = Ids(120_000);
    let CreateOutcome::Created(copy) =
        g.fx.cat
            .clone_object(
                &owner,
                ctx(),
                None,
                &Fx::clone_spec(ObjectKind::Schema, "SALES.CORE", "SALES.CORE_C"),
                &mut ids,
                g.fx.now,
            )
            .unwrap()
    else {
        panic!()
    };
    assert!(
        g.fx.cat
            .objects()
            .all(|o| !(o.kind == ObjectKind::MlModel && o.parent == Some(copy)))
    );
    assert!(
        g.fx.cat
            .lookup(ObjectKind::MlModel, Some(copy), &n("M"))
            .is_none()
    );
    g.fx.invariants();
}

#[test]
fn malformed_ml_detail_and_mismatched_detail_are_rejected() {
    let mut g = governed();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    let good_scope = scope(1, 2, &[2], &[], &[(g.orders.0, 1)]);
    for detail in [
        MlModelDetail::default(),
        MlModelDetail {
            kind: MlModelKind::Forecast,
            definition: "   ".into(),
            referenced: vec![g.orders],
            training_scope: good_scope.clone(),
        },
        MlModelDetail {
            kind: MlModelKind::Forecast,
            definition: "SELECT 1".into(),
            referenced: vec![],
            training_scope: good_scope.clone(),
        },
        MlModelDetail {
            kind: MlModelKind::Forecast,
            definition: "SELECT 1".into(),
            referenced: vec![g.orders, g.orders],
            training_scope: good_scope.clone(),
        },
        MlModelDetail {
            kind: MlModelKind::Forecast,
            definition: "SELECT 1".into(),
            referenced: vec![g.orders],
            training_scope: VisibilityScope::default(),
        },
        MlModelDetail {
            kind: MlModelKind::Forecast,
            definition: "SELECT 1".into(),
            referenced: vec![g.orders],
            training_scope: scope(1, 2, &[2], &[], &[(999, 1)]),
        },
        MlModelDetail {
            kind: MlModelKind::Forecast,
            definition: "SELECT 1".into(),
            referenced: vec![g.orders],
            training_scope: VisibilityScope {
                unknown: true,
                ..good_scope.clone()
            },
        },
    ] {
        assert_eq!(
            code(g.fx.create(
                &owner,
                ObjectKind::MlModel,
                "SALES.CORE.BAD",
                Detail::MlModel(detail)
            )),
            ErrorCode::InvalidParameterValue
        );
    }
    assert_eq!(
        code(g.fx.create(&owner, ObjectKind::MlModel, "SALES.CORE.BAD2", Detail::Role)),
        ErrorCode::InternalError
    );
}

#[test]
fn visibility_comparison_requires_every_field_and_rejects_role_swap_and_time() {
    let training = scope(
        1,
        2,
        &[2, 3],
        &[("TIMEZONE", "UTC"), ("CURRENT_ROLE", "R1")],
        &[(100, 4), (200, 7)],
    );
    assert!(training.has_all_fields());
    assert!(visibility_matches(&training, &training));

    let other_user = scope(
        9,
        2,
        &[2, 3],
        &[("TIMEZONE", "UTC"), ("CURRENT_ROLE", "R1")],
        &[(100, 4), (200, 7)],
    );
    assert!(!visibility_matches(&training, &other_user));
    // 主ロールとセカンダリロールの入れ替え（有効ロール集合は同じ）。
    let swapped = scope(
        1,
        3,
        &[2, 3],
        &[("TIMEZONE", "UTC"), ("CURRENT_ROLE", "R1")],
        &[(100, 4), (200, 7)],
    );
    assert!(!visibility_matches(&training, &swapped));
    // 有効ロール集合の追加。
    let extra_role = scope(
        1,
        2,
        &[2, 3, 4],
        &[("TIMEZONE", "UTC"), ("CURRENT_ROLE", "R1")],
        &[(100, 4), (200, 7)],
    );
    assert!(!visibility_matches(&training, &extra_role));
    // ポリシーが参照したセッション値の変化。
    let session_changed = scope(
        1,
        2,
        &[2, 3],
        &[("TIMEZONE", "Asia/Tokyo"), ("CURRENT_ROLE", "R1")],
        &[(100, 4), (200, 7)],
    );
    assert!(!visibility_matches(&training, &session_changed));
    // 認可依存先の版の変化。
    let dep_changed = scope(
        1,
        2,
        &[2, 3],
        &[("TIMEZONE", "UTC"), ("CURRENT_ROLE", "R1")],
        &[(100, 5), (200, 7)],
    );
    assert!(!visibility_matches(&training, &dep_changed));

    // 欠落（None）は両方欠けていても一致にしない。
    let mut missing_training = training.clone();
    missing_training.auth_dependencies = None;
    let mut missing_current = training.clone();
    missing_current.auth_dependencies = None;
    assert!(!missing_training.has_all_fields());
    assert!(!visibility_matches(&missing_training, &missing_current));
    assert!(!visibility_matches(&training, &missing_current));
    // 不明。
    let mut unknown = training.clone();
    unknown.unknown = true;
    assert!(!unknown.has_all_fields());
    assert!(!visibility_matches(&training, &unknown));
    // 時刻依存は学習時でも現在でも拒否。
    let mut time_training = training.clone();
    time_training.time_dependent = true;
    let mut time_current = training.clone();
    time_current.time_dependent = true;
    assert!(time_training.has_all_fields());
    assert!(!visibility_matches(&time_training, &time_current));
    assert!(!visibility_matches(&training, &time_training));
    // すべて欠落した既定値同士も一致にしない。
    assert!(!visibility_matches(
        &VisibilityScope::default(),
        &VisibilityScope::default()
    ));
}

// ---- §9.14.2・§9.14.4 関数識別子 ----

#[test]
fn ai_ml_and_vector_function_identifiers_are_bijective() {
    let expected = [
        (
            "AI_COMPLETE",
            2,
            AiPurpose::Complete,
            AiFunctionResult::Varchar,
        ),
        (
            "AI_CLASSIFY",
            2,
            AiPurpose::Classify,
            AiFunctionResult::Varchar,
        ),
        (
            "AI_EXTRACT",
            2,
            AiPurpose::Extract,
            AiFunctionResult::Varchar,
        ),
        (
            "AI_SUMMARIZE",
            1,
            AiPurpose::Summarize,
            AiFunctionResult::Varchar,
        ),
        (
            "AI_SENTIMENT",
            1,
            AiPurpose::Sentiment,
            AiFunctionResult::Float,
        ),
        (
            "AI_TRANSLATE",
            3,
            AiPurpose::Translate,
            AiFunctionResult::Varchar,
        ),
        ("AI_EMBED", 2, AiPurpose::Embed, AiFunctionResult::Vector),
    ];
    assert_eq!(AiFunction::ALL.len(), expected.len());
    let mut names = BTreeSet::new();
    for (f, (name, arity, purpose, result)) in AiFunction::ALL.iter().zip(expected) {
        assert!(names.insert(name));
        assert_eq!(f.name(), name);
        assert_eq!(f.arity(), arity);
        assert_eq!(f.purpose(), purpose);
        assert_eq!(f.result_type(), result);
        assert_eq!(AiFunction::from_name(&name.to_lowercase()), Some(*f));
    }
    assert_eq!(AiPurpose::ALL.len(), 8);
    assert_eq!(AiPurpose::from_name("embed"), Some(AiPurpose::Embed));
    assert_eq!(AiPurpose::from_name("NOPE"), None);

    let ml_expected = [
        ("FORECAST", 2, MlModelKind::Forecast),
        ("ANOMALY_DETECTION", 3, MlModelKind::AnomalyDetection),
        ("CLASSIFICATION", 2, MlModelKind::Classification),
    ];
    assert_eq!(MlFunction::ALL.len(), ml_expected.len());
    let mut names = BTreeSet::new();
    for (f, (name, arity, kind)) in MlFunction::ALL.iter().zip(ml_expected) {
        assert!(names.insert(name));
        assert_eq!(f.name(), name);
        assert_eq!(f.arity(), arity);
        assert_eq!(f.kind(), kind);
        assert_eq!(MlFunction::from_name(name), Some(*f));
    }
    assert_eq!(
        MlModelKind::from_name("anomaly_detection"),
        Some(MlModelKind::AnomalyDetection)
    );

    let vector_expected = [
        "VECTOR_COSINE_SIMILARITY",
        "VECTOR_L2_DISTANCE",
        "VECTOR_INNER_PRODUCT",
    ];
    assert_eq!(VectorFunction::ALL.len(), vector_expected.len());
    let mut names = BTreeSet::new();
    for (f, name) in VectorFunction::ALL.iter().zip(vector_expected) {
        assert!(names.insert(name));
        assert_eq!(f.name(), name);
        assert_eq!(f.arity(), 2);
        assert_eq!(VectorFunction::from_name(&name.to_lowercase()), Some(*f));
    }
}

// ---- §10.1 VECTOR ----

#[test]
fn vector_dimension_and_finite_element_validation() {
    assert_eq!(VectorType::new(1).unwrap().dimension(), 1);
    assert_eq!(
        VectorType::new(VECTOR_MAX_DIMENSION).unwrap().dimension(),
        VECTOR_MAX_DIMENSION
    );
    assert_eq!(
        VectorType::new(0).unwrap_err().code,
        ErrorCode::InvalidParameterValue
    );
    assert_eq!(
        VectorType::new(VECTOR_MAX_DIMENSION + 1).unwrap_err().code,
        ErrorCode::InvalidParameterValue
    );
    let ty = VectorType::new(3).unwrap();
    ty.validate(&[1.0, -2.5, 3.25]).unwrap();
    assert_eq!(
        ty.validate(&[1.0, 2.0]).unwrap_err().code,
        ErrorCode::VectorDimensionMismatch
    );
    for bad in [
        [f32::NAN, 1.0, 2.0],
        [f32::INFINITY, 1.0, 2.0],
        [f32::NEG_INFINITY, 1.0, 2.0],
    ] {
        assert_eq!(
            ty.validate(&bad).unwrap_err().code,
            ErrorCode::InvalidValueForType
        );
    }
    assert_eq!(
        validate_finite(&[1.0, f32::NAN]).unwrap_err().code,
        ErrorCode::InvalidValueForType
    );
    let vector = Vector::new(3, vec![1.0, 2.0, 3.0]).unwrap();
    assert_eq!(vector.dimension(), 3);
    assert_eq!(vector.values(), &[1.0, 2.0, 3.0]);
    assert_eq!(
        Vector::new(3, vec![1.0, f32::NAN, 3.0]).unwrap_err().code,
        ErrorCode::InvalidValueForType
    );
}

// ---- §5.3 パラメータ ----

#[test]
fn ai_parameters_have_spec_defaults_levels_and_validation() {
    assert_eq!(Param::AiEnabled.default_value(), ParamValue::Bool(false));
    assert_eq!(
        Param::AiDataScope.default_value(),
        ParamValue::Str("METADATA_ONLY".into())
    );
    assert_eq!(
        Param::AiRowErrorMode.default_value(),
        ParamValue::Str("ERROR".into())
    );
    assert_eq!(Param::AiEnabled.class(), ParamClass::Account);
    assert_eq!(Param::AiDataScope.class(), ParamClass::Account);
    assert_eq!(Param::AiRowErrorMode.class(), ParamClass::Session);

    for p in [Param::AiEnabled, Param::AiDataScope] {
        assert!(p.allowed_at(ParamLevel::Account));
        for level in [
            ParamLevel::User,
            ParamLevel::Session,
            ParamLevel::Warehouse,
            ParamLevel::Database,
            ParamLevel::Schema,
            ParamLevel::Table,
        ] {
            assert!(!p.allowed_at(level), "{p:?} at {level:?}");
        }
    }
    assert!(Param::AiRowErrorMode.allowed_at(ParamLevel::Session));
    assert!(Param::AiRowErrorMode.allowed_at(ParamLevel::User));
    assert!(Param::AiRowErrorMode.allowed_at(ParamLevel::Account));

    Param::AiEnabled
        .validate(ParamLevel::Account, &ParamValue::Bool(true))
        .unwrap();
    assert_eq!(
        Param::AiEnabled
            .validate(ParamLevel::Account, &ParamValue::Str("TRUE".into()))
            .unwrap_err()
            .code,
        ErrorCode::InvalidParameterValue
    );
    Param::AiDataScope
        .validate(ParamLevel::Account, &ParamValue::Str("MASKED_DATA".into()))
        .unwrap();
    Param::AiDataScope
        .validate(
            ParamLevel::Account,
            &ParamValue::Str("METADATA_ONLY".into()),
        )
        .unwrap();
    assert_eq!(
        Param::AiDataScope
            .validate(ParamLevel::Account, &ParamValue::Str("ALL".into()))
            .unwrap_err()
            .code,
        ErrorCode::InvalidParameterValue
    );
    assert_eq!(
        Param::AiDataScope
            .validate(
                ParamLevel::Session,
                &ParamValue::Str("METADATA_ONLY".into())
            )
            .unwrap_err()
            .code,
        ErrorCode::InvalidParameterValue
    );
    Param::AiRowErrorMode
        .validate(ParamLevel::Session, &ParamValue::Str("NULL".into()))
        .unwrap();
    assert_eq!(
        Param::AiRowErrorMode
            .validate(ParamLevel::Session, &ParamValue::Str("IGNORE".into()))
            .unwrap_err()
            .code,
        ErrorCode::InvalidParameterValue
    );

    // アカウント限定は、下位に偽造値があっても無視してアカウント値／既定値を使う。
    let mut forged_session = Params::new();
    forged_session.insert(Param::AiEnabled, ParamValue::Bool(false));
    forged_session.insert(Param::AiDataScope, ParamValue::Str("METADATA_ONLY".into()));
    let mut forged_user = Params::new();
    forged_user.insert(Param::AiEnabled, ParamValue::Bool(false));
    forged_user.insert(Param::AiDataScope, ParamValue::Str("METADATA_ONLY".into()));
    let mut account = Params::new();
    account.insert(Param::AiEnabled, ParamValue::Bool(true));
    account.insert(Param::AiDataScope, ParamValue::Str("MASKED_DATA".into()));
    assert_eq!(
        resolve_session(Param::AiEnabled, &forged_session, &forged_user, &account),
        ParamValue::Bool(true)
    );
    assert_eq!(
        resolve_session(Param::AiDataScope, &forged_session, &forged_user, &account),
        ParamValue::Str("MASKED_DATA".into())
    );
    let (v, level) =
        resolve_session_entry(Param::AiEnabled, &forged_session, &forged_user, &account);
    assert_eq!(
        (v, level),
        (ParamValue::Bool(true), Some(ParamLevel::Account))
    );
    // アカウントに値がなければ、下位の偽造値を使わず既定値。
    let empty = Params::new();
    assert_eq!(
        resolve_session(Param::AiEnabled, &forged_session, &forged_user, &empty),
        ParamValue::Bool(false)
    );
    let (v, level) = resolve_session_entry(Param::AiEnabled, &forged_session, &forged_user, &empty);
    assert_eq!((v, level), (ParamValue::Bool(false), None));
    let chain = [&forged_session, &forged_user];
    assert_eq!(
        resolve_object(Param::AiDataScope, &chain, &account),
        ParamValue::Str("MASKED_DATA".into())
    );
    assert_eq!(
        resolve_object(Param::AiDataScope, &chain, &empty),
        ParamValue::Str("METADATA_ONLY".into())
    );
    // 通常のセッションパラメータは従来どおりの優先順位。
    let mut s = Params::new();
    s.insert(Param::AiRowErrorMode, ParamValue::Str("NULL".into()));
    assert_eq!(
        resolve_session(Param::AiRowErrorMode, &s, &forged_user, &account),
        ParamValue::Str("NULL".into())
    );
}

#[test]
fn catalog_enforces_account_only_ai_parameters_even_with_forged_session_values() {
    let mut fx = Fx::new();
    fx.role_new("ANALYST");
    fx.user_new("ANALYST_U", &["ANALYST"]);
    let analyst = fx.p("ANALYST_U", "ANALYST");
    let aa = fx.admin("ACCOUNTADMIN");
    let mut s = fx.cat.open_session(fx.user("ANALYST_U")).unwrap();
    // 偽造した下位値があっても、アカウントの値が優先される。
    s.params.insert(Param::AiEnabled, ParamValue::Bool(false));
    s.params
        .insert(Param::AiDataScope, ParamValue::Str("METADATA_ONLY".into()));
    fx.cat
        .set_account_param(&aa, Param::AiEnabled, Some(ParamValue::Bool(true)))
        .unwrap();
    fx.cat
        .set_account_param(
            &aa,
            Param::AiDataScope,
            Some(ParamValue::Str("MASKED_DATA".into())),
        )
        .unwrap();
    assert_eq!(
        fx.cat.session_param(&s, Param::AiEnabled),
        ParamValue::Bool(true)
    );
    assert_eq!(
        fx.cat.session_param(&s, Param::AiDataScope),
        ParamValue::Str("MASKED_DATA".into())
    );
    let entries = fx.cat.session_param_entries(&s);
    assert!(
        entries
            .iter()
            .all(|e| e.param != Param::AiEnabled && e.param != Param::AiDataScope)
    );
    let account = fx.cat.account_param_entries();
    let enabled = account
        .iter()
        .find(|e| e.param == Param::AiEnabled)
        .unwrap();
    assert_eq!(
        (&enabled.value, enabled.level),
        (&ParamValue::Bool(true), Some(ParamLevel::Account))
    );
    let data_scope = account
        .iter()
        .find(|e| e.param == Param::AiDataScope)
        .unwrap();
    assert_eq!(
        (&data_scope.value, data_scope.level),
        (
            &ParamValue::Str("MASKED_DATA".into()),
            Some(ParamLevel::Account)
        )
    );
    // 下位の設定経路では拒否する。
    assert_eq!(
        code(
            fx.cat
                .alter_session(&mut s, Param::AiEnabled, Some(ParamValue::Bool(false)))
        ),
        ErrorCode::InvalidParameterValue
    );
    assert_eq!(
        code(fx.cat.alter_session(
            &mut s,
            Param::AiDataScope,
            Some(ParamValue::Str("METADATA_ONLY".into()))
        )),
        ErrorCode::InvalidParameterValue
    );
    assert_eq!(
        code(fx.cat.alter_user(
            &analyst,
            &n("ANALYST_U"),
            shirokuma_core::catalog::UserChange::Param(
                Param::AiEnabled,
                Some(ParamValue::Bool(true))
            )
        )),
        ErrorCode::InvalidParameterValue
    );
    // 非管理者は変更できない。
    assert_eq!(
        code(
            fx.cat
                .set_account_param(&analyst, Param::AiEnabled, Some(ParamValue::Bool(false)))
        ),
        ErrorCode::InsufficientPrivileges
    );
    // AI_ROW_ERROR_MODE はセッションで設定できる。
    fx.cat
        .alter_session(
            &mut s,
            Param::AiRowErrorMode,
            Some(ParamValue::Str("NULL".into())),
        )
        .unwrap();
    assert_eq!(
        fx.cat.session_param(&s, Param::AiRowErrorMode),
        ParamValue::Str("NULL".into())
    );
    // 不正値は何も変えない。
    let err = fx.cat.set_account_params(
        &aa,
        vec![
            (Param::AiEnabled, Some(ParamValue::Bool(false))),
            (Param::AiDataScope, Some(ParamValue::Str("INVALID".into()))),
        ],
    );
    assert_eq!(err.unwrap_err().code, ErrorCode::InvalidParameterValue);
    assert_eq!(
        fx.cat.session_param(&s, Param::AiEnabled),
        ParamValue::Bool(true)
    );
}

// ---- §9.14.4 ML 推論の認可 ----

#[test]
fn authorize_ml_inference_checks_usage_inputs_visibility_and_live_model() {
    let mut g = governed();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    g.fx.role_new("ML_ROLE");
    g.fx.user_new("ML_U", &["ML_ROLE"]);
    for (kind, target, privilege) in [
        (ObjectKind::Database, "SALES", Privilege::Usage),
        (ObjectKind::Schema, "SALES.CORE", Privilege::Usage),
        (ObjectKind::Schema, "SALES.CORE", Privilege::CreateMlModel),
        (ObjectKind::Table, "SALES.CORE.ORDERS", Privilege::Select),
    ] {
        g.fx.grant(&owner, &[privilege], kind, target, "ML_ROLE")
            .unwrap();
    }
    let ml = g.fx.p("ML_U", "ML_ROLE");
    let training = actual_scope(&g.fx.cat, &ml, &[("TIMEZONE", "UTC")], &[(g.orders.0, 7)]);
    let detail = MlModelDetail::new(
        MlModelKind::Forecast,
        "SELECT ts, value FROM SALES.CORE.ORDERS",
        vec![g.orders],
        training.clone(),
    )
    .unwrap();
    let model = g.fx.ok(
        &ml,
        ObjectKind::MlModel,
        "SALES.CORE.INFER",
        Detail::MlModel(detail),
    );
    g.fx.cat
        .authorize_ml_inference(&ml, model, &training)
        .unwrap();

    // 現在の利用者・範囲の偽造。
    let mut wrong_user = training.clone();
    wrong_user.user = Some(g.fx.user("OWNER"));
    assert_eq!(
        code(g.fx.cat.authorize_ml_inference(&ml, model, &wrong_user)),
        ErrorCode::ObjectNotFound
    );
    assert_eq!(
        code(g.fx.cat.authorize_ml_inference(&owner, model, &training)),
        ErrorCode::ObjectNotFound
    );
    let mut wrong_role_swap = training.clone();
    wrong_role_swap.primary_role = Some(g.fx.role("PUBLIC"));
    assert_eq!(
        code(
            g.fx.cat
                .authorize_ml_inference(&ml, model, &wrong_role_swap)
        ),
        ErrorCode::ObjectNotFound
    );
    let mut missing = training.clone();
    missing.auth_dependencies = None;
    assert_eq!(
        code(g.fx.cat.authorize_ml_inference(&ml, model, &missing)),
        ErrorCode::ObjectNotFound
    );

    // 入力の SELECT を取り消すと拒否し、戻せば成功する。
    g.fx.cat
        .revoke(
            &owner,
            ctx(),
            &privs(&[Privilege::Select]),
            &on(ObjectKind::Table, "SALES.CORE.ORDERS"),
            &n("ML_ROLE"),
            false,
            false,
        )
        .unwrap();
    assert_eq!(
        code(g.fx.cat.authorize_ml_inference(&ml, model, &training)),
        ErrorCode::ObjectNotFound
    );
    g.fx.grant(
        &owner,
        &[Privilege::Select],
        ObjectKind::Table,
        "SALES.CORE.ORDERS",
        "ML_ROLE",
    )
    .unwrap();
    g.fx.cat
        .authorize_ml_inference(&ml, model, &training)
        .unwrap();

    // 親スキーマの USAGE を取り消すとモデルが見えなくなる。
    g.fx.cat
        .revoke(
            &owner,
            ctx(),
            &privs(&[Privilege::Usage]),
            &on(ObjectKind::Schema, "SALES.CORE"),
            &n("ML_ROLE"),
            false,
            false,
        )
        .unwrap();
    assert_eq!(
        code(g.fx.cat.authorize_ml_inference(&ml, model, &training)),
        ErrorCode::ObjectNotFound
    );
    g.fx.grant(
        &owner,
        &[Privilege::Usage],
        ObjectKind::Schema,
        "SALES.CORE",
        "ML_ROLE",
    )
    .unwrap();
    g.fx.cat
        .authorize_ml_inference(&ml, model, &training)
        .unwrap();

    // 未公開のモデルは認可しない。
    let op = OperationId(0x0190_0000_0000_7000_8000_0000_0000_0200);
    let pending = g.fx.id();
    let pending_detail = MlModelDetail::new(
        MlModelKind::Forecast,
        "SELECT ts, value FROM SALES.CORE.ORDERS",
        vec![g.orders],
        training.clone(),
    )
    .unwrap();
    g.fx.cat
        .prepare_create(
            &ml,
            ctx(),
            op,
            pending,
            NewObject::new(
                ObjectKind::MlModel,
                name("SALES.CORE.PENDING_INFER"),
                Detail::MlModel(pending_detail),
            ),
            g.fx.now,
        )
        .unwrap();
    assert_eq!(
        code(g.fx.cat.authorize_ml_inference(&ml, pending, &training)),
        ErrorCode::ObjectNotFound
    );
    g.fx.cat.abandon(op).unwrap();

    // 削除済みのモデルも拒否する。
    g.fx.cat
        .drop(
            &ml,
            ctx(),
            ObjectKind::MlModel,
            &name("SALES.CORE.INFER"),
            false,
            g.fx.now,
        )
        .unwrap();
    assert_eq!(
        code(g.fx.cat.authorize_ml_inference(&ml, model, &training)),
        ErrorCode::ObjectNotFound
    );
    g.fx.invariants();
}

// ---- §9.14.3 AI_USAGE_HISTORY ----

#[test]
fn ai_usage_history_has_typed_units_states_and_no_secret_fields() {
    assert_eq!(MICROS_PER_USD, 1_000_000);
    assert_eq!(
        AiUsageState::ALL
            .iter()
            .map(|s| s.name())
            .collect::<Vec<_>>(),
        vec![
            "REJECTED",
            "RESERVED",
            "SUCCEEDED",
            "FAILED",
            "SETTLEMENT_PENDING",
        ]
    );
    assert_eq!(AiCaller::ALL.len(), 4);
    let row = AiUsageHistoryRow {
        attempt_id: OperationId(1),
        request_id: OperationId(2),
        query_id: None,
        user_id: id(10),
        primary_role_id: id(20),
        caller: AiCaller::Workbench,
        model_id: Some(id(30)),
        purpose: AiPurpose::Summarize,
        route: Some("openai-compatible".into()),
        at: Timestamp(123),
        state: AiUsageState::SettlementPending,
        input_tokens: Some(10),
        output_tokens: None,
        neurons_used: None,
        reserved_micros: Some(2_000),
        estimated_micros: None,
        pricing_version: Some("p1".into()),
        error_code: Some(ErrorCode::AiResponseInvalid),
    };
    row.validate().unwrap();
    assert!(row.visible_to(id(10), false));
    assert!(!row.visible_to(id(11), false));
    assert!(row.visible_to(id(11), true));
    let AiUsageHistoryRow {
        attempt_id,
        request_id,
        query_id,
        user_id,
        primary_role_id,
        caller,
        model_id,
        purpose,
        route,
        at,
        state,
        input_tokens,
        output_tokens,
        neurons_used,
        reserved_micros,
        estimated_micros,
        pricing_version,
        error_code,
    } = row;
    assert_eq!(
        (
            attempt_id,
            request_id,
            query_id,
            user_id,
            primary_role_id,
            caller
        ),
        (
            OperationId(1),
            OperationId(2),
            None,
            id(10),
            id(20),
            AiCaller::Workbench
        )
    );
    assert_eq!(
        (model_id, purpose, route, at, state, input_tokens),
        (
            Some(id(30)),
            AiPurpose::Summarize,
            Some("openai-compatible".into()),
            Timestamp(123),
            AiUsageState::SettlementPending,
            Some(10)
        )
    );
    assert_eq!(
        (
            output_tokens,
            neurons_used,
            reserved_micros,
            estimated_micros,
            pricing_version,
            error_code
        ),
        (
            None,
            None,
            Some(2_000),
            None,
            Some("p1".into()),
            Some(ErrorCode::AiResponseInvalid)
        )
    );
    let mut invalid = AiUsageHistoryRow {
        attempt_id: OperationId(1),
        request_id: OperationId(2),
        query_id: None,
        user_id: id(10),
        primary_role_id: id(20),
        caller: AiCaller::Sql,
        model_id: None,
        purpose: AiPurpose::Complete,
        route: Some(String::new()),
        at: Timestamp(0),
        state: AiUsageState::Rejected,
        input_tokens: None,
        output_tokens: None,
        neurons_used: None,
        reserved_micros: None,
        estimated_micros: None,
        pricing_version: None,
        error_code: Some(ErrorCode::AiDataScopeViolation),
    };
    assert_eq!(
        invalid.validate().unwrap_err().code,
        ErrorCode::InvalidParameterValue
    );
    // 送信前の拒否で未確定のモデル ID・経路は NULL（None）でよい。
    invalid.route = None;
    invalid.validate().unwrap();
    invalid.route = Some("sql".into());
    invalid.validate().unwrap();
    invalid.route = Some("bad/route".into());
    assert_eq!(
        invalid.validate().unwrap_err().code,
        ErrorCode::InvalidParameterValue
    );
    invalid.route = Some("route-1".into());
    invalid.pricing_version = Some("bad/version".into());
    assert_eq!(
        invalid.validate().unwrap_err().code,
        ErrorCode::InvalidParameterValue
    );
}
