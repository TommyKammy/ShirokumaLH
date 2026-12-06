//! 最初の管理者、管理者を0人にしない規則、登録待ち、外部ID（仕様書 §4.1）。
mod common;

use common::*;
use shirokuma_core::catalog::{
    BootstrapConfig, Catalog, Detail, DropOutcome, FirstAdmin, GranteeName, LoginOutcome,
    LoginRejection, SystemRoles, UserChange, UserDetail, UserExtras,
};
use shirokuma_core::error::ErrorCode;
use shirokuma_core::id::{ExternalId, ObjectId, RegistrationId, Timestamp};
use shirokuma_core::kind::ObjectKind;

fn ext(sub: &str) -> ExternalId {
    ExternalId::new(ISSUER, sub)
}

#[test]
fn first_admin_by_external_id_can_log_in_and_strangers_become_registrations() {
    let mut fx = Fx::new();
    let now = fx.now;
    assert_eq!(
        fx.cat
            .resolve_login(&ext("admin"), None, RegistrationId(1), now),
        LoginOutcome::User(fx.admin_user)
    );
    assert_eq!(
        fx.cat
            .resolve_login(&ext("stranger"), Some("Stranger"), RegistrationId(2), now),
        LoginOutcome::Registration(RegistrationId(2))
    );
    // 同じ (iss, sub) の登録待ちは1件にまとめる。
    assert_eq!(
        fx.cat
            .resolve_login(&ext("stranger"), Some("Stranger"), RegistrationId(3), now),
        LoginOutcome::Registration(RegistrationId(2))
    );
    // 発行者が違えば別人。
    assert_eq!(
        fx.cat.resolve_login(
            &ExternalId::new("https://other.test", "stranger"),
            None,
            RegistrationId(4),
            now
        ),
        LoginOutcome::Registration(RegistrationId(4))
    );
    // 登録待ちはSQLの権限を何も持たない（ユーザーではない）。
    assert!(fx.cat.user_by_external_id(&ext("stranger")).is_none());
}

#[test]
fn setup_credential_mode_rejects_logins_until_setup_completes() {
    let mut cat = Catalog::bootstrap(BootstrapConfig {
        account_name: n("ACME"),
        system_roles: SystemRoles {
            accountadmin: ObjectId(1),
            securityadmin: ObjectId(2),
            useradmin: ObjectId(3),
            sysadmin: ObjectId(4),
            public: ObjectId(5),
        },
        first_admin: FirstAdmin::SetupCredential,
        registration_limit: 100,
        now: Timestamp(0),
    })
    .unwrap();
    assert!(cat.setup_pending());
    assert_eq!(
        cat.resolve_login(&ext("first"), None, RegistrationId(1), Timestamp(0)),
        LoginOutcome::Rejected(LoginRejection::SetupRequired),
        "先着でログインした人を管理者にしない"
    );
    cat.complete_setup(ObjectId(10), n("FIRST"), ext("first"), Timestamp(0))
        .unwrap();
    assert!(!cat.setup_pending());
    assert_eq!(
        cat.resolve_login(&ext("first"), None, RegistrationId(2), Timestamp(0)),
        LoginOutcome::User(ObjectId(10))
    );
    assert_eq!(cat.loginable_admin_count(), 1);
    assert_eq!(
        code(cat.complete_setup(ObjectId(11), n("SECOND"), ext("second"), Timestamp(0))),
        ErrorCode::InvalidState
    );
    // デプロイの所有者が再発行すれば、もう一度だけ使える（管理者の復旧）。
    cat.reissue_setup();
    cat.complete_setup(ObjectId(11), n("SECOND"), ext("second"), Timestamp(0))
        .unwrap();
    assert_eq!(cat.loginable_admin_count(), 2);
}

