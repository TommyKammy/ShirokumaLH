//! Regression coverage for plan 3A-03: unsettled operation recovery.
use std::collections::BTreeSet;

use serde_json::{Value as Json, json};
use shirokuma_adapters_cloudflare::account::{
    Account, CtasStep, Entry, ExportResult, InsertAction, InsertPin, LOG_FORMAT, U128, uuid_string,
};

const NOW: i64 = 1_800_000_000_000;

fn op_id(ms: i64, serial: u128) -> U128 {
    U128(((ms as u128) << 80) | (7u128 << 76) | (2u128 << 62) | (serial & ((1u128 << 62) - 1)))
}

struct Primary {
    account: Account,
    log: Vec<Entry>,
    serial: u128,
}

impl Primary {
    fn new() -> Primary {
        let mut p = Primary {
            account: Account::new(),
            log: Vec::new(),
            serial: 0,
        };
        p.apply(Entry::Bootstrap {
            account: "ACME".into(),
            admin_user: "ADMIN".into(),
            issuer: "test".into(),
            seed: U128(0xabc << 64),
            now: NOW - 100,
            setup_credential: false,
            format: LOG_FORMAT,
            admin_subject: None,
        });
        p.apply(Entry::OpenSession {
            key: "admin".into(),
            user: "ADMIN".into(),
        });
        p
    }

    fn next_op(&mut self, now: i64) -> U128 {
        self.serial += 1;
        op_id(now, self.serial)
    }

    fn seed(&mut self) -> U128 {
        self.serial += 1;
        U128((self.serial << 96) | self.serial)
    }

    fn apply(&mut self, entry: Entry) -> Json {
        let applied = self.account.apply(&entry).expect("entry must apply");
        if applied.changed {
            self.log.push(entry);
        }
        applied.reply
    }

    fn try_apply(&mut self, entry: Entry) -> Result<Json, String> {
        let applied = self
            .account
            .apply(&entry)
            .map_err(|e| e.code.as_str().to_string())?;
        if applied.changed {
            self.log.push(entry);
        }
        if let Some(err) = applied.reply.get("error") {
            return Err(err["code"].as_str().unwrap().to_string());
        }
        Ok(applied.reply)
    }

    fn sql(&mut self, sql: &str) -> Result<Json, String> {
        let operation = self.next_op(NOW);
        let seed = self.seed();
        let reply = self.try_apply(Entry::Execute {
            ddl_v2: true,
            session: "admin".into(),
            sql: sql.into(),
            operation,
            seed,
            now: NOW,
            client_operation: false,
        })?;
        if reply["kind"] == "create_table" {
            let table_hex = reply["pending"]["table"].as_str().unwrap();
            let table = U128(u128::from_str_radix(table_hex, 16).unwrap());
            self.try_apply(Entry::PublishTable {
                session: "admin".into(),
                operation,
                now: NOW + 1,
                schema_id: Some(0),
            })?;
            self.try_apply(Entry::RegisterTableData {
                table,
                table_uuid: uuid_string(operation.0),
            })?;
            return Ok(reply);
        }
        Ok(reply)
    }

