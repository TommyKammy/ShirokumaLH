//! タグとタグベースのマスキングの Account 台帳・再プレイ・束縛（仕様書 §9.10.1）。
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
        p.apply(Entry::OpenSession {
            key: "admin".into(),
            user: "ADMIN".into(),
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
        if a.changed {
            self.log.push(entry);
        }
        if let Some(err) = a.reply.get("error") {
            return Err(err["code"].as_str().unwrap().to_string());
        }
        Ok(a.reply)
    }

    fn sql_at(&mut self, sql: &str, now: i64) -> Result<Json, String> {
        let (operation, seed) = (self.next(), self.next());
        let reply = self.apply(Entry::Execute {
            ddl_v2: true,
            session: "admin".into(),
            sql: sql.into(),
            operation,
            seed,
            now,
            client_operation: false,
        })?;
        if reply["kind"] == "create_table" {
            return self.apply(Entry::PublishTable {
                session: "admin".into(),
                operation,
                now: now + 1,
                schema_id: Some(0),
            });
        }
        Ok(reply)
    }

    fn sql(&mut self, sql: &str) -> Result<Json, String> {
        self.sql_at(sql, 1000)
    }

    fn all(&mut self, script: &str) {
        for s in script.split(';').map(str::trim).filter(|s| !s.is_empty()) {
            self.sql(s).unwrap_or_else(|e| panic!("{s}: {e}"));
        }
    }
}

fn replay(log: &[Entry]) -> Account {
    let mut a = Account::new();
    for e in log {
        let applied = a.apply(e).unwrap();
        assert!(applied.changed, "replayed entry must change: {e:?}");
    }
    a
}

#[test]
fn tag_masking_binds_and_replays_from_the_account_log() {
    let mut p = Primary::new();
    p.all(
        "USE ROLE ACCOUNTADMIN;
         CREATE WAREHOUSE WH;
         USE WAREHOUSE WH;
         CREATE DATABASE DB;
         CREATE SCHEMA DB.S;
         USE SCHEMA DB.S;
         CREATE TABLE T (ID NUMBER, EMAIL VARCHAR, NOTE VARCHAR);
         CREATE MASKING POLICY HIDE AS (v VARCHAR) RETURNS VARCHAR -> '***';
         CREATE TAG SENSITIVITY;
         ALTER TABLE T SET TAG SENSITIVITY = 'internal';
         ALTER TABLE T MODIFY COLUMN EMAIL SET TAG SENSITIVITY = 'pii';
         ALTER TAG SENSITIVITY SET MASKING POLICY HIDE",
    );
    let bound = p
        .account
        .bind("admin", "SELECT ID, EMAIL FROM T", U128(5), None)
        .unwrap();
    let masks = bound["request"]["bindings"][0]["policies"]["masks"]
        .as_array()
        .expect("tag masks bound");
    let columns: Vec<&str> = masks
        .iter()
        .map(|m| m["column"].as_str().unwrap())
        .collect();
    assert_eq!(columns, ["EMAIL", "NOTE"]);
    assert!(masks.iter().all(|m| m["policy"] == "DB.S.HIDE"));

    let replica = replay(&p.log);
    let bound_again = replica
        .bind("admin", "SELECT EMAIL FROM T", U128(6), None)
        .unwrap();
    assert_eq!(
        bound_again["request"]["bindings"][0]["policies"]["masks"][0]["column"],
        json!("EMAIL")
    );
    let tags = replica.bind("admin", "SHOW TAGS", U128(7), None).unwrap();
    assert_eq!(tags["rows"]["rows"][0][1], json!("SENSITIVITY"));

    // 使用中のタグは DROP できず、解除後だけ削除できる。
    assert_eq!(
        p.sql("DROP TAG SENSITIVITY").unwrap_err(),
        "OBJECT_HAS_DEPENDENTS"
    );
    p.all(
        "ALTER TABLE T MODIFY COLUMN EMAIL UNSET TAG SENSITIVITY;
         ALTER TABLE T UNSET TAG SENSITIVITY;
         ALTER TAG SENSITIVITY UNSET MASKING POLICY HIDE;
         DROP TAG SENSITIVITY",
    );
    let after = p
        .account
        .bind("admin", "SELECT * FROM T", U128(8), None)
        .unwrap();
    assert!(after["request"]["bindings"][0]["policies"].is_null());
}
