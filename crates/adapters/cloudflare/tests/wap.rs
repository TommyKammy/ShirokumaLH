//! WAP の Account 台帳・再プレイ・復旧・認可（仕様書 §9.13.4）。
use serde_json::{Value as Json, json};
use shirokuma_adapters_cloudflare::account::{Account, Entry, LOG_FORMAT, U128, WapEnginePin};
use shirokuma_core::id::OperationId;
use shirokuma_sql::operations::format_operation_id;

const TABLE_UUID: &str = "00000000-0000-4000-8000-000000000001";
const SESSION: &str = "admin";

struct Primary {
    account: Account,
    log: Vec<Entry>,
    n: u128,
    ops: u128,
}

impl Primary {
    fn new() -> Primary {
        let mut p = Primary {
            account: Account::new(),
            log: Vec::new(),
            n: 1,
            ops: 0,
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
            key: SESSION.into(),
            user: "ADMIN".into(),
        })
        .unwrap();
        p
    }

    fn next(&mut self) -> U128 {
        self.n += 1;
        U128((self.n << 96) | self.n)
    }

    fn op(&mut self) -> U128 {
        self.ops += 1;
        U128((10u128 << 80) | (7u128 << 76) | (2u128 << 62) | self.ops)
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
        let operation = self.op();
        let seed = self.next();
        self.apply(Entry::Execute {
            ddl_v2: true,
            session: SESSION.into(),
            sql: sql.into(),
            operation,
            seed,
            now: 30,
            client_operation: false,
        })
    }

    fn all(&mut self, sql: &str) {
        for part in sql.split(';').map(str::trim).filter(|s| !s.is_empty()) {
            self.sql(part).unwrap_or_else(|e| panic!("{part}: {e}"));
        }
    }

    fn create_table(&mut self, name: &str, columns: &str, uuid: &str) {
        let operation = self.op();
        let seed = self.next();
        let prepare = Entry::PrepareCreate {
            ddl_v2: true,
            session: SESSION.into(),
            operation,
            sql: format!("CREATE TABLE {name} ({columns})"),
            seed,
            now: 10,
        };
        let first = self.apply(prepare).unwrap();
        assert_eq!(first["send"], true);
        let finish: Entry = serde_json::from_value(json!({
            "type": "finish_create",
            "session": SESSION,
            "operation": operation,
            "proof": {"table_uuid": uuid, "schema_id": 0},
            "now": 11,
        }))
        .unwrap();
        let reply = self.apply(finish).unwrap();
        assert_eq!(reply["kind"], "done");
    }

    fn setup(&mut self) {
        self.all(
            "USE ROLE ACCOUNTADMIN;
             USE SECONDARY ROLES NONE;
             CREATE WAREHOUSE WH;
             USE WAREHOUSE WH;
             CREATE DATABASE sales;
             CREATE SCHEMA sales.raw;
             USE SCHEMA sales.raw",
        );
        self.create_table("sales.raw.wap_t", "id BIGINT, v VARCHAR", TABLE_UUID);
    }
}

fn replay(log: &[Entry]) -> Account {
    let mut account = Account::new();
    for entry in log {
        let applied = account.apply(entry).unwrap();
        assert!(
            applied.changed,
            "a logged entry must change the replay: {entry:?}"
        );
    }
    account
}

fn pin(
    namespace: &str,
    table: &str,
    uuid: &str,
    schema_id: i32,
    snapshot_id: Option<&str>,
    operation: U128,
) -> WapEnginePin {
    WapEnginePin {
        namespace: namespace.into(),
        table: table.into(),
        table_uuid: uuid.into(),
        schema_id,
        snapshot_id: snapshot_id.map(str::to_string),
        prefixes: vec![
            format!("warehouse/data/{:032x}", operation.0),
            format!("warehouse/metadata/{:032x}", operation.0),
        ],
    }
}

fn branch_of(operation: U128) -> String {
    format!("wap_{:032x}", operation.0)
}

fn write_body(
    operation: U128,
    snapshot: i64,
    base: Option<i64>,
    schema_id: i32,
    branch: &str,
    added_bytes: u64,
) -> String {
    let key = format!("shirokuma.op.{:032x}.0", operation.0);
    json!({
        "requirements": [
            {"type": "assert-table-uuid", "uuid": TABLE_UUID},
            {"type": "assert-ref-snapshot-id", "ref": "main", "snapshot-id": base},
            {"type": "assert-ref-snapshot-id", "ref": branch, "snapshot-id": null},
        ],
        "updates": [
            {"action": "add-snapshot", "snapshot": {
                "snapshot-id": snapshot,
                "parent-snapshot-id": base,
                "schema-id": schema_id,
                "timestamp-ms": 1000,
                "summary": { key: "wap", "operation": "append", "added-files-size": added_bytes.to_string() }
            }},
            {"action": "set-snapshot-ref", "ref-name": branch, "snapshot-id": snapshot},
        ]
    })
    .to_string()
}

fn publish_body(
    publish_op: U128,
    publish_snapshot: i64,
    base: Option<i64>,
    candidate_snapshot: i64,
    schema_id: i32,
    branch: &str,
    timestamp_ms: i64,
) -> String {
    let key = format!("shirokuma.op.{:032x}.0", publish_op.0);
    json!({
        "requirements": [
            {"type": "assert-table-uuid", "uuid": TABLE_UUID},
            {"type": "assert-current-schema-id", "current-schema-id": schema_id},
            {"type": "assert-ref-snapshot-id", "ref": "main", "snapshot-id": base},
            {"type": "assert-ref-snapshot-id", "ref": branch, "snapshot-id": candidate_snapshot},
        ],
        "updates": [
            {"action": "add-snapshot", "snapshot": {
                "snapshot-id": publish_snapshot,
                "parent-snapshot-id": base,
                "schema-id": schema_id,
                "timestamp-ms": timestamp_ms,
                "summary": { key: "wap-publish", "operation": "append", "added-files-size": "0" }
            }},
            {"action": "set-snapshot-ref", "ref-name": "main", "snapshot-id": publish_snapshot},
            {"action": "remove-snapshot-ref", "ref-name": branch},
            {"action": "remove-snapshots", "snapshot-ids": [candidate_snapshot]},
        ]
    })
    .to_string()
}

fn discard_body(branch: &str, candidate_snapshot: i64) -> String {
    json!({
        "requirements": [
            {"type": "assert-table-uuid", "uuid": TABLE_UUID},
            {"type": "assert-ref-snapshot-id", "ref": branch, "snapshot-id": candidate_snapshot},
        ],
        "updates": [
            {"action": "remove-snapshot-ref", "ref-name": branch},
            {"action": "remove-snapshots", "snapshot-ids": [candidate_snapshot]},
        ]
    })
    .to_string()
}

fn committed_proof(snapshot: i64, schema_id: i32, timestamp_ms: Option<i64>) -> String {
    let mut version = json!({
        "table_uuid": TABLE_UUID,
        "snapshot_id": snapshot.to_string(),
        "schema_id": schema_id,
    });
    if let Some(ts) = timestamp_ms {
        version["timestamp_ms"] = json!(ts);
    }
    json!({"kind": "committed", "version": version}).to_string()
}

fn wap_state(p: &mut Primary, candidate: &str) -> Option<String> {
    let reply = p.sql("SHOW WAPS ON sales.raw.wap_t").unwrap();
    let rows = reply["rows"]["rows"].as_array().unwrap();
    rows.iter().find_map(|row| {
        let r = row.as_array().unwrap();
        (r[0].as_str() == Some(candidate)).then(|| r[1].as_str().unwrap().to_string())
    })
}

#[allow(clippy::too_many_arguments)]
fn write_candidate_on(
    p: &mut Primary,
    operation: U128,
    table_name: &str,
    table_uuid: &str,
    candidate: &str,
    base: Option<i64>,
    snapshot: i64,
    rows: u64,
) -> (String, String) {
    let sql = format!("WRITE WAP {candidate} AS INSERT INTO {table_name} VALUES (1, 'new')");
    let inspect = p
        .apply(Entry::WapWriteAdmit {
            session: SESSION.into(),
            operation,
            query_id: None,
            sql,
            now: 20,
        })
        .unwrap();
    assert_eq!(inspect["kind"], "wap_write_inspect");
    let namespace = inspect["namespace"].as_str().unwrap().to_string();
    let table = inspect["table"].as_str().unwrap().to_string();
    let warehouse = inspect["warehouse"].as_str().unwrap().to_string();
    let prepare = p
        .apply(Entry::WapWritePin {
            session: SESSION.into(),
            operation,
            pin: pin(
                &namespace,
                &table,
                table_uuid,
                0,
                base.map(|v| v.to_string()).as_deref(),
                operation,
            ),
            now: 21,
        })
        .unwrap();
    assert_eq!(prepare["kind"], "wap_write_prepare");
    let branch = branch_of(operation);
    let sent = p
        .apply(Entry::WapWritePrepared {
            session: SESSION.into(),
            operation,
            body: write_body(operation, snapshot, base, 0, &branch, 512)
                .replace(TABLE_UUID, table_uuid),
            snapshot_id: snapshot.to_string(),
            rows: rows.to_string(),
            columns: vec!["ID".into(), "V".into()],
            now: 22,
        })
        .unwrap();
    assert_eq!(sent["kind"], "wap_write_send");
    let done = p
        .apply(Entry::WapProof {
            session: SESSION.into(),
            operation,
            epoch: 0,
            actor: None,
            proof: committed_proof(snapshot, 0, None).replace(TABLE_UUID, table_uuid),
            now: 23,
        })
        .unwrap();
    assert_eq!(done["kind"], "done");
    (warehouse, table)
}

fn write_candidate(
    p: &mut Primary,
    operation: U128,
    candidate: &str,
    base: Option<i64>,
    snapshot: i64,
    rows: u64,
) -> (String, String) {
    write_candidate_on(
        p,
        operation,
        "sales.raw.wap_t",
        TABLE_UUID,
        candidate,
        base,
        snapshot,
        rows,
    )
}

fn audit_candidate_on(
    p: &mut Primary,
    operation: U128,
    table_name: &str,
    candidate: &str,
    expected: u64,
    actual: u64,
) -> Result<Json, String> {
    let sql = format!("AUDIT WAP {candidate} ON {table_name} EXPECT ROWS = {expected}");
    let reply = p
        .apply(Entry::WapAuditAdmit {
            session: SESSION.into(),
            operation,
            query_id: None,
            sql,
            now: 24,
        })
        .unwrap();
    assert_eq!(reply["kind"], "wap_audit_read");
    let epoch = reply["epoch"].as_u64().unwrap() as u32;
    p.apply(Entry::WapAuditResult {
        session: SESSION.into(),
        operation,
        epoch,
        rows: actual.to_string(),
        now: 25,
    })
}

fn audit_candidate(
    p: &mut Primary,
    operation: U128,
    candidate: &str,
    expected: u64,
    actual: u64,
) -> Result<Json, String> {
    audit_candidate_on(p, operation, "sales.raw.wap_t", candidate, expected, actual)
}