    fn all(&mut self, script: &str) {
        for sql in script.split(';').map(str::trim).filter(|s| !s.is_empty()) {
            self.sql(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
    }

    fn reconcile_entry(&mut self, target: U128, now: i64) -> Entry {
        let operation = self.next_op(now);
        let seed = self.seed();
        Entry::Execute {
            ddl_v2: true,
            session: "admin".into(),
            sql: format!("ALTER OPERATION '{}' RECONCILE", uuid_string(target.0)),
            operation,
            seed,
            now,
            client_operation: false,
        }
    }

    fn admin_actor(&self) -> U128 {
        serde_json::from_value(self.account.session_info("admin").unwrap()["user_id"].clone())
            .unwrap()
    }
}

fn setup() -> Primary {
    let mut p = Primary::new();
    p.all(
        "USE ROLE ACCOUNTADMIN;
         USE SECONDARY ROLES NONE;
         CREATE WAREHOUSE wh;
         USE WAREHOUSE wh;
         CREATE DATABASE sales;
         CREATE SCHEMA sales.raw;
         USE SCHEMA sales.raw;
         CREATE TABLE sales.raw.t (id BIGINT);
         CREATE STAGE st",
    );
    p
}

fn replay(log: &[Entry]) -> Account {
    let mut account = Account::new();
    for entry in log {
        let applied = account
            .apply(entry)
            .unwrap_or_else(|e| panic!("replay failed for {entry:?}: {e:?}"));
        assert!(
            applied.changed,
            "logged entry must change replay: {entry:?}"
        );
    }
    account
}

fn row_state(reply: &Json) -> &str {
    reply["rows"]["rows"][0][1].as_str().unwrap()
}

fn assert_gc_completes(p: &mut Primary, now: i64) {
    let inventory = p.account.gc_inventory(now).unwrap();
    assert!(
        inventory.get("busy").is_none(),
        "GC must not be busy: {inventory}"
    );
    let generation = inventory["generation"].as_u64().unwrap();
    let roots = BTreeSet::new();
    p.apply(Entry::GcCheckpoint {
        generation,
        now,
        roots: roots.clone(),
        finish: false,
        storage_bytes: None,
    });
    let generation = p.account.version();
    p.apply(Entry::GcCheckpoint {
        generation,
        now: now + 1,
        roots,
        finish: true,
        storage_bytes: Some("0".into()),
    });
    assert!(!p.account.gc_locked());
}

fn insert_pin(p: &mut Primary, operation: U128, sql: &str, now: i64) -> (InsertPin, u32) {
    let inspect = p.apply(Entry::AdmitInsert {
        query_id: None,
        session: "admin".into(),
        operation,
        sql: sql.into(),
        pin: None,
        now,
    });
    assert_eq!(inspect["kind"], "inspect_insert", "{inspect}");
    let pin = InsertPin {
        namespace: inspect["namespace"].as_str().unwrap().into(),
        table: inspect["table"].as_str().unwrap().into(),
        table_uuid: "00000000-0000-0000-0000-000000000100".into(),
        schema_id: 0,
        snapshot_id: None,
        prefixes: vec!["warehouse/data/recovery-fixture".into()],
        input: None,
    };
    let admitted = p.apply(Entry::AdmitInsert {
        query_id: None,
        session: "admin".into(),
        operation,
        sql: sql.into(),
        pin: Some(pin.clone()),
        now: now + 1,
    });
    assert_eq!(admitted["state"], "RUNNING", "{admitted}");
    let epoch = admitted["epoch"].as_u64().unwrap() as u32;
    (pin, epoch)
}

#[test]
fn ordinary_insert_unsent_is_failed_without_second_send_and_gc_completes() {
    let mut p = setup();
    let operation = op_id(NOW, 101);
    let sql = "INSERT INTO sales.raw.t (id) VALUES (1)";
    let (pin, epoch) = insert_pin(&mut p, operation, sql, NOW);
    let lease = p.apply(Entry::LeaseInsert {
        session: "admin".into(),
        operation,
        epoch,
        now: NOW + 2,
    });
    assert_eq!(lease["kind"], "prepare_insert", "{lease}");
    assert_eq!(p.account.gc_inventory(NOW + 3).unwrap()["busy"], true);

    let reconcile = p.reconcile_entry(operation, NOW + 4);
    let before = p.log.len();
    let first = p.apply(reconcile.clone());
    assert_eq!(row_state(&first), "FAILED", "{first}");
    assert_eq!(p.log.len(), before + 1);

    let mut restarted = replay(&p.log);
    assert_eq!(restarted.version(), p.account.version());
    let second = restarted.apply(&reconcile).unwrap();
    assert!(!second.changed, "second reconciliation must be a no-op");
    assert_eq!(row_state(&second.reply), "FAILED");

    // Re-sending the same operation ID returns the recorded failure and cannot
    // claim another send.
    let resent = p.account.apply(&Entry::AdmitInsert {
        query_id: None,
        session: "admin".into(),
        operation,
        sql: sql.into(),
        pin: Some(pin),
        now: NOW + 5,
    });
    assert!(resent.is_ok());
    let resent = resent.unwrap();
    assert!(!resent.changed);
    assert_eq!(resent.reply["state"], "FAILED");

    assert_gc_completes(&mut p, NOW + 6);
    assert_eq!(replay(&p.log).version(), p.account.version());
}

#[test]
fn claimed_insert_stays_protected_until_physical_proof_and_reconciles_idempotently() {
    let mut p = setup();
    let operation = op_id(NOW, 201);
    let sql = "INSERT INTO sales.raw.t (id) VALUES (7)";
    let (pin, epoch) = insert_pin(&mut p, operation, sql, NOW);
    let lease = p.apply(Entry::LeaseInsert {
        session: "admin".into(),
        operation,
        epoch,
        now: NOW + 2,
    });
    let epoch = lease["epoch"].as_u64().unwrap() as u32;
    let marker = format!("shirokuma.op.{:032x}.0", operation.0);
    let body = json!({
        "updates": [{
            "action": "add-snapshot",
            "snapshot": {
                "snapshot-id": 42,
                "parent-snapshot-id": null,
                "schema-id": 0,
                "timestamp-ms": NOW * 1000,
                "summary": {
                    marker: "insert",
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
        now: NOW + 3,
    });
    let dispatch = p.apply(Entry::InsertStep {
        session: "admin".into(),
        operation,
        epoch,
        action: InsertAction::Claim,
        now: NOW + 4,
    });
    assert_eq!(dispatch["send"], true, "{dispatch}");

    let reconcile = p.reconcile_entry(operation, NOW + 5);
    let before = p.log.len();
    let first = p.apply(reconcile.clone());
    assert_eq!(first["kind"], "reconcile_data", "{first}");
    assert_eq!(
        first["intent"]["operation"],
        json!(format!("{:032x}", operation.0))
    );
    assert_eq!(p.log.len(), before, "reconcile_data is a read-only reply");
    let mut restarted = replay(&p.log);
    let repeated = restarted.apply(&reconcile).unwrap();
    assert!(!repeated.changed);
    assert_eq!(repeated.reply, first);
    // Same-ID resend asks for reconciliation instead of dispatching another send.
    let claim = p
        .account
        .apply(&Entry::InsertStep {
            session: "admin".into(),
            operation,
            epoch,
            action: InsertAction::Claim,
            now: NOW + 6,
        })
        .unwrap();
    assert!(!claim.changed);
    assert_eq!(claim.reply["kind"], "insert_dispatch");
    assert_eq!(claim.reply["send"], false);
    assert_eq!(p.account.gc_inventory(NOW + 6).unwrap()["busy"], true);

    let actor = p.admin_actor();
    let unknown = p.apply(Entry::DataProof {
        session: "admin".into(),
        actor,
        operation,
        proof: json!({"kind":"unknown"}).to_string(),
        now: NOW + 7,
    });
    assert_eq!(row_state(&unknown), "UNKNOWN", "{unknown}");
    assert_eq!(p.account.gc_inventory(NOW + 7).unwrap()["busy"], true);
    let before = p.log.len();
    let repeated_unknown = p
        .account
        .apply(&Entry::DataProof {
            session: "admin".into(),
            actor,
            operation,
            proof: json!({"kind":"unknown"}).to_string(),
            now: NOW + 8,
        })
        .unwrap();
    assert!(!repeated_unknown.changed);
    assert_eq!(row_state(&repeated_unknown.reply), "UNKNOWN");
    assert_eq!(p.log.len(), before);
    let reconcile_after_unknown = p.apply(reconcile.clone());
    assert_eq!(
        reconcile_after_unknown["intent"]["operation"],
        json!(format!("{:032x}", operation.0))
    );

    let committed = json!({
        "kind":"committed",
        "version": {
            "table_uuid": pin.table_uuid,
            "schema_id": 0,
            "snapshot_id": 42,
        }
    })
    .to_string();
    let done = p.apply(Entry::DataProof {
        session: "admin".into(),
        actor,
        operation,
        proof: committed,
        now: NOW + 9,
    });
    assert_eq!(row_state(&done), "COMMITTED", "{done}");
    let replay_version = replay(&p.log).version();
    assert_eq!(replay_version, p.account.version());
    let resend = p
        .account
        .apply(&Entry::AdmitInsert {
            query_id: None,
            session: "admin".into(),
            operation,
            sql: sql.into(),
            pin: None,
            now: NOW + 10,
        })
        .unwrap();
    assert_eq!(resend.reply["state"], "COMMITTED");
    assert_eq!(resend.reply["result"], "1");
    assert_gc_completes(&mut p, NOW + 11);
}

fn ctas_input(inspect: &Json) -> Json {
    json!({
        "request": inspect["request"],
        "plan": "opaque-plan",
        "columns": [{"name":"ID","logical_type":"BIGINT","nullable":true}],
    })
}

fn admit_ctas(p: &mut Primary, operation: U128, table: &str, now: i64) -> Json {
    let sql = format!("CREATE TABLE {table} AS SELECT 1 AS id");
    let seed = p.seed();
    let inspect_entry: Entry = serde_json::from_value(json!({
        "type":"admit_ctas", "session":"admin", "operation":operation,
        "sql":sql, "seed":seed, "now":now, "input":null,
    }))
    .unwrap();
    let inspect = p.apply(inspect_entry);
    assert_eq!(inspect["kind"], "inspect_ctas", "{inspect}");
    let admit: Entry = serde_json::from_value(json!({
        "type":"admit_ctas", "session":"admin", "operation":operation,
        "sql":sql, "seed":seed, "now":now + 1, "input":ctas_input(&inspect),
    }))
    .unwrap();
    let reply = p.apply(admit);
    assert_eq!(reply["kind"], "ctas_reserved", "{reply}");
    reply
}

#[test]
fn ctas_reservation_without_claim_is_abandoned_and_gc_completes() {
    let mut p = setup();
    let operation = op_id(NOW, 301);
    let reserved = admit_ctas(&mut p, operation, "sales.raw.reserved_ctas", NOW);
    assert_eq!(
        reserved["pending"]["operation"],
        json!(uuid_string(operation.0))
    );
    assert_eq!(p.account.gc_inventory(NOW + 2).unwrap()["busy"], true);
    assert!(
        p.account
            .bind(
                "admin",
                "SELECT * FROM sales.raw.reserved_ctas",
                U128(1),
                None
            )
            .is_err()
    );

    let reconcile = p.reconcile_entry(operation, NOW + 3);
    let first = p.apply(reconcile.clone());
    assert_eq!(row_state(&first), "FAILED", "{first}");
    let mut restarted = replay(&p.log);
    assert_eq!(restarted.version(), p.account.version());
    let repeated = restarted.apply(&reconcile).unwrap();
    assert!(!repeated.changed);
    assert_eq!(row_state(&repeated.reply), "FAILED");

    let resend: Entry = serde_json::from_value(json!({
        "type":"admit_ctas", "session":"admin", "operation":operation,
        "sql":"CREATE TABLE sales.raw.reserved_ctas AS SELECT 1 AS id",
        "seed":U128(1), "now":NOW + 4, "input":null,
    }))
    .unwrap();
    let resent = p.account.apply(&resend).unwrap();
    assert!(!resent.changed);
    assert_eq!(
        resent.reply["error"]["code"],
        json!("CATALOG_VERSION_CHANGED")
    );
    assert!(
        p.account
            .bind(
                "admin",
                "SELECT * FROM sales.raw.reserved_ctas",
                U128(1),
                None
            )
            .is_err()
    );
    assert_gc_completes(&mut p, NOW + 5);
}

#[test]
fn ctas_committed_create_without_data_claim_abandons_table_and_gc_completes() {
    let mut p = setup();
    let operation = op_id(NOW, 401);
    let reserved = admit_ctas(&mut p, operation, "sales.raw.unsent_data_ctas", NOW);
    let pending = &reserved["pending"];
    let claimed = p.apply(Entry::StepCtas {
        actor: None,
        session: "admin".into(),
        operation,
        step: CtasStep::ClaimCreate,
        now: NOW + 2,
    });
    assert_eq!(claimed["kind"], "ctas_claim", "{claimed}");
    assert_eq!(claimed["send"], true);
    let pin: InsertPin = serde_json::from_value(json!({
        "namespace": pending["namespace"],
        "table": pending["physical"],
        "table_uuid": "00000000-0000-0000-0000-000000000401",
        "schema_id": 0,
        "snapshot_id": null,
        "prefixes": ["warehouse/data/ctas-fixture"],
    }))
    .unwrap();
    let created = p.apply(Entry::StepCtas {
        actor: None,
        session: "admin".into(),
        operation,
        step: CtasStep::Created { pin },
        now: NOW + 3,
    });
    assert_eq!(created["kind"], "ctas_reserved", "{created}");
    assert_eq!(p.account.gc_inventory(NOW + 4).unwrap()["busy"], true);

    let reconcile = p.reconcile_entry(operation, NOW + 5);
    let first = p.apply(reconcile.clone());
    assert_eq!(row_state(&first), "ENDED_UNPUBLISHED", "{first}");
    let mut restarted = replay(&p.log);
    assert_eq!(restarted.version(), p.account.version());
    let repeated = restarted.apply(&reconcile).unwrap();
    assert!(!repeated.changed);
    assert_eq!(row_state(&repeated.reply), "ENDED_UNPUBLISHED");
    assert!(
        p.account
            .bind(
                "admin",
                "SELECT * FROM sales.raw.unsent_data_ctas",
                U128(1),
                None
            )
            .is_err()
    );
    assert_gc_completes(&mut p, NOW + 6);
}

#[test]
fn ctas_sent_unknown_is_protected_and_reconcile_stays_read_only() {
    let mut p = setup();
    let operation = op_id(NOW, 451);
    admit_ctas(&mut p, operation, "sales.raw.unknown_ctas", NOW);
    p.apply(Entry::StepCtas {
        actor: None,
        session: "admin".into(),
        operation,
        step: CtasStep::ClaimCreate,
        now: NOW + 2,
    });
    let unknown = p.apply(Entry::StepCtas {
        actor: None,
        session: "admin".into(),
        operation,
        step: CtasStep::Unknown { child: 0 },
        now: NOW + 3,
    });
    assert_eq!(unknown["error"]["code"], json!("OPERATION_OUTCOME_UNKNOWN"));
    let before = p.log.len();
    let reconcile = p.reconcile_entry(operation, NOW + 4);
    let reply = p.apply(reconcile.clone());
    assert_eq!(reply["kind"], "reconcile_ctas", "{reply}");
    assert_eq!(p.log.len(), before, "reconcile_ctas is a read-only reply");
    assert_eq!(p.account.gc_inventory(NOW + 4).unwrap()["busy"], true);
    let mut restarted = replay(&p.log);
    let repeated = restarted.apply(&reconcile).unwrap();
    assert!(!repeated.changed);
    assert_eq!(repeated.reply["kind"], "reconcile_ctas");
    assert_eq!(restarted.gc_inventory(NOW + 5).unwrap()["busy"], true);
}

#[test]
fn export_prepared_without_result_is_abandoned_and_gc_completes() {
    let mut p = setup();
    let operation = op_id(NOW, 501);
    let sql = "COPY INTO @st/out FROM sales.raw.t";
    let prepare_entry = Entry::PrepareExport {
        session: "admin".into(),
        operation,
        sql: sql.into(),
        now: NOW,
    };
    let prepared = p.apply(prepare_entry.clone());
    assert_eq!(prepared["kind"], "export_state", "{prepared}");
    assert_eq!(prepared["result"], Json::Null);
    assert_eq!(p.account.gc_inventory(NOW + 1).unwrap()["busy"], true);

    let reconcile = p.reconcile_entry(operation, NOW + 2);
    let first = p.apply(reconcile.clone());
    assert_eq!(row_state(&first), "FAILED", "{first}");
    let mut restarted = replay(&p.log);
    assert_eq!(restarted.version(), p.account.version());
    let repeated = restarted.apply(&reconcile).unwrap();
    assert!(!repeated.changed);
    assert_eq!(row_state(&repeated.reply), "FAILED");
    let resent = p.account.apply(&prepare_entry).unwrap();
    assert!(!resent.changed);
    assert_eq!(
        resent.reply["error"]["code"],
        json!("CATALOG_VERSION_CHANGED")
    );
    assert_gc_completes(&mut p, NOW + 3);
}

#[test]
fn export_ready_protects_unknown_until_same_id_finish_or_definite_failure() {
    let mut p = setup();
    for serial in [601_u128, 651] {
        let operation = op_id(NOW, serial);
        let sql = "COPY INTO @st/out FROM sales.raw.t";
        let prepared = p.apply(Entry::PrepareExport {
            session: "admin".into(),
            operation,
            sql: sql.into(),
            now: NOW,
        });
        let file = prepared["plan"]["file"].as_str().unwrap().to_string();
        p.apply(Entry::ExportReady {
            operation,
            result: ExportResult {
                file,
                rows: 1,
                bytes: 3,
                sha256: "a".repeat(64),
            },
            now: NOW + 1,
        });
        let reconcile = p.reconcile_entry(operation, NOW + 2);
        let before = p.log.len();
        let first = p.apply(reconcile.clone());
        assert_eq!(
            first["error"]["code"],
            json!("OPERATION_OUTCOME_UNKNOWN"),
            "{first}"
        );
        assert_eq!(p.log.len(), before + 1);
        assert_eq!(p.account.gc_inventory(NOW + 2).unwrap()["busy"], true);
        let mut restarted = replay(&p.log);
        assert_eq!(restarted.version(), p.account.version());
        let repeated = restarted.apply(&reconcile).unwrap();
        assert!(!repeated.changed);
        assert_eq!(repeated.reply, first);
        assert_eq!(p.log.len(), before + 1);
        assert_eq!(p.account.gc_inventory(NOW + 3).unwrap()["busy"], true);

        if serial == 601 {
            // Same-ID resubmission sees the stored plan/result and finishes after
            // verifying the stage object; it never prepares a new file.
            let replay_prepare = p.account.apply(&Entry::PrepareExport {
                session: "admin".into(),
                operation,
                sql: sql.into(),
                now: NOW + 4,
            });
            assert!(replay_prepare.is_ok());
            let replay_prepare = replay_prepare.unwrap();
            assert_eq!(replay_prepare.reply["kind"], "export_state");
            assert!(replay_prepare.reply["result"].is_object());
            let done = p.apply(Entry::FinishExport {
                session: "admin".into(),
                operation,
                now: NOW + 5,
            });
            assert_eq!(done["kind"], "done", "{done}");
            assert!(
                done["rows"]["rows"][0][0]
                    .as_str()
                    .is_some_and(|name| name.starts_with("out/data_")),
                "{done}"
            );
            assert_eq!(replay(&p.log).version(), p.account.version());
            assert_gc_completes(&mut p, NOW + 6);
        } else {
            let failed = p.apply(Entry::FailExport {
                session: "admin".into(),
                operation,
                error: json!({"code":"INTERNAL_ERROR","sqlstate":"XX000","message":"rejected","status":500}),
                now: NOW + 4,
            });
            assert!(failed["error"].is_object(), "{failed}");
            assert_eq!(replay(&p.log).version(), p.account.version());
            assert_gc_completes(&mut p, NOW + 5);
        }
    }
}

#[test]
fn legacy_create_migrates_to_ledger_and_requires_physical_proof() {
    let mut p = setup();
    let operation = op_id(NOW, 701);
    let entry = Entry::Execute {
        ddl_v2: true,
        session: "admin".into(),
        sql: "CREATE TABLE sales.raw.legacy_table (id BIGINT)".into(),
        operation,
        seed: U128(701),
        now: NOW,
        client_operation: false,
    };
    let created = p.apply(entry.clone());
    assert_eq!(created["kind"], "create_table", "{created}");
    assert_eq!(p.account.gc_inventory(NOW + 1).unwrap()["busy"], true);

    let reconcile = p.reconcile_entry(operation, NOW + 2);
    let first = p.apply(reconcile.clone());
    assert_eq!(first["kind"], "reconcile_create", "{first}");
    assert_eq!(
        first["pending"]["operation"],
        json!(uuid_string(operation.0))
    );
    assert_eq!(first["actor"], json!(p.admin_actor()));
    let mut restarted = replay(&p.log);
    assert_eq!(restarted.version(), p.account.version());
    let repeated = restarted.apply(&reconcile).unwrap();
    assert!(!repeated.changed);
    assert_eq!(repeated.reply["kind"], "reconcile_create");

    let actor = p.admin_actor();
    let no_proof = Entry::AdminCreateProof {
        session: "admin".into(),
        actor,
        operation,
        proof: None,
        now: NOW + 3,
    };
    let unknown = p.apply(no_proof.clone());
    assert_eq!(row_state(&unknown), "UNKNOWN", "{unknown}");
    assert_eq!(p.account.gc_inventory(NOW + 3).unwrap()["busy"], true);
    let mut restarted = replay(&p.log);
    let repeated_unknown = restarted.apply(&no_proof).unwrap();
    assert!(!repeated_unknown.changed);
    assert_eq!(row_state(&repeated_unknown.reply), "UNKNOWN");

    let proof_entry: Entry = serde_json::from_value(json!({
        "type":"admin_create_proof", "session":"admin", "actor":actor,
        "operation":operation,
        "proof":{"table_uuid":"00000000-0000-0000-0000-000000000701","schema_id":0},
        "now":NOW + 4,
    }))
    .unwrap();
    let done = p.apply(proof_entry.clone());
    assert_eq!(row_state(&done), "COMMITTED", "{done}");
    assert!(
        p.account
            .bind(
                "admin",
                "SELECT id FROM sales.raw.legacy_table",
                U128(1),
                None
            )
            .is_ok()
    );
    let mut restarted = replay(&p.log);
    assert_eq!(restarted.version(), p.account.version());
    let repeated_done = restarted.apply(&proof_entry).unwrap();
    assert!(!repeated_done.changed);
    assert_eq!(row_state(&repeated_done.reply), "COMMITTED");
    let resend = p.account.apply(&entry).unwrap();
    assert!(!resend.changed);
    assert_eq!(resend.reply["kind"], "done");
    assert_gc_completes(&mut p, NOW + 5);
}

#[test]
fn legacy_column_migrates_to_inspect_only_and_requires_physical_proof() {
    let mut p = setup();
    let create_op = p.next_op(NOW);
    let create_seed = p.seed();
    let reply = p.apply(Entry::Execute {
        ddl_v2: true,
        session: "admin".into(),
        sql: "CREATE TABLE sales.raw.col_table (id BIGINT)".into(),
        operation: create_op,
        seed: create_seed,
        now: NOW,
        client_operation: false,
    });
    let table =
        U128(u128::from_str_radix(reply["pending"]["table"].as_str().unwrap(), 16).unwrap());
    p.apply(Entry::PublishTable {
        session: "admin".into(),
        operation: create_op,
        now: NOW + 1,
        schema_id: Some(0),
    });
    let table_uuid = uuid_string(create_op.0);
    p.apply(Entry::RegisterTableData {
        table,
        table_uuid: table_uuid.clone(),
    });

    let operation = op_id(NOW, 801);
    let entry = Entry::Execute {
        ddl_v2: true,
        session: "admin".into(),
        sql: "ALTER TABLE sales.raw.col_table ADD COLUMN flag BIGINT".into(),
        operation,
        seed: U128(801),
        now: NOW,
        client_operation: false,
    };
    let alter = p.apply(entry.clone());
    assert_eq!(alter["kind"], "alter_columns", "{alter}");
    assert_eq!(p.account.gc_inventory(NOW + 1).unwrap()["busy"], true);

    let reconcile = p.reconcile_entry(operation, NOW + 2);
    let first = p.apply(reconcile.clone());
    assert_eq!(first["kind"], "column_step", "{first}");
    assert_eq!(first["plan"]["table_uuid"], json!(table_uuid));
    assert_eq!(first["plan"]["base_schema_id"], json!(0));
    assert_ne!(first["plan"]["schema_id"], json!(0));
    assert_eq!(first["actor"], json!(p.admin_actor()));
    let mut restarted = replay(&p.log);
    assert_eq!(restarted.version(), p.account.version());
    let repeated = restarted.apply(&reconcile).unwrap();
    assert!(!repeated.changed);
    assert_eq!(repeated.reply["kind"], "column_step");
    assert_eq!(repeated.reply["plan"]["table_uuid"], json!(table_uuid));

    let actor = p.admin_actor();
    let no_proof: Entry = serde_json::from_value(json!({
        "type":"column_proof", "actor":actor, "session":"admin",
        "operation":operation, "proof":null, "now":NOW + 3,
    }))
    .unwrap();
    let unknown = p.apply(no_proof.clone());
    assert_eq!(row_state(&unknown), "UNKNOWN", "{unknown}");
    assert_eq!(p.account.gc_inventory(NOW + 3).unwrap()["busy"], true);
    let mut restarted = replay(&p.log);
    let repeated_unknown = restarted.apply(&no_proof).unwrap();
    assert!(!repeated_unknown.changed);
    assert_eq!(row_state(&repeated_unknown.reply), "UNKNOWN");

    let proof: Entry = serde_json::from_value(json!({
        "type":"column_proof", "actor":actor, "session":"admin",
        "operation":operation,
        "proof":{
            "table_uuid":table_uuid, "base_schema_id":0,
            "schema_id":1, "added_field_id":7
        },
        "now":NOW + 4,
    }))
    .unwrap();
    let done = p.apply(proof.clone());
    assert_eq!(row_state(&done), "COMMITTED", "{done}");
    let description = p.sql("DESCRIBE TABLE sales.raw.col_table").unwrap();
    assert!(
        description["rows"]["rows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row[0] == "FLAG"),
        "{description}"
    );
    let mut restarted = replay(&p.log);
    assert_eq!(restarted.version(), p.account.version());
    let repeated_done = restarted.apply(&proof).unwrap();
    assert!(!repeated_done.changed);
    assert_eq!(row_state(&repeated_done.reply), "COMMITTED");
    let resend = p.account.apply(&entry).unwrap();
    assert!(!resend.changed);
    assert_gc_completes(&mut p, NOW + 5);
}

#[test]
fn modern_admitted_column_without_claim_is_failed_and_gc_completes() {
    let mut p = setup();
    let operation = op_id(NOW, 851);
    let seed = p.seed();
    let reply = p.apply(Entry::ExecuteColumns {
        ddl_v2: true,
        session: "admin".into(),
        sql: "ALTER TABLE sales.raw.t ADD COLUMN modern BIGINT".into(),
        operation,
        seed,
        now: NOW,
        client_operation: true,
    });
    assert_eq!(reply["kind"], "column_step", "{reply}");
    assert_eq!(reply["plan"], Json::Null);
    assert_eq!(p.account.gc_inventory(NOW + 1).unwrap()["busy"], true);

    let reconcile = p.reconcile_entry(operation, NOW + 2);
    let first = p.apply(reconcile.clone());
    assert_eq!(row_state(&first), "FAILED", "{first}");
    let mut restarted = replay(&p.log);
    assert_eq!(restarted.version(), p.account.version());
    let repeated = restarted.apply(&reconcile).unwrap();
    assert!(!repeated.changed);
    assert_eq!(row_state(&repeated.reply), "FAILED");
    assert_gc_completes(&mut p, NOW + 3);
}

const RETENTION_EXCEEDED_MS: i64 = NOW - 40 * 86_400_000;

#[test]
fn legacy_create_older_than_retention_migrates_and_commits() {
    let mut p = setup();
    let operation = op_id(RETENTION_EXCEEDED_MS, 901);
    let entry = Entry::Execute {
        ddl_v2: true,
        session: "admin".into(),
        sql: "CREATE TABLE sales.raw.expired_legacy (id BIGINT)".into(),
        operation,
        seed: U128(901),
        now: NOW,
        client_operation: false,
    };
    let created = p.apply(entry);
    assert_eq!(created["kind"], "create_table", "{created}");
    assert_eq!(p.account.gc_inventory(NOW + 1).unwrap()["busy"], true);

    let reconcile = p.reconcile_entry(operation, NOW + 2);
    let migrated = p.apply(reconcile.clone());
    assert_eq!(migrated["kind"], "reconcile_create", "{migrated}");
    let actor = p.admin_actor();
    let proof: Entry = serde_json::from_value(json!({
        "type":"admin_create_proof", "session":"admin", "actor":actor,
        "operation":operation,
        "proof":{"table_uuid":"00000000-0000-0000-0000-000000000901","schema_id":0},
        "now":NOW + 3,
    }))
    .unwrap();
    let done = p.apply(proof);
    assert_eq!(row_state(&done), "COMMITTED", "{done}");
    assert!(
        p.account
            .bind(
                "admin",
                "SELECT id FROM sales.raw.expired_legacy",
                U128(1),
                None
            )
            .is_ok()
    );
    let mut restarted = replay(&p.log);
    assert_eq!(restarted.version(), p.account.version());
    let repeated = restarted.apply(&reconcile).unwrap();
    assert!(!repeated.changed);
    assert_eq!(row_state(&repeated.reply), "COMMITTED");
    assert_gc_completes(&mut p, NOW + 4);
}

#[test]
fn legacy_column_older_than_retention_migrates_and_commits() {
    let mut p = setup();
    let create_op = p.next_op(NOW);
    let create_seed = p.seed();
    let reply = p.apply(Entry::Execute {
        ddl_v2: true,
        session: "admin".into(),
        sql: "CREATE TABLE sales.raw.expired_col_table (id BIGINT)".into(),
        operation: create_op,
        seed: create_seed,
        now: NOW,
        client_operation: false,
    });
    let table =
        U128(u128::from_str_radix(reply["pending"]["table"].as_str().unwrap(), 16).unwrap());
    p.apply(Entry::PublishTable {
        session: "admin".into(),
        operation: create_op,
        now: NOW + 1,
        schema_id: Some(0),
    });
    let table_uuid = uuid_string(create_op.0);
    p.apply(Entry::RegisterTableData {
        table,
        table_uuid: table_uuid.clone(),
    });

    let operation = op_id(RETENTION_EXCEEDED_MS, 951);
    let entry = Entry::Execute {
        ddl_v2: true,
        session: "admin".into(),
        sql: "ALTER TABLE sales.raw.expired_col_table ADD COLUMN old_flag BIGINT".into(),
        operation,
        seed: U128(951),
        now: NOW,
        client_operation: false,
    };
    let alter = p.apply(entry);
    assert_eq!(alter["kind"], "alter_columns", "{alter}");
    let reconcile = p.reconcile_entry(operation, NOW + 2);
    let first = p.apply(reconcile.clone());
    assert_eq!(first["kind"], "column_step", "{first}");
    assert_eq!(first["plan"]["table_uuid"], json!(table_uuid));
    let actor = p.admin_actor();
    let proof: Entry = serde_json::from_value(json!({
        "type":"column_proof", "actor":actor, "session":"admin",
        "operation":operation,
        "proof":{
            "table_uuid":table_uuid, "base_schema_id":0,
            "schema_id":1, "added_field_id":5
        },
        "now":NOW + 3,
    }))
    .unwrap();
    let done = p.apply(proof);
    assert_eq!(row_state(&done), "COMMITTED", "{done}");
    let description = p.sql("DESCRIBE TABLE sales.raw.expired_col_table").unwrap();
    assert!(
        description["rows"]["rows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row[0] == "OLD_FLAG"),
        "{description}"
    );
    assert_eq!(replay(&p.log).version(), p.account.version());
    assert_gc_completes(&mut p, NOW + 4);
}

#[test]
fn legacy_column_missing_uuid_records_identity_then_inspects_without_commit() {
    let mut p = setup();
    let create_op = p.next_op(NOW);
    let create_seed = p.seed();
    let reply = p.apply(Entry::Execute {
        ddl_v2: true,
        session: "admin".into(),
        sql: "CREATE TABLE sales.raw.no_uuid_table (id BIGINT)".into(),
        operation: create_op,
        seed: create_seed,
        now: NOW,
        client_operation: false,
    });
    p.apply(Entry::PublishTable {
        session: "admin".into(),
        operation: create_op,
        now: NOW + 1,
        schema_id: Some(0),
    });
    assert!(reply["pending"]["table"].is_string());

    let operation = op_id(NOW, 961);
    let alter = p.apply(Entry::Execute {
        ddl_v2: true,
        session: "admin".into(),
        sql: "ALTER TABLE sales.raw.no_uuid_table ADD COLUMN flag BIGINT".into(),
        operation,
        seed: U128(961),
        now: NOW,
        client_operation: false,
    });
    assert_eq!(alter["kind"], "alter_columns", "{alter}");

    let first_reconcile = p.reconcile_entry(operation, NOW + 2);
    let first = p.apply(first_reconcile.clone());
    assert_eq!(first["kind"], "column_step", "{first}");
    assert_eq!(first["plan"], Json::Null);
    assert_eq!(first["actor"], json!(p.admin_actor()));
    assert_eq!(p.account.gc_inventory(NOW + 2).unwrap()["busy"], true);

    // A reconcile before the client prepare remains read-only and asks for the
    // same discovery step instead of failing the operation as unsent.
    let before_prepare = replay(&p.log);
    assert_eq!(before_prepare.version(), p.account.version());
    let repeated_discovery = {
        let mut restarted = Primary {
            account: before_prepare,
            log: p.log.clone(),
            serial: p.serial + 100,
        };
        let entry = restarted.reconcile_entry(operation, NOW + 3);
        let applied = restarted.account.apply(&entry).unwrap();
        assert!(!applied.changed);
        applied.reply
    };
    assert_eq!(repeated_discovery["kind"], "column_step");
    assert_eq!(repeated_discovery["plan"], Json::Null);

    let table_uuid = "00000000-0000-0000-0000-000000000961";
    let claim: Entry = serde_json::from_value(json!({
        "type":"claim_columns", "operation":operation, "failure":null,
        "plan":{
            "table_uuid":table_uuid, "base_schema_id":0,
            "schema_id":1, "added_field_id":7
        },
        "now":NOW + 3,
    }))
    .unwrap();
    let claimed = p.apply(claim);
    assert_eq!(
        claimed["error"]["code"],
        json!("OPERATION_OUTCOME_UNKNOWN"),
        "{claimed}"
    );
    assert!(
        claimed["error"]["message"]
            .as_str()
            .unwrap()
            .contains("physical table identity was recorded")
    );
    assert_eq!(p.account.gc_inventory(NOW + 3).unwrap()["busy"], true);

    let inspect_reconcile = p.reconcile_entry(operation, NOW + 4);
    let inspect = p.apply(inspect_reconcile.clone());
    assert_eq!(inspect["kind"], "column_step", "{inspect}");
    assert_eq!(inspect["plan"]["table_uuid"], json!(table_uuid));

    let actor = p.admin_actor();
    let proof_none: Entry = serde_json::from_value(json!({
        "type":"column_proof", "actor":actor, "session":"admin",
        "operation":operation, "proof":null, "now":NOW + 5,
    }))
    .unwrap();
    let unknown = p.apply(proof_none);
    assert_eq!(row_state(&unknown), "UNKNOWN", "{unknown}");
    assert_eq!(p.account.gc_inventory(NOW + 5).unwrap()["busy"], true);

    let proof: Entry = serde_json::from_value(json!({
        "type":"column_proof", "actor":actor, "session":"admin",
        "operation":operation,
        "proof":{
            "table_uuid":table_uuid, "base_schema_id":0,
            "schema_id":1, "added_field_id":7
        },
        "now":NOW + 6,
    }))
    .unwrap();
    let done = p.apply(proof);
    assert_eq!(row_state(&done), "COMMITTED", "{done}");
    let description = p.sql("DESCRIBE TABLE sales.raw.no_uuid_table").unwrap();
    assert!(
        description["rows"]["rows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row[0] == "FLAG"),
        "{description}"
    );
    assert_eq!(replay(&p.log).version(), p.account.version());
    assert_gc_completes(&mut p, NOW + 7);
}

#[test]
fn legacy_column_missing_uuid_abandons_when_original_ownership_is_lost() {
    let mut p = setup();
    let create_op = p.next_op(NOW);
    let create_seed = p.seed();
    let reply = p.apply(Entry::Execute {
        ddl_v2: true,
        session: "admin".into(),
        sql: "CREATE TABLE sales.raw.no_uuid_denied (id BIGINT)".into(),
        operation: create_op,
        seed: create_seed,
        now: NOW,
        client_operation: false,
    });
    assert_eq!(reply["kind"], "create_table", "{reply}");
    p.apply(Entry::PublishTable {
        session: "admin".into(),
        operation: create_op,
        now: NOW + 1,
        schema_id: Some(0),
    });
    let alice_seed = p.seed();
    p.apply(Entry::DevCreateUser {
        session: "admin".into(),
        name: "ALICE".into(),
        issuer: "test".into(),
        subject: "alice".into(),
        default_role: Some("ANALYST".into()),
        no_secondary_roles: true,
        seed: alice_seed,
        now: NOW,
    });
    p.all(
        "CREATE ROLE analyst;
         GRANT ROLE analyst TO USER alice;
         GRANT USAGE ON DATABASE sales TO ROLE analyst;
         GRANT USAGE ON SCHEMA sales.raw TO ROLE analyst;
         GRANT OWNERSHIP ON TABLE sales.raw.no_uuid_denied TO ROLE analyst COPY CURRENT GRANTS",
    );
    p.apply(Entry::OpenSession {
        key: "alice".into(),
        user: "ALICE".into(),
    });

    let operation = op_id(NOW, 971);
    let alter = p.apply(Entry::Execute {
        ddl_v2: true,
        session: "alice".into(),
        sql: "ALTER TABLE sales.raw.no_uuid_denied ADD COLUMN denied BIGINT".into(),
        operation,
        seed: U128(971),
        now: NOW,
        client_operation: false,
    });
    assert_eq!(alter["kind"], "alter_columns", "{alter}");
    p.all(
        "GRANT OWNERSHIP ON TABLE sales.raw.no_uuid_denied TO ROLE ACCOUNTADMIN COPY CURRENT GRANTS",
    );

    let reconcile = p.reconcile_entry(operation, NOW + 2);
    let first = p.apply(reconcile);
    assert_eq!(first["kind"], "column_step", "{first}");
    assert_eq!(first["plan"], Json::Null);
    let claim: Entry = serde_json::from_value(json!({
        "type":"claim_columns", "operation":operation, "failure":null,
        "plan":{
            "table_uuid":"00000000-0000-0000-0000-000000000971",
            "base_schema_id":0, "schema_id":1, "added_field_id":9
        },
        "now":NOW + 3,
    }))
    .unwrap();
    let denied = p.apply(claim);
    let denied_code = denied["error"]["code"].as_str().unwrap();
    assert!(
        matches!(denied_code, "INSUFFICIENT_PRIVILEGES" | "OBJECT_NOT_FOUND"),
        "{denied}"
    );
    assert!(
        p.account
            .gc_inventory(NOW + 3)
            .unwrap()
            .get("busy")
            .is_none()
    );
    let description = p.sql("DESCRIBE TABLE sales.raw.no_uuid_denied").unwrap();
    assert!(
        !description["rows"]["rows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row[0] == "DENIED"),
        "{description}"
    );
    assert_gc_completes(&mut p, NOW + 4);
}

#[test]
fn normal_operation_id_expiry_check_is_not_bypassed_by_legacy_migration() {
    let mut p = setup();
    let version = p.account.version();
    let entry = Entry::Execute {
        ddl_v2: true,
        session: "admin".into(),
        sql: "CREATE ROLE expired_role".into(),
        operation: op_id(RETENTION_EXCEEDED_MS, 981),
        seed: p.seed(),
        now: NOW,
        client_operation: true,
    };
    let err = p.account.apply(&entry).unwrap_err();
    assert_eq!(err.code.as_str(), "OPERATION_ID_EXPIRED");
    assert_eq!(p.account.version(), version);
}

#[test]
fn completed_legacy_log_replays_without_reopening_reservations() {
    let mut p = setup();
    let create_op = op_id(NOW, 991);
    let created = p.apply(Entry::Execute {
        ddl_v2: true,
        session: "admin".into(),
        sql: "CREATE TABLE sales.raw.completed_legacy (id BIGINT)".into(),
        operation: create_op,
        seed: U128(991),
        now: NOW,
        client_operation: false,
    });
    assert_eq!(created["kind"], "create_table", "{created}");
    p.apply(Entry::PublishTable {
        session: "admin".into(),
        operation: create_op,
        now: NOW + 1,
        schema_id: Some(0),
    });
    let alter_op = op_id(NOW, 992);
    let altered = p.apply(Entry::Execute {
        ddl_v2: true,
        session: "admin".into(),
        sql: "ALTER TABLE sales.raw.t ADD COLUMN legacy_done BIGINT".into(),
        operation: alter_op,
        seed: U128(992),
        now: NOW,
        client_operation: false,
    });
    assert_eq!(altered["kind"], "alter_columns", "{altered}");
    let published = p
        .try_apply(Entry::PublishColumns {
            session: "admin".into(),
            operation: alter_op,
            now: NOW + 1,
            schema_id: 1,
            added_field: Some(7),
            base_schema_id: Some(0),
        })
        .unwrap();
    assert_eq!(published["kind"], "done", "{published}");

    let restarted = replay(&p.log);
    assert_eq!(restarted.version(), p.account.version());
    assert!(
        restarted
            .bind(
                "admin",
                "SELECT id FROM sales.raw.completed_legacy",
                U128(1),
                None
            )
            .is_ok()
    );
    let mut restarted_p = Primary {
        account: restarted,
        log: p.log.clone(),
        serial: p.serial + 100,
    };
    let description = restarted_p.sql("DESCRIBE TABLE sales.raw.t").unwrap();
    assert!(
        description["rows"]["rows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row[0] == "LEGACY_DONE"),
        "{description}"
    );
    let inv = restarted_p.account.gc_inventory(NOW + 2).unwrap();
    assert!(inv.get("busy").is_none(), "{inv}");
    // The completed legacy reservations are not reopened or mutated by reconciliation.
    let op = restarted_p
        .account
        .apply(&Entry::Execute {
            ddl_v2: true,
            session: "admin".into(),
            sql: format!("ALTER OPERATION '{}' RECONCILE", uuid_string(create_op.0)),
            operation: op_id(NOW + 3, 993),
            seed: U128(993),
            now: NOW + 3,
            client_operation: false,
        })
        .unwrap_err();
    assert_eq!(op.code.as_str(), "OBJECT_NOT_FOUND");
    let op = restarted_p
        .account
        .apply(&Entry::Execute {
            ddl_v2: true,
            session: "admin".into(),
            sql: format!("ALTER OPERATION '{}' RECONCILE", uuid_string(alter_op.0)),
            operation: op_id(NOW + 3, 994),
            seed: U128(994),
            now: NOW + 3,
            client_operation: false,
        })
        .unwrap_err();
    assert_eq!(op.code.as_str(), "OBJECT_NOT_FOUND");
}