#[test]
fn recovery_brings_back_a_linked_user_or_rejects_another_name() {
    let mut fx = Fx::new();
    let admin2 = fx.user_new("ADMIN2", &["ACCOUNTADMIN"]);
    let aa = fx.admin("ACCOUNTADMIN");
    // ADMIN2 は ACCOUNTADMIN を外され、無効にされた（ADMIN が残るので、規則には触れない）。
    fx.cat
        .revoke_role(&aa, &n("ACCOUNTADMIN"), &GranteeName::User(n("ADMIN2")))
        .unwrap();
    fx.cat
        .alter_user(&aa, &n("ADMIN2"), UserChange::Disabled(true))
        .unwrap();
    assert_eq!(fx.cat.loginable_admin_count(), 1);

    // デプロイの所有者が再発行した。結び付いた外部IDを、別の名前で管理者にすることはできない。
    fx.cat.reissue_setup();
    let now = fx.now;
    assert_eq!(
        code(
            fx.cat
                .complete_setup(ObjectId(900), n("OTHER"), ext("admin2"), now)
        ),
        ErrorCode::ObjectAlreadyExists
    );
    assert!(fx.cat.setup_pending(), "失敗した復旧は資格情報を使わない");
    // 同じ名前なら、その利用者を有効にし、ACCOUNTADMINを付け直す（新しい利用者は作らない）。
    let back = fx
        .cat
        .complete_setup(ObjectId(900), n("ADMIN2"), ext("admin2"), now)
        .unwrap();
    assert_eq!(back, admin2);
    assert!(!fx.cat.setup_pending());
    assert_eq!(fx.cat.loginable_admin_count(), 2);
    assert_eq!(
        fx.cat
            .resolve_login(&ext("admin2"), None, RegistrationId(1), now),
        LoginOutcome::User(admin2)
    );
    fx.invariants();
}

#[test]
fn the_last_loginable_accountadmin_cannot_be_removed() {
    let mut fx = Fx::new();
    let aa = fx.admin("ACCOUNTADMIN");
    let now = fx.now;
    let err = fx
        .cat
        .revoke_role(&aa, &n("ACCOUNTADMIN"), &GranteeName::User(n("ADMIN")))
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::LastAccountadmin);
    let err = fx
        .cat
        .alter_user(&aa, &n("ADMIN"), UserChange::Disabled(true))
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::LastAccountadmin);
    let err = fx
        .cat
        .alter_user(
            &aa,
            &n("ADMIN"),
            UserChange::ExternalId(ext("someone-else")),
        )
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::LastAccountadmin);
    let err = fx
        .cat
        .drop(&aa, ctx(), ObjectKind::User, &name("ADMIN"), false, now)
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::LastAccountadmin);
    assert_eq!(fx.cat.loginable_admin_count(), 1);

    // 2人目の管理者がいれば、1人目を外せる。
    fx.user_new("ADMIN2", &["ACCOUNTADMIN"]);
    fx.cat
        .alter_user(&aa, &n("ADMIN"), UserChange::Disabled(true))
        .unwrap();
    assert_eq!(fx.cat.loginable_admin_count(), 1);
    // 無効にした管理者は数えないので、残る1人を消すことはできない。
    let aa2 = fx.p("ADMIN2", "ACCOUNTADMIN");
    let err = fx
        .cat
        .drop(&aa2, ctx(), ObjectKind::User, &name("ADMIN2"), false, now)
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::LastAccountadmin);
    fx.invariants();
}

#[test]
fn indirect_paths_to_accountadmin_count_and_are_protected() {
    let mut fx = Fx::new();
    // ADMIN2はACCOUNTADMINを継承するロール経由で管理者になる。
    fx.role_new("ADMINS");
    fx.grant_role("ACCOUNTADMIN", "ADMINS");
    fx.user_new("ADMIN2", &["ADMINS"]);
    assert_eq!(fx.cat.loginable_admin_count(), 2);
    let aa = fx.admin("ACCOUNTADMIN");
    fx.cat
        .revoke_role(&aa, &n("ACCOUNTADMIN"), &GranteeName::User(n("ADMIN")))
        .unwrap();
    // 残るのはADMINS経由のADMIN2だけ。経路の途中の取り消しも拒否する。
    let aa2 = fx.p("ADMIN2", "ADMINS");
    let err = fx
        .cat
        .revoke_role(&aa2, &n("ACCOUNTADMIN"), &GranteeName::Role(n("ADMINS")))
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::LastAccountadmin);
    let err = fx.cat.drop_role(&aa2, &n("ADMINS"), false).unwrap_err();
    assert!(matches!(
        err.code,
        ErrorCode::LastAccountadmin | ErrorCode::InvalidState
    ));
}

