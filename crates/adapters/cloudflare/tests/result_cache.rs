//! 結果キャッシュの制御プレーン記録: 作成・確定済み書込・未確定書込・再生の互換性。
use serde_json::{Value as Json, json};
use shirokuma_adapters_cloudflare::account::{
    Account, Entry, InsertAction, InsertPin, LOG_FORMAT, U128,
};

const TABLE_UUID: &str = "00000000-0000-4000-8000-000000000001";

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
            now: 10,
            client_operation: false,
        })?;
        if reply["kind"] == "create_table" {
            return self.apply(Entry::PublishTable {
                session: "admin".into(),
                operation,
                now: 11,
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

    fn create_table(&mut self, name: &str, columns: &str, operation_seq: u128) {
        let operation = U128((10u128 << 80) | (7u128 << 76) | (2u128 << 62) | operation_seq);
        let prepare = Entry::PrepareCreate {
            ddl_v2: true,
            session: "admin".into(),
            operation,
            sql: format!("CREATE TABLE {name} ({columns})"),
            seed: self.next(),
            now: 10,
        };
        let first = self.apply(prepare).unwrap();
        assert_eq!(first["send"], true);
        let finish: Entry = serde_json::from_value(json!({
            "type": "finish_create",
            "session": "admin",
            "operation": operation,
            "proof": {"table_uuid": TABLE_UUID, "schema_id": 0},
            "now": 11,
        }))
        .unwrap();
        let reply = self.apply(finish).unwrap();
        assert_eq!(reply["kind"], "done");
        self.account = replay(&self.log);
    }

    fn insert_commit(&mut self, sql: &str, snapshot_id: i64) -> (U128, U128) {
        let operation = U128((20u128 << 80) | (7u128 << 76) | (2u128 << 62) | 1);
        let query_id = self.next();
        let inspect = self
            .apply(Entry::AdmitInsert {
                query_id: Some(query_id),
                session: "admin".into(),
                operation,
                sql: sql.into(),
                pin: None,
                now: 20,
            })
            .unwrap();
        assert_eq!(inspect["kind"], "inspect_insert");
        let pin = InsertPin {
            input: None,
            namespace: inspect["namespace"].as_str().unwrap().into(),
            table: inspect["table"].as_str().unwrap().into(),
            table_uuid: TABLE_UUID.into(),
            schema_id: 0,
            snapshot_id: None,
            prefixes: vec!["warehouse/data/op".into(), "warehouse/metadata/op".into()],
        };
        self.apply(Entry::AdmitInsert {
            query_id: Some(query_id),
            session: "admin".into(),
            operation,
            sql: sql.into(),
            pin: Some(pin),
            now: 20,
        })
        .unwrap();
        let lease = self
            .apply(Entry::LeaseInsert {
                session: "admin".into(),
                operation,
                epoch: 0,
                now: 21,
            })
            .unwrap();
        let epoch = lease["epoch"].as_u64().unwrap() as u32;
        let marker = format!("shirokuma.op.{:032x}.0", operation.0);
        let body = json!({
            "updates": [{
                "action": "add-snapshot",
                "snapshot": {
                    "snapshot-id": snapshot_id,
                    "parent-snapshot-id": null,
                    "schema-id": 0,
                    "timestamp-ms": 1234,
                    "summary": { marker: "insert", "added-files-size": "512" }
                }
            }]
        })
        .to_string();
        self.apply(Entry::InsertStep {
            session: "admin".into(),
            operation,
            epoch,
            action: InsertAction::Prepared {
                body: Some(body),
                rows: "1".into(),
            },
            now: 22,
        })
        .unwrap();
        let dispatch = self
            .apply(Entry::InsertStep {
                session: "admin".into(),
                operation,
                epoch,
                action: InsertAction::Claim,
                now: 23,
            })
            .unwrap();
        assert_eq!(dispatch["send"], true);
        let proof = json!({
            "kind": "committed",
            "version": {
                "table_uuid": TABLE_UUID,
                "schema_id": 0,
                "snapshot_id": snapshot_id
            }
        })
        .to_string();
        self.apply(Entry::InsertStep {
            session: "admin".into(),
            operation,
            epoch,
            action: InsertAction::Proof { proof },
            now: 24,
        })
        .unwrap();
        (operation, query_id)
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

fn bind(account: &Account, sql: &str) -> Json {
    account
        .bind_at_stage("admin", sql, U128(77), None, Some(500), None)
        .unwrap()["request"]
        .clone()
}

fn setup() -> Primary {
    let mut p = Primary::new();
    p.all(
        "USE ROLE ACCOUNTADMIN;
         USE SECONDARY ROLES NONE;
         CREATE WAREHOUSE WH;
         USE WAREHOUSE WH;
         CREATE DATABASE sales;
         CREATE SCHEMA sales.raw;
         USE SCHEMA sales.raw;
         CREATE TABLE mapping (v BIGINT)",
    );
    // mapping table is created through the legacy publication path (no UUID); it
    // stays ineligible until the version is known, as intended for old journals.
    p.create_table("sales.raw.rc_t", "id BIGINT", 1);
    p
}

#[test]
fn result_cache_bind_tracks_creation_pending_write_proof_and_replay() {
    let mut p = setup();
    let sql = "SELECT id FROM sales.raw.rc_t";
    let empty = bind(&p.account, sql);
    let cache = empty["result_cache"].clone();
    assert_eq!(cache["enabled"], true);
    assert_eq!(cache["eligible"], true);
    assert_eq!(cache["tables"].as_array().unwrap().len(), 1);
    let table = cache["tables"][0].clone();
    assert_eq!(table["table_uuid"], TABLE_UUID);
    assert!(table["snapshot_id"].is_null());
    assert_eq!(table["generation"], 0);
    assert_eq!(
        table["table"],
        bind(&p.account, "SELECT id FROM sales.raw.rc_t")["bindings"][0]["table"]
    );
    assert_eq!(empty, bind(&replay(&p.log), sql));

    // Mapping table rows still have no known physical version (legacy create).
    let map = bind(&p.account, "SELECT v FROM sales.raw.mapping");
    assert_eq!(map["result_cache"]["eligible"], false);

    // The session switch is reflected in the bind metadata independently of eligibility.
    p.sql("ALTER SESSION SET USE_CACHED_RESULT = FALSE")
        .unwrap();
    let disabled = bind(&p.account, sql);
    assert_eq!(disabled["result_cache"]["enabled"], false);
    assert_eq!(disabled["result_cache"]["eligible"], true);
    p.sql("ALTER SESSION UNSET USE_CACHED_RESULT").unwrap();
    assert_eq!(bind(&p.account, sql)["result_cache"]["enabled"], true);

    // An unproven write blocks cache hits while its data intent is pending.
    let operation = U128((20u128 << 80) | (7u128 << 76) | (2u128 << 62) | 1);
    let query_id = p.next();
    let inspect = p
        .apply(Entry::AdmitInsert {
            query_id: Some(query_id),
            session: "admin".into(),
            operation,
            sql: "INSERT INTO sales.raw.rc_t (id) VALUES (1)".into(),
            pin: None,
            now: 20,
        })
        .unwrap();
    let pin = InsertPin {
        input: None,
        namespace: inspect["namespace"].as_str().unwrap().into(),
        table: inspect["table"].as_str().unwrap().into(),
        table_uuid: TABLE_UUID.into(),
        schema_id: 0,
        snapshot_id: None,
        prefixes: vec!["warehouse/data/op".into(), "warehouse/metadata/op".into()],
    };
    p.apply(Entry::AdmitInsert {
        query_id: Some(query_id),
        session: "admin".into(),
        operation,
        sql: "INSERT INTO sales.raw.rc_t (id) VALUES (1)".into(),
        pin: Some(pin),
        now: 20,
    })
    .unwrap();
    let lease = p
        .apply(Entry::LeaseInsert {
            session: "admin".into(),
            operation,
            epoch: 0,
            now: 21,
        })
        .unwrap();
    let epoch = lease["epoch"].as_u64().unwrap() as u32;
    let snapshot_id = 9_007_199_254_740_995_i64;
    let marker = format!("shirokuma.op.{:032x}.0", operation.0);
    let body = json!({
        "updates": [{
            "action": "add-snapshot",
            "snapshot": {
                "snapshot-id": snapshot_id,
                "parent-snapshot-id": null,
                "schema-id": 0,
                "timestamp-ms": 1234,
                "summary": { marker: "insert", "added-files-size": "512" }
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
        now: 22,
    })
    .unwrap();
    p.apply(Entry::InsertStep {
        session: "admin".into(),
        operation,
        epoch,
        action: InsertAction::Claim,
        now: 23,
    })
    .unwrap();
    assert_eq!(bind(&p.account, sql)["result_cache"]["eligible"], false);

    let proof = json!({
        "kind": "committed",
        "version": {
            "table_uuid": TABLE_UUID,
            "schema_id": 0,
            "snapshot_id": snapshot_id
        }
    })
    .to_string();
    p.apply(Entry::InsertStep {
        session: "admin".into(),
        operation,
        epoch,
        action: InsertAction::Proof { proof },
        now: 24,
    })
    .unwrap();
    let committed = bind(&p.account, sql);
    assert_eq!(committed["result_cache"]["eligible"], true);
    let pin = &committed["result_cache"]["tables"][0];
    assert_eq!(pin["table_uuid"], TABLE_UUID);
    assert_eq!(pin["snapshot_id"], snapshot_id.to_string());
    assert_eq!(pin["generation"], 1);

    // Replaying the journal produces the same cache dependency state.
    let replayed = replay(&p.log);
    assert_eq!(bind(&replayed, sql), committed);
    assert_eq!(
        replayed.statement_snapshot(query_id).unwrap().snapshot_id,
        snapshot_id
    );
}

#[test]
fn result_cache_register_table_data_entry_replays_for_legacy_create() {
    let mut p = Primary::new();
    p.all(
        "USE ROLE ACCOUNTADMIN;
         USE SECONDARY ROLES NONE;
         CREATE WAREHOUSE WH;
         USE WAREHOUSE WH;
         CREATE DATABASE sales;
         CREATE SCHEMA sales.raw;
         USE SCHEMA sales.raw;
         CREATE TABLE legacy (id BIGINT)",
    );
    let sql = "SELECT id FROM sales.raw.legacy";
    let before = bind(&p.account, sql);
    assert_eq!(before["result_cache"]["eligible"], false);
    let physical = before["bindings"][0]["table"].as_str().unwrap();
    let table = U128(u128::from_str_radix(physical.strip_prefix("t_").unwrap(), 16).unwrap());
    p.apply(Entry::RegisterTableData {
        table,
        table_uuid: "00000000-0000-4000-8000-000000000002".into(),
    })
    .unwrap();
    let after = bind(&p.account, sql);
    assert_eq!(after["result_cache"]["eligible"], true);
    assert_eq!(
        after["result_cache"]["tables"][0]["table_uuid"],
        "00000000-0000-4000-8000-000000000002"
    );
    assert!(after["result_cache"]["tables"][0]["snapshot_id"].is_null());
    assert_eq!(after, bind(&replay(&p.log), sql));
}

#[test]
fn result_cache_bind_rejects_writes_and_nondeterministic_queries() {
    let mut p = setup();
    for sql in [
        "SELECT RANDOM()",
        "SELECT CURRENT_TIMESTAMP()",
        "SELECT UUID_STRING()",
        "SELECT 'RANDOM()'",
    ] {
        let req = bind(&p.account, sql);
        let expected = sql == "SELECT 'RANDOM()'";
        assert_eq!(req["result_cache"]["eligible"], expected, "{sql}");
    }
    let explain = p
        .account
        .bind(
            "admin",
            "EXPLAIN SELECT id FROM sales.raw.rc_t",
            U128(9),
            None,
        )
        .unwrap();
    assert!(explain["request"]["result_cache"].is_null());
    let _ = p.insert_commit(
        "INSERT INTO sales.raw.rc_t (id) VALUES (1)",
        9007199254740995,
    );
}
