//! 正本と写し（段階0の計画07）。正本で状態を変えた記録だけを、写しが同じ順に適用すると、同じ束縛になる。
//! 写しは追いつくまで古い権限で束縛してしまうので、ウェアハウスのDOは文ごとに版を照合する（apps/edge）。

use serde_json::{Value as Json, json};
use shirokuma_adapters_cloudflare::account::{Account, Entry, LOG_FORMAT, U128};

struct Primary {
    account: Account,
    log: Vec<Entry>,
    n: u128,
}

impl Primary {
    fn new() -> Primary {
        let mut p = Primary {
            account: Account::new(),
            log: Vec::new(),
            n: 1,
        };
        p.apply(Entry::Bootstrap {
            account: "ACME".into(),
            admin_user: "ADMIN".into(),
            issuer: "test".into(),
            seed: U128(0xabc << 64),
            now: 1,
            setup_credential: false,
            format: LOG_FORMAT,
            admin_subject: None,
        })
        .unwrap();
        p
    }

    fn next(&mut self) -> U128 {
        self.n += 1;
        U128((self.n << 96) | self.n)
    }

    fn apply(&mut self, entry: Entry) -> Result<Json, String> {
        let a = self
            .account
            .apply(&entry)
            .map_err(|e| e.code.as_str().to_string())?;
        // 状態を変えたエラーの応答（失敗を記録した操作など）も、記録に残す。
        if a.changed {
            self.log.push(entry);
        }
        if let Some(err) = a.reply.get("error") {
            return Err(err["code"].as_str().unwrap().to_string());
        }
        Ok(a.reply)
    }

    fn open(&mut self, key: &str, user: &str) {
        self.apply(Entry::OpenSession {
            key: key.into(),
            user: user.into(),
        })
        .unwrap();
    }

    fn create_user(&mut self, name: &str) {
        let seed = self.next();
        self.apply(Entry::DevCreateUser {
            session: "admin".into(),
            name: name.into(),
            issuer: "test".into(),
            subject: name.to_lowercase(),
            default_role: None,
            no_secondary_roles: true,
            seed,
            now: 5,
        })
        .unwrap();
    }

    fn sql(&mut self, session: &str, sql: &str) -> Result<Json, String> {
        let (operation, seed) = (self.next(), self.next());
        let reply = self.apply(Entry::Execute {
            ddl_v2: true,
            session: session.into(),
            sql: sql.into(),
            operation,
            seed,
            now: 10,
            client_operation: false,
        })?;
        if reply["kind"] == "create_table" {
            return self.apply(Entry::PublishTable {
                session: session.into(),
                operation,
                now: 11,
                schema_id: Some(0),
            });
        }
        Ok(reply)
    }

    fn all(&mut self, session: &str, sql: &str) {
        for s in sql.split(';').map(str::trim).filter(|s| !s.is_empty()) {
            self.sql(session, s).unwrap_or_else(|e| panic!("{s}: {e}"));
        }
    }
}

fn replay(log: &[Entry]) -> Account {
    let mut a = Account::new();
    for e in log {
        let applied = a.apply(e).unwrap();
        assert!(
            applied.changed,
            "a logged entry must change the replica: {e:?}"
        );
    }
    a
}

fn bind(a: &Account, session: &str, sql: &str) -> Result<Json, String> {
    a.bind(session, sql, U128(7), None)
        .map(|b| b["request"].clone())
        .map_err(|e| e.code.as_str().to_string())
}

fn setup() -> Primary {
    let mut p = Primary::new();
    p.open("admin", "ADMIN");
    p.create_user("ALICE");
    p.all(
        "admin",
        "USE ROLE ACCOUNTADMIN;
         CREATE WAREHOUSE wh;
         CREATE WAREHOUSE wh2;
         CREATE DATABASE sales;
         CREATE SCHEMA raw;
         CREATE TABLE orders (id NUMBER, region VARCHAR, email VARCHAR);
         CREATE TABLE regions (region VARCHAR, role_name VARCHAR);
         CREATE ROLE analyst;
         GRANT ROLE analyst TO USER alice;
         GRANT USAGE ON WAREHOUSE wh TO ROLE analyst;
         GRANT USAGE ON WAREHOUSE wh2 TO ROLE analyst;
         GRANT USAGE ON DATABASE sales TO ROLE analyst;
         GRANT USAGE ON SCHEMA sales.raw TO ROLE analyst;
         GRANT SELECT ON TABLE sales.raw.orders TO ROLE analyst",
    );
    p.open("analyst", "ALICE");
    p.all(
        "analyst",
        "USE ROLE analyst; USE WAREHOUSE wh; USE SCHEMA sales.raw",
    );
    p
}

#[test]
fn replica_binds_the_same_request_as_the_primary() {
    let p = setup();
    let r = replay(&p.log);
    assert_eq!(r.version(), p.account.version());
    let sql = "SELECT id, region FROM orders";
    assert_eq!(
        bind(&r, "analyst", sql).unwrap(),
        bind(&p.account, "analyst", sql).unwrap()
    );
    // 制御プレーンの文で読むだけのもの（SHOW）は記録しない。
    let mut p = p;
    let before = p.log.len();
    p.sql("admin", "SHOW TABLES IN SCHEMA sales.raw").unwrap();
    assert_eq!(p.log.len(), before);
}

#[test]
fn fixed_role_read_only_session_is_enforced_and_replicated() {
    let mut p = setup();
    let seed = p.next();
    p.apply(Entry::OpenSessionFor {
        key: "pat:1".into(),
        issuer: "test".into(),
        subject: "alice".into(),
        display_name: None,
        seed,
        now: 20,
        fixed_role: Some("analyst".into()),
        read_only: true,
        warehouse_id: None,
        database_id: None,
        schema_id: None,
    })
    .unwrap();
    p.sql("pat:1", "USE WAREHOUSE wh").unwrap();
    p.sql("pat:1", "USE SCHEMA sales.raw").unwrap();
    let mut r = replay(&p.log);
    assert!(bind(&r, "pat:1", "SELECT id FROM orders").is_ok());
    assert_eq!(
        p.sql("pat:1", "USE ROLE ACCOUNTADMIN").unwrap_err(),
        "INSUFFICIENT_PRIVILEGES"
    );
    assert_eq!(
        p.sql("pat:1", "USE SECONDARY ROLES ALL").unwrap_err(),
        "INSUFFICIENT_PRIVILEGES"
    );
    assert_eq!(
        p.sql("pat:1", "CREATE ROLE forbidden").unwrap_err(),
        "INSUFFICIENT_PRIVILEGES"
    );
    // 固定ロールは利用者に無いロールを指定できない。
    let seed = p.next();
    assert_eq!(
        p.apply(Entry::OpenSessionFor {
            key: "pat:2".into(),
            issuer: "test".into(),
            subject: "alice".into(),
            display_name: None,
            seed,
            now: 21,
            fixed_role: Some("ACCOUNTADMIN".into()),
            read_only: true,
            warehouse_id: None,
            database_id: None,
            schema_id: None,
        })
        .unwrap_err(),
        "OBJECT_NOT_FOUND"
    );
    let info = serde_json::json!({"op": "session_valid", "session": "pat:1"});
    assert_eq!(
        shirokuma_adapters_cloudflare::call(&mut r, info.to_string().as_bytes(),)["ok"]["valid"],
        true
    );
}

#[test]
fn revoke_is_seen_by_the_replica_only_after_it_catches_up() {
    let mut p = setup();
    let mut r = replay(&p.log);
    let sql = "SELECT id FROM orders";
    assert!(bind(&r, "analyst", sql).is_ok());
    let from = p.log.len();
    p.sql(
        "admin",
        "REVOKE SELECT ON TABLE sales.raw.orders FROM ROLE analyst",
    )
    .unwrap();
    // 追いつく前の写しは古い権限のまま（だから最終的な許可に使う前に版を照合する）。
    assert!(bind(&r, "analyst", sql).is_ok());
    for e in &p.log[from..] {
        r.apply(e).unwrap();
    }
    assert_eq!(r.version(), p.account.version());
    assert_eq!(
        bind(&r, "analyst", sql).unwrap_err(),
        bind(&p.account, "analyst", sql).unwrap_err()
    );
}

#[test]
fn existing_session_loses_a_revoked_primary_role() {
    let mut p = setup();
    p.sql("admin", "REVOKE ROLE analyst FROM USER alice")
        .unwrap();
    let r = replay(&p.log);
    // 主ロールが取り消されたセッションの文は OBJECT_NOT_FOUND（仕様書 §4.4「取り消されたロール」）。
    assert_eq!(
        bind(&r, "analyst", "SELECT id FROM orders").unwrap_err(),
        "OBJECT_NOT_FOUND"
    );
}

#[test]
fn policy_changes_and_mapping_tables_are_bound_from_one_version() {
    let mut p = setup();
    p.all(
        "admin",
        "USE SCHEMA sales.raw;
         CREATE ROW ACCESS POLICY by_region AS (r VARCHAR) RETURNS BOOLEAN ->
           EXISTS (SELECT 1 FROM sales.raw.regions m WHERE m.region = r AND m.role_name = CURRENT_ROLE());
         ALTER TABLE orders ADD ROW ACCESS POLICY by_region ON (region)",
    );
    let r = replay(&p.log);
    let req = bind(&r, "analyst", "SELECT id FROM orders").unwrap();
    let pol = &req["bindings"][0]["policies"];
    assert_eq!(pol["mapping"][0]["name"], "SALES.RAW.REGIONS");
    assert!(
        pol["row_access"]["body"]
            .as_str()
            .unwrap()
            .contains("REGIONS")
    );
    // マスキングポリシーを足すと、次の束縛から入る。
    p.all(
        "admin",
        "CREATE MASKING POLICY hide AS (v VARCHAR) RETURNS VARCHAR -> '***';
         ALTER TABLE orders MODIFY COLUMN email SET MASKING POLICY hide",
    );
    let r = replay(&p.log);
    let req = bind(&r, "analyst", "SELECT email FROM orders").unwrap();
    assert_eq!(
        req["bindings"][0]["policies"]["masks"][0]["policy"],
        json!("SALES.RAW.HIDE")
    );
}

#[test]
fn table_creation_is_logged_as_intent_then_publication() {
    let mut p = setup();
    let from = p.log.len();
    let (operation, seed) = (p.next(), p.next());
    let reply = p
        .apply(Entry::Execute {
            ddl_v2: true,
            session: "admin".into(),
            sql: "CREATE TABLE sales.raw.later (x INT)".into(),
            operation,
            seed,
            now: 20,
            client_operation: false,
        })
        .unwrap();
    assert_eq!(reply["kind"], "create_table");
    // 公開前の写しでは、名前が見えない。
    let r = replay(&p.log);
    assert_eq!(
        bind(&r, "admin", "SELECT x FROM sales.raw.later").unwrap_err(),
        "OBJECT_NOT_FOUND"
    );
    p.apply(Entry::PublishTable {
        session: "admin".into(),
        operation,
        now: 21,
        schema_id: Some(0),
    })
    .unwrap();
    assert_eq!(p.log.len(), from + 2);
    let r = replay(&p.log);
    assert!(bind(&r, "admin", "SELECT x FROM sales.raw.later").is_ok());
}

#[test]
fn failed_user_creation_leaves_no_registration_behind() {
    let mut p = setup();
    let before = p.account.version();
    // 名前が既にある利用者は作れない。登録待ちも残さない（記録されない状態を作らない）。
    let seed = p.next();
    let err = p
        .apply(Entry::DevCreateUser {
            session: "admin".into(),
            name: "ALICE".into(),
            issuer: "test".into(),
            subject: "someone-else".into(),
            default_role: None,
            no_secondary_roles: true,
            seed,
            now: 6,
        })
        .unwrap_err();
    assert_eq!(err, "OBJECT_ALREADY_EXISTS");
    assert_eq!(p.account.version(), before);
    assert_eq!(p.account.pending_registrations("admin", 6).unwrap(), 0);
    // 同じ外部IDで、別の名前なら作れる（前の失敗が登録待ちを残していない）。
    let seed = p.next();
    p.apply(Entry::DevCreateUser {
        session: "admin".into(),
        name: "CAROL".into(),
        issuer: "test".into(),
        subject: "someone-else".into(),
        default_role: None,
        no_secondary_roles: true,
        seed,
        now: 7,
    })
    .unwrap();
    let r = replay(&p.log);
    assert_eq!(r.version(), p.account.version());
    assert_eq!(p.account.pending_registrations("admin", 8).unwrap(), 0);
    assert_eq!(r.pending_registrations("admin", 8).unwrap(), 0);
}

fn setup_mode() -> Primary {
    let mut p = Primary {
        account: Account::new(),
        log: Vec::new(),
        n: 1,
    };
    p.apply(Entry::Bootstrap {
        account: "ACME".into(),
        admin_user: "ADMIN".into(),
        issuer: "auth".into(),
        seed: U128(0xdef << 64),
        now: 1,
        setup_credential: true,
        format: LOG_FORMAT,
        admin_subject: None,
    })
    .unwrap();
    p
}

fn login(p: &mut Primary, key: &str, subject: &str) -> Result<Json, String> {
    let seed = p.next();
    p.apply(Entry::OpenSessionFor {
        key: key.into(),
        issuer: "auth".into(),
        subject: subject.into(),
        display_name: Some(subject.into()),
        seed,
        now: 100,
        fixed_role: None,
        read_only: false,
        warehouse_id: None,
        database_id: None,
        schema_id: None,
    })
}

#[test]
fn setup_credential_makes_the_first_admin_and_logins_map_external_ids() {
    let mut p = setup_mode();
    // 管理者がいない間は、ログインを受け付けない（先着を管理者にしない）。
    assert_eq!(login(&mut p, "k0", "u-admin").unwrap()["kind"], "rejected");
    let seed = p.next();
    p.apply(Entry::CompleteSetup {
        name: "ADMIN".into(),
        issuer: "auth".into(),
        subject: "u-admin".into(),
        seed,
        now: 2,
        credential: None,
    })
    .unwrap();
    // 2回目のセットアップはできない。
    let seed = p.next();
    assert_eq!(
        p.apply(Entry::CompleteSetup {
            name: "OTHER".into(),
            issuer: "auth".into(),
            subject: "u-other".into(),
            seed,
            now: 3,
            credential: None,
        })
        .unwrap_err(),
        "INVALID_STATE"
    );
    let r = login(&mut p, "k1", "u-admin").unwrap();
    assert_eq!(r["kind"], "session");
    assert_eq!(r["session"]["user"], "ADMIN");
    // 知らない外部IDは登録待ち（権限なし）。同じ人の2回目は同じ登録待ちで、記録は増えない。
    let r = login(&mut p, "k2", "u-stranger").unwrap();
    assert_eq!(r["kind"], "registration");
    let before = p.log.len();
    let again = login(&mut p, "k3", "u-stranger").unwrap();
    assert_eq!(again["registration"], r["registration"]);
    assert_eq!(p.log.len(), before);
    assert_eq!(p.account.pending_registrations("k1", 101).unwrap(), 1);
    // 写しも同じ状態になる。
    let replica = replay(&p.log);
    assert_eq!(replica.version(), p.account.version());
    assert_eq!(
        replica.session_info("k1").unwrap(),
        p.account.session_info("k1").unwrap()
    );
}

fn complete(p: &mut Primary, name: &str, subject: &str, credential: &str) -> Result<Json, String> {
    let seed = p.next();
    p.apply(Entry::CompleteSetup {
        name: name.into(),
        issuer: "auth".into(),
        subject: subject.into(),
        seed,
        now: 5,
        credential: Some(credential.into()),
    })
}

#[test]
fn a_setup_credential_works_once_and_a_new_one_recovers_an_admin() {
    let mut p = setup_mode();
    let r = complete(&mut p, "ADMIN", "u-admin", "c1").unwrap();
    assert_eq!(r["recovered"], false);
    // 同じ資格情報は、セットアップの後にもう一度使えない（復旧にも使えない）。
    assert_eq!(
        complete(&mut p, "OTHER", "u-other", "c1").unwrap_err(),
        "INVALID_STATE"
    );
    // デプロイの所有者が新しい資格情報を与えると、管理者の復旧になる。
    let r = complete(&mut p, "RESCUE", "u-rescue", "c2").unwrap();
    assert_eq!(r["recovered"], true);
    assert_eq!(
        login(&mut p, "k1", "u-rescue").unwrap()["session"]["role"],
        "ACCOUNTADMIN"
    );
    assert_eq!(
        complete(&mut p, "THIRD", "u-third", "c2").unwrap_err(),
        "INVALID_STATE"
    );
    // 失敗した復旧（外部IDが別の名前の利用者に結び付いている）は、資格情報を使わない。
    assert_eq!(
        complete(&mut p, "NOT_ADMIN", "u-admin", "c3").unwrap_err(),
        "OBJECT_ALREADY_EXISTS"
    );
    assert_eq!(
        complete(&mut p, "THIRD", "u-third", "c3").unwrap()["recovered"],
        true
    );
    // 写しも同じ状態になる（使った資格情報も記録から作り直す）。
    let mut replica = replay(&p.log);
    assert_eq!(replica.version(), p.account.version());
    let seed = p.next();
    let again = Entry::CompleteSetup {
        name: "FOURTH".into(),
        issuer: "auth".into(),
        subject: "u-fourth".into(),
        seed,
        now: 6,
        credential: Some("c3".into()),
    };
    assert_eq!(
        replica.apply(&again).unwrap_err().code.as_str(),
        "INVALID_STATE"
    );
}

#[test]
fn the_first_admin_can_be_a_configured_external_id() {
    let mut p = Primary {
        account: Account::new(),
        log: Vec::new(),
        n: 1,
    };
    p.apply(Entry::Bootstrap {
        account: "ACME".into(),
        admin_user: "OWNER".into(),
        issuer: "auth".into(),
        seed: U128(0x123 << 64),
        now: 1,
        setup_credential: false,
        format: LOG_FORMAT,
        admin_subject: Some("u-owner".into()),
    })
    .unwrap();
    // 設定した外部IDの人だけが管理者。ほかの人は（先に来ても）登録待ち。
    assert_eq!(
        login(&mut p, "k0", "u-first-comer").unwrap()["kind"],
        "registration"
    );
    let r = login(&mut p, "k1", "u-owner").unwrap();
    assert_eq!(r["session"]["user"], "OWNER");
    assert_eq!(r["session"]["role"], "ACCOUNTADMIN");
    assert_eq!(
        login(&mut p, "k2", "OWNER").unwrap()["kind"],
        "registration"
    );
}

#[test]
fn token_scope_limits_warehouse_statements() {
    use shirokuma_contracts::capability::{Capabilities, Capability};
    let mut p = setup();
    p.all(
        "admin",
        "USE SCHEMA sales.raw; GRANT INSERT ON TABLE sales.raw.orders TO ROLE analyst",
    );
    let read: Capabilities = [Capability::Read].into_iter().collect();
    let ok = p
        .account
        .bind("analyst", "SELECT id FROM orders", U128(1), Some(read));
    assert!(ok.is_ok());
    let err = p
        .account
        .bind(
            "analyst",
            "INSERT INTO orders (id) VALUES (1)",
            U128(1),
            Some(read),
        )
        .unwrap_err();
    assert_eq!(err.code.as_str(), "INSUFFICIENT_PRIVILEGES");
}