#[test]
fn registrations_have_a_cap_that_frees_up_on_approval() {
    let mut fx = Fx::new();
    let now = fx.now;
    // 上限を2件にしたデプロイ。
    let mut cat = Catalog::bootstrap(BootstrapConfig {
        account_name: n("ACME"),
        system_roles: fx.sys(),
        first_admin: FirstAdmin::ExternalId {
            user_id: ObjectId(10),
            name: n("ADMIN"),
            external_id: ext("admin"),
        },
        registration_limit: 2,
        now,
    })
    .unwrap();
    assert!(matches!(
        cat.resolve_login(&ext("a"), None, RegistrationId(1), now),
        LoginOutcome::Registration(_)
    ));
    assert!(matches!(
        cat.resolve_login(&ext("b"), None, RegistrationId(2), now),
        LoginOutcome::Registration(_)
    ));
    // 残り0枠: 3人目は受け付けない。既存のユーザーのログインと、既存の登録待ちは続けられる。
    assert_eq!(
        cat.resolve_login(&ext("c"), None, RegistrationId(3), now),
        LoginOutcome::Rejected(LoginRejection::RegistrationLimitReached)
    );
    assert_eq!(
        cat.resolve_login(&ext("admin"), None, RegistrationId(4), now),
        LoginOutcome::User(ObjectId(10))
    );
    assert_eq!(
        cat.resolve_login(&ext("a"), None, RegistrationId(5), now),
        LoginOutcome::Registration(RegistrationId(1))
    );

    // 1人を承認すると、次の1人が入れる。
    fx.cat = cat;
    let ua = fx.admin("USERADMIN");
    let regs = fx.cat.show_registrations(&ua, now).unwrap();
    assert_eq!(regs.len(), 2);
    let id = fx.id();
    fx.cat
        .create_user_from_registration(
            &ua,
            id,
            RegistrationId(1),
            n("ALICE"),
            UserDetail::new("alice", ext("ignored")),
            UserExtras::default(),
            now,
        )
        .unwrap();
    assert_eq!(
        fx.cat.user_by_external_id(&ext("a")),
        Some(id),
        "サーバーが保持する検証済みの組を使う"
    );
    assert!(fx.cat.user_by_external_id(&ext("ignored")).is_none());
    assert_eq!(
        fx.cat
            .resolve_login(&ext("a"), None, RegistrationId(6), now),
        LoginOutcome::User(id)
    );
    assert!(matches!(
        fx.cat
            .resolve_login(&ext("c"), None, RegistrationId(7), now),
        LoginOutcome::Registration(_)
    ));
}

#[test]
fn only_one_of_two_concurrent_registrations_fits_the_last_slot() {
    let fx = Fx::new();
    let now = fx.now;
    let mut cat = Catalog::bootstrap(BootstrapConfig {
        account_name: n("ACME"),
        system_roles: fx.sys(),
        first_admin: FirstAdmin::ExternalId {
            user_id: ObjectId(10),
            name: n("ADMIN"),
            external_id: ext("admin"),
        },
        registration_limit: 1,
        now,
    })
    .unwrap();
    // Account DOは要求を1つずつ適用する。同時に届いた2件は、どちらかが先に適用される。
    let first = cat.resolve_login(&ext("x"), None, RegistrationId(1), now);
    let second = cat.resolve_login(&ext("y"), None, RegistrationId(2), now);
    assert!(matches!(first, LoginOutcome::Registration(_)));
    assert_eq!(
        second,
        LoginOutcome::Rejected(LoginRejection::RegistrationLimitReached)
    );
}

#[test]
fn registrations_expire_after_seven_days_without_extension() {
    let mut fx = Fx::new();
    let t0 = fx.now;
    fx.cat
        .resolve_login(&ext("late"), None, RegistrationId(1), t0);
    // 6日後の再ログインでも期限は延びない。
    let t6 = t0.plus_days(6);
    assert_eq!(
        fx.cat
            .resolve_login(&ext("late"), None, RegistrationId(2), t6),
        LoginOutcome::Registration(RegistrationId(1))
    );
    let t7 = t0.plus_days(7);
    let ua = fx.admin("USERADMIN");
    assert!(fx.cat.show_registrations(&ua, t7).unwrap().is_empty());
    let id = fx.id();
    let err = fx
        .cat
        .create_user_from_registration(
            &ua,
            id,
            RegistrationId(1),
            n("LATE"),
            UserDetail::new("late", ext("x")),
            UserExtras::default(),
            t7,
        )
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::ObjectNotFound);
    // 期限後のログインは新しい登録待ちになる。
    assert_eq!(
        fx.cat
            .resolve_login(&ext("late"), None, RegistrationId(3), t7),
        LoginOutcome::Registration(RegistrationId(3))
    );
}