fn discard_candidate(p: &mut Primary, operation: U128, candidate: &str, snapshot: i64) -> Json {
    let sql = format!("DISCARD WAP {candidate} ON sales.raw.wap_t");
    let reply = p
        .apply(Entry::WapDiscardAdmit {
            session: SESSION.into(),
            operation,
            query_id: None,
            sql,
            now: 26,
        })
        .unwrap();
    assert_eq!(reply["kind"], "wap_discard_prepare");
    let branch = reply["branch"].as_str().unwrap().to_string();
    let epoch = reply["epoch"].as_u64().unwrap() as u32;
    let sent = p
        .apply(Entry::WapDiscardPrepared {
            session: SESSION.into(),
            operation,
            body: discard_body(&branch, snapshot),
            now: 27,
        })
        .unwrap();
    assert_eq!(sent["kind"], "wap_discard_send");
    let done = p
        .apply(Entry::WapProof {
            session: SESSION.into(),
            operation,
            epoch,
            actor: None,
            proof: committed_proof(snapshot, 0, None),
            now: 28,
        })
        .unwrap();
    assert_eq!(done["kind"], "done");
    done
}

#[test]
fn wap_prepared_duplicates_do_not_resend_before_or_after_unknown_and_restart() {
    let mut p = Primary::new();
    p.setup();
    let other_seed = p.next();
    p.apply(Entry::DevCreateUser {
        session: SESSION.into(),
        name: "OTHER".into(),
        issuer: "test".into(),
        subject: "other".into(),
        default_role: None,
        no_secondary_roles: false,
        seed: other_seed,
        now: 2,
    })
    .unwrap();
    p.apply(Entry::OpenSession {
        key: OTHER_SESSION.into(),
        user: "OTHER".into(),
    })
    .unwrap();

    let write_op = p.op();
    let write_sql = "WRITE WAP BATCH1 AS INSERT INTO sales.raw.wap_t VALUES (1, 'x')";
    let inspect = p
        .apply(Entry::WapWriteAdmit {
            session: SESSION.into(),
            operation: write_op,
            query_id: None,
            sql: write_sql.into(),
            now: 20,
        })
        .unwrap();
    assert_eq!(inspect["kind"], "wap_write_inspect");
    let namespace = inspect["namespace"].as_str().unwrap().to_string();
    let physical = inspect["table"].as_str().unwrap().to_string();
    p.apply(Entry::WapWritePin {
        session: SESSION.into(),
        operation: write_op,
        pin: pin(&namespace, &physical, TABLE_UUID, 0, None, write_op),
        now: 21,
    })
    .unwrap();
    let write_branch = branch_of(write_op);
    assert_wap_prepared_replay(
        &mut p,
        write_op,
        |session, now| Entry::WapWritePrepared {
            session: session.into(),
            operation: write_op,
            body: write_body(write_op, 100, None, 0, &write_branch, 512),
            snapshot_id: "100".into(),
            rows: "2".into(),
            columns: vec!["ID".into(), "V".into()],
            now,
        },
        "write",
        |reply| {
            assert_eq!(reply["branch"], write_branch);
            assert_eq!(reply["table_uuid"], TABLE_UUID);
        },
        &committed_proof(100, 0, None),
        22,
    );

    let audit_op = p.op();
    audit_candidate(&mut p, audit_op, "BATCH1", 2, 2).unwrap();
    let publish_op = p.op();
    let publish_sql = "PUBLISH WAP BATCH1 ON sales.raw.wap_t";
    let inspect = p
        .apply(Entry::WapPublishAdmit {
            session: SESSION.into(),
            operation: publish_op,
            query_id: None,
            sql: publish_sql.into(),
            now: 27,
        })
        .unwrap();
    assert_eq!(inspect["kind"], "wap_publish_inspect");
    p.apply(Entry::WapPublishPin {
        session: SESSION.into(),
        operation: publish_op,
        pin: pin(&namespace, &physical, TABLE_UUID, 0, None, publish_op),
        now: 28,
    })
    .unwrap();
    assert_wap_prepared_replay(
        &mut p,
        publish_op,
        |session, now| Entry::WapPublishPrepared {
            session: session.into(),
            operation: publish_op,
            body: publish_body(publish_op, 200, None, 100, 0, &write_branch, 5000),
            snapshot_id: "200".into(),
            timestamp_ms: 5000,
            now,
        },
        "publish",
        |reply| {
            assert_eq!(reply["branch"], write_branch);
            assert_eq!(reply["table_uuid"], TABLE_UUID);
            assert_eq!(reply["candidate_snapshot"], "100");
        },
        &committed_proof(200, 0, Some(5000)),
        29,
    );

    let write2 = p.op();
    write_candidate(&mut p, write2, "BATCH2", Some(200), 300, 2);
    let audit2 = p.op();
    audit_candidate(&mut p, audit2, "BATCH2", 2, 2).unwrap();
    let discard_op = p.op();
    let discard_sql = "DISCARD WAP BATCH2 ON sales.raw.wap_t";
    let inspect = p
        .apply(Entry::WapDiscardAdmit {
            session: SESSION.into(),
            operation: discard_op,
            query_id: None,
            sql: discard_sql.into(),
            now: 26,
        })
        .unwrap();
    assert_eq!(inspect["kind"], "wap_discard_prepare");
    let discard_branch = branch_of(write2);
    assert_wap_prepared_replay(
        &mut p,
        discard_op,
        |session, now| Entry::WapDiscardPrepared {
            session: session.into(),
            operation: discard_op,
            body: discard_body(&discard_branch, 300),
            now,
        },
        "discard",
        |reply| {
            assert_eq!(reply["branch"], discard_branch);
            assert_eq!(reply["table_uuid"], TABLE_UUID);
            assert_eq!(reply["candidate_snapshot"], "300");
        },
        &committed_proof(300, 0, None),
        27,
    );
}