#[test]
fn reused_sessions_are_checked_against_the_current_external_id() {
    let mut p = setup_mode();
    let seed = p.next();
    p.apply(Entry::CompleteSetup {
        name: "ADMIN".into(),
        issuer: "auth".into(),
        subject: "u-admin".into(),
        seed,
        now: 2,
        credential: None,
    })
    .unwrap();
    assert_eq!(login(&mut p, "k1", "u-admin").unwrap()["kind"], "session");
    assert!(p.account.session_owner("k1", "auth", "u-admin").unwrap());
    // 別の外部IDの人が同じ鍵を使おうとしても、持ち主ではない。
    assert!(!p.account.session_owner("k1", "auth", "u-other").unwrap());
    assert!(!p.account.session_owner("nope", "auth", "u-admin").unwrap());
    // 開き直すと、古いセッションは置き換わる（u-other は利用者でないので登録待ちになり、鍵のセッションは消える）。
    let r = login(&mut p, "k1", "u-other").unwrap();
    assert_eq!(r["kind"], "registration");
    assert!(p.account.session_info("k1").is_err());
    let replica = replay(&p.log);
    assert!(replica.session_info("k1").is_err());
}

/// 記録の形式の違いだけを持つアカウント（`now` はエッジの時計のミリ秒）。
fn account_with_format(format: u32) -> Primary {
    let mut p = Primary {
        account: Account::new(),
        log: Vec::new(),
        n: 1,
    };
    p.apply(Entry::Bootstrap {
        account: "ACME".into(),
        admin_user: "ADMIN".into(),
        issuer: "test".into(),
        seed: U128(0x123 << 64),
        now: 1_800_000_000_000,
        setup_credential: false,
        format,
        admin_subject: None,
    })
    .unwrap();
    p
}

fn sign_in(p: &mut Primary, subject: &str, now_ms: i64) -> Json {
    let seed = p.next();
    p.apply(Entry::OpenSessionFor {
        key: format!("k-{subject}"),
        issuer: "test".into(),
        subject: subject.into(),
        display_name: None,
        seed,
        now: now_ms,
        fixed_role: None,
        read_only: false,
        warehouse_id: None,
        database_id: None,
        schema_id: None,
    })
    .unwrap()
}

#[test]
fn bootstrap_entries_without_a_format_are_the_legacy_format() {
    let e: Entry = serde_json::from_value(json!({
        "type": "bootstrap", "account": "ACME", "admin_user": "ADMIN", "issuer": "test",
        "seed": "00000000000000000000000000000001", "now": 1
    }))
    .unwrap();
    assert!(matches!(e, Entry::Bootstrap { format: 0, .. }));
}

#[test]
fn new_accounts_limit_registrations_per_hour_in_real_time() {
    let mut p = account_with_format(LOG_FORMAT);
    let t0 = 1_800_000_000_000_i64;
    for i in 0..30 {
        assert_eq!(
            sign_in(&mut p, &format!("s{i}"), t0 + i)["kind"],
            "registration"
        );
    }
    let r = sign_in(&mut p, "late", t0 + 60_000);
    assert_eq!(r["kind"], "rejected");
    assert_eq!(r["reason"], "RegistrationRateLimited");
    // ミリ秒の時計で、1時間後には次の1件を受け付ける。
    assert_eq!(
        sign_in(&mut p, "late", t0 + 3_600_000)["kind"],
        "registration"
    );
    // 記録を適用し直すと、同じ状態になる。
    assert_eq!(replay(&p.log).version(), p.account.version());
}

#[test]
fn legacy_accounts_replay_registrations_accepted_before_the_rate_limit() {
    // 形式0（1A-01の前）のアカウントには頻度の上限がない。記録を適用し直しても、受け付けた記録を拒否しない。
    let mut p = account_with_format(0);
    for i in 0..40 {
        assert_eq!(
            sign_in(&mut p, &format!("s{i}"), 1_800_000_000_000 + i)["kind"],
            "registration"
        );
    }
    assert_eq!(replay(&p.log).version(), p.account.version());
}

/// UUIDv7 の操作ID（`ms` はUNIXエポックからのミリ秒）。
fn op_id(ms: u128, n: u128) -> U128 {
    U128((ms << 80) | (7 << 76) | (0b10 << 62) | n)
}

/// 操作IDを付けて文を送る（`now` はミリ秒）。
fn sql_op(
    p: &mut Primary,
    session: &str,
    sql: &str,
    op: U128,
    client: bool,
    now: i64,
) -> Result<Json, String> {
    let seed = p.next();
    p.apply(Entry::Execute {
        ddl_v2: true,
        session: session.into(),
        sql: sql.into(),
        operation: op,
        seed,
        now,
        client_operation: client,
    })
}