#[test]
fn external_ids_are_unique_and_disabled_users_cannot_log_in() {
    let mut fx = Fx::new();
    fx.user_new("BOB", &[]);
    let ua = fx.admin("USERADMIN");
    let dup = UserDetail::new("bob2", ExternalId::new(ISSUER, "bob"));
    let err = fx
        .create(&ua, ObjectKind::User, "BOB2", Detail::User(dup))
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::ObjectAlreadyExists);
    fx.cat
        .alter_user(&ua, &n("BOB"), UserChange::Disabled(true))
        .unwrap();
    let now = fx.now;
    assert_eq!(
        fx.cat.resolve_login(
            &ExternalId::new(ISSUER, "bob"),
            None,
            RegistrationId(1),
            now
        ),
        LoginOutcome::Rejected(LoginRejection::Disabled)
    );
    assert_eq!(
        code(fx.cat.open_session(fx.user("BOB"))),
        ErrorCode::InvalidState
    );
}

#[test]
fn users_can_change_their_own_defaults_but_not_other_attributes() {
    let mut fx = Fx::new();
    fx.role_new("WORKER");
    fx.user_new("CAROL", &["WORKER"]);
    let carol = fx.p("CAROL", "WORKER");
    fx.cat
        .alter_user(
            &carol,
            &n("CAROL"),
            UserChange::DefaultRole(Some(n("PUBLIC"))),
        )
        .unwrap();
    let err = fx
        .cat
        .alter_user(&carol, &n("CAROL"), UserChange::Disabled(true))
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InsufficientPrivileges);
    let err = fx
        .cat
        .alter_user(&carol, &n("ADMIN"), UserChange::DefaultRole(None))
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::ObjectNotFound);
}

#[test]
fn dropping_a_user_removes_its_role_grants() {
    let mut fx = Fx::new();
    fx.role_new("WORKER");
    let dave = fx.user_new("DAVE", &["WORKER"]);
    let ua = fx.admin("USERADMIN");
    let now = fx.now;
    assert_eq!(
        fx.cat
            .drop(&ua, ctx(), ObjectKind::User, &name("DAVE"), false, now)
            .unwrap(),
        DropOutcome::Removed(dave)
    );
    assert!(fx.cat.user_direct_roles(dave).is_empty());
    fx.invariants();
}

#[test]
fn new_registrations_are_rate_limited_per_hour() {
    let mut fx = Fx::new();
    let t0 = fx.now;
    fx.cat.set_registration_rate(2);
    let at = |s: i64| Timestamp(t0.0 + s * Timestamp::MICROS_PER_SECOND);
    assert!(matches!(
        fx.cat
            .resolve_login(&ext("a"), None, RegistrationId(1), at(0)),
        LoginOutcome::Registration(_)
    ));
    assert!(matches!(
        fx.cat
            .resolve_login(&ext("b"), None, RegistrationId(2), at(10)),
        LoginOutcome::Registration(_)
    ));
    // 直近1時間に2件: 3人目は受け付けない。既存の登録待ちと既存のユーザーのログインは続けられる。
    assert_eq!(
        fx.cat
            .resolve_login(&ext("c"), None, RegistrationId(3), at(20)),
        LoginOutcome::Rejected(LoginRejection::RegistrationRateLimited)
    );
    assert_eq!(
        fx.cat
            .resolve_login(&ext("a"), None, RegistrationId(4), at(30)),
        LoginOutcome::Registration(RegistrationId(1))
    );
    assert!(matches!(
        fx.cat
            .resolve_login(&ext("admin"), None, RegistrationId(5), at(30)),
        LoginOutcome::User(_)
    ));
    // 1件目から1時間が過ぎると、次の1件を受け付ける（承認しても頻度の枠は戻らない）。
    assert_eq!(
        fx.cat
            .resolve_login(&ext("c"), None, RegistrationId(6), at(3599)),
        LoginOutcome::Rejected(LoginRejection::RegistrationRateLimited)
    );
    assert_eq!(
        fx.cat
            .resolve_login(&ext("c"), None, RegistrationId(7), at(3600)),
        LoginOutcome::Registration(RegistrationId(7))
    );
}