#[test]
fn wap_write_audit_publish_journal_replay_and_cache_gating() {
    let mut p = Primary::new();
    p.setup();
    let write_op = p.op();
    let sql = "WRITE WAP batch1 AS INSERT INTO sales.raw.wap_t VALUES (3, 'new')";
    let admit = Entry::WapWriteAdmit {
        session: SESSION.into(),
        operation: write_op,
        query_id: None,
        sql: sql.into(),
        now: 20,
    };
    let inspect = p.apply(admit.clone()).unwrap();
    assert_eq!(inspect["kind"], "wap_write_inspect");
    assert_eq!(inspect["epoch"], 0);
    let namespace = inspect["namespace"].as_str().unwrap().to_string();
    let physical = inspect["table"].as_str().unwrap().to_string();
    let warehouse = inspect["warehouse"].as_str().unwrap().to_string();
    assert!(!warehouse.is_empty());

    // A pending WAP operation blocks conflicting writes, cache eligibility and GC.
    assert_eq!(p.account.gc_inventory(20).unwrap()["busy"], true);
    let bind_op = p.op();
    let err = p
        .account
        .bind_at_stage(
            SESSION,
            "INSERT INTO sales.raw.wap_t VALUES (4, 'x')",
            bind_op,
            None,
            Some(500),
            None,
        )
        .unwrap_err();
    assert_eq!(err.code.as_str(), "OPERATION_OUTCOME_UNKNOWN");
    let select_op = p.op();
    let bound = p
        .account
        .bind_at_stage(
            SESSION,
            "SELECT id FROM sales.raw.wap_t",
            select_op,
            None,
            Some(500),
            None,
        )
        .unwrap();
    assert_eq!(bound["request"]["result_cache"]["eligible"], false);
    let other_op = p.op();
    let err = p
        .apply(Entry::WapWriteAdmit {
            session: SESSION.into(),
            operation: other_op,
            query_id: None,
            sql: "WRITE WAP batch9 AS INSERT INTO sales.raw.wap_t VALUES (9, 'x')".into(),
            now: 20,
        })
        .unwrap_err();
    assert_eq!(err, "OPERATION_OUTCOME_UNKNOWN");

    let prepare = p
        .apply(Entry::WapWritePin {
            session: SESSION.into(),
            operation: write_op,
            pin: pin(&namespace, &physical, TABLE_UUID, 0, None, write_op),
            now: 21,
        })
        .unwrap();
    assert_eq!(prepare["kind"], "wap_write_prepare");
    let branch = branch_of(write_op);
    assert_eq!(prepare["branch"], branch);

    let candidate = 100;
    let sent = p
        .apply(Entry::WapWritePrepared {
            session: SESSION.into(),
            operation: write_op,
            body: write_body(write_op, candidate, None, 0, &branch, 512),
            snapshot_id: candidate.to_string(),
            rows: "3".into(),
            columns: vec!["ID".into(), "V".into()],
            now: 22,
        })
        .unwrap();
    assert_eq!(sent["kind"], "wap_write_send");
    assert_eq!(
        sent["body"],
        write_body(write_op, candidate, None, 0, &branch, 512)
    );
    assert_eq!(p.account.gc_inventory(22).unwrap()["busy"], true);

    let done = p
        .apply(Entry::WapProof {
            session: SESSION.into(),
            operation: write_op,
            epoch: 0,
            actor: None,
            proof: committed_proof(candidate, 0, None),
            now: 23,
        })
        .unwrap();
    assert_eq!(done["kind"], "done");
    let profile: Json = serde_json::from_str(done["profile"].as_str().unwrap()).unwrap();
    assert_eq!(profile["route"], "warehouse");
    assert_eq!(
        profile["access"]["modified"][0]["objectName"],
        "SALES.RAW.WAP_T"
    );
    let columns: Vec<&str> = profile["access"]["modified"][0]["columns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["columnName"].as_str().unwrap())
        .collect();
    assert_eq!(columns, ["ID", "V"]);
    assert!(profile["access"]["direct"].as_array().unwrap().is_empty());
    assert!(profile["access"]["base"].as_array().unwrap().is_empty());
    assert_eq!(wap_state(&mut p, "BATCH1").as_deref(), Some("WRITTEN"));
    let early_publish = p.op();
    assert_eq!(
        p.apply(Entry::WapPublishAdmit {
            session: SESSION.into(),
            operation: early_publish,
            query_id: None,
            sql: "PUBLISH WAP batch1 ON sales.raw.wap_t".into(),
            now: 23,
        })
        .unwrap_err(),
        "INVALID_STATE"
    );
    let inventory = p.account.gc_inventory(24).unwrap();
    assert!(inventory.get("busy").is_none());
    assert!(
        inventory["targets"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| { t["table"].as_str() == Some(physical.as_str()) })
    );

    // Replaying the same operation ID after commit does not create another candidate.
    let log_len = p.log.len();
    let replay_reply = p.apply(admit).unwrap();
    assert_eq!(replay_reply["kind"], "done");
    assert_eq!(p.log.len(), log_len);

    // Mismatched audit fails and leaves the candidate WRITTEN; a matching retry succeeds.
    let bad_audit_op = p.op();
    assert_eq!(
        audit_candidate(&mut p, bad_audit_op, "BATCH1", 4, 3),
        Err("POLICY_VIOLATION".into())
    );
    assert_eq!(wap_state(&mut p, "BATCH1").as_deref(), Some("WRITTEN"));
    // The failed operation ID cannot be reused with different SQL.
    let err = p
        .apply(Entry::WapAuditAdmit {
            session: SESSION.into(),
            operation: bad_audit_op,
            query_id: None,
            sql: "AUDIT WAP batch1 ON sales.raw.wap_t EXPECT ROWS = 3".into(),
            now: 26,
        })
        .unwrap_err();
    assert_eq!(err, "OPERATION_ID_CONFLICT");
    let audit_op = p.op();
    let audit_done = audit_candidate(&mut p, audit_op, "BATCH1", 3, 3).unwrap();
    let audit_profile: Json =
        serde_json::from_str(audit_done["profile"].as_str().unwrap()).unwrap();
    assert_eq!(audit_profile["route"], "warehouse");
    assert_eq!(
        audit_profile["access"]["direct"][0]["objectName"],
        "SALES.RAW.WAP_T"
    );
    assert!(
        audit_profile["access"]["direct"][0]["columns"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        audit_profile["access"]["base"][0]["objectName"],
        "SALES.RAW.WAP_T"
    );
    assert!(
        audit_profile["access"]["base"][0]["columns"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(
        audit_profile["access"]["modified"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(wap_state(&mut p, "BATCH1").as_deref(), Some("AUDITED"));
    // A matching audit result replay does not change state or append a second journal entry.
    let log_len = p.log.len();
    let epoch = 0;
    let replay_audit = p.apply(Entry::WapAuditResult {
        session: SESSION.into(),
        operation: audit_op,
        epoch,
        rows: "3".into(),
        now: 26,
    });
    assert!(replay_audit.is_err() || p.log.len() == log_len);

    // DROP TABLE and parent DROP SCHEMA are rejected while the candidate is unpublished.
    assert_eq!(
        p.sql("DROP TABLE sales.raw.wap_t").unwrap_err(),
        "OBJECT_HAS_DEPENDENTS"
    );
    assert_eq!(
        p.sql("DROP SCHEMA sales.raw").unwrap_err(),
        "OBJECT_HAS_DEPENDENTS"
    );

    // Publish: pin rejects a changed main snapshot, then a matching pin prepares and commits.
    let publish_op = p.op();
    let publish_query = p.next();
    let publish_sql = "PUBLISH WAP batch1 ON sales.raw.wap_t";
    let inspect = p
        .apply(Entry::WapPublishAdmit {
            session: SESSION.into(),
            operation: publish_op,
            query_id: Some(publish_query),
            sql: publish_sql.into(),
            now: 27,
        })
        .unwrap();
    assert_eq!(inspect["kind"], "wap_publish_inspect");
    assert_eq!(inspect["branch"], branch);
    assert_eq!(inspect["candidate_snapshot"], candidate.to_string());
    assert!(inspect["base_snapshot"].is_null());
    let wrong_pin = pin(
        &namespace,
        &physical,
        TABLE_UUID,
        0,
        Some("999"),
        publish_op,
    );
    let err = p
        .apply(Entry::WapPublishPin {
            session: SESSION.into(),
            operation: publish_op,
            pin: wrong_pin,
            now: 27,
        })
        .unwrap_err();
    assert_eq!(err, "CATALOG_VERSION_CHANGED");
    assert_eq!(wap_state(&mut p, "BATCH1").as_deref(), Some("AUDITED"));
    assert!(p.account.gc_inventory(27).unwrap().get("busy").is_none());

    let publish_op2 = p.op();
    let inspect = p
        .apply(Entry::WapPublishAdmit {
            session: SESSION.into(),
            operation: publish_op2,
            query_id: Some(publish_query),
            sql: publish_sql.into(),
            now: 28,
        })
        .unwrap();
    assert_eq!(inspect["kind"], "wap_publish_inspect");
    let prepare = p
        .apply(Entry::WapPublishPin {
            session: SESSION.into(),
            operation: publish_op2,
            pin: pin(&namespace, &physical, TABLE_UUID, 0, None, publish_op2),
            now: 28,
        })
        .unwrap();
    assert_eq!(prepare["kind"], "wap_publish_prepare");
    let publish_snapshot = 200;
    let publish_body_text = publish_body(
        publish_op2,
        publish_snapshot,
        None,
        candidate,
        0,
        &branch,
        5000,
    );
    let sent = p
        .apply(Entry::WapPublishPrepared {
            session: SESSION.into(),
            operation: publish_op2,
            body: publish_body_text.clone(),
            snapshot_id: publish_snapshot.to_string(),
            timestamp_ms: 5000,
            now: 29,
        })
        .unwrap();
    assert_eq!(sent["kind"], "wap_publish_send");
    assert_eq!(sent["body"], publish_body_text);
    assert_eq!(p.account.gc_inventory(29).unwrap()["busy"], true);
    let done = p
        .apply(Entry::WapProof {
            session: SESSION.into(),
            operation: publish_op2,
            epoch: 0,
            actor: None,
            proof: committed_proof(publish_snapshot, 0, Some(5000)),
            now: 30,
        })
        .unwrap();
    assert_eq!(done["kind"], "done");
    let publish_profile: Json = serde_json::from_str(done["profile"].as_str().unwrap()).unwrap();
    assert_eq!(
        publish_profile["access"]["modified"][0]["objectName"],
        "SALES.RAW.WAP_T"
    );
    let publish_columns: Vec<&str> = publish_profile["access"]["modified"][0]["columns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["columnName"].as_str().unwrap())
        .collect();
    assert_eq!(publish_columns, ["ID", "V"]);
    assert!(
        publish_profile["access"]["direct"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(wap_state(&mut p, "BATCH1").as_deref(), Some("PUBLISHED"));
    let snapshot = p
        .account
        .statement_snapshot(publish_query)
        .expect("publish statement snapshot");
    assert_eq!(snapshot.operation, publish_op2);
    assert_eq!(snapshot.snapshot_id, publish_snapshot);
    assert_eq!(snapshot.parent_snapshot_id, None);
    assert_eq!(snapshot.timestamp_ms, 5000);
    assert_eq!(snapshot.table_uuid, TABLE_UUID);
    assert_eq!(snapshot.namespace, namespace);
    assert_eq!(snapshot.table, physical);

    // A published candidate cannot be published or discarded again.
    let after_publish_op = p.op();
    let err = p
        .apply(Entry::WapPublishAdmit {
            session: SESSION.into(),
            operation: after_publish_op,
            query_id: None,
            sql: publish_sql.into(),
            now: 31,
        })
        .unwrap_err();
    assert_eq!(err, "INVALID_STATE");
    let discard_op = p.op();
    let discard_err = p
        .apply(Entry::WapDiscardAdmit {
            session: SESSION.into(),
            operation: discard_op,
            query_id: None,
            sql: "DISCARD WAP batch1 ON sales.raw.wap_t".into(),
            now: 31,
        })
        .unwrap_err();
    assert_eq!(discard_err, "INVALID_STATE");

    // Replaying the complete journal keeps the candidate state and statement snapshot.
    let replay_account = replay(&p.log);
    assert_eq!(
        replay_account
            .statement_snapshot(publish_query)
            .unwrap()
            .snapshot_id,
        publish_snapshot
    );
    let mut rp = Primary {
        account: replay_account,
        log: Vec::new(),
        n: p.n + 1000,
        ops: p.ops + 1000,
    };
    assert_eq!(wap_state(&mut rp, "BATCH1").as_deref(), Some("PUBLISHED"));
    assert!(rp.account.gc_inventory(32).unwrap().get("busy").is_none());
}

fn unknown_proof() -> String {
    r#"{"kind":"unknown"}"#.into()
}

const OTHER_SESSION: &str = "other";

fn apply_without_change(account: &mut Account, entry: &Entry) -> Json {
    let version = account.version();
    let applied = account.apply(entry).unwrap();
    assert!(!applied.changed, "replayed entry must not change state");
    assert_eq!(account.version(), version);
    applied.reply
}

fn apply_conflict_without_change(account: &mut Account, entry: &Entry) {
    let version = account.version();
    let error = account.apply(entry).unwrap_err();
    assert_eq!(error.code.as_str(), "OPERATION_ID_CONFLICT");
    assert_eq!(account.version(), version);
}

fn assert_wap_prepared_replay(
    p: &mut Primary,
    operation: U128,
    prepared: impl Fn(&str, i64) -> Entry,
    kind: &str,
    verify_reconcile: impl Fn(&Json),
    committed_proof: &str,
    now: i64,
) {
    let send_kind = format!("wap_{kind}_send");
    let reconcile_kind = format!("wap_{kind}_reconcile");
    let committed_has_profile = matches!(kind, "write" | "publish");
    let prepared_entry = |session: &str| prepared(session, now);
    apply_conflict_without_change(&mut p.account, &prepared_entry(OTHER_SESSION));

    let version = p.account.version();
    let sent = p.apply(prepared_entry(SESSION)).unwrap();
    assert_eq!(sent["kind"], send_kind);
    assert_eq!(p.account.version(), version + 1);

    let reconcile = apply_without_change(&mut p.account, &prepared_entry(SESSION));
    assert_eq!(reconcile["kind"], reconcile_kind);
    verify_reconcile(&reconcile);
    apply_conflict_without_change(&mut p.account, &prepared_entry(OTHER_SESSION));

    let mut replayed_maybe_sent = replay(&p.log);
    assert_eq!(
        apply_without_change(&mut replayed_maybe_sent, &prepared_entry(SESSION)),
        reconcile
    );

    let unknown_entry = Entry::WapProof {
        session: SESSION.into(),
        operation,
        epoch: 0,
        actor: None,
        proof: unknown_proof(),
        now: now + 1,
    };
    let version = p.account.version();
    assert_eq!(
        p.apply(unknown_entry).unwrap_err(),
        "OPERATION_OUTCOME_UNKNOWN"
    );
    assert_eq!(p.account.version(), version + 1);

    let after_unknown = apply_without_change(&mut p.account, &prepared_entry(SESSION));
    assert_eq!(after_unknown, reconcile);
    let mut replayed_unknown = replay(&p.log);
    assert_eq!(
        apply_without_change(&mut replayed_unknown, &prepared_entry(SESSION)),
        reconcile
    );

    let committed_entry = Entry::WapProof {
        session: SESSION.into(),
        operation,
        epoch: 0,
        actor: None,
        proof: committed_proof.to_string(),
        now: now + 2,
    };
    let version = p.account.version();
    let first_reply = p.apply(committed_entry.clone()).unwrap();
    assert_eq!(p.account.version(), version + 1);
    assert_eq!(first_reply["kind"], "done");
    assert_eq!(first_reply.get("profile").is_some(), committed_has_profile);
    apply_conflict_without_change(
        &mut p.account,
        &Entry::WapProof {
            session: OTHER_SESSION.into(),
            operation,
            epoch: 0,
            actor: None,
            proof: committed_proof.to_string(),
            now: now + 2,
        },
    );

    let stored = apply_without_change(&mut p.account, &prepared_entry(SESSION));
    assert_eq!(stored["kind"], "done");
    if committed_has_profile {
        assert!(first_reply["profile"].is_string());
        assert!(stored.get("profile").is_none());
        let mut expected = first_reply.clone();
        assert!(
            expected
                .as_object_mut()
                .unwrap()
                .remove("profile")
                .is_some()
        );
        assert_eq!(stored, expected);
    } else {
        assert!(first_reply.get("profile").is_none());
        assert_eq!(stored, first_reply);
    }
    assert_eq!(
        apply_without_change(&mut p.account, &committed_entry),
        stored
    );
    apply_conflict_without_change(&mut p.account, &prepared_entry(OTHER_SESSION));

    let mut replayed = replay(&p.log);
    assert_eq!(
        apply_without_change(&mut replayed, &prepared_entry(SESSION)),
        stored
    );
    assert_eq!(
        apply_without_change(&mut replayed, &committed_entry),
        stored
    );
}

fn set_storage_limit(p: &mut Primary, storage_bytes: Option<u64>) {
    p.apply(Entry::SetLimits {
        max_instances: None,
        daily_run_seconds: None,
        storage_bytes,
        warm_pool: 0,
    })
    .unwrap();
}

#[test]
fn wap_reconcile_replies_include_warehouse_for_publish_and_discard() {
    let mut p = Primary::new();
    p.setup();
    let write_op = p.op();
    write_candidate(&mut p, write_op, "BATCH1", None, 100, 2);
    let audit_op = p.op();
    audit_candidate(&mut p, audit_op, "BATCH1", 2, 2).unwrap();

    let publish_op = p.op();
    let publish_query = p.next();
    let publish_sql = "PUBLISH WAP batch1 ON sales.raw.wap_t";
    let inspect = p
        .apply(Entry::WapPublishAdmit {
            session: SESSION.into(),
            operation: publish_op,
            query_id: Some(publish_query),
            sql: publish_sql.into(),
            now: 27,
        })
        .unwrap();
    let namespace = inspect["namespace"].as_str().unwrap().to_string();
    let physical = inspect["table"].as_str().unwrap().to_string();
    assert!(!inspect["warehouse"].as_str().unwrap().is_empty());
    p.apply(Entry::WapPublishPin {
        session: SESSION.into(),
        operation: publish_op,
        pin: pin(&namespace, &physical, TABLE_UUID, 0, None, publish_op),
        now: 28,
    })
    .unwrap();
    let branch = branch_of(write_op);
    let publish_body = publish_body(publish_op, 200, None, 100, 0, &branch, 5000);
    p.apply(Entry::WapPublishPrepared {
        session: SESSION.into(),
        operation: publish_op,
        body: publish_body,
        snapshot_id: "200".into(),
        timestamp_ms: 5000,
        now: 29,
    })
    .unwrap();
    assert_eq!(
        p.apply(Entry::WapProof {
            session: SESSION.into(),
            operation: publish_op,
            epoch: 0,
            actor: None,
            proof: unknown_proof(),
            now: 30,
        })
        .unwrap_err(),
        "OPERATION_OUTCOME_UNKNOWN"
    );
    let log_len = p.log.len();
    let retry = p
        .apply(Entry::WapPublishAdmit {
            session: SESSION.into(),
            operation: publish_op,
            query_id: Some(publish_query),
            sql: publish_sql.into(),
            now: 30,
        })
        .unwrap();
    assert_eq!(retry["kind"], "wap_publish_reconcile");
    assert_eq!(retry["warehouse"], inspect["warehouse"]);
    assert_eq!(retry["branch"], branch);
    assert_eq!(retry["candidate_snapshot"], "100");
    assert_eq!(p.log.len(), log_len);
    p.apply(Entry::WapProof {
        session: SESSION.into(),
        operation: publish_op,
        epoch: 0,
        actor: None,
        proof: committed_proof(200, 0, Some(5000)),
        now: 31,
    })
    .unwrap();
    assert_eq!(wap_state(&mut p, "BATCH1").as_deref(), Some("PUBLISHED"));

    // A second candidate based on the published main snapshot can be discarded through reconciliation.
    let write2 = p.op();
    write_candidate(&mut p, write2, "BATCH2", Some(200), 300, 2);
    let audit2 = p.op();
    audit_candidate(&mut p, audit2, "BATCH2", 2, 2).unwrap();
    let discard_op = p.op();
    let discard_sql = "DISCARD WAP batch2 ON sales.raw.wap_t";
    let inspect = p
        .apply(Entry::WapDiscardAdmit {
            session: SESSION.into(),
            operation: discard_op,
            query_id: None,
            sql: discard_sql.into(),
            now: 26,
        })
        .unwrap();
    assert_eq!(inspect["kind"], "wap_discard_prepare");
    let branch2 = branch_of(write2);
    p.apply(Entry::WapDiscardPrepared {
        session: SESSION.into(),
        operation: discard_op,
        body: discard_body(&branch2, 300),
        now: 27,
    })
    .unwrap();
    assert_eq!(
        p.apply(Entry::WapProof {
            session: SESSION.into(),
            operation: discard_op,
            epoch: 0,
            actor: None,
            proof: unknown_proof(),
            now: 28,
        })
        .unwrap_err(),
        "OPERATION_OUTCOME_UNKNOWN"
    );
    let retry = p
        .apply(Entry::WapDiscardAdmit {
            session: SESSION.into(),
            operation: discard_op,
            query_id: None,
            sql: discard_sql.into(),
            now: 26,
        })
        .unwrap();
    assert_eq!(retry["kind"], "wap_discard_reconcile");
    assert_eq!(retry["warehouse"], inspect["warehouse"]);
    assert_eq!(retry["branch"], branch2);
    assert_eq!(retry["candidate_snapshot"], "300");
    p.apply(Entry::WapProof {
        session: SESSION.into(),
        operation: discard_op,
        epoch: 0,
        actor: None,
        proof: committed_proof(300, 0, None),
        now: 29,
    })
    .unwrap();
    assert_eq!(wap_state(&mut p, "BATCH2").as_deref(), Some("DISCARDED"));
    replay(&p.log);
}

#[test]
fn wap_storage_limit_blocks_new_operations_but_keeps_discard_replay_and_reconcile() {
    let mut p = Primary::new();
    p.setup();
    p.apply(Entry::StorageAdded { bytes: 1508 }).unwrap();
    set_storage_limit(&mut p, Some(1));

    let blocked = p.op();
    assert_eq!(
        p.apply(Entry::WapWriteAdmit {
            session: SESSION.into(),
            operation: blocked,
            query_id: None,
            sql: "WRITE WAP BATCH1 AS INSERT INTO sales.raw.wap_t VALUES (1, 'x')".into(),
            now: 20,
        })
        .unwrap_err(),
        "RESOURCE_LIMIT_EXCEEDED"
    );
    assert_eq!(wap_state(&mut p, "BATCH1"), None);

    set_storage_limit(&mut p, None);
    let write_op = p.op();
    write_candidate(&mut p, write_op, "BATCH1", None, 100, 2);
    let audit_op = p.op();
    let audit_sql = "AUDIT WAP BATCH1 ON sales.raw.wap_t EXPECT ROWS = 2";
    let audit_admit = Entry::WapAuditAdmit {
        session: SESSION.into(),
        operation: audit_op,
        query_id: None,
        sql: audit_sql.into(),
        now: 24,
    };
    let audit_read = p.apply(audit_admit.clone()).unwrap();
    assert_eq!(audit_read["kind"], "wap_audit_read");
    let epoch = audit_read["epoch"].as_u64().unwrap() as u32;
    p.apply(Entry::WapAuditResult {
        session: SESSION.into(),
        operation: audit_op,
        epoch,
        rows: "2".into(),
        now: 25,
    })
    .unwrap();
    assert_eq!(wap_state(&mut p, "BATCH1").as_deref(), Some("AUDITED"));

    set_storage_limit(&mut p, Some(1));
    let new_audit = p.op();
    assert_eq!(
        p.apply(Entry::WapAuditAdmit {
            session: SESSION.into(),
            operation: new_audit,
            query_id: None,
            sql: audit_sql.into(),
            now: 24,
        })
        .unwrap_err(),
        "RESOURCE_LIMIT_EXCEEDED"
    );
    let new_publish = p.op();
    assert_eq!(
        p.apply(Entry::WapPublishAdmit {
            session: SESSION.into(),
            operation: new_publish,
            query_id: None,
            sql: "PUBLISH WAP BATCH1 ON sales.raw.wap_t".into(),
            now: 27,
        })
        .unwrap_err(),
        "RESOURCE_LIMIT_EXCEEDED"
    );
    let new_write = p.op();
    assert_eq!(
        p.apply(Entry::WapWriteAdmit {
            session: SESSION.into(),
            operation: new_write,
            query_id: None,
            sql: "WRITE WAP BATCH9 AS INSERT INTO sales.raw.wap_t VALUES (9, 'x')".into(),
            now: 20,
        })
        .unwrap_err(),
        "RESOURCE_LIMIT_EXCEEDED"
    );
    // A decided operation still replays its recorded result under the limit.
    let log_len = p.log.len();
    let replay_audit = p.apply(audit_admit).unwrap();
    assert_eq!(replay_audit["kind"], "done");
    assert_eq!(p.log.len(), log_len);
    // DISCARD remains available for collection.
    let discard_op = p.op();
    discard_candidate(&mut p, discard_op, "BATCH1", 100);
    assert_eq!(wap_state(&mut p, "BATCH1").as_deref(), Some("DISCARDED"));

    // A send confirmed while the limit is reached is refused and releases the reservation.
    set_storage_limit(&mut p, None);
    let write2 = p.op();
    let sql2 = "WRITE WAP BATCH2 AS INSERT INTO sales.raw.wap_t VALUES (2, 'x')";
    let inspect = p
        .apply(Entry::WapWriteAdmit {
            session: SESSION.into(),
            operation: write2,
            query_id: None,
            sql: sql2.into(),
            now: 20,
        })
        .unwrap();
    let namespace = inspect["namespace"].as_str().unwrap().to_string();
    let physical = inspect["table"].as_str().unwrap().to_string();
    p.apply(Entry::WapWritePin {
        session: SESSION.into(),
        operation: write2,
        pin: pin(&namespace, &physical, TABLE_UUID, 0, None, write2),
        now: 21,
    })
    .unwrap();
    set_storage_limit(&mut p, Some(1));
    let branch = branch_of(write2);
    assert_eq!(
        p.apply(Entry::WapWritePrepared {
            session: SESSION.into(),
            operation: write2,
            body: write_body(write2, 101, None, 0, &branch, 512),
            snapshot_id: "101".into(),
            rows: "1".into(),
            columns: vec!["ID".into()],
            now: 22,
        })
        .unwrap_err(),
        "RESOURCE_LIMIT_EXCEEDED"
    );
    assert_eq!(wap_state(&mut p, "BATCH2"), None);

    // The released reservation allows a new operation; its sent-unknown retry still reconciles under the limit.
    set_storage_limit(&mut p, None);
    let write3 = p.op();
    let inspect = p
        .apply(Entry::WapWriteAdmit {
            session: SESSION.into(),
            operation: write3,
            query_id: None,
            sql: sql2.into(),
            now: 20,
        })
        .unwrap();
    let namespace = inspect["namespace"].as_str().unwrap().to_string();
    let physical = inspect["table"].as_str().unwrap().to_string();
    p.apply(Entry::WapWritePin {
        session: SESSION.into(),
        operation: write3,
        pin: pin(&namespace, &physical, TABLE_UUID, 0, None, write3),
        now: 21,
    })
    .unwrap();
    let branch3 = branch_of(write3);
    p.apply(Entry::WapWritePrepared {
        session: SESSION.into(),
        operation: write3,
        body: write_body(write3, 102, None, 0, &branch3, 512),
        snapshot_id: "102".into(),
        rows: "1".into(),
        columns: vec!["ID".into()],
        now: 22,
    })
    .unwrap();
    assert_eq!(
        p.apply(Entry::WapProof {
            session: SESSION.into(),
            operation: write3,
            epoch: 0,
            actor: None,
            proof: unknown_proof(),
            now: 23,
        })
        .unwrap_err(),
        "OPERATION_OUTCOME_UNKNOWN"
    );
    set_storage_limit(&mut p, Some(1));
    let log_len = p.log.len();
    let reconcile = p
        .apply(Entry::WapWriteAdmit {
            session: SESSION.into(),
            operation: write3,
            query_id: None,
            sql: sql2.into(),
            now: 20,
        })
        .unwrap();
    assert_eq!(reconcile["kind"], "wap_write_reconcile");
    assert_eq!(reconcile["warehouse"], inspect["warehouse"]);
    assert_eq!(p.log.len(), log_len);
    p.apply(Entry::WapProof {
        session: SESSION.into(),
        operation: write3,
        epoch: 0,
        actor: None,
        proof: committed_proof(102, 0, None),
        now: 24,
    })
    .unwrap();
    assert_eq!(wap_state(&mut p, "BATCH2").as_deref(), Some("WRITTEN"));

    // AUDIT result confirmation also rechecks the storage limit.
    set_storage_limit(&mut p, None);
    let audit2 = p.op();
    let audit_read = p
        .apply(Entry::WapAuditAdmit {
            session: SESSION.into(),
            operation: audit2,
            query_id: None,
            sql: "AUDIT WAP BATCH2 ON sales.raw.wap_t EXPECT ROWS = 1".into(),
            now: 24,
        })
        .unwrap();
    let epoch = audit_read["epoch"].as_u64().unwrap() as u32;
    set_storage_limit(&mut p, Some(1));
    assert_eq!(
        p.apply(Entry::WapAuditResult {
            session: SESSION.into(),
            operation: audit2,
            epoch,
            rows: "1".into(),
            now: 25,
        })
        .unwrap_err(),
        "RESOURCE_LIMIT_EXCEEDED"
    );
    assert_eq!(wap_state(&mut p, "BATCH2").as_deref(), Some("WRITTEN"));
    set_storage_limit(&mut p, None);
    let discard2 = p.op();
    discard_candidate(&mut p, discard2, "BATCH2", 102);
    replay(&p.log);
}

#[test]
fn wap_revalidation_checks_current_role_warehouse_and_target_before_send() {
    let mut p = Primary::new();
    p.setup();
    p.sql("CREATE ROLE r_test").unwrap();
    p.sql("GRANT USAGE ON WAREHOUSE WH TO ROLE r_test").unwrap();
    p.sql("GRANT USAGE ON DATABASE sales TO ROLE r_test")
        .unwrap();
    p.sql("GRANT USAGE ON SCHEMA sales.raw TO ROLE r_test")
        .unwrap();
    p.sql("GRANT ROLE r_test TO USER ADMIN").unwrap();

    let sql = "WRITE WAP BATCH1 AS INSERT INTO sales.raw.wap_t VALUES (1, 'x')";
    let op = p.op();
    let inspect = p
        .apply(Entry::WapWriteAdmit {
            session: SESSION.into(),
            operation: op,
            query_id: None,
            sql: sql.into(),
            now: 20,
        })
        .unwrap();
    let namespace = inspect["namespace"].as_str().unwrap().to_string();
    let physical = inspect["table"].as_str().unwrap().to_string();
    p.apply(Entry::WapWritePin {
        session: SESSION.into(),
        operation: op,
        pin: pin(&namespace, &physical, TABLE_UUID, 0, None, op),
        now: 21,
    })
    .unwrap();
    p.sql("USE ROLE r_test").unwrap();
    let branch = branch_of(op);
    assert_eq!(
        p.apply(Entry::WapWritePrepared {
            session: SESSION.into(),
            operation: op,
            body: write_body(op, 100, None, 0, &branch, 512),
            snapshot_id: "100".into(),
            rows: "1".into(),
            columns: vec!["ID".into()],
            now: 22,
        })
        .unwrap_err(),
        "OBJECT_NOT_FOUND"
    );
    p.sql("USE ROLE ACCOUNTADMIN").unwrap();
    assert_eq!(wap_state(&mut p, "BATCH1"), None);

    let op = p.op();
    let inspect = p
        .apply(Entry::WapWriteAdmit {
            session: SESSION.into(),
            operation: op,
            query_id: None,
            sql: sql.into(),
            now: 20,
        })
        .unwrap();
    let namespace = inspect["namespace"].as_str().unwrap().to_string();
    let physical = inspect["table"].as_str().unwrap().to_string();
    p.apply(Entry::WapWritePin {
        session: SESSION.into(),
        operation: op,
        pin: pin(&namespace, &physical, TABLE_UUID, 0, None, op),
        now: 21,
    })
    .unwrap();
    p.sql("CREATE WAREHOUSE wh2").unwrap();
    p.sql("USE WAREHOUSE wh2").unwrap();
    let branch = branch_of(op);
    assert_eq!(
        p.apply(Entry::WapWritePrepared {
            session: SESSION.into(),
            operation: op,
            body: write_body(op, 101, None, 0, &branch, 512),
            snapshot_id: "101".into(),
            rows: "1".into(),
            columns: vec!["ID".into()],
            now: 22,
        })
        .unwrap_err(),
        "CATALOG_VERSION_CHANGED"
    );
    assert_eq!(wap_state(&mut p, "BATCH1"), None);
    p.sql("USE WAREHOUSE WH").unwrap();

    let op = p.op();
    let inspect = p
        .apply(Entry::WapWriteAdmit {
            session: SESSION.into(),
            operation: op,
            query_id: None,
            sql: sql.into(),
            now: 20,
        })
        .unwrap();
    let namespace = inspect["namespace"].as_str().unwrap().to_string();
    let physical = inspect["table"].as_str().unwrap().to_string();
    p.apply(Entry::WapWritePin {
        session: SESSION.into(),
        operation: op,
        pin: pin(&namespace, &physical, TABLE_UUID, 0, None, op),
        now: 21,
    })
    .unwrap();
    p.sql("ALTER TABLE sales.raw.wap_t RENAME TO sales.raw.wap_renamed")
        .unwrap();
    let branch = branch_of(op);
    assert_eq!(
        p.apply(Entry::WapWritePrepared {
            session: SESSION.into(),
            operation: op,
            body: write_body(op, 102, None, 0, &branch, 512),
            snapshot_id: "102".into(),
            rows: "1".into(),
            columns: vec!["ID".into()],
            now: 22,
        })
        .unwrap_err(),
        "OBJECT_NOT_FOUND"
    );
    p.sql("ALTER TABLE sales.raw.wap_renamed RENAME TO sales.raw.wap_t")
        .unwrap();
    assert_eq!(wap_state(&mut p, "BATCH1"), None);
    replay(&p.log);
}

#[test]
fn wap_policy_change_revalidates_before_audit_result_and_send_but_allows_discard() {
    let mut p = Primary::new();
    p.setup();
    let write_op = p.op();
    write_candidate(&mut p, write_op, "BATCH1", None, 100, 2);

    // AUDIT result fails if a policy is added after the audit was admitted.
    let audit_op = p.op();
    let sql = "AUDIT WAP BATCH1 ON sales.raw.wap_t EXPECT ROWS = 2";
    let audit_read = p
        .apply(Entry::WapAuditAdmit {
            session: SESSION.into(),
            operation: audit_op,
            query_id: None,
            sql: sql.into(),
            now: 24,
        })
        .unwrap();
    let epoch = audit_read["epoch"].as_u64().unwrap() as u32;
    p.sql("CREATE ROW ACCESS POLICY sales.raw.wap_rap AS (arg BIGINT) RETURNS BOOLEAN -> arg > 0")
        .unwrap();
    p.sql("ALTER TABLE sales.raw.wap_t ADD ROW ACCESS POLICY sales.raw.wap_rap ON (id)")
        .unwrap();
    assert_eq!(
        p.apply(Entry::WapAuditResult {
            session: SESSION.into(),
            operation: audit_op,
            epoch,
            rows: "2".into(),
            now: 25,
        })
        .unwrap_err(),
        "FEATURE_NOT_SUPPORTED"
    );
    assert_eq!(wap_state(&mut p, "BATCH1").as_deref(), Some("WRITTEN"));
    p.sql("ALTER TABLE sales.raw.wap_t DROP ROW ACCESS POLICY sales.raw.wap_rap")
        .unwrap();
    let audit_op = p.op();
    audit_candidate(&mut p, audit_op, "BATCH1", 2, 2).unwrap();
    assert_eq!(wap_state(&mut p, "BATCH1").as_deref(), Some("AUDITED"));

    // PUBLISH prepared fails if a policy is added before the send is confirmed.
    let publish_op = p.op();
    let publish_sql = "PUBLISH WAP batch1 ON sales.raw.wap_t";
    let inspect = p
        .apply(Entry::WapPublishAdmit {
            session: SESSION.into(),
            operation: publish_op,
            query_id: None,
            sql: publish_sql.into(),
            now: 27,
        })
        .unwrap();
    let namespace = inspect["namespace"].as_str().unwrap().to_string();
    let physical = inspect["table"].as_str().unwrap().to_string();
    p.apply(Entry::WapPublishPin {
        session: SESSION.into(),
        operation: publish_op,
        pin: pin(&namespace, &physical, TABLE_UUID, 0, None, publish_op),
        now: 28,
    })
    .unwrap();
    p.sql("ALTER TABLE sales.raw.wap_t ADD ROW ACCESS POLICY sales.raw.wap_rap ON (id)")
        .unwrap();
    let branch = branch_of(write_op);
    assert_eq!(
        p.apply(Entry::WapPublishPrepared {
            session: SESSION.into(),
            operation: publish_op,
            body: publish_body(publish_op, 200, None, 100, 0, &branch, 5000),
            snapshot_id: "200".into(),
            timestamp_ms: 5000,
            now: 29,
        })
        .unwrap_err(),
        "FEATURE_NOT_SUPPORTED"
    );
    assert_eq!(wap_state(&mut p, "BATCH1").as_deref(), Some("AUDITED"));

    // DISCARD is still allowed even after the policy is attached.
    let discard_op = p.op();
    discard_candidate(&mut p, discard_op, "BATCH1", 100);
    assert_eq!(wap_state(&mut p, "BATCH1").as_deref(), Some("DISCARDED"));

    // WRITE prepared also rechecks the policy before confirming the send.
    p.sql("ALTER TABLE sales.raw.wap_t DROP ROW ACCESS POLICY sales.raw.wap_rap")
        .unwrap();
    let write2 = p.op();
    let sql2 = "WRITE WAP BATCH2 AS INSERT INTO sales.raw.wap_t VALUES (2, 'x')";
    let inspect = p
        .apply(Entry::WapWriteAdmit {
            session: SESSION.into(),
            operation: write2,
            query_id: None,
            sql: sql2.into(),
            now: 20,
        })
        .unwrap();
    let namespace = inspect["namespace"].as_str().unwrap().to_string();
    let physical = inspect["table"].as_str().unwrap().to_string();
    p.apply(Entry::WapWritePin {
        session: SESSION.into(),
        operation: write2,
        pin: pin(&namespace, &physical, TABLE_UUID, 0, None, write2),
        now: 21,
    })
    .unwrap();
    p.sql("ALTER TABLE sales.raw.wap_t ADD ROW ACCESS POLICY sales.raw.wap_rap ON (id)")
        .unwrap();
    let branch2 = branch_of(write2);
    assert_eq!(
        p.apply(Entry::WapWritePrepared {
            session: SESSION.into(),
            operation: write2,
            body: write_body(write2, 300, None, 0, &branch2, 512),
            snapshot_id: "300".into(),
            rows: "1".into(),
            columns: vec!["ID".into()],
            now: 22,
        })
        .unwrap_err(),
        "FEATURE_NOT_SUPPORTED"
    );
    assert_eq!(wap_state(&mut p, "BATCH2"), None);
    replay(&p.log);
}

#[test]
fn wap_audit_result_revalidation_rejects_role_change() {
    let mut p = Primary::new();
    p.setup();
    let write_op = p.op();
    write_candidate(&mut p, write_op, "BATCH1", None, 100, 2);
    let audit_op = p.op();
    let audit_read = p
        .apply(Entry::WapAuditAdmit {
            session: SESSION.into(),
            operation: audit_op,
            query_id: None,
            sql: "AUDIT WAP BATCH1 ON sales.raw.wap_t EXPECT ROWS = 2".into(),
            now: 24,
        })
        .unwrap();
    let epoch = audit_read["epoch"].as_u64().unwrap() as u32;
    p.sql("USE ROLE PUBLIC").unwrap();
    assert_eq!(
        p.apply(Entry::WapAuditResult {
            session: SESSION.into(),
            operation: audit_op,
            epoch,
            rows: "2".into(),
            now: 25,
        })
        .unwrap_err(),
        "NO_CURRENT_WAREHOUSE"
    );
    p.sql("USE ROLE ACCOUNTADMIN").unwrap();
    assert_eq!(wap_state(&mut p, "BATCH1").as_deref(), Some("WRITTEN"));
    replay(&p.log);
}

#[test]
fn wap_audit_result_revalidation_rejects_warehouse_change() {
    let mut p = Primary::new();
    p.setup();
    let write_op = p.op();
    write_candidate(&mut p, write_op, "BATCH1", None, 100, 2);
    let audit_op = p.op();
    let audit_read = p
        .apply(Entry::WapAuditAdmit {
            session: SESSION.into(),
            operation: audit_op,
            query_id: None,
            sql: "AUDIT WAP BATCH1 ON sales.raw.wap_t EXPECT ROWS = 2".into(),
            now: 24,
        })
        .unwrap();
    let epoch = audit_read["epoch"].as_u64().unwrap() as u32;
    p.sql("CREATE WAREHOUSE wh2").unwrap();
    p.sql("USE WAREHOUSE wh2").unwrap();
    assert_eq!(
        p.apply(Entry::WapAuditResult {
            session: SESSION.into(),
            operation: audit_op,
            epoch,
            rows: "2".into(),
            now: 25,
        })
        .unwrap_err(),
        "CATALOG_VERSION_CHANGED"
    );
    assert_eq!(wap_state(&mut p, "BATCH1").as_deref(), Some("WRITTEN"));
    p.sql("USE WAREHOUSE WH").unwrap();
    replay(&p.log);
}

#[test]
fn wap_failed_audit_result_has_no_access_profile() {
    let mut p = Primary::new();
    p.setup();
    let write_op = p.op();
    write_candidate(&mut p, write_op, "BATCH1", None, 100, 2);
    let audit_op = p.op();
    let audit_read = p
        .apply(Entry::WapAuditAdmit {
            session: SESSION.into(),
            operation: audit_op,
            query_id: None,
            sql: "AUDIT WAP BATCH1 ON sales.raw.wap_t EXPECT ROWS = 2".into(),
            now: 24,
        })
        .unwrap();
    let epoch = audit_read["epoch"].as_u64().unwrap() as u32;
    let applied = p
        .account
        .apply(&Entry::WapAuditResult {
            session: SESSION.into(),
            operation: audit_op,
            epoch,
            rows: "9".into(),
            now: 25,
        })
        .unwrap();
    assert!(applied.reply.get("profile").is_none());
    assert_eq!(applied.reply["error"]["code"], "POLICY_VIOLATION");
    assert_eq!(p.account.gc_inventory(25).unwrap().get("busy"), None);
}

#[test]
fn wap_unknown_proof_stays_pinned_until_reconciled() {
    let mut p = Primary::new();
    p.setup();
    let write_op = p.op();
    let sql = "WRITE WAP batch1 AS INSERT INTO sales.raw.wap_t VALUES (1, 'a')";
    let admit = Entry::WapWriteAdmit {
        session: SESSION.into(),
        operation: write_op,
        query_id: None,
        sql: sql.into(),
        now: 20,
    };
    let inspect = p.apply(admit.clone()).unwrap();
    let namespace = inspect["namespace"].as_str().unwrap().to_string();
    let physical = inspect["table"].as_str().unwrap().to_string();
    p.apply(Entry::WapWritePin {
        session: SESSION.into(),
        operation: write_op,
        pin: pin(&namespace, &physical, TABLE_UUID, 0, None, write_op),
        now: 21,
    })
    .unwrap();
    let branch = branch_of(write_op);
    p.apply(Entry::WapWritePrepared {
        session: SESSION.into(),
        operation: write_op,
        body: write_body(write_op, 100, None, 0, &branch, 512),
        snapshot_id: "100".into(),
        rows: "1".into(),
        columns: vec!["ID".into()],
        now: 22,
    })
    .unwrap();
    let err = p
        .apply(Entry::WapProof {
            session: SESSION.into(),
            operation: write_op,
            epoch: 0,
            actor: None,
            proof: r#"{"kind":"unknown"}"#.into(),
            now: 23,
        })
        .unwrap_err();
    assert_eq!(err, "OPERATION_OUTCOME_UNKNOWN");
    assert_eq!(wap_state(&mut p, "BATCH1"), None);
    assert_eq!(p.account.gc_inventory(23).unwrap()["busy"], true);

    // Retrying the same operation ID asks the engine to reconcile, without changing the journal.
    let log_len = p.log.len();
    let retry = p.apply(admit).unwrap();
    assert_eq!(retry["kind"], "wap_write_reconcile");
    assert_eq!(retry["branch"], branch);
    assert_eq!(retry["base_snapshot"], Json::Null);
    assert_eq!(retry["warehouse"], inspect["warehouse"]);
    assert!(!retry["warehouse"].as_str().unwrap().is_empty());
    assert_eq!(p.log.len(), log_len);

    // ACCOUNTADMIN can reconcile through the operation ledger; the proof entry keeps the admin actor.
    let reconcile = p
        .sql(&format!(
            "ALTER OPERATION '{}' RECONCILE",
            format_operation_id(OperationId(write_op.0))
        ))
        .unwrap();
    assert_eq!(reconcile["kind"], "reconcile_wap");
    assert_eq!(reconcile["wap_kind"], "write");
    assert_eq!(
        reconcile["operation"],
        format_operation_id(OperationId(write_op.0))
    );
    assert!(reconcile["actor"].is_string());
    let actor: U128 = serde_json::from_value(reconcile["actor"].clone()).unwrap();
    let proof = p
        .apply(Entry::WapProof {
            session: SESSION.into(),
            operation: write_op,
            epoch: 0,
            actor: Some(actor),
            proof: committed_proof(100, 0, None),
            now: 24,
        })
        .unwrap();
    assert_eq!(proof["kind"], "done");
    assert_eq!(proof["rows"]["rows"][0][1], "COMMITTED");
    assert_eq!(wap_state(&mut p, "BATCH1").as_deref(), Some("WRITTEN"));
    let mut rp = Primary {
        account: replay(&p.log),
        log: Vec::new(),
        n: p.n + 1000,
        ops: p.ops + 1000,
    };
    assert_eq!(wap_state(&mut rp, "BATCH1").as_deref(), Some("WRITTEN"));
}

#[test]
fn wap_delayed_publish_visibility_uses_proof_journal_time_and_survives_replay() {
    let mut p = Primary::new();
    p.setup();
    let write_op = p.op();
    write_candidate(&mut p, write_op, "BATCH1", None, 100, 2);
    let audit_op = p.op();
    audit_candidate(&mut p, audit_op, "BATCH1", 2, 2).unwrap();

    let publish_op = p.op();
    let publish_query = p.next();
    let publish_sql = "PUBLISH WAP batch1 ON sales.raw.wap_t";
    let inspect = p
        .apply(Entry::WapPublishAdmit {
            session: SESSION.into(),
            operation: publish_op,
            query_id: Some(publish_query),
            sql: publish_sql.into(),
            now: 27,
        })
        .unwrap();
    let namespace = inspect["namespace"].as_str().unwrap().to_string();
    let physical = inspect["table"].as_str().unwrap().to_string();
    p.apply(Entry::WapPublishPin {
        session: SESSION.into(),
        operation: publish_op,
        pin: pin(&namespace, &physical, TABLE_UUID, 0, None, publish_op),
        now: 28,
    })
    .unwrap();
    let branch = branch_of(write_op);
    let publish_snapshot = 200;
    // The engine prepares snapshot timestamp 5000 before the network send.
    p.apply(Entry::WapPublishPrepared {
        session: SESSION.into(),
        operation: publish_op,
        body: publish_body(publish_op, publish_snapshot, None, 100, 0, &branch, 5000),
        snapshot_id: publish_snapshot.to_string(),
        timestamp_ms: 5000,
        now: 29,
    })
    .unwrap();

    fn history(account: &Account, sql: &str) -> Json {
        let bound = account
            .bind_at(SESSION, sql, U128(1), None, Some(10_000))
            .unwrap();
        bound["request"]["bindings"][0]["history"].clone()
    }
    let timestamp_sql = "SELECT id FROM sales.raw.wap_t AT(TIMESTAMP => '2026-01-01T00:00:05Z')";
    let offset_sql = "SELECT id FROM sales.raw.wap_t BEFORE(OFFSET => -5)";
    // While the commit/proof is pending, the prepared snapshot is guarded even after
    // a restart; its prepare timestamp is not a publication visibility boundary.
    let pending_history = history(&p.account, timestamp_sql);
    assert_eq!(pending_history["pending_snapshots"], json!(["200"]));
    assert!(pending_history.get("snapshot_visibility").is_none());
    assert_eq!(
        history(&replay(&p.log), offset_sql)["pending_snapshots"],
        json!(["200"])
    );

    // The delayed proof is journaled at 9000 ms; the physical snapshot timestamp stays 5000.
    p.apply(Entry::WapProof {
        session: SESSION.into(),
        operation: publish_op,
        epoch: 0,
        actor: None,
        proof: committed_proof(publish_snapshot, 0, Some(5000)),
        now: 9000,
    })
    .unwrap();
    for sql in [timestamp_sql, offset_sql] {
        let h = history(&p.account, sql);
        assert_eq!(h["snapshot_visibility"], json!([["200", 9000]]));
        assert!(h.get("pending_snapshots").is_none());
        let h = history(&replay(&p.log), sql);
        assert_eq!(h["snapshot_visibility"], json!([["200", 9000]]));
        assert!(h.get("pending_snapshots").is_none());
    }

    // AT(STATEMENT) keeps physical snapshot verification fields and omits visibility data.
    let statement_sql = format!(
        "SELECT id FROM sales.raw.wap_t AT(STATEMENT => '{}')",
        format_operation_id(OperationId(publish_query.0))
    );
    let h = history(&p.account, &statement_sql);
    assert_eq!(h["point"]["kind"], "statement");
    assert_eq!(h["point"]["snapshot_id"], "200");
    assert_eq!(h["point"]["timestamp_ms"], 5000);
    assert!(h.get("snapshot_visibility").is_none());
    assert!(h.get("pending_snapshots").is_none());
    assert_eq!(history(&replay(&p.log), &statement_sql), h);
}

#[test]
fn wap_operation_id_binds_name_resolution_warehouse_and_session_context() {
    let mut p = Primary::new();
    p.setup();
    p.all("CREATE SCHEMA sales.other");
    p.create_table(
        "sales.other.wap_t",
        "id BIGINT, v VARCHAR",
        "00000000-0000-4000-8000-000000000002",
    );
    p.sql("USE SCHEMA sales.raw").unwrap();
    let op = p.op();
    let sql = "WRITE WAP scope AS INSERT INTO wap_t VALUES (1, 'a')";
    let admit = |op| Entry::WapWriteAdmit {
        session: SESSION.into(),
        operation: op,
        query_id: None,
        sql: sql.into(),
        now: 20,
    };
    let first = p.apply(admit(op)).unwrap();
    assert_eq!(first["kind"], "wap_write_inspect");

    p.sql("USE SCHEMA sales.other").unwrap();
    let log_len = p.log.len();
    assert_eq!(p.apply(admit(op)).unwrap_err(), "OPERATION_ID_CONFLICT");
    assert_eq!(p.log.len(), log_len);
    p.sql("USE SCHEMA sales.raw").unwrap();
    let log_len = p.log.len();
    assert_eq!(p.apply(admit(op)).unwrap(), first);
    assert_eq!(p.log.len(), log_len);

    p.all("CREATE WAREHOUSE wh2; USE WAREHOUSE wh2");
    assert_eq!(p.apply(admit(op)).unwrap_err(), "OPERATION_ID_CONFLICT");
    p.sql("USE WAREHOUSE WH").unwrap();
    p.sql("ALTER SESSION SET TIMEZONE = 'America/New_York'")
        .unwrap();
    assert_eq!(p.apply(admit(op)).unwrap_err(), "OPERATION_ID_CONFLICT");
    p.sql("ALTER SESSION SET TIMEZONE = 'UTC'").unwrap();
    p.sql("ALTER SESSION SET QUERY_TAG = 'not-result-affecting'")
        .unwrap();
    assert_eq!(p.apply(admit(op)).unwrap(), first);
    let _ = replay(&p.log);
}

#[test]
fn wap_discard_conflict_policy_drop_and_fail_paths() {
    let mut p = Primary::new();
    p.setup();
    let write_op = p.op();
    let (_, physical) = write_candidate(&mut p, write_op, "BATCH1", None, 100, 2);
    let audit_op = p.op();
    audit_candidate(&mut p, audit_op, "BATCH1", 2, 2).unwrap();
    assert_eq!(wap_state(&mut p, "BATCH1").as_deref(), Some("AUDITED"));

    // A failed WAP-pin (main changed) leaves the candidate intact and allows DISCARD afterwards.
    let publish_op = p.op();
    let query_id = p.next();
    let publish = p
        .apply(Entry::WapPublishAdmit {
            session: SESSION.into(),
            operation: publish_op,
            query_id: Some(query_id),
            sql: "PUBLISH WAP batch1 ON sales.raw.wap_t".into(),
            now: 27,
        })
        .unwrap();
    assert_eq!(publish["kind"], "wap_publish_inspect");
    let namespace = publish["namespace"].as_str().unwrap().to_string();
    let wrong = pin(
        &namespace,
        &physical,
        TABLE_UUID,
        0,
        Some("999"),
        publish_op,
    );
    assert_eq!(
        p.apply(Entry::WapPublishPin {
            session: SESSION.into(),
            operation: publish_op,
            pin: wrong,
            now: 27,
        })
        .unwrap_err(),
        "CATALOG_VERSION_CHANGED"
    );
    assert_eq!(wap_state(&mut p, "BATCH1").as_deref(), Some("AUDITED"));
    // A second write while a candidate is open fails.
    let second_write_op = p.op();
    let err = p
        .apply(Entry::WapWriteAdmit {
            session: SESSION.into(),
            operation: second_write_op,
            query_id: None,
            sql: "WRITE WAP batch2 AS INSERT INTO sales.raw.wap_t VALUES (2, 'b')".into(),
            now: 27,
        })
        .unwrap_err();
    assert_eq!(err, "INVALID_STATE");

    // A policy added after AUDIT disables WRITE/AUDIT/PUBLISH but not DISCARD.
    p.all(
        "CREATE ROW ACCESS POLICY sales.raw.wap_rap AS (arg BIGINT) RETURNS BOOLEAN -> arg > 0;
         ALTER TABLE sales.raw.wap_t ADD ROW ACCESS POLICY sales.raw.wap_rap ON (id)",
    );
    let policy_audit_op = p.op();
    let err = p
        .apply(Entry::WapAuditAdmit {
            session: SESSION.into(),
            operation: policy_audit_op,
            query_id: None,
            sql: "AUDIT WAP batch1 ON sales.raw.wap_t EXPECT ROWS = 2".into(),
            now: 27,
        })
        .unwrap_err();
    assert_eq!(err, "FEATURE_NOT_SUPPORTED");
    let policy_publish_op = p.op();
    let err = p
        .apply(Entry::WapPublishAdmit {
            session: SESSION.into(),
            operation: policy_publish_op,
            query_id: None,
            sql: "PUBLISH WAP batch1 ON sales.raw.wap_t".into(),
            now: 27,
        })
        .unwrap_err();
    assert_eq!(err, "FEATURE_NOT_SUPPORTED");
    let policy_write_op = p.op();
    let err = p
        .apply(Entry::WapWriteAdmit {
            session: SESSION.into(),
            operation: policy_write_op,
            query_id: None,
            sql: "WRITE WAP batch3 AS INSERT INTO sales.raw.wap_t VALUES (3, 'c')".into(),
            now: 27,
        })
        .unwrap_err();
    assert_eq!(err, "FEATURE_NOT_SUPPORTED");
    assert_eq!(
        p.sql("DROP TABLE sales.raw.wap_t").unwrap_err(),
        "OBJECT_HAS_DEPENDENTS"
    );
    let discard_op = p.op();
    discard_candidate(&mut p, discard_op, "BATCH1", 100);
    assert_eq!(wap_state(&mut p, "BATCH1").as_deref(), Some("DISCARDED"));
    // Once discarded, the table can be dropped.
    p.sql("DROP TABLE sales.raw.wap_t").unwrap();

    // A fail before send releases the reservation and keeps the failed operation ID reusable only for replay.
    p.create_table(
        "sales.raw.wap_f",
        "id BIGINT",
        "00000000-0000-4000-8000-000000000002",
    );
    p.sql("USE SCHEMA sales.raw").unwrap();
    let fail_op = p.op();
    let fail_sql = "WRITE WAP failed AS INSERT INTO sales.raw.wap_f VALUES (1)";
    let admit = Entry::WapWriteAdmit {
        session: SESSION.into(),
        operation: fail_op,
        query_id: None,
        sql: fail_sql.into(),
        now: 40,
    };
    let inspect = p.apply(admit.clone()).unwrap();
    assert_eq!(inspect["kind"], "wap_write_inspect");
    let err = p
        .apply(Entry::WapFail {
            session: SESSION.into(),
            operation: fail_op,
            epoch: 0,
            error: json!({"code": "INVALID_PARAMETER_VALUE", "sqlstate": "22023", "message": "stop"}),
            now: 40,
        })
        .unwrap_err();
    assert_eq!(err, "INVALID_PARAMETER_VALUE");
    assert_eq!(
        p.apply(admit).unwrap_err(),
        "INVALID_PARAMETER_VALUE",
        "a decided failure replays its recorded error"
    );
    // The failed reservation is released, so a new operation can write the same candidate name.
    let retry_op = p.op();
    let ok = p
        .apply(Entry::WapWriteAdmit {
            session: SESSION.into(),
            operation: retry_op,
            query_id: None,
            sql: "WRITE WAP failed AS INSERT INTO sales.raw.wap_f VALUES (2)".into(),
            now: 41,
        })
        .unwrap();
    assert_eq!(ok["kind"], "wap_write_inspect");
    let _ = replay(&p.log);
}

#[test]
fn wap_pending_audit_serializes_candidate_and_failed_reaudit_requires_audit() {
    let mut p = Primary::new();
    p.setup();
    let write_op = p.op();
    write_candidate(&mut p, write_op, "BATCH1", None, 100, 2);
    let audit_op = p.op();
    audit_candidate(&mut p, audit_op, "BATCH1", 2, 2).unwrap();
    assert_eq!(wap_state(&mut p, "BATCH1").as_deref(), Some("AUDITED"));

    let reaudit_op = p.op();
    let reaudit_sql = "AUDIT WAP BATCH1 ON sales.raw.wap_t EXPECT ROWS = 2";
    let reaudit_admit = Entry::WapAuditAdmit {
        session: SESSION.into(),
        operation: reaudit_op,
        query_id: None,
        sql: reaudit_sql.into(),
        now: 24,
    };
    let reaudit_reply = p.apply(reaudit_admit.clone()).unwrap();
    assert_eq!(reaudit_reply["kind"], "wap_audit_read");
    let reaudit_epoch = reaudit_reply["epoch"].as_u64().unwrap() as u32;
    let log_len = p.log.len();

    // Same-ID retry returns the pending audit read without appending to the journal.
    assert_eq!(p.apply(reaudit_admit.clone()).unwrap(), reaudit_reply);
    assert_eq!(p.log.len(), log_len);

    // Pending re-audit blocks publish, discard, and another audit on the same candidate.
    let publish_sql = "PUBLISH WAP BATCH1 ON sales.raw.wap_t";
    let publish_admit = |operation| Entry::WapPublishAdmit {
        session: SESSION.into(),
        operation,
        query_id: None,
        sql: publish_sql.into(),
        now: 27,
    };
    let blocked_publish = p.op();
    assert_eq!(
        p.apply(publish_admit(blocked_publish)).unwrap_err(),
        "INVALID_STATE"
    );
    let blocked_discard = p.op();
    assert_eq!(
        p.apply(Entry::WapDiscardAdmit {
            session: SESSION.into(),
            operation: blocked_discard,
            query_id: None,
            sql: "DISCARD WAP BATCH1 ON sales.raw.wap_t".into(),
            now: 26,
        })
        .unwrap_err(),
        "INVALID_STATE"
    );
    let concurrent_audit = p.op();
    assert_eq!(
        p.apply(Entry::WapAuditAdmit {
            session: SESSION.into(),
            operation: concurrent_audit,
            query_id: None,
            sql: reaudit_sql.into(),
            now: 24,
        })
        .unwrap_err(),
        "INVALID_STATE"
    );
    assert_eq!(p.log.len(), log_len);

    // A pending audit does not block ordinary writes to the table.
    let ordinary_op = p.op();
    assert!(
        p.account
            .bind_at_stage(
                SESSION,
                "INSERT INTO sales.raw.wap_t VALUES (4, 'x')",
                ordinary_op,
                None,
                Some(500),
                None,
            )
            .is_ok()
    );

    // Replay restores the pending re-audit and the same-ID replay/serialization behavior.
    let mut rp = Primary {
        account: replay(&p.log),
        log: Vec::new(),
        n: p.n + 1000,
        ops: p.ops + 1000,
    };
    assert_eq!(rp.apply(reaudit_admit.clone()).unwrap(), reaudit_reply);
    assert!(rp.log.is_empty());
    let replayed_publish = rp.op();
    assert_eq!(
        rp.apply(publish_admit(replayed_publish)).unwrap_err(),
        "INVALID_STATE"
    );

    // Failing re-audit clears AUDITED; publication stays blocked until a matching audit.
    assert_eq!(
        p.apply(Entry::WapAuditResult {
            session: SESSION.into(),
            operation: reaudit_op,
            epoch: reaudit_epoch,
            rows: "3".into(),
            now: 25,
        })
        .unwrap_err(),
        "POLICY_VIOLATION"
    );
    assert_eq!(wap_state(&mut p, "BATCH1").as_deref(), Some("WRITTEN"));
    let publish_while_written = p.op();
    assert_eq!(
        p.apply(publish_admit(publish_while_written)).unwrap_err(),
        "INVALID_STATE"
    );
    let fresh_audit = p.op();
    audit_candidate(&mut p, fresh_audit, "BATCH1", 2, 2).unwrap();
    assert_eq!(wap_state(&mut p, "BATCH1").as_deref(), Some("AUDITED"));

    // After a matching re-audit, a fresh publish ID completes and replays its result.
    let publish_op = p.op();
    let publish_query = p.next();
    let inspect = p
        .apply(Entry::WapPublishAdmit {
            session: SESSION.into(),
            operation: publish_op,
            query_id: Some(publish_query),
            sql: publish_sql.into(),
            now: 27,
        })
        .unwrap();
    assert_eq!(inspect["kind"], "wap_publish_inspect");
    let namespace = inspect["namespace"].as_str().unwrap().to_string();
    let physical = inspect["table"].as_str().unwrap().to_string();
    p.apply(Entry::WapPublishPin {
        session: SESSION.into(),
        operation: publish_op,
        pin: pin(&namespace, &physical, TABLE_UUID, 0, None, publish_op),
        now: 28,
    })
    .unwrap();
    let branch = branch_of(write_op);
    let publish_snapshot = 200;
    p.apply(Entry::WapPublishPrepared {
        session: SESSION.into(),
        operation: publish_op,
        body: publish_body(publish_op, publish_snapshot, None, 100, 0, &branch, 5000),
        snapshot_id: publish_snapshot.to_string(),
        timestamp_ms: 5000,
        now: 29,
    })
    .unwrap();
    let done = p
        .apply(Entry::WapProof {
            session: SESSION.into(),
            operation: publish_op,
            epoch: 0,
            actor: None,
            proof: committed_proof(publish_snapshot, 0, Some(5000)),
            now: 30,
        })
        .unwrap();
    assert_eq!(done["kind"], "done");
    assert_eq!(wap_state(&mut p, "BATCH1").as_deref(), Some("PUBLISHED"));
    replay(&p.log);
    let log_len = p.log.len();
    let replay_publish = p
        .apply(Entry::WapPublishAdmit {
            session: SESSION.into(),
            operation: publish_op,
            query_id: Some(publish_query),
            sql: publish_sql.into(),
            now: 30,
        })
        .unwrap();
    assert_eq!(replay_publish["kind"], "done");
    assert_eq!(p.log.len(), log_len);
}

#[test]
fn wap_publish_and_discard_pending_serialize_same_candidate() {
    let mut p = Primary::new();
    p.setup();
    let write_op = p.op();
    write_candidate(&mut p, write_op, "BATCH1", None, 100, 2);
    let audit_op = p.op();
    audit_candidate(&mut p, audit_op, "BATCH1", 2, 2).unwrap();

    let publish_op = p.op();
    let publish_query = p.next();
    let publish_admit = Entry::WapPublishAdmit {
        session: SESSION.into(),
        operation: publish_op,
        query_id: Some(publish_query),
        sql: "PUBLISH WAP BATCH1 ON sales.raw.wap_t".into(),
        now: 27,
    };
    let inspect = p.apply(publish_admit.clone()).unwrap();
    assert_eq!(inspect["kind"], "wap_publish_inspect");
    let log_len = p.log.len();
    assert_eq!(p.apply(publish_admit.clone()).unwrap(), inspect);
    assert_eq!(p.log.len(), log_len);

    // Same-candidate audit and discard are rejected while publish is pending.
    let blocked_audit = p.op();
    assert_eq!(
        p.apply(Entry::WapAuditAdmit {
            session: SESSION.into(),
            operation: blocked_audit,
            query_id: None,
            sql: "AUDIT WAP BATCH1 ON sales.raw.wap_t EXPECT ROWS = 2".into(),
            now: 24,
        })
        .unwrap_err(),
        "OPERATION_OUTCOME_UNKNOWN"
    );
    let blocked_discard = p.op();
    assert_eq!(
        p.apply(Entry::WapDiscardAdmit {
            session: SESSION.into(),
            operation: blocked_discard,
            query_id: None,
            sql: "DISCARD WAP BATCH1 ON sales.raw.wap_t".into(),
            now: 26,
        })
        .unwrap_err(),
        "OPERATION_OUTCOME_UNKNOWN"
    );
    assert_eq!(p.log.len(), log_len);

    // The rejected audit did not disturb the pending publish; proof still completes it.
    let namespace = inspect["namespace"].as_str().unwrap().to_string();
    let physical = inspect["table"].as_str().unwrap().to_string();
    p.apply(Entry::WapPublishPin {
        session: SESSION.into(),
        operation: publish_op,
        pin: pin(&namespace, &physical, TABLE_UUID, 0, None, publish_op),
        now: 28,
    })
    .unwrap();
    let branch = branch_of(write_op);
    let publish_snapshot = 200;
    p.apply(Entry::WapPublishPrepared {
        session: SESSION.into(),
        operation: publish_op,
        body: publish_body(publish_op, publish_snapshot, None, 100, 0, &branch, 5000),
        snapshot_id: publish_snapshot.to_string(),
        timestamp_ms: 5000,
        now: 29,
    })
    .unwrap();
    let done = p
        .apply(Entry::WapProof {
            session: SESSION.into(),
            operation: publish_op,
            epoch: 0,
            actor: None,
            proof: committed_proof(publish_snapshot, 0, Some(5000)),
            now: 30,
        })
        .unwrap();
    assert_eq!(done["kind"], "done");
    assert_eq!(wap_state(&mut p, "BATCH1").as_deref(), Some("PUBLISHED"));

    // Pending discard likewise rejects audit and publish until its proof completes.
    let write2 = p.op();
    write_candidate(&mut p, write2, "BATCH2", Some(200), 300, 2);
    let audit2 = p.op();
    audit_candidate(&mut p, audit2, "BATCH2", 2, 2).unwrap();
    let discard_op = p.op();
    let discard_admit = Entry::WapDiscardAdmit {
        session: SESSION.into(),
        operation: discard_op,
        query_id: None,
        sql: "DISCARD WAP BATCH2 ON sales.raw.wap_t".into(),
        now: 26,
    };
    let discard_inspect = p.apply(discard_admit.clone()).unwrap();
    assert_eq!(discard_inspect["kind"], "wap_discard_prepare");
    let epoch = discard_inspect["epoch"].as_u64().unwrap() as u32;
    let log_len = p.log.len();
    assert_eq!(p.apply(discard_admit.clone()).unwrap(), discard_inspect);
    assert_eq!(p.log.len(), log_len);
    let blocked_audit = p.op();
    assert_eq!(
        p.apply(Entry::WapAuditAdmit {
            session: SESSION.into(),
            operation: blocked_audit,
            query_id: None,
            sql: "AUDIT WAP BATCH2 ON sales.raw.wap_t EXPECT ROWS = 2".into(),
            now: 24,
        })
        .unwrap_err(),
        "OPERATION_OUTCOME_UNKNOWN"
    );
    let blocked_publish = p.op();
    assert_eq!(
        p.apply(Entry::WapPublishAdmit {
            session: SESSION.into(),
            operation: blocked_publish,
            query_id: None,
            sql: "PUBLISH WAP BATCH2 ON sales.raw.wap_t".into(),
            now: 27,
        })
        .unwrap_err(),
        "OPERATION_OUTCOME_UNKNOWN"
    );
    assert_eq!(p.log.len(), log_len);
    let branch2 = branch_of(write2);
    p.apply(Entry::WapDiscardPrepared {
        session: SESSION.into(),
        operation: discard_op,
        body: discard_body(&branch2, 300),
        now: 27,
    })
    .unwrap();
    let done = p
        .apply(Entry::WapProof {
            session: SESSION.into(),
            operation: discard_op,
            epoch,
            actor: None,
            proof: committed_proof(300, 0, None),
            now: 28,
        })
        .unwrap();
    assert_eq!(done["kind"], "done");
    assert_eq!(wap_state(&mut p, "BATCH2").as_deref(), Some("DISCARDED"));
    replay(&p.log);
}

#[test]
fn wap_pending_audit_does_not_block_other_candidate_or_ordinary_writes() {
    let mut p = Primary::new();
    p.setup();
    let other_uuid = "00000000-0000-4000-8000-000000000002";
    p.create_table("sales.raw.wap_o", "id BIGINT, v VARCHAR", other_uuid);
    let write_op = p.op();
    write_candidate(&mut p, write_op, "BATCH1", None, 100, 2);
    let audit_op = p.op();
    audit_candidate(&mut p, audit_op, "BATCH1", 2, 2).unwrap();

    let reaudit_op = p.op();
    let reaudit_reply = p
        .apply(Entry::WapAuditAdmit {
            session: SESSION.into(),
            operation: reaudit_op,
            query_id: None,
            sql: "AUDIT WAP BATCH1 ON sales.raw.wap_t EXPECT ROWS = 2".into(),
            now: 24,
        })
        .unwrap();
    assert_eq!(reaudit_reply["kind"], "wap_audit_read");

    // Ordinary writes are not blocked by a pending audit.
    let ordinary_op = p.op();
    assert!(
        p.account
            .bind_at_stage(
                SESSION,
                "INSERT INTO sales.raw.wap_t VALUES (4, 'x')",
                ordinary_op,
                None,
                Some(500),
                None,
            )
            .is_ok()
    );

    // A different candidate on another table remains writable and auditable.
    let other_write = p.op();
    write_candidate_on(
        &mut p,
        other_write,
        "sales.raw.wap_o",
        other_uuid,
        "OTHER",
        None,
        500,
        2,
    );
    let other_audit = p.op();
    audit_candidate_on(&mut p, other_audit, "sales.raw.wap_o", "OTHER", 2, 2).unwrap();
    let reply = p.sql("SHOW WAPS ON sales.raw.wap_o").unwrap();
    let rows = reply["rows"]["rows"].as_array().unwrap();
    assert!(rows.iter().any(|row| {
        let r = row.as_array().unwrap();
        r[0].as_str() == Some("OTHER") && r[1].as_str() == Some("AUDITED")
    }));

    p.apply(Entry::WapAuditResult {
        session: SESSION.into(),
        operation: reaudit_op,
        epoch: reaudit_reply["epoch"].as_u64().unwrap() as u32,
        rows: "2".into(),
        now: 25,
    })
    .unwrap();
    assert_eq!(wap_state(&mut p, "BATCH1").as_deref(), Some("AUDITED"));
    replay(&p.log);
}