fn rows(reply: &Json) -> Vec<Vec<Json>> {
    reply["rows"]["rows"]
        .as_array()
        .map(|r| {
            r.iter()
                .map(|row| row.as_array().unwrap().clone())
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn replaying_a_table_retention_change_preserves_later_inheritance() {
    let mut p = setup();
    p.all(
        "admin",
        "ALTER SCHEMA sales.raw SET DATA_RETENTION_TIME_IN_DAYS = 7",
    );
    let now = 1_800_000_000_000_i64;
    let id = op_id(now as u128, 1);
    let set = "ALTER TABLE sales.raw.orders SET DATA_RETENTION_TIME_IN_DAYS = 0";
    let unset = "ALTER TABLE sales.raw.orders UNSET DATA_RETENTION_TIME_IN_DAYS";
    let show = "SHOW PARAMETERS LIKE 'DATA_RETENTION_TIME_IN_DAYS' IN TABLE sales.raw.orders";
    let first = sql_op(&mut p, "admin", set, id, true, now).unwrap();
    p.account = replay(&p.log);
    let explicit = rows(&p.sql("admin", show).unwrap());
    assert_eq!(explicit[0][1], "0");
    assert_eq!(explicit[0][3], "TABLE");

    sql_op(&mut p, "admin", unset, op_id(now as u128, 2), true, now + 1).unwrap();
    p.account = replay(&p.log);
    let before = p.log.len();
    assert_eq!(
        sql_op(&mut p, "admin", set, id, true, now + 2).unwrap(),
        first
    );
    assert_eq!(p.log.len(), before);
    let inherited = rows(&p.sql("admin", show).unwrap());
    assert_eq!(inherited[0][1], "7");
    assert_eq!(inherited[0][3], "SCHEMA");
}

#[test]
fn control_writes_are_operations_and_resends_return_the_first_result() {
    let mut p = setup();
    let now = 1_800_000_000_000_i64;
    let ms = now as u128;
    // エッジが作った操作ID: 記録し、応答に操作IDを返す。
    let r = sql_op(&mut p, "admin", "CREATE ROLE r1", op_id(ms, 1), false, now).unwrap();
    assert_eq!(r["operation"].as_str().unwrap().len(), 36);
    // クライアントの操作ID: 再送は文を実行し直さずに、最初の結果を返す（記録は増えない）。
    let first = sql_op(&mut p, "admin", "CREATE ROLE r2", op_id(ms, 2), true, now).unwrap();
    let before = p.log.len();
    let again = sql_op(
        &mut p,
        "admin",
        "CREATE ROLE r2",
        op_id(ms, 2),
        true,
        now + 5,
    )
    .unwrap();
    assert_eq!(again, first);
    assert_eq!(p.log.len(), before);
    // 同じ操作IDで違う文は OPERATION_ID_CONFLICT。
    assert_eq!(
        sql_op(&mut p, "admin", "CREATE ROLE r3", op_id(ms, 2), true, now).unwrap_err(),
        "OPERATION_ID_CONFLICT"
    );
    // 失敗も記録し（不成立）、再送には同じエラーを返す。
    let err = sql_op(&mut p, "admin", "CREATE ROLE r2", op_id(ms, 3), true, now).unwrap_err();
    assert_eq!(err, "OBJECT_ALREADY_EXISTS");
    let before = p.log.len();
    assert_eq!(
        sql_op(&mut p, "admin", "CREATE ROLE r2", op_id(ms, 3), true, now).unwrap_err(),
        "OBJECT_ALREADY_EXISTS"
    );
    assert_eq!(p.log.len(), before);
    // 文そのものがセッションの文脈を変えても（CREATE DATABASE・CREATE SCHEMA は作ったものを選び、現在の
    // データベースの DROP は選択を外す）、同じセッションからの再送は最初の結果を返す。
    for (n, text) in [
        (20, "CREATE DATABASE opdb"),
        (21, "CREATE SCHEMA ops"),
        (22, "DROP DATABASE opdb"),
    ] {
        let first = sql_op(&mut p, "admin", text, op_id(ms, n), true, now).unwrap();
        let before = p.log.len();
        assert_eq!(
            sql_op(&mut p, "admin", text, op_id(ms, n), true, now + 5).unwrap(),
            first,
            "{text}"
        );
        assert_eq!(p.log.len(), before, "{text}");
    }
    // クライアントの操作IDの誤り: UUIDv7でない、古すぎる、未来すぎる。ウェアハウスの文とCREATE TABLEは1A-04。
    assert_eq!(
        sql_op(&mut p, "admin", "CREATE ROLE r4", U128(5), true, now).unwrap_err(),
        "INVALID_PARAMETER_VALUE"
    );
    assert_eq!(
        sql_op(
            &mut p,
            "admin",
            "CREATE ROLE r4",
            op_id(ms - 31 * 86_400_000, 4),
            true,
            now
        )
        .unwrap_err(),
        "OPERATION_ID_EXPIRED"
    );
    assert_eq!(
        sql_op(
            &mut p,
            "admin",
            "CREATE ROLE r4",
            op_id(ms + 10 * 60_000, 4),
            true,
            now
        )
        .unwrap_err(),
        "OPERATION_ID_CLOCK_SKEW"
    );
    assert_eq!(
        sql_op(
            &mut p,
            "analyst",
            "SELECT id FROM orders",
            op_id(ms, 5),
            true,
            now
        )
        .unwrap_err(),
        "FEATURE_NOT_SUPPORTED"
    );
    assert_eq!(
        sql_op(
            &mut p,
            "admin",
            "CREATE TABLE sales.raw.t9 (x INT)",
            op_id(ms, 6),
            true,
            now
        )
        .unwrap_err(),
        "FEATURE_NOT_SUPPORTED"
    );

    // SHOW OPERATIONS: 本人の操作だけ。ACCOUNTADMIN（MONITOR EXECUTION）はほかの人の操作も見える。
    let show = sql_op(&mut p, "admin", "SHOW OPERATIONS", op_id(ms, 7), false, now).unwrap();
    let mine = rows(&show);
    let kinds: Vec<&str> = mine.iter().map(|r| r[1].as_str().unwrap()).collect();
    assert_eq!(
        kinds,
        [
            "CREATE ROLE",
            "CREATE ROLE",
            "CREATE ROLE",
            "CREATE DATABASE",
            "CREATE SCHEMA",
            "DROP DATABASE"
        ]
    );
    let states: Vec<&str> = mine.iter().map(|r| r[2].as_str().unwrap()).collect();
    assert_eq!(
        states,
        [
            "COMMITTED",
            "COMMITTED",
            "FAILED",
            "COMMITTED",
            "COMMITTED",
            "COMMITTED"
        ]
    );
    let next: Vec<&str> = mine.iter().map(|r| r[5].as_str().unwrap()).collect();
    assert_eq!(
        next,
        ["NONE", "NONE", "RETRY_WITH_NEW_ID", "NONE", "NONE", "NONE"]
    );
    // ALICE は自分の操作がなく、ADMIN の操作をIDで指定しても見えない（ない操作と同じエラー）。
    let alice = sql_op(
        &mut p,
        "analyst",
        "SHOW OPERATIONS",
        op_id(ms, 8),
        false,
        now,
    )
    .unwrap();
    assert!(rows(&alice).is_empty());
    let id = mine[1][0].as_str().unwrap().to_string();
    assert_eq!(
        sql_op(
            &mut p,
            "analyst",
            &format!("SHOW OPERATIONS ID = '{id}'"),
            op_id(ms, 9),
            false,
            now
        )
        .unwrap_err(),
        "OBJECT_NOT_FOUND"
    );
    let by_id = sql_op(
        &mut p,
        "admin",
        &format!("SHOW OPERATIONS ID = '{id}'"),
        op_id(ms, 10),
        false,
        now,
    )
    .unwrap();
    assert_eq!(rows(&by_id).len(), 1);
    let none = sql_op(
        &mut p,
        "admin",
        "SHOW OPERATIONS LIKE 'GRANT%'",
        op_id(ms, 11),
        false,
        now,
    )
    .unwrap();
    assert!(rows(&none).is_empty());
    // 一覧の表示期間（7日）を過ぎた操作は一覧に出ないが、IDでは最終的な状態を取得できる。
    let later = now + 8 * 86_400_000;
    let list = sql_op(
        &mut p,
        "admin",
        "SHOW OPERATIONS",
        op_id(ms, 12),
        false,
        later,
    )
    .unwrap();
    assert!(rows(&list).is_empty());
    let by_id = sql_op(
        &mut p,
        "admin",
        &format!("SHOW OPERATIONS ID = '{id}'"),
        op_id(ms, 13),
        false,
        later,
    )
    .unwrap();
    assert_eq!(rows(&by_id)[0][2], "COMMITTED");

    // 写しも同じ台帳を作る（再送が同じ結果になる）。
    let mut replica = replay(&p.log);
    assert_eq!(replica.version(), p.account.version());
    let seed = p.next();
    let resend = replica
        .apply(&Entry::Execute {
            ddl_v2: true,
            session: "admin".into(),
            sql: "CREATE ROLE r2".into(),
            operation: op_id(ms, 2),
            seed,
            now,
            client_operation: true,
        })
        .unwrap();
    assert!(!resend.changed);
    assert_eq!(resend.reply, first);
}

#[test]
fn changing_a_users_external_id_ends_their_sessions() {
    let mut p = setup();
    // 外部IDを変えない ALTER USER では、セッションは続く。
    p.sql("admin", "ALTER USER alice SET DEFAULT_ROLE = analyst")
        .unwrap();
    p.sql("analyst", "SHOW TABLES IN SCHEMA sales.raw").unwrap();
    // 外部IDを付け替えると、その利用者のセッションを終える（前の外部IDの人が使い続けないため）。
    // 文を実行した管理者のセッションは続く。
    p.sql(
        "admin",
        "ALTER USER alice SET EXTERNAL_ID = (ISSUER = 'https://idp.example.test', SUBJECT = 'alice-2')",
    )
    .unwrap();
    assert_eq!(
        p.sql("analyst", "SHOW TABLES IN SCHEMA sales.raw")
            .unwrap_err(),
        "OBJECT_NOT_FOUND"
    );
    p.sql("admin", "SHOW TABLES IN SCHEMA sales.raw").unwrap();
    // レプリカも同じ状態になる。
    assert_eq!(replay(&p.log).version(), p.account.version());
}

#[test]
fn reassigning_your_own_external_id_keeps_your_session_and_abandons_ended_creates() {
    let mut p = setup();
    p.sql("admin", "GRANT ROLE ACCOUNTADMIN TO USER alice")
        .unwrap();
    // ADMIN の別のセッションで、テーブルの作成を始める（公開の前）。
    p.open("admin2", "ADMIN");
    p.sql("admin2", "USE ROLE ACCOUNTADMIN").unwrap();
    let (operation, seed) = (p.next(), p.next());
    let reply = p
        .apply(Entry::Execute {
            ddl_v2: true,
            session: "admin2".into(),
            sql: "CREATE TABLE sales.raw.later2 (x INT)".into(),
            operation,
            seed,
            now: 20,
            client_operation: false,
        })
        .unwrap();
    assert_eq!(reply["kind"], "create_table");
    // 管理者がほかにいれば、自分の外部IDも付け替えられる。文を実行したセッションは続き、ほかのセッションは終わる。
    p.sql(
        "admin",
        "ALTER USER admin SET EXTERNAL_ID = (ISSUER = 'https://idp.example.test', SUBJECT = 'admin-2')",
    )
    .unwrap();
    p.sql("admin", "SHOW TABLES IN SCHEMA sales.raw").unwrap();
    // 終わったセッションの作成は、公開せずに放棄する（作りかけのテーブルを残さない）。
    assert_eq!(
        p.apply(Entry::PublishTable {
            session: "admin2".into(),
            operation,
            now: 21,
            schema_id: Some(0),
        })
        .unwrap_err(),
        "OBJECT_NOT_FOUND"
    );
    assert_eq!(
        bind(&p.account, "admin", "SELECT x FROM sales.raw.later2").unwrap_err(),
        "OBJECT_NOT_FOUND"
    );
    p.sql("admin", "CREATE TABLE sales.raw.later2 (x INT)")
        .unwrap();
    assert_eq!(replay(&p.log).version(), p.account.version());
}

/// ウェアハウスの実体の出来事（計画1A-03のステップ1）。状態が変わったときだけ記録し、写しも同じ状態になる。
/// 名前（正規化済み）のウェアハウスのオブジェクトID（ウェアハウスのDOを引く）。
fn wid(account: &Account, name: &str) -> String {
    account
        .warehouse_ids(&[name.to_string()])
        .unwrap()
        .remove(0)
}

#[test]
fn warehouse_events_are_logged_only_when_the_state_changes() {
    let mut p = setup();
    let wh = wid(&p.account, "WH");
    let info = p.account.warehouse_info(&wh).unwrap();
    assert_eq!(info["state"], "RESUMING");
    let id = U128(u128::from_str_radix(info["id"].as_str().unwrap(), 16).unwrap());
    let event = |event: &str| Entry::WarehouseEvent {
        warehouse: id,
        event: event.into(),
        now: 20,
        gate: Some("WH".into()),
    };
    let before = p.log.len();
    assert_eq!(
        p.apply(event("ready")).unwrap()["warehouse"]["state"],
        "STARTED"
    );
    // もう一度届いても、記録しない。
    p.apply(event("ready")).unwrap();
    p.apply(event("query_arrived")).unwrap();
    assert_eq!(p.log.len(), before + 1);
    // 文の結果は、合わせるウェアハウスのDOを知らせる。RESUME だけは起動の失敗を文のエラーにする。
    let suspended = p.sql("admin", "ALTER WAREHOUSE wh SUSPEND").unwrap();
    assert_eq!(suspended["reconcile"], json!([wh]));
    assert_eq!(suspended.get("resume"), None);
    assert_eq!(
        p.account.warehouse_info(&wh).unwrap()["state"],
        "SUSPENDING"
    );
    p.apply(event("drained")).unwrap();
    let renamed = p.sql("admin", "ALTER WAREHOUSE wh RENAME TO wh9").unwrap();
    // 改名の後も同じDO（オブジェクトIDで引く）。
    assert_eq!(renamed["reconcile"], json!([wh]));
    assert_eq!(wid(&p.account, "WH9"), wh);
    assert_eq!(p.account.warehouse_info(&wh).unwrap()["name"], "WH9");
    p.sql("admin", "ALTER WAREHOUSE wh9 SET AUTO_RESUME = FALSE")
        .unwrap();
    assert_eq!(
        p.apply(event("query_arrived")).unwrap_err(),
        "WAREHOUSE_SUSPENDED"
    );
    let resumed = p.sql("admin", "ALTER WAREHOUSE wh9 RESUME").unwrap();
    assert_eq!(resumed["resume"], json!(true));
    p.apply(event("start_failed")).unwrap();
    assert_eq!(p.account.warehouse_info(&wh).unwrap()["state"], "SUSPENDED");
    assert_eq!(
        p.sql("admin", "SHOW WAREHOUSES").unwrap().get("reconcile"),
        None
    );
    // 記録を適用し直した写しも、同じ状態になる。
    let replica = replay(&p.log);
    assert_eq!(
        replica.warehouse_info(&wh).unwrap(),
        p.account.warehouse_info(&wh).unwrap()
    );
}

/// サイズの変更（計画1A-03のステップ3）。ウェアハウスのDOに新しいサイズを知らせ、起動の失敗を文のエラーにし、
/// 2つのインスタンスが同時に動いた時間を記録の時刻で数えて `SHOW WAREHOUSES` に出す。
#[test]
fn resize_reports_the_target_size_and_the_overlap() {
    let mut p = setup();
    let wh = wid(&p.account, "WH");
    let info = p.account.warehouse_info(&wh).unwrap();
    let id = U128(u128::from_str_radix(info["id"].as_str().unwrap(), 16).unwrap());
    let event = |event: &str, now: i64| Entry::WarehouseEvent {
        warehouse: id,
        event: event.into(),
        now,
        gate: Some("WH".into()),
    };
    p.apply(event("ready", 10)).unwrap();
    assert_eq!(info["target_size"], Json::Null);
    let resized = p
        .sql("admin", "ALTER WAREHOUSE wh SET WAREHOUSE_SIZE = SMALL")
        .unwrap();
    assert_eq!(resized["reconcile"], json!([wh]));
    assert_eq!(resized["resume"], json!(true));
    let info = p.account.warehouse_info(&wh).unwrap();
    assert_eq!(
        (&info["state"], &info["size"], &info["target_size"]),
        (&json!("RESIZING"), &json!("XSMALL"), &json!("SMALL"))
    );
    p.apply(event("resize_switched:SMALL", 1_000)).unwrap();
    p.apply(event("previous_stopped", 3_500)).unwrap();
    let show = |p: &mut Primary| {
        let r = p.sql("admin", "SHOW WAREHOUSES LIKE 'WH'").unwrap();
        let names: Vec<String> = r["rows"]["columns"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["name"].as_str().unwrap().to_string())
            .collect();
        let row = rows(&r).remove(0);
        let at = |n: &str| row[names.iter().position(|c| c == n).unwrap()].clone();
        (
            at("state"),
            at("size"),
            at("resize_overlap_since"),
            at("last_resize_overlap_ms"),
        )
    };
    assert_eq!(
        show(&mut p),
        (json!("STARTED"), json!("SMALL"), Json::Null, json!(2_500))
    );
    // 起動できなかったサイズの変更は元のサイズに戻す。
    p.sql("admin", "ALTER WAREHOUSE wh SET WAREHOUSE_SIZE = MEDIUM")
        .unwrap();
    p.apply(event("resize_failed", 4_000)).unwrap();
    let info = p.account.warehouse_info(&wh).unwrap();
    assert_eq!(
        (&info["state"], &info["size"], &info["target_size"]),
        (&json!("STARTED"), &json!("SMALL"), &Json::Null)
    );
    // 記録を適用し直した写しも、同じ時間を数える。
    let replica = replay(&p.log);
    assert_eq!(
        replica.warehouse_info(&wh).unwrap(),
        p.account.warehouse_info(&wh).unwrap()
    );
}

/// RESUME の結果は実体の起動で決まるので、クライアントの操作IDはまだ受け付けない（1A-04）。台帳にも成功を確定しない。
#[test]
fn resume_is_not_recorded_as_a_finished_operation() {
    let mut p = setup();
    let (operation, seed) = (p.next(), p.next());
    let err = p
        .apply(Entry::Execute {
            ddl_v2: true,
            session: "admin".into(),
            sql: "ALTER WAREHOUSE wh RESUME IF SUSPENDED".into(),
            operation,
            seed,
            now: 10,
            client_operation: true,
        })
        .unwrap_err();
    assert_eq!(err, "FEATURE_NOT_SUPPORTED");
    let resumed = p
        .sql("admin", "ALTER WAREHOUSE wh RESUME IF SUSPENDED")
        .unwrap();
    assert_eq!(resumed.get("operation"), None);
    assert_eq!(resumed["resume"], json!(true));
    // サイズの変更も、結果が実体の起動で決まるので同じ（計画1A-03のステップ3）。
    let (operation, seed) = (p.next(), p.next());
    let err = p
        .apply(Entry::Execute {
            ddl_v2: true,
            session: "admin".into(),
            sql: "ALTER WAREHOUSE wh SET WAREHOUSE_SIZE = SMALL".into(),
            operation,
            seed,
            now: 20,
            client_operation: true,
        })
        .unwrap_err();
    assert_eq!(err, "FEATURE_NOT_SUPPORTED");
    let resized = p
        .sql("admin", "ALTER WAREHOUSE wh SET WAREHOUSE_SIZE = SMALL")
        .unwrap();
    assert_eq!(resized.get("operation"), None);
    assert_eq!(resized["resume"], json!(true));
    let unset = p
        .sql("admin", "ALTER WAREHOUSE wh UNSET WAREHOUSE_SIZE")
        .unwrap();
    assert_eq!(unset["resume"], json!(true));
    let unset_comment = p.sql("admin", "ALTER WAREHOUSE wh UNSET COMMENT").unwrap();
    assert_eq!(unset_comment.get("resume"), None);
    // サイズを変えない属性の変更は、これまでどおり台帳に記録する。
    let now = 1_800_000_000_000_i64;
    let commented = sql_op(
        &mut p,
        "admin",
        "ALTER WAREHOUSE wh SET COMMENT = 'x'",
        op_id(now as u128, 1),
        true,
        now,
    )
    .unwrap();
    assert!(commented.get("operation").is_some());
}

#[test]
fn abort_all_queries_names_the_warehouse_and_is_not_recorded() {
    let mut p = setup();
    let (operation, seed) = (p.next(), p.next());
    let err = p
        .apply(Entry::Execute {
            ddl_v2: true,
            session: "admin".into(),
            sql: "ALTER WAREHOUSE wh ABORT ALL QUERIES".into(),
            operation,
            seed,
            now: 10,
            client_operation: true,
        })
        .unwrap_err();
    assert_eq!(err, "FEATURE_NOT_SUPPORTED");
    let aborted = p
        .sql("admin", "ALTER WAREHOUSE wh ABORT ALL QUERIES")
        .unwrap();
    assert_eq!(aborted.get("operation"), None);
    assert_eq!(aborted["abort"], json!([wid(&p.account, "WH")]));
    assert_eq!(aborted.get("reconcile"), None);
}

#[test]
fn session_info_carries_the_effective_timeouts() {
    let mut p = setup();
    p.sql(
        "admin",
        "ALTER WAREHOUSE wh SET STATEMENT_TIMEOUT_IN_SECONDS = 30",
    )
    .unwrap();
    p.sql(
        "admin",
        "ALTER SESSION SET STATEMENT_TIMEOUT_IN_SECONDS = 60",
    )
    .unwrap();
    p.sql(
        "admin",
        "ALTER SESSION SET STATEMENT_QUEUED_TIMEOUT_IN_SECONDS = 5",
    )
    .unwrap();
    p.sql("admin", "USE WAREHOUSE wh").unwrap();
    let info = p.account.session_info("admin").unwrap();
    assert_eq!(info["statement_timeout_in_seconds"], json!(30));
    assert_eq!(info["statement_queued_timeout_in_seconds"], json!(5));
}

#[test]
fn abort_if_exists_on_an_invisible_warehouse_aborts_nothing() {
    let mut p = setup();
    p.all("admin", "CREATE WAREHOUSE hidden");
    p.open("alice", "ALICE");
    let r = p
        .sql(
            "alice",
            "ALTER WAREHOUSE IF EXISTS hidden ABORT ALL QUERIES",
        )
        .unwrap();
    assert_eq!(r.get("abort"), None);
    assert_eq!(
        p.sql("alice", "ALTER WAREHOUSE hidden ABORT ALL QUERIES")
            .unwrap_err(),
        "OBJECT_NOT_FOUND"
    );
    let r = p
        .sql(
            "admin",
            "ALTER WAREHOUSE IF EXISTS hidden ABORT ALL QUERIES",
        )
        .unwrap();
    assert_eq!(r["abort"], json!([wid(&p.account, "HIDDEN")]));
}

/// 改名の後も、同じウェアハウスのDO（オブジェクトID）の文を中断する。置き換えたウェアハウスは別のDO。
#[test]
fn abort_after_a_rename_names_the_same_warehouse_id() {
    let mut p = setup();
    p.all("admin", "CREATE WAREHOUSE w1");
    let id = wid(&p.account, "W1");
    p.all("admin", "ALTER WAREHOUSE w1 RENAME TO w2");
    let r = p
        .sql("admin", "ALTER WAREHOUSE w2 ABORT ALL QUERIES")
        .unwrap();
    assert_eq!(r["abort"], json!([id]));
    assert_eq!(r["abort_id"], json!(id));
    // 記録から作り直しても同じ。
    let replica = replay(&p.log);
    assert_eq!(replica.warehouse_info(&id).unwrap()["name"], "W2");
    // 置き換えは別の実体: 前のIDの実体を止め、新しいIDの実体を起動する。
    let replaced = p.sql("admin", "CREATE OR REPLACE WAREHOUSE w2").unwrap();
    let new_id = wid(&p.account, "W2");
    assert_ne!(new_id, id);
    assert_eq!(replaced["reconcile"], json!([id, new_id]));
    assert_eq!(p.account.warehouse_info(&id).unwrap(), Json::Null);
    assert_eq!(p.account.warehouse_info("not-hex").unwrap(), Json::Null);
}

#[test]
fn cost_limits_are_logged_and_checked_by_the_replica() {
    let mut p = setup();
    p.apply(Entry::SetLimits {
        max_instances: Some(1),
        daily_run_seconds: Some(60),
        storage_bytes: Some(1_000),
        warm_pool: 0,
    })
    .unwrap();
    let start = |instance: &str, now: i64| Entry::InstanceStart {
        instance: instance.into(),
        size: "XSMALL".into(),
        now,
        replaces: None,
    };
    let r = p.apply(start("A@XSMALL@A", 0)).unwrap();
    assert_eq!(r["granted"], json!(true));
    assert_eq!(r["renew_at"], json!(60_000));
    // 2つ目は数の上限で断られ、記録しない。
    let before = p.log.len();
    let r = p.apply(start("B@XSMALL@B", 1_000)).unwrap();
    assert_eq!(
        (&r["granted"], &r["limit"]),
        (&json!(false), &json!("instances"))
    );
    assert_eq!(p.log.len(), before);
    assert_eq!(p.account.instance_renew(30_000)["granted"], json!(true));
    assert_eq!(
        p.account.instance_renew(60_000)["limit"],
        json!("daily_run_time")
    );
    // 動いている実体の付け替えは、枠が埋まっていても断らない。門とサイズで閉じられる。
    let r = p
        .apply(Entry::InstanceStart {
            instance: "A2@XSMALL@A".into(),
            size: "XSMALL".into(),
            now: 30_000,
            replaces: Some("A@XSMALL@A".into()),
        })
        .unwrap();
    assert_eq!(r["granted"], json!(true));
    p.apply(Entry::GateInstanceStop {
        gate: "A".into(),
        size: "XSMALL".into(),
        now: 60_000,
    })
    .unwrap();
    // 付け替えた稼働は 0 秒から数え続け、閉じたら 60 秒（下の SHOW LIMITS）。
    let r = p.apply(start("B@XSMALL@B", 61_000)).unwrap();
    assert_eq!(r["limit"], json!("daily_run_time"));

    // 保存量の上限に達したら、写しは書き込みの文を束縛しない（読み取りは通す）。
    p.all(
        "admin",
        "GRANT INSERT ON TABLE sales.raw.orders TO ROLE analyst",
    );
    assert!(bind(&p.account, "analyst", "INSERT INTO orders (id) VALUES (1)").is_ok());
    p.apply(Entry::StorageAdded { bytes: 1_000 }).unwrap();
    let replica = replay(&p.log);
    assert_eq!(
        bind(&replica, "analyst", "INSERT INTO orders (id) VALUES (1)").unwrap_err(),
        "RESOURCE_LIMIT_EXCEEDED"
    );
    assert!(bind(&replica, "analyst", "SELECT id FROM orders").is_ok());
    assert_eq!(replica.limits(), p.account.limits());

    // SHOW LIMITS は ACCOUNTADMIN だけ。
    assert_eq!(
        p.sql("analyst", "SHOW LIMITS").unwrap_err(),
        "INSUFFICIENT_PRIVILEGES"
    );
    let r = p.sql("admin", "SHOW LIMITS").unwrap();
    assert_eq!(
        rows(&r),
        vec![
            vec![
                json!("running_instances"),
                json!(1),
                json!(0),
                json!("instances")
            ],
            vec![
                json!("daily_run_time"),
                json!(60),
                json!(60),
                json!("seconds")
            ],
            vec![json!("storage"), json!(1_000), json!(1_000), json!("bytes")],
            vec![
                json!("quarantined_storage"),
                Json::Null,
                json!(0),
                json!("bytes")
            ],
            vec![
                json!("oldest_unsettled_operation"),
                Json::Null,
                Json::Null,
                json!("seconds")
            ],
            vec![json!("warm_pool"), json!(0), json!(0), json!("instances")],
        ]
    );
}

#[test]
fn insert_select_persists_opaque_inputs_and_rechecks_source_grants() {
    let mut p = setup();
    p.all(
        "admin",
        "CREATE TABLE sales.raw.bounded (region VARCHAR(3));
         GRANT INSERT ON TABLE sales.raw.bounded TO ROLE analyst",
    );
    let operation = U128((1000 << 80) | (7 << 76) | (2 << 62) | 18);
    let sql = "INSERT INTO bounded (region) SELECT region FROM regions";
    let admit = |sql: &str, pin| Entry::AdmitInsert {
        query_id: None,
        operation,
        session: "analyst".into(),
        sql: sql.into(),
        pin,
        now: 1000,
    };
    assert_eq!(p.apply(admit(sql, None)).unwrap_err(), "OBJECT_NOT_FOUND");
    assert_eq!(
        p.apply(admit(
            "INSERT OVERWRITE INTO orders SELECT * FROM orders",
            None
        ))
        .unwrap_err(),
        "INSUFFICIENT_PRIVILEGES"
    );
    p.all(
        "admin",
        "GRANT SELECT ON TABLE sales.raw.regions TO ROLE analyst",
    );
    let inspect = p.apply(admit(sql, None)).unwrap();
    let request = inspect["request"].as_str().unwrap();
    let bound: Json = serde_json::from_str(request).unwrap();
    assert_eq!(bound["bindings"].as_array().unwrap().len(), 2);
    assert_eq!(bound["bindings"][0]["table"], inspect["table"]);
    assert!(!request.contains("string_limits"));
    let plan = r#"{"snapshot_id":9007199254740993}"#;
    let mut pin = json!({"namespace":inspect["namespace"],"table":inspect["table"],"table_uuid":"dst",
        "schema_id":0,"snapshot_id":null,"prefixes":["operation-tag"],"input":{"request":"stale","plan":plan}});
    assert!(
        p.apply(admit(
            sql,
            Some(serde_json::from_value(pin.clone()).unwrap())
        ))
        .is_err()
    );
    pin["input"]["request"] = json!(request);
    p.apply(admit(
        sql,
        Some(serde_json::from_value(pin.clone()).unwrap()),
    ))
    .unwrap();
    p.account = replay(&p.log);
    let lease = p
        .apply(Entry::LeaseInsert {
            session: "analyst".into(),
            operation,
            epoch: 0,
            now: 1001,
        })
        .unwrap();
    pin["string_limits"] = json!([[1, 3]]);
    assert_eq!(lease["pin"], pin);
    assert_eq!(lease["request"], request);
    p.all(
        "admin",
        "REVOKE SELECT ON TABLE sales.raw.regions FROM ROLE analyst",
    );
    assert_eq!(p.apply(admit(sql, None)).unwrap_err(), "OBJECT_NOT_FOUND");
}

#[test]
fn insert_admission_and_lease_survive_restart_and_fence_preparation() {
    use shirokuma_adapters_cloudflare::account::InsertPin;
    let mut p = setup();
    p.all(
        "admin",
        "GRANT INSERT ON TABLE sales.raw.orders TO ROLE analyst",
    );
    let sql = "INSERT INTO orders (id) VALUES (1)";
    let operation = U128((1000 << 80) | (7 << 76) | (2 << 62) | 17);
    let original = p.next();
    let retry_query = p.next();
    let admit = |session: &str, sql: &str, pin: Option<InsertPin>| Entry::AdmitInsert {
        query_id: Some(if pin.is_some() { original } else { retry_query }),
        operation,
        session: session.into(),
        sql: sql.into(),
        pin,
        now: 1000,
    };
    assert_eq!(
        p.apply(admit(
            "analyst",
            "INSERT OVERWRITE INTO orders (id) VALUES (1)",
            None
        ))
        .unwrap_err(),
        "INSUFFICIENT_PRIVILEGES"
    );
    let target = p.apply(admit("analyst", sql, None)).unwrap();
    let pin = InsertPin {
        input: None,
        namespace: target["namespace"].as_str().unwrap().into(),
        table: target["table"].as_str().unwrap().into(),
        table_uuid: "table-uuid".into(),
        schema_id: 0,
        snapshot_id: Some("9007199254740993".into()),
        prefixes: vec![
            "warehouse/data/operation-tag".into(),
            "warehouse/metadata/operation-tag".into(),
        ],
    };
    let first = p.apply(admit("analyst", sql, Some(pin.clone()))).unwrap();
    assert_eq!(first["epoch"], 0);
    p.account = replay(&p.log);
    assert_eq!(p.apply(admit("analyst", sql, None)).unwrap(), first);
    assert_eq!(
        p.apply(admit("admin", sql, None)).unwrap_err(),
        "OPERATION_ID_CONFLICT"
    );
    assert_eq!(
        p.apply(admit("analyst", "INSERT INTO orders (id) VALUES (2)", None))
            .unwrap_err(),
        "OPERATION_ID_CONFLICT"
    );
    let lease = |epoch| Entry::LeaseInsert {
        session: "analyst".into(),
        operation,
        epoch,
        now: 1001,
    };
    let work = p.apply(lease(0)).unwrap();
    assert_eq!(work["pin"], json!(pin));
    assert_eq!(work["epoch"], 1);
    p.account = replay(&p.log);
    assert_eq!(p.apply(lease(0)).unwrap_err(), "COMMIT_CONFLICT");
    let resumed = p.apply(lease(1)).unwrap();
    assert_eq!(resumed["epoch"], 2);
    assert_eq!(work["request"], resumed["request"]);
    assert_eq!(work["pin"], resumed["pin"]);
    use shirokuma_adapters_cloudflare::account::InsertAction;
    let step = |epoch, action| Entry::InsertStep {
        session: "analyst".into(),
        operation,
        epoch,
        action,
        now: 1002,
    };
    let body = json!({"updates":[{"action":"add-snapshot","snapshot":{"snapshot-id":9007199254740995_i64,
        "parent-snapshot-id":9007199254740993_i64,"schema-id":0,"timestamp-ms":1234,
        "summary":{format!("shirokuma.op.{:032x}.0",operation.0):"insert","added-files-size":"512"}}}]}).to_string();
    let prepared = InsertAction::Prepared {
        body: Some(body.clone()),
        rows: "1".into(),
    };
    assert_eq!(
        p.apply(step(1, prepared.clone())).unwrap_err(),
        "OPERATION_ID_CONFLICT"
    );
    // Do not dispatch a write whose parent changed or lost integer precision.
    let wrong_parent = InsertAction::Prepared {
        body: Some(body.replace("9007199254740993", "9007199254740992")),
        rows: "1".into(),
    };
    assert_eq!(
        p.apply(step(2, wrong_parent)).unwrap_err(),
        "INTERNAL_ERROR"
    );
    p.apply(step(2, prepared)).unwrap();
    p.account = replay(&p.log);
    let first = p.apply(step(2, InsertAction::Claim)).unwrap();
    assert_eq!(first["send"], true);
    assert_eq!(first["intent"]["body"], body);
    p.account = replay(&p.log);
    let retry = p.apply(step(2, InsertAction::Claim)).unwrap();
    assert_eq!(retry["send"], false);
    assert_eq!(retry["intent"], first["intent"]);
    assert!(
        p.apply(step(
            2,
            InsertAction::Fail {
                reason: "no proof".into()
            }
        ))
        .is_err()
    );
    let committed = |snapshot_id: i64| {
        json!({"kind":"committed","version":{
        "table_uuid":"table-uuid","schema_id":0,"snapshot_id":snapshot_id}})
        .to_string()
    };
    let snapshot_id = 9007199254740995;
    assert!(
        p.apply(step(
            2,
            InsertAction::Proof {
                proof: committed(42)
            }
        ))
        .is_err()
    );
    assert!(p.account.statement_snapshot(original).is_none());

    // Neither an uncertain commit nor proof of its invalidation creates a mapping.
    let fork = || Primary {
        account: replay(&p.log),
        log: p.log.clone(),
        n: p.n,
    };
    let mut failed = fork();
    failed
        .apply(step(
            2,
            InsertAction::Proof {
                proof: json!({"kind":"invalidated","main":1}).to_string(),
            },
        ))
        .unwrap();
    assert!(replay(&failed.log).statement_snapshot(original).is_none());
    let mut lost = fork();
    lost.apply(step(
        2,
        InsertAction::Proof {
            proof: json!({"kind":"unknown"}).to_string(),
        },
    ))
    .unwrap();
    lost.account = replay(&lost.log);
    assert!(lost.account.statement_snapshot(original).is_none());
    let actor =
        serde_json::from_value(lost.account.session_info("admin").unwrap()["user_id"].clone())
            .unwrap();
    lost.apply(Entry::DataProof {
        session: "admin".into(),
        actor,
        operation,
        proof: committed(snapshot_id),
        now: 2000,
    })
    .unwrap();

    let proof = InsertAction::Proof {
        proof: committed(snapshot_id),
    };
    assert_eq!(
        p.apply(step(2, proof.clone())).unwrap()["state"],
        "COMMITTED"
    );
    p.account = replay(&p.log);
    let head = p.log.len();
    assert_eq!(p.apply(step(2, proof)).unwrap()["result"], "1");
    assert_eq!(head, p.log.len());

    let record = p.account.statement_snapshot(original).unwrap();
    assert_eq!(record.operation, operation);
    assert_eq!(record.namespace, pin.namespace);
    assert_eq!(record.table, pin.table);
    assert_eq!(record.table_uuid, pin.table_uuid);
    assert_eq!(record.snapshot_id, snapshot_id);
    assert_eq!(record.parent_snapshot_id, Some(9007199254740993));
    assert_eq!((record.schema_id, record.timestamp_ms), (0, 1234));
    assert_eq!(replay(&lost.log).statement_snapshot(original), Some(record));
    assert!(p.account.statement_snapshot(retry_query).is_none());

    // Legacy journals have no query ID. Do not infer one from the operation ID.
    let mut legacy = p.log.clone();
    for entry in &mut legacy {
        if matches!(entry, Entry::AdmitInsert { .. }) {
            let mut value = serde_json::to_value(&*entry).unwrap();
            value.as_object_mut().unwrap().remove("query_id");
            *entry = serde_json::from_value(value).unwrap();
        }
    }
    let old = replay(&legacy);
    assert!(old.statement_snapshot(original).is_none());
    assert!(old.statement_snapshot(operation).is_none());

    // A successful zero-row preparation closes the operation without allocating a child.
    let empty = U128(operation.0 + 1);
    let zero_query = p.next();
    let admit_empty = |pin| Entry::AdmitInsert {
        query_id: Some(zero_query),
        session: "analyst".into(),
        operation: empty,
        sql: format!("{sql} LIMIT 0"),
        pin,
        now: 1003,
    };
    p.apply(admit_empty(Some(pin))).unwrap();
    p.apply(Entry::LeaseInsert {
        session: "analyst".into(),
        operation: empty,
        epoch: 0,
        now: 1003,
    })
    .unwrap();
    let noop = Entry::InsertStep {
        session: "analyst".into(),
        operation: empty,
        epoch: 1,
        action: InsertAction::Prepared {
            body: None,
            rows: "0".into(),
        },
        now: 1003,
    };
    assert_eq!(p.apply(noop).unwrap()["state"], "COMMITTED");
    p.account = replay(&p.log);
    let head = p.log.len();
    let settled = p.apply(admit_empty(None)).unwrap();
    assert_eq!(settled["state"], "COMMITTED");
    assert_eq!(settled["children"], 0);
    assert_eq!(settled["result"], "0");
    assert!(p.account.statement_snapshot(zero_query).is_none());
    assert_eq!(p.log.len(), head);
}

#[test]
fn durable_create_recovers_from_the_journal_and_rechecks_grants() {
    let mut p = setup();
    p.sql(
        "admin",
        "GRANT CREATE TABLE ON SCHEMA sales.raw TO ROLE analyst",
    )
    .unwrap();
    for (sequence, revoke) in [(1, false), (2, true)] {
        let operation = U128((10 << 80) | (7 << 76) | (2 << 62) | sequence);
        let sql = format!("CREATE TABLE sales.raw.new{sequence} (id BIGINT)");
        let prepare = Entry::PrepareCreate {
            ddl_v2: true,
            session: "analyst".into(),
            operation,
            sql: sql.clone(),
            seed: p.next(),
            now: 10,
        };
        let first = p.apply(prepare.clone()).unwrap();
        assert_eq!(first["send"], true);
        p.account = replay(&p.log);
        assert_eq!(
            p.apply(Entry::FinishCreate {
                session: "analyst".into(),
                operation,
                proof: None,
                now: 11
            })
            .unwrap_err(),
            "OPERATION_OUTCOME_UNKNOWN"
        );
        p.account = replay(&p.log);
        let again = p.apply(prepare.clone()).unwrap();
        assert_eq!(again["send"], false);
        assert_eq!(again["pending"], first["pending"]);
        if revoke {
            p.sql(
                "admin",
                "REVOKE CREATE TABLE ON SCHEMA sales.raw FROM ROLE analyst",
            )
            .unwrap();
        }
        let finish = serde_json::from_value(json!({"type":"finish_create","session":"analyst","operation":operation,"proof":{"table_uuid":"00000000-0000-4000-8000-000000000001","schema_id":0},"now":12})).unwrap();
        let result = p.apply(finish);
        assert_eq!(result.is_err(), revoke);
        p.account = replay(&p.log);
        assert_eq!(p.apply(prepare), result);
        assert_eq!(
            bind(
                &p.account,
                "analyst",
                &format!("SELECT id FROM sales.raw.new{sequence}")
            )
            .is_ok(),
            !revoke
        );
    }
}

#[test]
fn administrator_records_create_evidence_with_the_original_creators_grants() {
    let mut p = setup();
    let actor = p.account.session_info("admin").unwrap()["user_id"].clone();
    p.all(
        "admin",
        "GRANT CREATE TABLE ON SCHEMA sales.raw TO ROLE analyst",
    );
    for (i, expected) in [(1, "COMMITTED"), (2, "ENDED_UNPUBLISHED")] {
        let operation = U128((10 << 80) | (7 << 76) | (2 << 62) | i);
        let seed = p.next();
        let prepare = Entry::PrepareCreate {
            ddl_v2: true,
            session: "analyst".into(),
            operation,
            sql: format!("CREATE TABLE sales.raw.by_admin{i} (v BIGINT)"),
            seed,
            now: 10,
        };
        p.apply(prepare.clone()).unwrap();
        p.account = replay(&p.log);
        let inspect = |session: &str, actor: &Json, proof: Json| {
            serde_json::from_value(json!({
            "type":"admin_create_proof","session":session,"actor":actor,"operation":operation,"proof":proof,"now":11
        })).unwrap()
        };
        let proof = json!({"table_uuid":format!("{i:032x}"),"schema_id":0});
        let head = p.log.len();
        assert_eq!(
            p.apply(inspect("analyst", &actor, proof.clone()))
                .unwrap_err(),
            "INSUFFICIENT_PRIVILEGES"
        );
        assert_eq!(p.log.len(), head);
        assert!(
            p.apply(inspect("admin", &actor, Json::Null))
                .unwrap()
                .to_string()
                .contains("UNKNOWN")
        );
        assert_eq!(p.apply(prepare.clone()).unwrap()["send"], false);
        if i == 2 {
            p.all(
                "admin",
                "REVOKE CREATE TABLE ON SCHEMA sales.raw FROM ROLE analyst",
            );
        }
        let decision = p.apply(inspect("admin", &actor, proof.clone())).unwrap();
        assert!(decision.to_string().contains(expected));
        p.account = replay(&p.log);
        let head = p.log.len();
        assert_eq!(p.apply(inspect("admin", &actor, proof)).unwrap(), decision);
        assert_eq!(p.apply(prepare).is_ok(), i == 1);
        assert_eq!(p.log.len(), head);
    }
}

#[test]
fn like_recovery_binds_the_source_name_and_checks_both_grants() {
    check_like_recovery(false);
    check_like_recovery(true);
}

fn check_like_recovery(replace: bool) {
    for change in ["extend", "replace", "revoke_select", "revoke_create"] {
        let mut p = setup();
        p.all(
            "admin",
            "CREATE SCHEMA sales.other;
            GRANT USAGE ON SCHEMA sales.other TO ROLE analyst;
            GRANT CREATE TABLE ON SCHEMA sales.raw TO ROLE analyst",
        );
        let verb = if replace {
            p.all("analyst", "CREATE TABLE sales.raw.copy (old_col BIGINT)");
            "CREATE OR REPLACE"
        } else {
            "CREATE"
        };
        let operation = U128((10 << 80) | (7 << 76) | (2 << 62) | 10);
        let prepare = Entry::PrepareCreate {
            ddl_v2: true,
            session: "analyst".into(),
            operation,
            seed: p.next(),
            now: 10,
            sql: format!("{verb} TABLE sales.raw.copy LIKE orders"),
        };
        let first = p.apply(prepare.clone()).unwrap();
        assert_eq!(first["send"], true);
        assert_eq!(first["pending"]["columns"].as_array().unwrap().len(), 3);
        p.all("analyst", "USE SCHEMA sales.other");
        assert_eq!(
            p.apply(prepare.clone()).unwrap_err(),
            "OPERATION_ID_CONFLICT"
        );
        p.all("analyst", "USE SCHEMA sales.raw");
        match change {
            "replace" => p.all(
                "admin",
                "CREATE OR REPLACE TABLE sales.raw.orders (new_col BIGINT);
                GRANT SELECT ON TABLE sales.raw.orders TO ROLE analyst",
            ),
            "revoke_select" => p.all(
                "admin",
                "REVOKE SELECT ON TABLE sales.raw.orders FROM ROLE analyst",
            ),
            "revoke_create" => p.all(
                "admin",
                "REVOKE CREATE TABLE ON SCHEMA sales.raw FROM ROLE analyst",
            ),
            "extend" => {
                let alter = p
                    .sql(
                        "admin",
                        "ALTER TABLE sales.raw.orders ADD COLUMN later BIGINT",
                    )
                    .unwrap();
                p.apply(serde_json::from_value(json!({
                    "type":"publish_columns","session":"admin","operation":alter["pending"]["operation"],
                    "schema_id":1,"added_field":4,"base_schema_id":0,"now":11
                })).unwrap()).unwrap();
                assert_eq!(
                    p.sql("analyst", "DESCRIBE TABLE sales.raw.orders").unwrap()["rows"]["rows"]
                        .as_array()
                        .unwrap()
                        .len(),
                    4
                );
            }
            _ => unreachable!(),
        }
        p.account = replay(&p.log);
        let again = p.apply(prepare.clone()).unwrap();
        assert_eq!(again["pending"], first["pending"]);
        assert_eq!(again["send"], false);
        let actor = p.account.session_info("admin").unwrap()["user_id"].clone();
        let inspected = p.apply(serde_json::from_value(json!({
            "type":"admin_create_proof","session":"admin","actor":actor,"operation":operation,
            "proof":{"table_uuid":"00000000-0000-4000-8000-000000000010","schema_id":0},"now":12,
        })).unwrap()).unwrap();
        let success = change == "extend";
        assert_eq!(
            inspected["rows"]["rows"][0][1],
            if success {
                "COMMITTED"
            } else {
                "ENDED_UNPUBLISHED"
            }
        );
        p.account = replay(&p.log);
        assert_eq!(p.apply(prepare).is_ok(), success);
        if replace && !success {
            assert_eq!(
                p.sql("analyst", "DESCRIBE TABLE sales.raw.copy").unwrap()["rows"]["rows"][0][0],
                "OLD_COL"
            );
        }
        if success {
            assert_eq!(
                p.sql("analyst", "DESCRIBE TABLE sales.raw.copy").unwrap()["rows"]["rows"]
                    .as_array()
                    .unwrap()
                    .len(),
                3
            );
        }
        assert_eq!(
            p.sql("analyst", "DESCRIBE TABLE sales.raw.copy").is_ok(),
            success || replace
        );
    }
}

#[test]
fn replacement_recovery_publishes_only_over_the_authorized_original() {
    check_replacement_recovery("(new_col BIGINT)", "new_col");
    check_replacement_recovery("LIKE sales.raw.orders", "region");
}

fn check_replacement_recovery(definition: &str, result_column: &str) {
    for change in [
        "unchanged",
        "absent",
        "appeared",
        "altered",
        "replaced",
        "ownership",
        "create_grant",
    ] {
        let mut p = setup();
        p.all(
            "admin",
            "GRANT CREATE TABLE ON SCHEMA sales.raw TO ROLE analyst",
        );
        p.all("admin", "USE WAREHOUSE wh");
        let had_original = !matches!(change, "absent" | "appeared");
        if had_original {
            p.all("analyst", "CREATE TABLE sales.raw.dst (old_col BIGINT)");
        }
        let operation = U128((10 << 80) | (7 << 76) | (2 << 62) | 11);
        let prepare = Entry::PrepareCreate {
            ddl_v2: true,
            session: "analyst".into(),
            operation,
            seed: p.next(),
            now: 10,
            sql: format!("CREATE OR REPLACE TABLE sales.raw.dst {definition}"),
        };
        let first = p.apply(prepare.clone()).unwrap();
        assert_eq!(first["send"], true);
        assert_eq!(
            bind(&p.account, "analyst", "SELECT old_col FROM sales.raw.dst").is_ok(),
            had_original
        );
        match change {
            "appeared" | "replaced" => p.all(
                "analyst",
                "CREATE OR REPLACE TABLE sales.raw.dst (other_col BIGINT)",
            ),
            "altered" => {
                let alter = p
                    .sql(
                        "analyst",
                        "ALTER TABLE sales.raw.dst ADD COLUMN later BIGINT",
                    )
                    .unwrap();
                p.apply(serde_json::from_value(json!({
                    "type":"publish_columns","session":"analyst","operation":alter["pending"]["operation"],
                    "schema_id":1,"added_field":2,"base_schema_id":0,"now":11
                })).unwrap()).unwrap();
            }
            "ownership" => p.all(
                "admin",
                "GRANT OWNERSHIP ON TABLE sales.raw.dst TO ROLE ACCOUNTADMIN",
            ),
            "create_grant" => p.all(
                "admin",
                "REVOKE CREATE TABLE ON SCHEMA sales.raw FROM ROLE analyst",
            ),
            _ => {}
        }
        p.account = replay(&p.log);
        let retry = p.apply(prepare.clone()).unwrap();
        assert_eq!(retry["pending"], first["pending"]);
        assert_eq!(retry["send"], false);
        let actor = p.account.session_info("admin").unwrap()["user_id"].clone();
        let inspect: Entry = serde_json::from_value(json!({"type":"admin_create_proof","session":"admin","actor":actor,"operation":operation,
            "proof":{"table_uuid":"00000000-0000-4000-8000-000000000011","schema_id":0},"now":12})).unwrap();
        let success = matches!(change, "unchanged" | "absent");
        let decision = p.apply(inspect.clone()).unwrap();
        assert_eq!(
            decision["rows"]["rows"][0][1],
            if success {
                "COMMITTED"
            } else {
                "ENDED_UNPUBLISHED"
            },
            "{change}"
        );
        p.account = replay(&p.log);
        let head = p.log.len();
        assert_eq!(p.apply(inspect).unwrap(), decision);
        assert_eq!(p.apply(prepare).is_ok(), success);
        assert_eq!(p.log.len(), head);
        let column = match change {
            "appeared" | "replaced" => "other_col",
            "ownership" | "create_grant" => "old_col",
            "altered" => "later",
            _ => result_column,
        };
        let reader = if change == "ownership" {
            "admin"
        } else {
            "analyst"
        };
        let description = p.sql(reader, "DESCRIBE TABLE sales.raw.dst").unwrap();
        assert!(
            description["rows"]["rows"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row[0] == column.to_uppercase()),
            "{change}"
        );
    }
}

#[test]
fn self_like_replacement_matches_the_ordinary_statement() {
    let mut p = setup();
    let sql = "CREATE OR REPLACE TABLE sales.raw.orders LIKE orders";
    let mut ordinary = setup();
    let expected = ordinary.sql("admin", sql).unwrap();
    let operation = U128((10 << 80) | (7 << 76) | (2 << 62) | 12);
    let prepare = Entry::PrepareCreate {
        ddl_v2: true,
        session: "admin".into(),
        operation,
        seed: p.next(),
        now: 10,
        sql: sql.into(),
    };
    p.all("admin", "USE WAREHOUSE wh");
    assert_eq!(p.apply(prepare.clone()).unwrap()["send"], true);
    p.account = replay(&p.log);
    let result = p
        .apply(
            serde_json::from_value(json!({
                "type":"finish_create","session":"admin","operation":operation,
                "proof":{"table_uuid":"00000000-0000-4000-8000-000000000012","schema_id":0},"now":12
            }))
            .unwrap(),
        )
        .unwrap();
    assert_eq!(result["rows"], expected["rows"]);
    assert_eq!(p.apply(prepare).unwrap(), result);
    // The catalogs allocate their replacement IDs independently. The public
    // schema must match, and the durable path must retain its own ID on replay.
    let describe = "DESCRIBE TABLE sales.raw.orders";
    let actual = p.sql("admin", describe).unwrap();
    let reference = ordinary.sql("admin", describe).unwrap();
    for key in ["columns", "rows"] {
        assert_eq!(actual["rows"][key], reference["rows"][key]);
    }
    for response in [&actual, &reference] {
        let id = response["rows"]["object_id"].as_str().unwrap();
        assert_eq!(id.len(), 32);
        assert!(id.bytes().all(|b| b.is_ascii_hexdigit()));
    }
    p.account = replay(&p.log);
    assert_eq!(actual["rows"], p.sql("admin", describe).unwrap()["rows"]);
}

#[test]
fn conditional_ctas_records_visibility_and_replays_a_planning_race() {
    let mut p = setup();
    p.all(
        "admin",
        "GRANT CREATE TABLE ON SCHEMA sales.raw TO ROLE analyst",
    );
    let seed = p.next();
    let admit = |name: &str, input: Json, serial: u128| {
        serde_json::from_value(json!({
            "type":"admit_ctas", "session":"analyst",
            "operation":U128((10 << 80) | (7 << 76) | (2 << 62) | serial),
            "sql":format!("CREATE TABLE IF NOT EXISTS {name} AS SELECT region FROM orders"),
            "seed":seed, "now":10, "input":input,
        }))
        .unwrap()
    };
    assert_eq!(
        p.apply(admit("regions", Json::Null, 41)).unwrap_err(),
        "OBJECT_ALREADY_EXISTS"
    );
    let existing = p.apply(admit("orders", Json::Null, 42)).unwrap();
    assert_eq!(existing["kind"], "done");
    let inspect = p.apply(admit("late", Json::Null, 43)).unwrap();
    assert_eq!(inspect["kind"], "inspect_ctas");
    p.all("analyst", "CREATE TABLE late (winner BIGINT)");
    let input = json!({"request":inspect["request"],"plan":"unused",
        "columns":[{"name":"REGION","logical_type":"VARCHAR","nullable":true}]});
    let result = p.apply(admit("late", input, 43)).unwrap();
    assert_eq!(
        result["rows"]["rows"][0][0],
        "LATE already exists, statement succeeded."
    );
    p.all("analyst", "DROP TABLE late");
    p.account = replay(&p.log);
    assert_eq!(p.apply(admit("late", Json::Null, 43)).unwrap(), result);
    assert_eq!(
        p.apply(admit("orders", Json::Null, 43)).unwrap_err(),
        "OPERATION_ID_CONFLICT"
    );
    assert!(p.sql("analyst", "DESCRIBE TABLE late").is_err());
}

#[test]
fn replacement_ctas_checks_ownership_and_never_adopts_a_late_destination() {
    let mut p = setup();
    p.all(
        "admin",
        "GRANT CREATE TABLE ON SCHEMA sales.raw TO ROLE analyst",
    );
    let seed = p.next();
    let admit = |name: &str, input: Json, serial: u128| {
        serde_json::from_value(json!({
            "type":"admit_ctas", "session":"analyst",
            "operation":U128((10 << 80) | (7 << 76) | (2 << 62) | serial),
            "sql":format!("CREATE OR REPLACE TABLE {name} AS SELECT region FROM orders"),
            "seed":seed, "now":10, "input":input,
        }))
        .unwrap()
    };
    let denied = p.apply(admit("orders", Json::Null, 31)).unwrap_err();
    assert_eq!(denied, "INSUFFICIENT_PRIVILEGES");
    let inspect = p.apply(admit("dest", Json::Null, 32)).unwrap();
    assert!(inspect["target"].is_null());
    p.all("analyst", "CREATE TABLE dest (other BIGINT)");
    let input = json!({"request":inspect["request"],"plan":"frozen",
        "columns":[{"name":"REGION","logical_type":"VARCHAR","nullable":true}]});
    let failed = p.apply(admit("dest", input, 32)).unwrap_err();
    assert_eq!(failed, "CATALOG_VERSION_CHANGED");
    p.account = replay(&p.log);
    assert_eq!(p.apply(admit("dest", Json::Null, 32)).unwrap_err(), failed);
    assert!(
        p.sql("analyst", "DESCRIBE TABLE dest").unwrap()["rows"]
            .to_string()
            .contains("OTHER")
    );
}

#[test]
fn ctas_reservation_is_hidden_and_replayed_before_rebinding() {
    let mut p = setup();
    p.all(
        "admin",
        "GRANT CREATE TABLE ON SCHEMA sales.raw TO ROLE analyst;
         CREATE SECURE VIEW protected_orders AS SELECT region FROM orders;
         GRANT SELECT ON VIEW protected_orders TO ROLE analyst",
    );
    let operation = U128((10 << 80) | (7 << 76) | (2 << 62) | 20);
    let seed = p.next();
    let sql = "CREATE TABLE sales.raw.dest AS SELECT region FROM protected_orders";
    let admit = |sql: &str, input: Json| {
        serde_json::from_value(json!({
            "type":"admit_ctas","session":"analyst","operation":operation,"sql":sql,
            "seed":seed,"now":10,"input":input,
        }))
        .unwrap()
    };
    let inspect = p.apply(admit(sql, Json::Null)).unwrap();
    assert!(
        !inspect["request"]
            .as_str()
            .unwrap()
            .contains("profile_owners")
    );
    let input = json!({"request":inspect["request"],"plan":"opaque frozen engine plan",
        "columns":[{"name":"REGION","logical_type":"VARCHAR","nullable":true}]});
    let first = p.apply(admit(sql, input)).unwrap();
    assert_eq!(first["pending"]["row_identity"], true);
    p.all("admin", "CREATE OR REPLACE TABLE orders (different BIGINT)");
    p.account = replay(&p.log);
    assert_eq!(p.apply(admit(sql, Json::Null)).unwrap(), first);
    assert_eq!(
        p.apply(admit("CREATE TABLE sales.raw.dest AS SELECT 1", Json::Null))
            .unwrap_err(),
        "OPERATION_ID_CONFLICT"
    );
    assert!(p.sql("analyst", "DESCRIBE TABLE sales.raw.dest").is_err());
}

#[test]
fn ctas_source_select_must_be_authorized_by_the_primary_role() {
    let mut p = setup();
    p.all(
        "admin",
        "CREATE ROLE side_reader;
        GRANT ROLE side_reader TO USER alice;
        REVOKE SELECT ON TABLE sales.raw.orders FROM ROLE analyst;
        GRANT SELECT ON TABLE sales.raw.orders TO ROLE side_reader;
        GRANT CREATE TABLE ON SCHEMA sales.raw TO ROLE analyst",
    );
    p.all("analyst", "USE SECONDARY ROLES ALL");
    bind(&p.account, "analyst", "SELECT region FROM orders").unwrap();
    let seed = p.next();
    let result = p.apply(Entry::AdmitCtas {
        query_id: None,
        session: "analyst".into(),
        operation: U128((10 << 80) | (7 << 76) | (2 << 62) | 21),
        sql: "CREATE TABLE dest AS SELECT region FROM orders".into(),
        seed,
        now: 10,
        input: None,
    });
    assert!(result.is_err());
}

#[test]
fn replay_keeps_legacy_constraint_skipping_and_new_key_metadata() {
    let mut p = setup();
    let (operation, seed) = (p.next(), p.next());
    // Before informational keys the parser skipped even an invalid local key.
    let old: Entry = serde_json::from_value(json!({
      "type":"execute", "session":"admin", "operation":operation, "seed":seed,
      "sql":"CREATE TABLE sales.raw.old_keys (x BIGINT PRIMARY KEY, UNIQUE (absent))", "now":10
    }))
    .unwrap();
    p.apply(old).unwrap();
    p.apply(Entry::PublishTable {
        session: "admin".into(),
        operation,
        now: 11,
        schema_id: Some(0),
    })
    .unwrap();
    let operation = op_id(12, 1);
    let prepare = Entry::PrepareCreate {
        ddl_v2: true,
        session: "admin".into(),
        operation,
        seed: p.next(),
        now: 12,
        sql: "CREATE TABLE sales.raw.new_keys (x BIGINT PRIMARY KEY UNIQUE)".into(),
    };
    p.sql("admin", "USE WAREHOUSE wh").unwrap();
    p.apply(prepare.clone()).unwrap();
    p.account = replay(&p.log);
    assert_eq!(p.apply(prepare).unwrap()["send"], false);
    let finish = serde_json::from_value(
        json!({"type":"finish_create","session":"admin","operation":operation,
        "proof":{"table_uuid":"00000000-0000-4000-8000-000000000001","schema_id":0},"now":13}),
    )
    .unwrap();
    p.apply(finish).unwrap();
    p.account = replay(&p.log);
    for (table, mark) in [("old_keys", "N"), ("new_keys", "Y")] {
        let r = rows(
            &p.sql("admin", &format!("DESCRIBE TABLE sales.raw.{table}"))
                .unwrap(),
        );
        assert_eq!(r[0][5], mark);
        assert_eq!(r[0][6], mark);
    }
}

#[test]
fn workbench_rechecks_visible_objects_and_creation_scope() {
    let mut p = setup();
    let read = |p: &Primary| p.account.workbench_session("analyst").unwrap();
    let initial = read(&p);
    assert_eq!(initial["active_roles"], json!(["ANALYST", "PUBLIC"]));
    assert_eq!(initial["available_roles"], initial["active_roles"]);
    assert_eq!(initial["secondary_roles"], "NONE");
    assert_eq!(initial["has_policy"], false);
    assert_eq!(initial["manages_users"], false);
    assert_eq!(initial["owns_role"], false);
    assert_eq!(initial["account_privileges"], json!([]));
    assert_eq!(initial["policy_schemas"], json!([]));
    let wh = |s: &Json| {
        s["warehouses"]
            .as_array()
            .unwrap()
            .iter()
            .find(|o| o["name"] == "WH")
            .unwrap()
            .clone()
    };
    assert_eq!(wh(&initial)["privileges"], json!(["USAGE"]));
    assert_eq!(wh(&initial)["warehouse_id"], initial["warehouse_id"]);
    p.all(
        "admin",
        "CREATE ROLE operator;
        GRANT ROLE operator TO USER alice;
        GRANT CREATE USER ON ACCOUNT TO ROLE operator;
        GRANT MODIFY ON WAREHOUSE wh TO ROLE operator;
        GRANT CREATE MASKING POLICY ON SCHEMA sales.raw TO ROLE analyst",
    );
    let granted = read(&p);
    assert_eq!(
        granted["available_roles"],
        json!(["ANALYST", "OPERATOR", "PUBLIC"])
    );
    assert_eq!(granted["active_roles"], initial["active_roles"]);
    assert_eq!(
        granted["policy_schemas"],
        json!([{"database":"SALES", "schema":"RAW","privileges":["CREATE MASKING POLICY"]}])
    );
    p.all("analyst", "USE SECONDARY ROLES operator");
    let secondary = read(&p);
    assert_eq!(secondary["secondary_roles"], json!(["OPERATOR"]));
    assert_eq!(secondary["account_privileges"], json!(["CREATE USER"]));
    assert_eq!(secondary["create_privileges"], json!([]));
    assert_eq!(wh(&secondary)["privileges"], json!(["USAGE", "MODIFY"]));
    p.all("analyst", "USE ROLE operator; USE SECONDARY ROLES ALL");
    let primary = read(&p);
    assert_eq!(primary["create_privileges"], json!(["CREATE USER"]));
    assert_eq!(primary["policy_schemas"], json!([]));
    p.all("analyst", "USE ROLE analyst");
    p.all(
        "admin",
        "REVOKE ROLE operator FROM USER alice;
         REVOKE USAGE ON WAREHOUSE wh FROM ROLE analyst;
         ALTER WAREHOUSE wh RENAME TO hidden",
    );
    let revoked = read(&p);
    assert_eq!(revoked["active_roles"], initial["active_roles"]);
    assert_eq!(revoked["account_privileges"], json!([]));
    assert_eq!(revoked["warehouse"], Json::Null);
    assert_eq!(revoked["warehouse_id"], Json::Null);
    assert!(!revoked.to_string().contains("HIDDEN"));
    assert_eq!(
        revoked,
        replay(&p.log).workbench_session("analyst").unwrap()
    );
}

#[test]
fn time_travel_authorizes_the_table_and_binds_the_statement_clock() {
    let mut p = setup();
    let read = |p: &Primary, sql: &str| {
        p.account
            .bind_at("analyst", sql, U128(1), None, Some(200_000_000))
            .map(|b| b["request"].clone())
            .map_err(|e| e.code.as_str().to_string())
    };
    let req = read(
        &p,
        "SELECT o.id FROM orders AT(OFFSET => -60*5) AS o JOIN orders n ON o.id=n.id",
    )
    .unwrap();
    assert!(!req["sql"].as_str().unwrap().contains("OFFSET"));
    assert_eq!(req["bindings"].as_array().unwrap().len(), 2);
    let old = &req["bindings"][0];
    assert_eq!(old["history"]["point"]["seconds"], -300);
    assert_eq!(old["history"]["started_ms"], 200_000_000);
    assert_eq!(old["history"]["earliest_ms"], 113_600_000);
    assert_eq!(old["table"], req["bindings"][1]["table"]);
    assert_ne!(old["name"], req["bindings"][1]["name"]);
    assert!(req["bindings"][1].get("history").is_none());
    for time in [
        "'2026-01-02T03:04:05Z'",
        "TIMESTAMP '2026-01-01 00:00:00'",
        "TO_TIMESTAMP_TZ('2026-01-01 00:00:00 +0000')",
        "'2026-01-01'::TIMESTAMP",
    ] {
        let req = read(
            &p,
            &format!("SELECT id FROM orders AT(TIMESTAMP => {time})"),
        )
        .unwrap();
        assert_eq!(req["bindings"][0]["history"]["point"]["timezone"], "UTC");
    }
    let missing = "BEFORE(STATEMENT => '01234567-89ab-cdef-0123-456789abcdef')";
    for selector in [missing, "AT(OFFSET => -86401)"] {
        assert_eq!(
            read(&p, &format!("SELECT * FROM orders {selector}")).unwrap_err(),
            "TIME_TRAVEL_DATA_NOT_AVAILABLE"
        );
    }
    for selector in [
        "AT(OFFSET => 1)",
        "AT(OFFSET => id)",
        "AT(OFFSET => 0, OFFSET => 1)",
        "AT(STATEMENT => 'bad')",
        "AT(OFFSET => -9223372036854775807*2)",
    ] {
        assert_eq!(
            read(&p, &format!("SELECT * FROM orders {selector}")).unwrap_err(),
            "INVALID_PARAMETER_VALUE"
        );
    }
    assert!(
        read(
            &p,
            "WITH c AS (SELECT * FROM orders) SELECT * FROM c AT(OFFSET => 0)"
        )
        .is_err()
    );
    assert!(read(&p, "SELECT * FROM orders AT(OFFSET => -86400)").is_ok());
    p.all(
        "admin",
        "ALTER SCHEMA sales.raw SET DATA_RETENTION_TIME_IN_DAYS = 0",
    );
    assert_eq!(
        read(&p, "SELECT * FROM orders AT(OFFSET => 0)").unwrap_err(),
        "TIME_TRAVEL_DATA_NOT_AVAILABLE"
    );
    p.all(
        "admin",
        "REVOKE SELECT ON TABLE sales.raw.orders FROM ROLE analyst",
    );
    assert_eq!(
        read(&p, &format!("SELECT * FROM orders {missing}")).unwrap_err(),
        "OBJECT_NOT_FOUND"
    );
}

#[test]
fn sequence_ranges_survive_replay_and_refuse_stale_definitions_and_overflow() {
    let mut p = setup();
    p.all(
        "admin",
        "USE WAREHOUSE wh; USE SCHEMA sales.raw;
      CREATE SEQUENCE ids START WITH -4 INCREMENT BY 2;
      CREATE SEQUENCE last_id START=9223372036854775806",
    );
    let reserve = |a: &Account, sql: &str| {
        let ids =
            serde_json::from_value(bind(a, "admin", sql).unwrap()["security"]["sequences"].clone())
                .unwrap();
        Entry::ReserveSequences { ids }
    };
    let block = |r: Json| {
        r["ranges"]
            .as_object()
            .unwrap()
            .values()
            .next()
            .unwrap()
            .clone()
    };
    let regular = reserve(&p.account, "SELECT ids.nextval");
    let last = reserve(&p.account, "SELECT last_id.nextval");
    let both = reserve(&p.account, "SELECT ids.nextval, last_id.nextval");
    assert_eq!(
        block(p.apply(regular.clone()).unwrap()),
        json!(["-4", "2", 65536])
    );
    assert_eq!(
        block(p.apply(last.clone()).unwrap()),
        json!(["9223372036854775806", "1", 2])
    );
    let log: Vec<Entry> = serde_json::from_slice(&serde_json::to_vec(&p.log).unwrap()).unwrap();
    p.account = replay(&log);
    assert!(p.apply(last).is_err());
    assert!(p.apply(both).is_err());
    assert_eq!(
        block(p.apply(regular.clone()).unwrap()),
        json!(["131068", "2", 65536])
    );
    p.all("admin", "ALTER SEQUENCE ids SET INCREMENT=5");
    assert!(p.apply(regular).is_err());
    let fresh = reserve(&p.account, "SELECT ids.nextval");
    assert_eq!(
        block(p.apply(fresh).unwrap()),
        json!(["262140", "5", 65536])
    );
}

#[test]
fn definer_sequence_usage_still_requires_caller_write_scope() {
    use shirokuma_contracts::capability::Capabilities;
    let mut p = setup();
    p.all(
        "admin",
        "USE WAREHOUSE wh; USE SCHEMA sales.raw;
        CREATE SEQUENCE ids;
        CREATE SECURE FUNCTION allocate_id() RETURNS BIGINT AS 'ids.nextval';
        GRANT USAGE ON FUNCTION allocate_id() TO ROLE analyst;
        CREATE VIEW issued AS SELECT allocate_id() AS n;
        GRANT SELECT ON VIEW issued TO ROLE analyst",
    );
    assert!(bind(&p.account, "analyst", "SELECT ids.nextval").is_err());
    for sql in ["SELECT allocate_id()", "SELECT n FROM issued"] {
        assert!(
            p.account
                .bind("analyst", sql, U128(42), Some(Capabilities::READ))
                .is_err()
        );
        let request = bind(&p.account, "analyst", sql).unwrap();
        assert_eq!(
            request["security"]["sequences"].as_object().unwrap().len(),
            1
        );
        assert_eq!(request, bind(&replay(&p.log), "analyst", sql).unwrap());
    }
    p.all(
        "admin",
        "REVOKE USAGE ON FUNCTION allocate_id() FROM ROLE analyst",
    );
    assert!(bind(&p.account, "analyst", "SELECT allocate_id()").is_err());
    assert!(bind(&p.account, "analyst", "SELECT n FROM issued").is_ok());
}

#[test]
fn metering_keeps_the_last_interval_across_drop_replacement_and_replay() {
    for replace in [false, true] {
        let mut p = setup();
        p.all("admin", "USE WAREHOUSE wh2");
        let id = wid(&p.account, "WH");
        let instance = format!("{id}@XSMALL@{id}");
        p.apply(Entry::InstanceStart {
            instance: instance.clone(),
            size: "XSMALL".into(),
            now: 5,
            replaces: None,
        })
        .unwrap();
        p.all("admin", "ALTER WAREHOUSE wh RENAME TO retired");
        p.all(
            "admin",
            if replace {
                "CREATE OR REPLACE WAREHOUSE retired"
            } else {
                "DROP WAREHOUSE retired"
            },
        );
        let rows = |a: &Account, table: &str| {
            let q = format!("SELECT * FROM SHIROKUMA.ACCOUNT_USAGE.{table}");
            let b = a.bind_at("admin", &q, U128(7), None, Some(500)).unwrap();
            b["request"]["views"][0]["metadata"]["rows"]
                .as_array()
                .unwrap()
                .clone()
        };
        let history = "WAREHOUSE_METERING_HISTORY";
        let open = rows(&replay(&p.log), history);
        assert!(
            open.iter()
                .any(|r| r[0] == id && r[1] == "RETIRED" && r[4].is_null())
        );
        p.apply(if replace {
            Entry::GateInstanceStop {
                gate: id.clone(),
                size: "XSMALL".into(),
                now: 500,
            }
        } else {
            Entry::InstanceStop { instance, now: 500 }
        })
        .unwrap();
        for account in [&p.account, &replay(&p.log)] {
            let closed = rows(account, history);
            assert_eq!(closed.len(), 1);
            assert_eq!(
                closed[0],
                json!([id, "RETIRED", "XSMALL", 5000, 500000, 495])
            );
            let events = rows(account, "WAREHOUSE_EVENTS_HISTORY");
            for event in ["DROP", "STOP"] {
                assert_eq!(
                    events
                        .iter()
                        .filter(|r| r[1] == id && r[2] == "RETIRED" && r[3] == event)
                        .count(),
                    1
                );
            }
        }
    }
}

#[test]
fn stream_create_is_journaled_and_gc_protects_the_consumed_snapshot() {
    use shirokuma_adapters_cloudflare::account::StreamSource;
    let mut p = setup();
    // UUIDv7 with millisecond time 5 (accepted by the fixed now=10 test clock).
    let operation = U128((5u128 << 80) | (7u128 << 76) | (2u128 << 62) | 1);
    let seed = p.next();
    let sql = "CREATE STREAM orders_s ON TABLE sales.raw.orders APPEND_ONLY = TRUE";
    let reply = p
        .apply(Entry::PrepareStream {
            session: "admin".into(),
            operation,
            sql: sql.into(),
            seed,
            now: 10,
        })
        .unwrap();
    assert_eq!(reply["kind"], "create_stream");
    assert_eq!(reply["pending"]["append_only"], true);
    assert_eq!(p.account.gc_inventory(20).unwrap()["busy"], true);
    let published = p
        .apply(Entry::PublishStream {
            session: "admin".into(),
            operation,
            source: StreamSource {
                table_uuid: "00000000-0000-0000-0000-000000000001".into(),
                snapshot_id: Some("123".into()),
                schema_id: 0,
            },
            now: 11,
        })
        .unwrap();
    assert_eq!(published["kind"], "done");
    let q = "SELECT id, METADATA$ACTION FROM sales.raw.orders_s";
    let request = bind(&p.account, "admin", q).unwrap();
    assert_eq!(request["streams"].as_array().unwrap().len(), 1);
    assert_eq!(request["streams"][0]["start_snapshot"], "123");
    assert_eq!(request["streams"][0]["append_only"], true);
    assert_eq!(
        bind(&replay(&p.log), "admin", q).unwrap(),
        request,
        "replica applies the same stream journal"
    );
    let table = request["streams"][0]["source"]["table"]
        .as_str()
        .unwrap()
        .to_string();
    let inventory = p.account.gc_inventory(20).unwrap();
    let target = inventory["targets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["table"] == table)
        .unwrap()
        .clone();
    let pins = target["pins"].as_array().unwrap();
    let pin = |days: i64| format!("stream:123:{}:1:latest", 20 - days * 86_400_000);
    assert!(
        pins.iter().any(|value| value.as_str() == Some(&pin(14))),
        "{pins:?}"
    );
    // The stream keeps ordinary retention when it is longer than the extension,
    // and the extension applies when ordinary retention is zero or shorter.
    p.all(
        "admin",
        "ALTER TABLE sales.raw.orders SET MAX_DATA_EXTENSION_TIME_IN_DAYS = 0;
         ALTER TABLE sales.raw.orders SET DATA_RETENTION_TIME_IN_DAYS = 30",
    );
    let inventory = p.account.gc_inventory(20).unwrap();
    let target = inventory["targets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["table"] == table)
        .unwrap()
        .clone();
    assert!(
        target["pins"]
            .as_array()
            .unwrap()
            .iter()
            .any(|value| value.as_str() == Some(&pin(30))),
        "{target:?}"
    );
    p.all(
        "admin",
        "ALTER TABLE sales.raw.orders SET DATA_RETENTION_TIME_IN_DAYS = 0;
         ALTER TABLE sales.raw.orders SET MAX_DATA_EXTENSION_TIME_IN_DAYS = 5",
    );
    let inventory = p.account.gc_inventory(20).unwrap();
    let target = inventory["targets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["table"] == table)
        .unwrap()
        .clone();
    assert!(
        target["pins"]
            .as_array()
            .unwrap()
            .iter()
            .any(|value| value.as_str() == Some(&pin(5))),
        "{target:?}"
    );
    // DROP removes the protection again.
    p.sql("admin", "DROP STREAM sales.raw.orders_s").unwrap();
    let inventory = p.account.gc_inventory(20).unwrap();
    let target = inventory["targets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["table"] == table)
        .unwrap()
        .clone();
    assert!(target["pins"].as_array().unwrap().is_empty());
}

#[test]
fn stream_create_reservation_identity_includes_the_name_context() {
    let mut p = setup();
    p.all(
        "admin",
        "USE WAREHOUSE wh;
         CREATE SCHEMA sales.other;
         USE SCHEMA sales.raw",
    );
    let prepare = |p: &mut Primary, operation: U128, sql: &str| {
        let seed = p.next();
        p.apply(Entry::PrepareStream {
            session: "admin".into(),
            operation,
            sql: sql.into(),
            seed,
            now: 10,
        })
    };
    // Either an unqualified target or an unqualified source depends on the session schema.
    for (serial, sql) in [
        (1, "CREATE STREAM ns_s ON TABLE orders"),
        (2, "CREATE STREAM ns_src ON TABLE sales.raw.orders"),
        (3, "CREATE STREAM sales.raw.ns_tgt ON TABLE orders"),
    ] {
        let operation = op_id(10, serial);
        let first = prepare(&mut p, operation, sql).unwrap();
        assert_eq!(first["send"], true, "{sql}");
        let head = p.log.len();
        let again = prepare(&mut p, operation, sql).unwrap();
        assert_eq!(again["send"], false, "{sql}");
        assert_eq!(again["pending"], first["pending"], "{sql}");
        assert_eq!(p.log.len(), head, "{sql}");
        p.all("admin", "USE SCHEMA sales.other");
        assert_eq!(
            prepare(&mut p, operation, sql).unwrap_err(),
            "OPERATION_ID_CONFLICT",
            "{sql}"
        );
        p.all("admin", "USE SCHEMA sales.raw");
        p.apply(Entry::AbandonStream {
            session: "admin".into(),
            operation,
            failure: None,
            now: 11,
        })
        .unwrap();
        p.all("admin", "USE SCHEMA sales.other");
        assert_eq!(
            prepare(&mut p, operation, sql).unwrap_err(),
            "OPERATION_ID_CONFLICT",
            "{sql}"
        );
        p.all("admin", "USE SCHEMA sales.raw");
    }
    // Fully qualified target and source ignore the current schema.
    let operation = op_id(10, 4);
    let sql = "CREATE STREAM sales.raw.qualified_s ON TABLE sales.raw.orders";
    let first = prepare(&mut p, operation, sql).unwrap();
    assert_eq!(first["send"], true);
    p.all("admin", "USE SCHEMA sales.other");
    let head = p.log.len();
    let again = prepare(&mut p, operation, sql).unwrap();
    assert_eq!(again["send"], false);
    assert_eq!(again["pending"], first["pending"]);
    assert_eq!(p.log.len(), head);
    p.apply(Entry::AbandonStream {
        session: "admin".into(),
        operation,
        failure: None,
        now: 11,
    })
    .unwrap();
    assert_eq!(
        prepare(&mut p, operation, sql).unwrap_err(),
        "CATALOG_VERSION_CHANGED"
    );
    assert_eq!(replay(&p.log).version(), p.account.version());
}

fn stream_consume_setup(p: &mut Primary, stream_name: &str) -> String {
    use shirokuma_adapters_cloudflare::account::StreamSource;
    p.all(
        "admin",
        "USE WAREHOUSE wh;
         USE SCHEMA sales.raw;
         CREATE TABLE sales.raw.stream_src (id BIGINT NOT NULL, v VARCHAR);
         CREATE TABLE sales.raw.stream_dst (id BIGINT, v VARCHAR, a VARCHAR, u BOOLEAN, r VARCHAR)",
    );
    let stream_op = op_id(10, 1);
    let sql = format!("CREATE STREAM sales.raw.{stream_name} ON TABLE sales.raw.stream_src");
    let seed = p.next();
    p.apply(Entry::PrepareStream {
        session: "admin".into(),
        operation: stream_op,
        sql,
        seed,
        now: 10,
    })
    .unwrap();
    p.apply(Entry::PublishStream {
        session: "admin".into(),
        operation: stream_op,
        source: StreamSource {
            table_uuid: "00000000-0000-0000-0000-000000000005".into(),
            snapshot_id: Some("5".into()),
            schema_id: 0,
        },
        now: 11,
    })
    .unwrap();
    format!(
        "INSERT INTO sales.raw.stream_dst SELECT id, v, METADATA$ACTION, METADATA$ISUPDATE, METADATA$ROW_ID FROM sales.raw.{stream_name}"
    )
}

fn stream_insert_pin(
    p: &mut Primary,
    sql: &str,
    operation: U128,
    end: i64,
) -> shirokuma_adapters_cloudflare::account::InsertPin {
    use shirokuma_adapters_cloudflare::account::InsertPin;
    let inspect = p
        .apply(Entry::AdmitInsert {
            query_id: None,
            session: "admin".into(),
            operation,
            sql: sql.into(),
            pin: None,
            now: 1000,
        })
        .unwrap();
    assert_eq!(inspect["kind"], "inspect_insert", "{inspect}");
    let request = inspect["request"].as_str().unwrap().to_string();
    let bound: Json = serde_json::from_str(&request).unwrap();
    let mut item = bound["streams"][0].clone();
    assert_eq!(item["from"], true);
    let source_uuid = item["source_table_uuid"].as_str().unwrap().to_string();
    item["end_fixed"] = json!(true);
    item["end_snapshot"] = json!(end.to_string());
    item["source"]["frozen"] = json!({
        "table_uuid": source_uuid,
        "schema_id": 0,
        "snapshot_id": end,
    });
    let plan = json!({
        "sql": sql,
        "scope": { "streams": [item], "bindings": bound["bindings"], "views": [], "security": bound["security"] },
        "columns": [],
    });
    let pin = json!({
        "namespace": inspect["namespace"],
        "table": inspect["table"],
        "table_uuid": "00000000-0000-0000-0000-000000000010",
        "schema_id": 0,
        "snapshot_id": null,
        "prefixes": ["warehouse/data/op-fixture"],
        "input": { "request": request, "plan": plan.to_string() },
    });
    serde_json::from_value::<InsertPin>(pin).unwrap()
}

fn stream_prepared_body(
    pin: &shirokuma_adapters_cloudflare::account::InsertPin,
    operation: U128,
    end: i64,
) -> String {
    let input = pin.input.as_ref().unwrap();
    let plan: Json = serde_json::from_str(&input.plan).unwrap();
    let item = &plan["scope"]["streams"][0];
    let stream_id = item["stream_id"].as_str().unwrap();
    let start = match &item["start_snapshot"] {
        Json::Null => "empty".to_string(),
        Json::String(s) => s.clone(),
        Json::Number(n) => n.to_string(),
        other => panic!("unexpected start snapshot {other}"),
    };
    let op_hex = format!("{:032x}", operation.0);
    let mut summary = serde_json::Map::new();
    summary.insert(format!("shirokuma.op.{op_hex}.0"), json!("insert"));
    summary.insert("added-files-size".into(), json!("512"));
    summary.insert(
        format!("shirokuma.stream.{stream_id}.operation"),
        json!(op_hex),
    );
    summary.insert(format!("shirokuma.stream.{stream_id}.start"), json!(start));
    summary.insert(
        format!("shirokuma.stream.{stream_id}.end"),
        json!(end.to_string()),
    );
    json!({
        "updates": [{
            "action": "add-snapshot",
            "snapshot": {
                "snapshot-id": 9007199254740995_i64,
                "parent-snapshot-id": null,
                "schema-id": 0,
                "timestamp-ms": 1234,
                "summary": summary,
            }
        }]
    })
    .to_string()
}

fn stream_consume_commit(
    p: &mut Primary,
    sql: &str,
    operation: U128,
    pin: &shirokuma_adapters_cloudflare::account::InsertPin,
    end: i64,
) -> u32 {
    use shirokuma_adapters_cloudflare::account::InsertAction;
    let admitted = p
        .apply(Entry::AdmitInsert {
            query_id: None,
            session: "admin".into(),
            operation,
            sql: sql.into(),
            pin: Some(pin.clone()),
            now: 1000,
        })
        .unwrap();
    assert_eq!(admitted["state"], "RUNNING", "{admitted}");
    let lease = p
        .apply(Entry::LeaseInsert {
            session: "admin".into(),
            operation,
            epoch: 0,
            now: 1001,
        })
        .unwrap();
    let epoch = lease["epoch"].as_u64().unwrap() as u32;
    let body = stream_prepared_body(pin, operation, end);
    p.apply(Entry::InsertStep {
        session: "admin".into(),
        operation,
        epoch,
        action: InsertAction::Prepared {
            body: Some(body),
            rows: "1".into(),
        },
        now: 1002,
    })
    .unwrap();
    let dispatch = p
        .apply(Entry::InsertStep {
            session: "admin".into(),
            operation,
            epoch,
            action: InsertAction::Claim,
            now: 1003,
        })
        .unwrap();
    assert_eq!(dispatch["send"], true);
    let proof = json!({
        "kind": "committed",
        "version": {
            "table_uuid": "00000000-0000-0000-0000-000000000010",
            "schema_id": 0,
            "snapshot_id": 9007199254740995_i64,
        }
    })
    .to_string();
    let done = p
        .apply(Entry::InsertStep {
            session: "admin".into(),
            operation,
            epoch,
            action: InsertAction::Proof { proof },
            now: 1004,
        })
        .unwrap();
    assert_eq!(done["state"], "COMMITTED", "{done}");
    epoch
}

#[test]
fn stream_create_reconcile_abandon_and_replay() {
    use shirokuma_adapters_cloudflare::account::{StreamSource, uuid_string};
    let mut p = setup();
    let sql = "CREATE STREAM sales.raw.recon_s ON TABLE sales.raw.orders";
    let operation = op_id(10, 1);
    let seed = p.next();
    let prepared = p
        .apply(Entry::PrepareStream {
            session: "admin".into(),
            operation,
            sql: sql.into(),
            seed,
            now: 10,
        })
        .unwrap();
    assert_eq!(prepared["kind"], "create_stream");
    // A wrong principal or an unrelated operation cannot touch the pending name.
    assert_eq!(
        p.apply(Entry::AbandonStream {
            session: "analyst".into(),
            operation,
            failure: None,
            now: 11,
        })
        .unwrap_err(),
        "OPERATION_ID_CONFLICT"
    );
    assert_eq!(
        p.apply(Entry::AbandonStream {
            session: "admin".into(),
            operation: op_id(10, 2),
            failure: None,
            now: 11,
        })
        .unwrap_err(),
        "OBJECT_NOT_FOUND"
    );
    // Administrator reconciliation proves the prepared creation was never sent.
    let reconciled = sql_op(
        &mut p,
        "admin",
        &format!("ALTER OPERATION '{}' RECONCILE", uuid_string(operation.0)),
        op_id(12, 1),
        false,
        12,
    )
    .unwrap();
    let result = rows(&reconciled);
    assert_eq!(result[0][0], json!(uuid_string(operation.0)));
    assert_eq!(result[0][1], json!("FAILED"));
    // A late publication is rejected and does not create the stream.
    let source = StreamSource {
        table_uuid: "00000000-0000-0000-0000-000000000005".into(),
        snapshot_id: Some("1".into()),
        schema_id: 0,
    };
    assert_eq!(
        p.apply(Entry::PublishStream {
            session: "admin".into(),
            operation,
            source: source.clone(),
            now: 13,
        })
        .unwrap_err(),
        "CATALOG_VERSION_CHANGED"
    );
    assert_eq!(
        bind(&p.account, "admin", "SELECT * FROM sales.raw.recon_s").unwrap_err(),
        "OBJECT_NOT_FOUND"
    );
    let seed = p.next();
    assert_eq!(
        p.apply(Entry::PrepareStream {
            session: "admin".into(),
            operation,
            sql: sql.into(),
            seed,
            now: 14,
        })
        .unwrap_err(),
        "CATALOG_VERSION_CHANGED"
    );
    // The name is released for a new operation; abandoning with a concrete failure
    // stores that failure for replay and resend.
    let next = op_id(10, 3);
    let seed = p.next();
    assert_eq!(
        p.apply(Entry::PrepareStream {
            session: "admin".into(),
            operation: next,
            sql: sql.into(),
            seed,
            now: 10,
        })
        .unwrap()["kind"],
        "create_stream"
    );
    let failure = json!({
        "code": "CATALOG_VERSION_CHANGED",
        "sqlstate": "40001",
        "message": "source changed",
        "status": 409,
    });
    assert_eq!(
        p.apply(Entry::AbandonStream {
            session: "admin".into(),
            operation: next,
            failure: Some(failure),
            now: 11,
        })
        .unwrap()["kind"],
        "abandoned"
    );
    let seed = p.next();
    assert_eq!(
        p.apply(Entry::PrepareStream {
            session: "admin".into(),
            operation: next,
            sql: sql.into(),
            seed,
            now: 12,
        })
        .unwrap_err(),
        "CATALOG_VERSION_CHANGED"
    );
    // Legacy abandonment without an explicit failure also replays as a failure.
    let legacy = op_id(10, 4);
    let seed = p.next();
    p.apply(Entry::PrepareStream {
        session: "admin".into(),
        operation: legacy,
        sql: "CREATE STREAM sales.raw.legacy_s ON TABLE sales.raw.orders".into(),
        seed,
        now: 10,
    })
    .unwrap();
    p.apply(Entry::AbandonStream {
        session: "admin".into(),
        operation: legacy,
        failure: None,
        now: 11,
    })
    .unwrap();
    let seed = p.next();
    assert_eq!(
        p.apply(Entry::PrepareStream {
            session: "admin".into(),
            operation: legacy,
            sql: "CREATE STREAM sales.raw.legacy_s ON TABLE sales.raw.orders".into(),
            seed,
            now: 12,
        })
        .unwrap_err(),
        "CATALOG_VERSION_CHANGED"
    );
    let mut replayed = Primary {
        account: replay(&p.log),
        log: p.log.clone(),
        n: p.n,
    };
    assert_eq!(replayed.account.version(), p.account.version());
    let inventory = replayed.account.gc_inventory(20).unwrap();
    assert!(inventory.get("busy").is_none(), "{inventory}");
    assert_eq!(
        bind(
            &replayed.account,
            "admin",
            "SELECT * FROM sales.raw.recon_s"
        )
        .unwrap_err(),
        "OBJECT_NOT_FOUND"
    );
    for (failed, failed_sql) in [
        (operation, sql),
        (next, sql),
        (
            legacy,
            "CREATE STREAM sales.raw.legacy_s ON TABLE sales.raw.orders",
        ),
    ] {
        let seed = replayed.next();
        assert_eq!(
            replayed
                .apply(Entry::PrepareStream {
                    session: "admin".into(),
                    operation: failed,
                    sql: failed_sql.into(),
                    seed,
                    now: 21,
                })
                .unwrap_err(),
            "CATALOG_VERSION_CHANGED"
        );
    }
}

#[test]
fn stream_consumption_reconcile_releases_reservation_and_lease() {
    use shirokuma_adapters_cloudflare::account::{InsertAction, uuid_string};
    let mut p = setup();
    let sql = stream_consume_setup(&mut p, "consume_s");
    let operation = op_id(1000, 1);
    let pin = stream_insert_pin(&mut p, &sql, operation, 9);
    let admitted = p
        .apply(Entry::AdmitInsert {
            query_id: None,
            session: "admin".into(),
            operation,
            sql: sql.clone(),
            pin: Some(pin.clone()),
            now: 1000,
        })
        .unwrap();
    assert_eq!(admitted["state"], "RUNNING");
    // The reservation is exclusive while this operation is undecided.
    let blocked = op_id(1000, 2);
    let blocked_pin = stream_insert_pin(&mut p, &sql, blocked, 9);
    assert_eq!(
        p.apply(Entry::AdmitInsert {
            query_id: None,
            session: "admin".into(),
            operation: blocked,
            sql: sql.clone(),
            pin: Some(blocked_pin),
            now: 1000,
        })
        .unwrap_err(),
        "COMMIT_CONFLICT"
    );
    let lease = p
        .apply(Entry::LeaseInsert {
            session: "admin".into(),
            operation,
            epoch: 0,
            now: 1001,
        })
        .unwrap();
    let epoch = lease["epoch"].as_u64().unwrap() as u32;
    let body = stream_prepared_body(&pin, operation, 9);
    p.apply(Entry::InsertStep {
        session: "admin".into(),
        operation,
        epoch,
        action: InsertAction::Prepared {
            body: Some(body),
            rows: "1".into(),
        },
        now: 1002,
    })
    .unwrap();
    // No data intent exists: administrator reconciliation can settle it as not sent.
    let reconciled = sql_op(
        &mut p,
        "admin",
        &format!("ALTER OPERATION '{}' RECONCILE", uuid_string(operation.0)),
        op_id(1010, 1),
        false,
        1010,
    )
    .unwrap();
    let result = rows(&reconciled);
    assert_eq!(result[0][0], json!(uuid_string(operation.0)));
    assert_eq!(result[0][1], json!("FAILED"));
    let late = p
        .apply(Entry::InsertStep {
            session: "admin".into(),
            operation,
            epoch,
            action: InsertAction::Claim,
            now: 1011,
        })
        .unwrap();
    assert_eq!(late["kind"], "insert_result");
    assert_eq!(late["state"], "FAILED");
    assert_eq!(
        p.apply(Entry::LeaseInsert {
            session: "admin".into(),
            operation,
            epoch,
            now: 1012,
        })
        .unwrap_err(),
        "COMMIT_CONFLICT"
    );
    let mut replayed = Primary {
        account: replay(&p.log),
        log: p.log.clone(),
        n: p.n,
    };
    let inventory = replayed.account.gc_inventory(1013).unwrap();
    assert!(inventory.get("busy").is_none(), "{inventory}");
    assert_eq!(inventory["protected_prefixes"], json!([]));
    // The released reservation allows a new operation to consume the same interval.
    let next = op_id(1000, 3);
    let next_pin = stream_insert_pin(&mut replayed, &sql, next, 9);
    assert_eq!(
        replayed
            .apply(Entry::AdmitInsert {
                query_id: None,
                session: "admin".into(),
                operation: next,
                sql,
                pin: Some(next_pin),
                now: 1020,
            })
            .unwrap()["state"],
        "RUNNING"
    );
}

#[test]
fn stale_stream_plan_cannot_consume_again() {
    let mut p = setup();
    let sql = stream_consume_setup(&mut p, "stale_s");
    let stale_op = op_id(1000, 1);
    let stale_pin = stream_insert_pin(&mut p, &sql, stale_op, 9);
    let winner = op_id(1000, 2);
    let winner_pin = stream_insert_pin(&mut p, &sql, winner, 9);
    stream_consume_commit(&mut p, &sql, winner, &winner_pin, 9);
    let bound = bind(&p.account, "admin", "SELECT id FROM sales.raw.stale_s").unwrap();
    assert_eq!(bound["streams"][0]["start_snapshot"], "9");
    assert_eq!(
        p.apply(Entry::AdmitInsert {
            query_id: None,
            session: "admin".into(),
            operation: stale_op,
            sql: sql.clone(),
            pin: Some(stale_pin),
            now: 1020,
        })
        .unwrap_err(),
        "CATALOG_VERSION_CHANGED"
    );
    // The rejected stale plan left no reservation behind.
    let next = op_id(1000, 3);
    let next_pin = stream_insert_pin(&mut p, &sql, next, 12);
    assert_eq!(
        p.apply(Entry::AdmitInsert {
            query_id: None,
            session: "admin".into(),
            operation: next,
            sql,
            pin: Some(next_pin),
            now: 1021,
        })
        .unwrap()["state"],
        "RUNNING"
    );
    let replayed = replay(&p.log);
    assert_eq!(replayed.version(), p.account.version());
}

fn parse_uuid_u128(text: &str) -> U128 {
    let hex: String = text.chars().filter(|c| *c != '-').collect();
    U128(u128::from_str_radix(&hex, 16).unwrap())
}

#[test]
fn task_tick_steps_and_manual_run_replay_from_the_journal() {
    use shirokuma_adapters_cloudflare::account::TaskStepAction;
    let mut p = setup();
    p.all(
        "admin",
        "USE WAREHOUSE wh;
         USE SCHEMA sales.raw;
         CREATE TABLE counts (n BIGINT);
         CREATE TASK t_sched WAREHOUSE = wh SCHEDULE = '1 MINUTES' AS INSERT INTO counts VALUES (1);
         CREATE TASK t_child WAREHOUSE = wh AFTER t_sched AS INSERT INTO counts VALUES (2)",
    );
    p.apply(Entry::SetTaskTiming {
        minute_millis: 1000,
    })
    .unwrap();
    p.all(
        "admin",
        "ALTER TASK t_sched RESUME; ALTER TASK t_child RESUME",
    );
    // RESUME was at now=10ms; the first due time is 1010ms with a shortened minute.
    let before = p.log.len();
    p.apply(Entry::TaskTick { now: 500 }).unwrap();
    assert_eq!(
        p.log.len(),
        before,
        "before due is not recorded as a change"
    );
    let tick = p.apply(Entry::TaskTick { now: 1100 }).unwrap();
    let first = parse_uuid_u128(tick["runs"][0].as_str().unwrap());
    assert_eq!(
        p.account.task_pending().unwrap()["runs"],
        json!([tick["runs"][0]])
    );
    assert_eq!(p.account.task_get(&first).unwrap()["state"], "RUNNING");
    let prepared = p.account.task_prepare(&first).unwrap();
    assert_eq!(prepared["body"], "INSERT INTO counts VALUES (1)");
    // An unchanged duplicate notification does not create another run or journal entry.
    let before_dup = p.log.len();
    p.apply(Entry::TaskTick { now: 1100 }).unwrap();
    assert_eq!(p.log.len(), before_dup);
    p.apply(Entry::TaskStep {
        run: first,
        action: TaskStepAction::Skip,
        now: 1200,
    })
    .unwrap();
    assert_eq!(p.account.task_get(&first).unwrap()["state"], "SKIPPED");

    // Manual root execution creates a durable run; replay reproduces the same ID and binding.
    let reply = p.sql("admin", "EXECUTE TASK t_sched").unwrap();
    let manual = parse_uuid_u128(reply["task_runs"][0].as_str().unwrap());
    assert_eq!(p.account.task_get(&manual).unwrap()["state"], "RUNNING");
    let replayed = replay(&p.log);
    assert_eq!(replayed.version(), p.account.version());
    assert_eq!(
        replayed.task_get(&manual).unwrap(),
        p.account.task_get(&manual).unwrap()
    );
    assert_eq!(
        replayed.task_prepare(&manual).unwrap(),
        p.account.task_prepare(&manual).unwrap()
    );
    assert_eq!(
        replayed.task_pending().unwrap(),
        p.account.task_pending().unwrap()
    );

    p.apply(Entry::TaskStep {
        run: manual,
        action: TaskStepAction::Fail {
            code: "INSUFFICIENT_PRIVILEGES".into(),
        },
        now: 2000,
    })
    .unwrap();
    let failed = p.account.task_get(&manual).unwrap();
    assert_eq!(failed["state"], "FAILED");
    assert_eq!(failed["error_code"], "INSUFFICIENT_PRIVILEGES");
    let replayed = replay(&p.log);
    assert_eq!(replayed.task_get(&manual).unwrap(), failed);
    assert_eq!(replayed.version(), p.account.version());
}

fn commit_values(
    p: &mut Primary,
    sql: &str,
    operation: U128,
    table_uuid: &str,
    snapshot: i64,
    parent: Option<i64>,
    now: i64,
) {
    use shirokuma_adapters_cloudflare::account::InsertAction;
    let inspect = p
        .apply(Entry::AdmitInsert {
            query_id: None,
            session: "admin".into(),
            operation,
            sql: sql.into(),
            pin: None,
            now,
        })
        .unwrap();
    assert_eq!(inspect["kind"], "inspect_insert", "{inspect}");
    let pin = shirokuma_adapters_cloudflare::account::InsertPin {
        namespace: inspect["namespace"].as_str().unwrap().into(),
        table: inspect["table"].as_str().unwrap().into(),
        table_uuid: table_uuid.into(),
        schema_id: 0,
        snapshot_id: parent.map(|v| v.to_string()),
        prefixes: vec!["warehouse/data/op-fixture".into()],
        input: None,
    };
    let admitted = p
        .apply(Entry::AdmitInsert {
            query_id: None,
            session: "admin".into(),
            operation,
            sql: sql.into(),
            pin: Some(pin),
            now: now + 1,
        })
        .unwrap();
    assert_eq!(admitted["state"], "RUNNING", "{admitted}");
    let epoch = admitted["epoch"].as_u64().unwrap() as u32;
    let lease = p
        .apply(Entry::LeaseInsert {
            session: "admin".into(),
            operation,
            epoch,
            now: now + 2,
        })
        .unwrap();
    let epoch = lease["epoch"].as_u64().unwrap() as u32;
    let op_hex = format!("{:032x}", operation.0);
    let body = json!({
        "updates": [{
            "action": "add-snapshot",
            "snapshot": {
                "snapshot-id": snapshot,
                "parent-snapshot-id": parent,
                "schema-id": 0,
                "timestamp-ms": now * 1000,
                "summary": {
                    format!("shirokuma.op.{op_hex}.0"): "insert",
                    "added-files-size": "512"
                }
            }
        }]
    })
    .to_string();
    p.apply(Entry::InsertStep {
        session: "admin".into(),
        operation,
        epoch,
        action: InsertAction::Prepared {
            body: Some(body),
            rows: "1".into(),
        },
        now: now + 3,
    })
    .unwrap();
    let dispatch = p
        .apply(Entry::InsertStep {
            session: "admin".into(),
            operation,
            epoch,
            action: InsertAction::Claim,
            now: now + 4,
        })
        .unwrap();
    assert_eq!(dispatch["send"], true, "{dispatch}");
    let proof = json!({
        "kind": "committed",
        "version": {
            "table_uuid": table_uuid,
            "schema_id": 0,
            "snapshot_id": snapshot
        }
    })
    .to_string();
    let done = p
        .apply(Entry::InsertStep {
            session: "admin".into(),
            operation,
            epoch,
            action: InsertAction::Proof { proof },
            now: now + 5,
        })
        .unwrap();
    assert_eq!(done["state"], "COMMITTED", "{done}");
}

#[test]
fn task_when_uses_account_snapshots_for_existing_empty_and_two_streams() {
    use shirokuma_adapters_cloudflare::account::StreamSource;
    let mut p = setup();
    p.all(
        "admin",
        "USE WAREHOUSE wh;
         USE SCHEMA sales.raw;
         CREATE TABLE stream_src (id BIGINT NOT NULL, v VARCHAR);
         CREATE TABLE stream_dst (id BIGINT, a VARCHAR, u BOOLEAN, r VARCHAR)",
    );
    for (i, name) in ["stream_a", "stream_b"].iter().enumerate() {
        let op = op_id(10, i as u128 + 1);
        let seed = p.next();
        p.apply(Entry::PrepareStream {
            session: "admin".into(),
            operation: op,
            sql: format!("CREATE STREAM sales.raw.{name} ON TABLE sales.raw.stream_src"),
            seed,
            now: 10,
        })
        .unwrap();
        p.apply(Entry::PublishStream {
            session: "admin".into(),
            operation: op,
            source: StreamSource {
                table_uuid: "00000000-0000-0000-0000-000000000005".into(),
                snapshot_id: Some("5".into()),
                schema_id: 0,
            },
            now: 11,
        })
        .unwrap();
    }
    // An empty source table records a known empty snapshot, distinct from "not observed yet".
    let empty_op = op_id(10, 3);
    let empty_seed = p.next();
    p.apply(Entry::PrepareStream {
        session: "admin".into(),
        operation: empty_op,
        sql: "CREATE STREAM sales.raw.stream_empty ON TABLE sales.raw.stream_src".into(),
        seed: empty_seed,
        now: 10,
    })
    .unwrap();
    p.apply(Entry::PublishStream {
        session: "admin".into(),
        operation: empty_op,
        source: StreamSource {
            table_uuid: "00000000-0000-0000-0000-000000000006".into(),
            snapshot_id: None,
            schema_id: 0,
        },
        now: 11,
    })
    .unwrap();
    p.all(
        "admin",
        "CREATE TASK t_a WAREHOUSE = wh WHEN SYSTEM$STREAM_HAS_DATA('sales.raw.stream_a')
           AS INSERT INTO sales.raw.stream_dst SELECT id, METADATA$ACTION, METADATA$ISUPDATE, METADATA$ROW_ID FROM sales.raw.stream_a;
         CREATE TASK t_b WAREHOUSE = wh WHEN SYSTEM$STREAM_HAS_DATA('sales.raw.stream_b')
           AS INSERT INTO sales.raw.stream_dst SELECT id, METADATA$ACTION, METADATA$ISUPDATE, METADATA$ROW_ID FROM sales.raw.stream_b;
         CREATE TASK t_empty WAREHOUSE = wh WHEN SYSTEM$STREAM_HAS_DATA('sales.raw.stream_empty')
           AS INSERT INTO sales.raw.stream_dst SELECT id, METADATA$ACTION, METADATA$ISUPDATE, METADATA$ROW_ID FROM sales.raw.stream_empty",
    );
    let run_a = parse_uuid_u128(
        p.sql("admin", "EXECUTE TASK t_a").unwrap()["task_runs"][0]
            .as_str()
            .unwrap(),
    );
    let run_b = parse_uuid_u128(
        p.sql("admin", "EXECUTE TASK t_b").unwrap()["task_runs"][0]
            .as_str()
            .unwrap(),
    );
    let run_empty = parse_uuid_u128(
        p.sql("admin", "EXECUTE TASK t_empty").unwrap()["task_runs"][0]
            .as_str()
            .unwrap(),
    );
    // Stream creation recorded the existing snapshot (also valid for an empty table snapshot None).
    for run in [&run_a, &run_b] {
        let prep = p.account.task_prepare(run).unwrap();
        assert_eq!(prep["when"]["source_known"], true);
        assert_eq!(prep["when"]["source_snapshot"], "5");
        assert_eq!(prep["when"]["has_data"], false);
    }
    let prep_empty = p.account.task_prepare(&run_empty).unwrap();
    assert_eq!(prep_empty["when"]["source_known"], true);
    assert_eq!(prep_empty["when"]["source_snapshot"], Json::Null);
    assert_eq!(prep_empty["when"]["has_data"], false);
    // A commit recorded through the Account updates both Streams' source snapshot.
    commit_values(
        &mut p,
        "INSERT INTO sales.raw.stream_src VALUES (99,'x')",
        op_id(1000, 40),
        "00000000-0000-0000-0000-000000000005",
        7,
        Some(5),
        1000,
    );
    for run in [&run_a, &run_b] {
        assert_eq!(
            p.account.task_prepare(run).unwrap()["when"]["has_data"],
            true
        );
    }
    assert_eq!(
        p.account.task_prepare(&run_empty).unwrap()["when"]["has_data"],
        false,
        "a different physical table does not affect the empty Stream source"
    );
    commit_values(
        &mut p,
        "INSERT INTO sales.raw.stream_src VALUES (100,'y')",
        op_id(1000, 42),
        "00000000-0000-0000-0000-000000000006",
        2,
        None,
        1010,
    );
    let prep_empty = p.account.task_prepare(&run_empty).unwrap();
    assert_eq!(prep_empty["when"]["source_snapshot"], "2");
    assert_eq!(prep_empty["when"]["has_data"], true);
    // Consuming one Stream advances only that Stream; the other still sees changes.
    let sql_a = "INSERT INTO sales.raw.stream_dst SELECT id, METADATA$ACTION, METADATA$ISUPDATE, METADATA$ROW_ID FROM sales.raw.stream_a";
    let consume_op = op_id(1000, 41);
    let pin = stream_insert_pin(&mut p, sql_a, consume_op, 7);
    stream_consume_commit(&mut p, sql_a, consume_op, &pin, 7);
    let prep_a = p.account.task_prepare(&run_a).unwrap();
    assert_eq!(prep_a["when"]["consumed_snapshot"], "7");
    assert_eq!(prep_a["when"]["source_snapshot"], "7");
    assert_eq!(prep_a["when"]["has_data"], false);
    let prep_b = p.account.task_prepare(&run_b).unwrap();
    assert_eq!(prep_b["when"]["consumed_snapshot"], "5");
    assert_eq!(prep_b["when"]["has_data"], true);
    // Replay preserves the observed source snapshots and both Stream decisions.
    let replayed = replay(&p.log);
    assert_eq!(
        replayed.task_prepare(&run_a).unwrap(),
        p.account.task_prepare(&run_a).unwrap()
    );
    assert_eq!(
        replayed.task_prepare(&run_b).unwrap(),
        p.account.task_prepare(&run_b).unwrap()
    );
}

fn admit_prepared_task_insert(
    p: &mut Primary,
    session: &str,
    run: U128,
    sql: &str,
    table_uuid: &str,
    snapshot: i64,
    now: i64,
) -> u32 {
    use shirokuma_adapters_cloudflare::account::InsertAction;
    let inspect = p
        .apply(Entry::AdmitInsert {
            query_id: None,
            session: session.into(),
            operation: run,
            sql: sql.into(),
            pin: None,
            now,
        })
        .unwrap();
    assert_eq!(inspect["kind"], "inspect_insert", "{inspect}");
    let pin = shirokuma_adapters_cloudflare::account::InsertPin {
        namespace: inspect["namespace"].as_str().unwrap().into(),
        table: inspect["table"].as_str().unwrap().into(),
        table_uuid: table_uuid.into(),
        schema_id: 0,
        snapshot_id: None,
        prefixes: vec!["warehouse/data/op-fixture".into()],
        input: None,
    };
    let admitted = p
        .apply(Entry::AdmitInsert {
            query_id: None,
            session: session.into(),
            operation: run,
            sql: sql.into(),
            pin: Some(pin),
            now: now + 1,
        })
        .unwrap();
    assert_eq!(admitted["state"], "RUNNING", "{admitted}");
    let epoch = admitted["epoch"].as_u64().unwrap() as u32;
    let lease = p
        .apply(Entry::LeaseInsert {
            session: session.into(),
            operation: run,
            epoch,
            now: now + 2,
        })
        .unwrap();
    let epoch = lease["epoch"].as_u64().unwrap() as u32;
    let op_hex = format!("{:032x}", run.0);
    let body = json!({
        "updates": [{
            "action": "add-snapshot",
            "snapshot": {
                "snapshot-id": snapshot,
                "parent-snapshot-id": null,
                "schema-id": 0,
                "timestamp-ms": now * 1000,
                "summary": {
                    format!("shirokuma.op.{op_hex}.0"): "insert",
                    "added-files-size": "512"
                }
            }
        }]
    })
    .to_string();
    p.apply(Entry::InsertStep {
        session: session.into(),
        operation: run,
        epoch,
        action: InsertAction::Prepared {
            body: Some(body),
            rows: "1".into(),
        },
        now: now + 3,
    })
    .unwrap();
    epoch
}

#[test]
fn task_recovery_precedes_revoked_authorization_and_unsent_failures() {
    use shirokuma_adapters_cloudflare::account::{StreamSource, TaskStepAction, uuid_string};
    let mut p = setup();
    p.all(
        "admin",
        "USE WAREHOUSE wh;
         USE SCHEMA sales.raw;
         CREATE TABLE analyst_src (id BIGINT);
         CREATE TABLE analyst_dst (id BIGINT, a VARCHAR, u BOOLEAN, r VARCHAR)",
    );
    let op = op_id(10, 1);
    let seed = p.next();
    p.apply(Entry::PrepareStream {
        session: "admin".into(),
        operation: op,
        sql: "CREATE STREAM sales.raw.analyst_stream ON TABLE sales.raw.analyst_src".into(),
        seed,
        now: 10,
    })
    .unwrap();
    p.apply(Entry::PublishStream {
        session: "admin".into(),
        operation: op,
        source: StreamSource {
            table_uuid: "00000000-0000-0000-0000-000000000005".into(),
            snapshot_id: Some("5".into()),
            schema_id: 0,
        },
        now: 11,
    })
    .unwrap();
    commit_values(
        &mut p,
        "INSERT INTO sales.raw.analyst_src VALUES (1)",
        op_id(1000, 30),
        "00000000-0000-0000-0000-000000000005",
        7,
        Some(5),
        1000,
    );
    p.all(
        "admin",
        "GRANT CREATE TASK ON SCHEMA sales.raw TO ROLE analyst;
         GRANT INSERT ON TABLE sales.raw.analyst_dst TO ROLE analyst;
         GRANT EXECUTE TASK ON ACCOUNT TO ROLE analyst",
    );
    p.all(
        "analyst",
        "USE ROLE analyst; USE WAREHOUSE wh; USE SCHEMA sales.raw;
         CREATE TASK analyst_sent WAREHOUSE = wh WHEN SYSTEM$STREAM_HAS_DATA('analyst_stream')
           AS INSERT INTO analyst_dst (id) VALUES (99);
         CREATE TASK analyst_unsent WAREHOUSE = wh WHEN SYSTEM$STREAM_HAS_DATA('analyst_stream')
           AS INSERT INTO analyst_dst (id) VALUES (99);
         CREATE TASK analyst_revoked WAREHOUSE = wh WHEN SYSTEM$STREAM_HAS_DATA('analyst_stream')
           AS INSERT INTO analyst_dst (id) VALUES (99)",
    );
    let body = "INSERT INTO analyst_dst (id) VALUES (99)";

    // Sent intent: revoke authorization, but reconcile the sent evidence with the same run ID.
    let run_sent = parse_uuid_u128(
        p.sql("analyst", "EXECUTE TASK analyst_sent").unwrap()["task_runs"][0]
            .as_str()
            .unwrap(),
    );
    let session = format!("task:{:032x}", run_sent.0);
    let epoch = admit_prepared_task_insert(
        &mut p,
        &session,
        run_sent,
        body,
        "00000000-0000-0000-0000-000000000060",
        9007199254740996,
        2000,
    );
    let dispatch = p
        .apply(Entry::InsertStep {
            session: session.clone(),
            operation: run_sent,
            epoch,
            action: shirokuma_adapters_cloudflare::account::InsertAction::Claim,
            now: 2010,
        })
        .unwrap();
    assert_eq!(dispatch["send"], true, "{dispatch}");
    p.all("admin", "REVOKE EXECUTE TASK ON ACCOUNT FROM ROLE analyst");
    let denied = p.account.task_prepare(&run_sent).unwrap_err();
    assert_eq!(
        denied.code,
        shirokuma_core::error::ErrorCode::InsufficientPrivileges
    );
    let recovery = p.account.task_recovery(&run_sent).unwrap();
    assert_eq!(recovery["kind"], "reconcile", "{recovery}");
    assert_eq!(
        recovery["intent"]["operation"].as_str().unwrap(),
        format!("{:032x}", run_sent.0)
    );
    let epoch = recovery["epoch"].as_u64().unwrap() as u32;
    // Neither skip nor fail may bypass an unsettled sent operation.
    let before = p.log.len();
    p.apply(Entry::TaskStep {
        run: run_sent,
        action: TaskStepAction::Skip,
        now: 2020,
    })
    .unwrap();
    assert_eq!(
        p.log.len(),
        before,
        "skip must not skip an unsettled operation"
    );
    p.apply(Entry::TaskStep {
        run: run_sent,
        action: TaskStepAction::Fail {
            code: "INSUFFICIENT_PRIVILEGES".into(),
        },
        now: 2021,
    })
    .unwrap();
    assert_eq!(p.log.len(), before, "fail must not overwrite a sent intent");
    assert_eq!(p.account.task_get(&run_sent).unwrap()["state"], "RUNNING");
    let proof = json!({
        "kind": "committed",
        "version": {
            "table_uuid": "00000000-0000-0000-0000-000000000060",
            "schema_id": 0,
            "snapshot_id": 9007199254740996_i64
        }
    })
    .to_string();
    let recorded = p
        .apply(Entry::InsertStep {
            session,
            operation: run_sent,
            epoch,
            action: shirokuma_adapters_cloudflare::account::InsertAction::Proof { proof },
            now: 2030,
        })
        .unwrap();
    assert_eq!(recorded["state"], "COMMITTED", "{recorded}");
    assert_eq!(p.account.task_get(&run_sent).unwrap()["state"], "SUCCEEDED");
    let replayed = replay(&p.log);
    assert_eq!(
        replayed.task_get(&run_sent).unwrap(),
        p.account.task_get(&run_sent).unwrap()
    );

    // Unsent prepared operation: administrator reconciliation records FAILED in task history.
    p.all("admin", "GRANT EXECUTE TASK ON ACCOUNT TO ROLE analyst");
    let run_unsent = parse_uuid_u128(
        p.sql("analyst", "EXECUTE TASK analyst_unsent").unwrap()["task_runs"][0]
            .as_str()
            .unwrap(),
    );
    let session_unsent = format!("task:{:032x}", run_unsent.0);
    let _ = admit_prepared_task_insert(
        &mut p,
        &session_unsent,
        run_unsent,
        body,
        "00000000-0000-0000-0000-000000000061",
        9007199254740997,
        2100,
    );
    let reconciled = p
        .sql(
            "admin",
            &format!("ALTER OPERATION '{}' RECONCILE", uuid_string(run_unsent.0)),
        )
        .unwrap();
    assert_eq!(reconciled["rows"]["rows"][0][1], "FAILED");
    let failed = p.account.task_get(&run_unsent).unwrap();
    assert_eq!(failed["state"], "FAILED");
    assert!(failed["error_code"].is_string());

    // Revocation after preparation but before Claim must fail the run without sending.
    let run_revoked = parse_uuid_u128(
        p.sql("analyst", "EXECUTE TASK analyst_revoked").unwrap()["task_runs"][0]
            .as_str()
            .unwrap(),
    );
    let session_revoked = format!("task:{:032x}", run_revoked.0);
    let epoch = admit_prepared_task_insert(
        &mut p,
        &session_revoked,
        run_revoked,
        body,
        "00000000-0000-0000-0000-000000000062",
        9007199254740998,
        2200,
    );
    p.all("admin", "REVOKE EXECUTE TASK ON ACCOUNT FROM ROLE analyst");
    assert_eq!(
        p.account.task_prepare(&run_revoked).unwrap_err().code,
        shirokuma_core::error::ErrorCode::InsufficientPrivileges
    );
    assert_eq!(
        p.apply(Entry::InsertStep {
            session: session_revoked.clone(),
            operation: run_revoked,
            epoch,
            action: shirokuma_adapters_cloudflare::account::InsertAction::Claim,
            now: 2205,
        })
        .unwrap_err(),
        "INSUFFICIENT_PRIVILEGES"
    );
    p.apply(Entry::TaskStep {
        run: run_revoked,
        action: TaskStepAction::Fail {
            code: "INSUFFICIENT_PRIVILEGES".into(),
        },
        now: 2210,
    })
    .unwrap();
    assert_eq!(p.account.task_get(&run_revoked).unwrap()["state"], "FAILED");
    let late = p.apply(Entry::InsertStep {
        session: session_revoked,
        operation: run_revoked,
        epoch,
        action: shirokuma_adapters_cloudflare::account::InsertAction::Claim,
        now: 2211,
    });
    assert!(late.is_err(), "a failed run must not be sent: {late:?}");
}

#[test]
fn execute_resends_and_replay_keep_exact_reply_changed_and_version() {
    let mut p = setup();
    let now = 1_800_000_000_000_i64;
    let ms = now as u128;

    // 成功した制御操作は、初回の応答・changed・版をそのまま残し、再送では記録も版も増やさない。
    let create = Entry::Execute {
        ddl_v2: true,
        session: "admin".into(),
        sql: "CREATE ROLE resend_ok".into(),
        operation: op_id(ms, 1),
        seed: p.next(),
        now,
        client_operation: true,
    };
    let version = p.account.version();
    let first = p.account.apply(&create).unwrap();
    assert!(first.changed);
    assert!(first.reply.get("operation").is_some());
    assert_eq!(p.account.version(), version + 1);
    p.log.push(create.clone());
    let again = p.account.apply(&create).unwrap();
    assert!(!again.changed);
    assert_eq!(again.reply, first.reply);
    assert_eq!(p.account.version(), version + 1);

    // 失敗した制御操作も不成立として記録し、同じIDの再送は同じエラー応答を返す。
    let fail = Entry::Execute {
        ddl_v2: true,
        session: "admin".into(),
        sql: "CREATE ROLE resend_ok".into(),
        operation: op_id(ms, 2),
        seed: p.next(),
        now,
        client_operation: true,
    };
    let version = p.account.version();
    let failed = p.account.apply(&fail).unwrap();
    assert!(failed.changed);
    assert_eq!(failed.reply["error"]["code"], "OBJECT_ALREADY_EXISTS");
    assert_eq!(p.account.version(), version + 1);
    p.log.push(fail.clone());
    let failed_again = p.account.apply(&fail).unwrap();
    assert!(!failed_again.changed);
    assert_eq!(failed_again.reply, failed.reply);
    assert_eq!(p.account.version(), version + 1);

    // 記録から作り直した写しでも、初回の応答と版が同じで、再送は最初の応答を返す。
    let mut replica = replay(&p.log);
    assert_eq!(replica.version(), p.account.version());
    let version = replica.version();
    let replayed_ok = replica.apply(&create).unwrap();
    assert!(!replayed_ok.changed);
    assert_eq!(replayed_ok.reply, first.reply);
    let replayed_fail = replica.apply(&fail).unwrap();
    assert!(!replayed_fail.changed);
    assert_eq!(replayed_fail.reply, failed.reply);
    assert_eq!(replica.version(), version);
}

#[test]
fn failed_execute_leaves_session_and_catalog_unchanged() {
    let mut p = setup();
    p.all("admin", "USE WAREHOUSE wh; USE SCHEMA sales.raw");
    let before_session = p.account.session_info("admin").unwrap();
    let before_databases = rows(&p.sql("admin", "SHOW DATABASES").unwrap());
    let now = 1_800_000_000_000_i64;
    let before_version = p.account.version();

    // クライアントの操作IDで失敗した文は、不成立だけを記録し、セッションとカタログは変えない。
    let fail = Entry::Execute {
        ddl_v2: true,
        session: "admin".into(),
        sql: "CREATE DATABASE sales".into(),
        operation: op_id(now as u128, 10),
        seed: p.next(),
        now,
        client_operation: true,
    };
    let applied = p.account.apply(&fail).unwrap();
    assert!(applied.changed);
    assert_eq!(applied.reply["error"]["code"], "OBJECT_ALREADY_EXISTS");
    p.log.push(fail);
    assert_eq!(p.account.version(), before_version + 1);
    assert_eq!(p.account.session_info("admin").unwrap(), before_session);
    assert_eq!(
        rows(&p.sql("admin", "SHOW DATABASES").unwrap()),
        before_databases
    );

    // クライアントの操作IDでない失敗は記録せず、版も変えない（セッションは元に戻す）。
    let before_version = p.account.version();
    let edge_fail = Entry::Execute {
        ddl_v2: true,
        session: "admin".into(),
        sql: "CREATE DATABASE sales".into(),
        operation: op_id(now as u128, 11),
        seed: p.next(),
        now,
        client_operation: false,
    };
    let err = p.account.apply(&edge_fail).unwrap_err();
    assert_eq!(err.code.as_str(), "OBJECT_ALREADY_EXISTS");
    assert_eq!(p.account.version(), before_version);
    assert_eq!(p.account.session_info("admin").unwrap(), before_session);
    assert_eq!(
        rows(&p.sql("admin", "SHOW DATABASES").unwrap()),
        before_databases
    );
}

#[test]
fn execute_operation_id_rejects_statement_and_role_context_changes() {
    let mut p = setup();
    p.all(
        "admin",
        "CREATE ROLE ctxrole; GRANT ROLE ctxrole TO USER admin",
    );
    let now = 1_800_000_000_000_i64;
    let ms = now as u128;
    let id = op_id(ms, 20);
    let sql = "CREATE ROLE ctx_target";
    let first = sql_op(&mut p, "admin", sql, id, true, now).unwrap();
    assert!(first.get("operation").is_some());
    assert_eq!(
        sql_op(&mut p, "admin", "CREATE ROLE ctx_other", id, true, now).unwrap_err(),
        "OPERATION_ID_CONFLICT"
    );
    // 主ロールが違えば、同じ文でも同じ操作IDとして受け付けない。
    p.all("admin", "USE ROLE ctxrole");
    assert_eq!(
        sql_op(&mut p, "admin", sql, id, true, now).unwrap_err(),
        "OPERATION_ID_CONFLICT"
    );
    p.all("admin", "USE ROLE ACCOUNTADMIN");
    // セカンダリロールの文脈も操作IDの同一性に含める（既定は ALL）。
    p.all("admin", "USE SECONDARY ROLES NONE");
    assert_eq!(
        sql_op(&mut p, "admin", sql, id, true, now).unwrap_err(),
        "OPERATION_ID_CONFLICT"
    );
    p.all("admin", "USE SECONDARY ROLES ALL");
    let again = sql_op(&mut p, "admin", sql, id, true, now + 1).unwrap();
    assert_eq!(again, first);
}

#[test]
fn legacy_format_uses_microsecond_ledger_time_and_falls_back_for_edge_operation_ids() {
    let mut p = account_with_format(0);
    p.open("admin", "ADMIN");
    let now = 1_800_000_000_000_i64;

    // 古いエッジが作った形の不正な操作IDは、記録せずに実行する。
    let unrecorded = Entry::Execute {
        ddl_v2: true,
        session: "admin".into(),
        sql: "CREATE ROLE legacy_unrecorded".into(),
        operation: U128(5),
        seed: p.next(),
        now,
        client_operation: false,
    };
    let applied = p.account.apply(&unrecorded).unwrap();
    assert!(applied.changed);
    assert!(applied.reply.get("operation").is_none());
    p.log.push(unrecorded);
    let version = p.account.version();
    // クライアントの操作IDなら同じ不正なIDを拒否し、版も変えない。
    let rejected = Entry::Execute {
        ddl_v2: true,
        session: "admin".into(),
        sql: "CREATE ROLE legacy_client".into(),
        operation: U128(5),
        seed: p.next(),
        now,
        client_operation: true,
    };
    let err = p.account.apply(&rejected).unwrap_err();
    assert_eq!(err.code.as_str(), "INVALID_PARAMETER_VALUE");
    assert_eq!(p.account.version(), version);

    // 記録形式0でも、台帳の時刻は本当のマイクロ秒（now * 1000）。
    let id = op_id(now as u128, 1);
    let recorded = sql_op(
        &mut p,
        "admin",
        "CREATE ROLE legacy_recorded",
        id,
        true,
        now,
    )
    .unwrap();
    let operation = recorded["operation"].as_str().unwrap();
    let shown = sql_op(
        &mut p,
        "admin",
        &format!("SHOW OPERATIONS ID = '{operation}'"),
        op_id(now as u128, 2),
        false,
        now,
    )
    .unwrap();
    let row = rows(&shown).remove(0);
    assert_eq!(row[3], json!(now.saturating_mul(1000)));
    assert_eq!(row[4], json!(now.saturating_mul(1000)));
    let replica = replay(&p.log);
    assert_eq!(replica.version(), p.account.version());
}

#[test]
fn execute_columns_resends_and_replays_across_context_privilege_and_decision() {
    let mut p = setup();
    p.all(
        "admin",
        "USE WAREHOUSE wh;
         CREATE TABLE sales.raw.cols (id NUMBER);
         GRANT SELECT ON TABLE sales.raw.cols TO ROLE analyst;
         GRANT OWNERSHIP ON TABLE sales.raw.cols TO ROLE analyst COPY CURRENT GRANTS;
         CREATE SCHEMA sales.other;
         GRANT USAGE ON SCHEMA sales.other TO ROLE analyst",
    );
    let now = 1_800_000_000_000_i64;
    let ms = now as u128;
    let sql = "ALTER TABLE cols ADD COLUMN extra BIGINT";
    let op = op_id(ms, 30);
    let entry = Entry::ExecuteColumns {
        ddl_v2: true,
        session: "analyst".into(),
        sql: sql.into(),
        operation: op,
        seed: p.next(),
        now,
        client_operation: true,
    };
    // ExecuteColumns はクライアントでなくても、受け付けられない操作IDを記録せず実行しない。
    let invalid = Entry::ExecuteColumns {
        ddl_v2: true,
        session: "analyst".into(),
        sql: sql.into(),
        operation: U128(5),
        seed: p.next(),
        now,
        client_operation: false,
    };
    let version = p.account.version();
    let err = p.account.apply(&invalid).unwrap_err();
    assert_eq!(err.code.as_str(), "INVALID_PARAMETER_VALUE");
    assert_eq!(p.account.version(), version);

    let version = p.account.version();
    let first = p.account.apply(&entry).unwrap();
    assert!(first.changed);
    assert_eq!(p.account.version(), version + 1);
    assert_eq!(first.reply["kind"], "column_step");
    assert_eq!(first.reply["warehouse"], json!(wid(&p.account, "WH")));
    p.log.push(entry.clone());
    let mut expected_pending = first.reply.clone();
    expected_pending["plan"] = Json::Null;
    let version = p.account.version();
    let pending = p.account.apply(&entry).unwrap();
    assert!(!pending.changed);
    assert_eq!(pending.reply, expected_pending);
    assert_eq!(p.account.version(), version);

    // 権限変更前の未決定状態でも、記録から作り直した写しの再送は同じ保留応答を返す。
    let mut replica = replay(&p.log);
    assert_eq!(replica.version(), p.account.version());
    let version = replica.version();
    let replayed_pending = replica.apply(&entry).unwrap();
    assert!(!replayed_pending.changed);
    assert_eq!(replayed_pending.reply, expected_pending);
    assert_eq!(replica.version(), version);

    // 現在のスキーマ文脈が変われば、同じ文・同じIDでも別の要求として拒否する。
    p.all("analyst", "USE SCHEMA sales.other");
    let version = p.account.version();
    let conflict = p.account.apply(&entry).unwrap_err();
    assert_eq!(conflict.code.as_str(), "OPERATION_ID_CONFLICT");
    assert_eq!(p.account.version(), version);
    p.all("analyst", "USE SCHEMA sales.raw");

    // 権限が変わっても、保留中の同じIDの再送は最初の保留応答を返す。
    p.all(
        "admin",
        "GRANT OWNERSHIP ON TABLE sales.raw.cols TO ROLE ACCOUNTADMIN COPY CURRENT GRANTS",
    );
    let version = p.account.version();
    let pending_after = p.account.apply(&entry).unwrap();
    assert!(!pending_after.changed);
    assert_eq!(pending_after.reply, expected_pending);
    assert_eq!(p.account.version(), version);
    // 新しい操作IDの送信は、現在の権限で拒否する（記録も版も変えない）。
    let denied = Entry::ExecuteColumns {
        ddl_v2: true,
        session: "analyst".into(),
        sql: sql.into(),
        operation: op_id(ms, 31),
        seed: p.next(),
        now,
        client_operation: true,
    };
    let version = p.account.version();
    let err = p.account.apply(&denied).unwrap_err();
    assert_eq!(err.code.as_str(), "INSUFFICIENT_PRIVILEGES");
    assert_eq!(p.account.version(), version);

    // 失敗で決定した後は、同じIDの再送がそのエラー応答を返す。
    let claim = Entry::ClaimColumns {
        operation: op,
        plan: None,
        failure: None,
        now,
    };
    let claimed = p.account.apply(&claim).unwrap();
    assert!(claimed.changed);
    assert_eq!(claimed.reply["error"]["code"], "INSUFFICIENT_PRIVILEGES");
    p.log.push(claim);
    let version = p.account.version();
    let decided = p.account.apply(&entry).unwrap();
    assert!(!decided.changed);
    assert_eq!(decided.reply, claimed.reply);
    assert_eq!(p.account.version(), version);

    let mut decided_replica = replay(&p.log);
    assert_eq!(decided_replica.version(), p.account.version());
    let version = decided_replica.version();
    let replayed = decided_replica.apply(&entry).unwrap();
    assert!(!replayed.changed);
    assert_eq!(replayed.reply, claimed.reply);
    assert_eq!(decided_replica.version(), version);
}
