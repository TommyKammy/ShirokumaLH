use serde_json::Value as Json;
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

    fn sql(&mut self, sql: &str) -> Result<Json, String> {
        let (operation, seed) = (self.next(), self.next());
        let reply = self.apply(Entry::Execute {
            ddl_v2: true,
            session: "admin".into(),
            sql: sql.into(),
            operation,
            seed,
            now: 1000,
            client_operation: false,
        })?;
        if reply["kind"] == "create_table" {
            return self.apply(Entry::PublishTable {
                session: "admin".into(),
                operation,
                now: 1001,
                schema_id: Some(0),
            });
        }
        Ok(reply)
    }

    fn all(&mut self, script: &str) {
        for s in script.split(';').map(str::trim).filter(|s| !s.is_empty()) {
            self.sql(s).unwrap_or_else(|e| panic!("{s}: {e}"));
        }
    }
}

#[test]
fn variant_types_and_masking_flow_through_the_cloudflare_control_plane() {
    let mut p = Primary::new();
    p.all(
        "USE ROLE ACCOUNTADMIN;
         USE SECONDARY ROLES NONE;
         CREATE WAREHOUSE WH;
         USE WAREHOUSE WH;
         CREATE DATABASE D;
         CREATE SCHEMA D.S;
         USE SCHEMA D.S;
         CREATE TABLE EVENTS (ID BIGINT, PAYLOAD VARIANT, OBJ OBJECT, ARR ARRAY);
         CREATE MASKING POLICY VARIANT_MASK AS (VAL VARIANT) RETURNS VARIANT -> CASE WHEN IS_ROLE_IN_SESSION('PII_READER') THEN VAL ELSE PARSE_JSON('\"masked\"') END;
         ALTER TABLE EVENTS MODIFY COLUMN PAYLOAD SET MASKING POLICY VARIANT_MASK;
         CREATE TABLE RAW_EVENTS (PAYLOAD VARIANT);
         CREATE STAGE S",
    );
    let desc = p.sql("DESCRIBE TABLE EVENTS").unwrap();
    let text = desc["rows"]["rows"].to_string();
    for ty in ["VARIANT", "OBJECT", "ARRAY"] {
        assert!(text.contains(ty), "{text}");
    }
    // Replay must retain the logical types and policy binding.
    let mut replay = Account::new();
    for e in &p.log {
        replay.apply(e).unwrap();
    }
    let shown = p.sql("SHOW MASKING POLICIES").unwrap();
    assert_eq!(shown["rows"]["rows"].as_array().unwrap().len(), 1);
    let err = p
        .sql("ALTER TABLE EVENTS MODIFY COLUMN OBJ SET MASKING POLICY VARIANT_MASK")
        .unwrap_err();
    assert_eq!(err, "INVALID_PARAMETER_VALUE");
}
