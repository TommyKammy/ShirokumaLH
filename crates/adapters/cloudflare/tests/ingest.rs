//! Stage expansion, storage integration, pipe and export journal coverage.
use serde_json::{Value as Json, json};
use shirokuma_adapters_cloudflare::account::{
    Account, Entry, ExportResult, InsertAction, InsertPin, LOG_FORMAT, TaskStepAction, U128,
};

struct Primary {
    account: Account,
    log: Vec<Entry>,
    n: u128,
}

fn op(now: i64, n: u128) -> U128 {
    U128(((now as u128) << 80) | (7u128 << 76) | (0b10u128 << 62) | n)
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

fn replay(log: &[Entry]) -> Account {
    let mut a = Account::new();
    for e in log {
        let applied = a.apply(e).unwrap();
        assert!(applied.changed, "replayed entry must change: {e:?}");
    }
    a
}

fn setup() -> Primary {
    let mut p = Primary::new();
    p.all(
        "USE ROLE ACCOUNTADMIN;
         USE SECONDARY ROLES NONE;
         CREATE WAREHOUSE WH;
         USE WAREHOUSE WH;
         CREATE DATABASE D;
         CREATE SCHEMA D.S;
         USE SCHEMA D.S;
         CREATE TABLE T (ID BIGINT);
         CREATE STAGE S;
         CREATE FILE FORMAT FF TYPE=CSV",
    );
    p
}

fn pipe_owner_setup() -> Primary {
    let mut p = setup();
    p.apply(Entry::SetTaskTiming {
        minute_millis: 1000,
    })
    .unwrap();
    p.all(
        "CREATE ROLE PIPE_OWNER;
         GRANT ROLE PIPE_OWNER TO USER ADMIN;
         GRANT USAGE ON WAREHOUSE WH TO ROLE PIPE_OWNER;
         GRANT USAGE ON DATABASE D TO ROLE PIPE_OWNER;
         GRANT USAGE ON SCHEMA D.S TO ROLE PIPE_OWNER;
         GRANT INSERT ON TABLE T TO ROLE PIPE_OWNER;
         GRANT SELECT ON TABLE T TO ROLE PIPE_OWNER;
         GRANT READ ON STAGE S TO ROLE PIPE_OWNER;
         GRANT CREATE PIPE ON SCHEMA D.S TO ROLE PIPE_OWNER;
         USE ROLE PIPE_OWNER;
         USE WAREHOUSE WH;
         USE SCHEMA D.S;
         CREATE PIPE P AUTO_INGEST=TRUE AS COPY INTO T FROM @S/in;
         USE ROLE ACCOUNTADMIN",
    );
    p
}

fn pipe_tick_run(p: &mut Primary, now: i64) -> U128 {
    let ticked = p.apply(Entry::PipeTick { now }).unwrap();
    let runs = ticked["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 1, "{ticked}");
    U128(u128::from_str_radix(&runs[0].as_str().unwrap().replace('-', ""), 16).unwrap())
}

fn copy_files() -> Json {
    json!([{
        "name": "in/a.csv",
        "location": "http://localhost/bucket/key/in/a.csv",
        "etag": "\"etag\"",
        "size": 3,
    }])
}

fn copy_pin(
    p: &mut Primary,
    session: &str,
    operation: U128,
    sql: &str,
    now: i64,
    files: &Json,
) -> InsertPin {
    let inspect = p
        .apply(Entry::AdmitInsert {
            query_id: None,
            session: session.into(),
            operation,
            sql: sql.into(),
            pin: None,
            now,
        })
        .unwrap();
    assert_eq!(inspect["kind"], json!("inspect_insert"), "{inspect}");
    assert_eq!(inspect["copy"], json!(true), "{inspect}");
    let request = inspect["request"].as_str().unwrap().to_string();
    let bound: Json = serde_json::from_str(&request).unwrap();
    let binding = &bound["bindings"][0];
    let snapshot_id = match &binding["snapshot_id"] {
        Json::Null => None,
        Json::Number(n) => Some(n.as_i64().unwrap()),
        Json::String(s) => Some(s.parse::<i64>().unwrap()),
        other => panic!("unexpected snapshot id: {other}"),
    };
    let stamp = p.account.stage_plan(session, sql).unwrap()["copy"]["stamp"]
        .as_str()
        .unwrap()
        .to_string();
    let pin = json!({
        "namespace": inspect["namespace"],
        "table": inspect["table"],
        "table_uuid": "00000000-0000-0000-0000-000000000117",
        "schema_id": binding["schema_id"].as_i64().unwrap_or(0),
        "snapshot_id": snapshot_id.map(|v| v.to_string()),
        "prefixes": ["warehouse/data/pipe-copy-regression"],
        "input": {
            "request": request,
            "plan": "{}",
            "copy": {
                "stamp": stamp,
                "files": files,
            },
        },
    });
    serde_json::from_value(pin).unwrap()
}

fn admit_copy(
    p: &mut Primary,
    session: &str,
    operation: U128,
    sql: &str,
    now: i64,
    files: &Json,
) -> (InsertPin, u32) {
    let pin = copy_pin(p, session, operation, sql, now, files);
    let admitted = p
        .apply(Entry::AdmitInsert {
            query_id: None,
            session: session.into(),
            operation,
            sql: sql.into(),
            pin: Some(pin.clone()),
            now: now + 1,
        })
        .unwrap();
    assert_eq!(admitted["kind"], json!("insert_state"), "{admitted}");
    assert_eq!(admitted["state"], json!("RUNNING"), "{admitted}");
    let epoch = admitted["epoch"].as_u64().unwrap() as u32;
    (pin, epoch)
}

fn lease_copy(p: &mut Primary, session: &str, operation: U128, epoch: u32, now: i64) -> u32 {
    let lease = p
        .apply(Entry::LeaseInsert {
            session: session.into(),
            operation,
            epoch,
            now,
        })
        .unwrap();
    assert_eq!(lease["kind"], json!("prepare_insert"), "{lease}");
    lease["epoch"].as_u64().unwrap() as u32
}

fn prepared_copy(
    operation: U128,
    file: &Json,
    snapshot_id: i64,
    timestamp_ms: i64,
) -> (String, String) {
    let report = json!([{
        "file": file,
        "parsed": 1,
        "loaded": 1,
        "errors": 0,
        "status": "LOADED",
    }])
    .to_string();
    let op_hex = format!("{:032x}", operation.0);
    let mut summary = serde_json::Map::new();
    summary.insert(format!("shirokuma.op.{op_hex}.0"), json!("copy"));
    summary.insert("added-files-size".into(), json!("123"));
    summary.insert("shirokuma.copy.files".into(), json!(report.clone()));
    summary.insert("added-records".into(), json!("1"));
    let body = json!({
        "updates": [{
            "action": "add-snapshot",
            "snapshot": {
                "snapshot-id": snapshot_id,
                "parent-snapshot-id": null,
                "schema-id": 0,
                "timestamp-ms": timestamp_ms,
                "summary": summary,
            },
        }],
    })
    .to_string();
    (body, report)
}

fn copy_proof(pin: &InsertPin, snapshot_id: i64) -> String {
    json!({
        "kind": "committed",
        "version": {
            "table_uuid": pin.table_uuid,
            "schema_id": pin.schema_id,
            "snapshot_id": snapshot_id,
        },
    })
    .to_string()
}

#[test]
fn ingest_integration_and_pipe_contract_and_replay() {
    let mut p = setup();
    p.all(
        "CREATE STORAGE INTEGRATION I1 TYPE=EXTERNAL_STAGE STORAGE_PROVIDER='S3' ENABLED=TRUE STORAGE_ALLOWED_LOCATIONS=('s3://bucket/allowed/');
         CREATE STAGE EXT URL='s3://bucket/allowed/in' STORAGE_INTEGRATION=I1",
    );
    let shown = p.sql("SHOW INTEGRATIONS").unwrap();
    assert_eq!(shown["rows"]["rows"].as_array().unwrap().len(), 1);
    let desc = p.sql("DESCRIBE STORAGE INTEGRATION I1").unwrap();
    let text = desc["rows"]["rows"].to_string();
    assert!(text.contains("ENABLED") && text.contains("true"));
    assert_eq!(
        p.sql("DROP STORAGE INTEGRATION I1").unwrap_err(),
        "OBJECT_HAS_DEPENDENTS"
    );
    assert_eq!(
        p.sql(
            "CREATE OR REPLACE STORAGE INTEGRATION I1 TYPE=EXTERNAL_STAGE STORAGE_PROVIDER='S3' ENABLED=TRUE STORAGE_ALLOWED_LOCATIONS=('s3://bucket/other/')"
        )
        .unwrap_err(),
        "OBJECT_HAS_DEPENDENTS"
    );
    p.all("ALTER STORAGE INTEGRATION I1 SET STORAGE_ALLOWED_LOCATIONS=('s3://bucket/other/')");
    assert_eq!(
        p.account
            .stage_plan("admin", "LIST @EXT")
            .unwrap_err()
            .code
            .as_str(),
        "INSUFFICIENT_PRIVILEGES"
    );
    p.all("ALTER STORAGE INTEGRATION I1 SET STORAGE_ALLOWED_LOCATIONS=('s3://bucket/allowed/')");
    p.all("ALTER STORAGE INTEGRATION I1 SET ENABLED=FALSE");
    let plan = p.account.stage_plan("admin", "LIST @EXT").unwrap_err();
    assert_eq!(plan.code.as_str(), "INSUFFICIENT_PRIVILEGES");
    p.all("ALTER STORAGE INTEGRATION I1 SET ENABLED=TRUE");
    p.all("CREATE PIPE P AUTO_INGEST=TRUE AS COPY INTO T FROM @S/in");
    let pipes = p.sql("SHOW PIPES").unwrap();
    let rows = pipes["rows"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][1], json!("P"));
    assert_eq!(rows[0][7], json!(false));
    // Tick completes and creates one running pipe run.
    let ticked = p.apply(Entry::PipeTick { now: 1002 }).unwrap();
    let runs = ticked["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 1);
    let run_hex =
        U128(u128::from_str_radix(&runs[0].as_str().unwrap().replace('-', ""), 16).unwrap());
    let pending = p.account.pipe_pending().unwrap();
    assert_eq!(pending["runs"].as_array().unwrap().len(), 1);
    let prepared = p.account.pipe_prepare(&run_hex).unwrap();
    assert_eq!(prepared["body"], json!("COPY INTO T FROM @S/in"));
    assert_eq!(prepared["warehouse"].as_str().unwrap().len(), 32);
    // Pause and resume.
    p.all("ALTER PIPE P SET PIPE_EXECUTION_PAUSED=TRUE");
    let ticked = p.apply(Entry::PipeTick { now: 1_000_000 }).unwrap();
    assert_eq!(ticked["runs"].as_array().unwrap().len(), 0);
    p.all("ALTER PIPE P SET PIPE_EXECUTION_PAUSED=FALSE");
    let ticked = p.apply(Entry::PipeTick { now: 1_000_000 }).unwrap();
    assert_eq!(ticked["runs"].as_array().unwrap().len(), 0);
    // Fail the first run and verify a later tick can retry.
    p.apply(Entry::PipeStep {
        run: run_hex,
        action: TaskStepAction::Fail {
            code: "INSUFFICIENT_PRIVILEGES".into(),
        },
        now: 1_000_001,
    })
    .unwrap();
    let retry = p.apply(Entry::PipeTick { now: 1_000_001 }).unwrap();
    assert_eq!(retry["runs"].as_array().unwrap().len(), 1);
    p.all("DROP PIPE P");
    // Same-name recreations are distinct objects for implicit table stages.
    let t1 = p.account.stage_plan("admin", "LIST @%T").unwrap();
    p.all("ALTER TABLE T RENAME TO T2");
    let t2 = p.account.stage_plan("admin", "LIST @%T2").unwrap();
    assert_eq!(t1["root"], t2["root"]);
    p.all("DROP TABLE T2");
    p.all("CREATE TABLE T (ID BIGINT)");
    let t3 = p.account.stage_plan("admin", "LIST @%T").unwrap();
    assert_ne!(t1["root"], t3["root"]);
    // User stage is isolated per immutable user id and does not reuse table roots.
    let u = p.account.stage_plan("admin", "LIST @~").unwrap();
    assert_ne!(u["root"], t1["root"]);
    let replayed = replay(&p.log);
    assert_eq!(replayed.version(), p.account.version());
    let replay_t = replayed.stage_plan("admin", "LIST @%T").unwrap();
    assert_eq!(replay_t["root"], t3["root"]);
}

#[test]
fn ingest_export_is_idempotent_and_binds_stage_queries() {
    let mut p = setup();
    let op1 = op(1000, 41);
    let sql = "COPY INTO @S/out FROM T";
    let plan_reply = p
        .apply(Entry::PrepareExport {
            session: "admin".into(),
            operation: op1,
            sql: sql.into(),
            now: 1000,
        })
        .unwrap();
    assert_eq!(plan_reply["kind"], json!("export_state"));
    let plan = plan_reply["plan"].clone();
    let file = plan["file"].as_str().unwrap().to_string();
    assert!(file.starts_with("out/data_"));
    assert!(file.ends_with(".csv"));
    assert!(plan["root"].as_str().unwrap().len() > "stages/".len());
    assert_eq!(plan["options"]["delimiter"], json!(","));
    assert_eq!(plan["options"]["null_string"], json!("\\N"));
    // Retry before upload returns the same plan without duplicating files.
    let again = p
        .apply(Entry::PrepareExport {
            session: "admin".into(),
            operation: op1,
            sql: sql.into(),
            now: 1001,
        })
        .unwrap();
    assert_eq!(again["plan"], plan);
    assert_eq!(again["result"], Json::Null);
    // Ready persists the result before the object-store write.
    p.apply(Entry::ExportReady {
        operation: op1,
        result: ExportResult {
            file: file.clone(),
            rows: 2,
            bytes: 10,
            sha256: "0".repeat(64),
        },
        now: 1002,
    })
    .unwrap();
    let finished = p
        .apply(Entry::FinishExport {
            session: "admin".into(),
            operation: op1,
            now: 1003,
        })
        .unwrap();
    assert_eq!(finished["kind"], json!("done"));
    assert_eq!(finished["rows"]["rows"][0][0], json!(file));
    assert_eq!(finished["rows"]["rows"][0][2], json!(2));
    assert_eq!(finished["rows"]["rows"][0][4], json!(10));
    // Replaying the completed operation returns the recorded result without a new file.
    let replay_reply = p
        .apply(Entry::PrepareExport {
            session: "admin".into(),
            operation: op1,
            sql: sql.into(),
            now: 1004,
        })
        .unwrap();
    assert_eq!(replay_reply, finished);
    // Same-name stage recreation produces a different immutable root for a new operation.
    p.all("DROP STAGE S");
    p.all("CREATE STAGE S");
    let op2 = op(1000, 42);
    let other = p
        .apply(Entry::PrepareExport {
            session: "admin".into(),
            operation: op2,
            sql: sql.into(),
            now: 1005,
        })
        .unwrap();
    assert_ne!(other["plan"]["root"], plan["root"]);
    assert_ne!(other["plan"]["file"], plan["file"]);
    // A bad content hash is rejected before any upload can be considered ready.
    let bad_ready = p.apply(Entry::ExportReady {
        operation: op2,
        result: ExportResult {
            file: other["plan"]["file"].as_str().unwrap().to_string(),
            rows: 2,
            bytes: 10,
            sha256: "not-a-digest".into(),
        },
        now: 1005,
    });
    assert!(bad_ready.is_err());
    p.apply(Entry::ExportReady {
        operation: op2,
        result: ExportResult {
            file: other["plan"]["file"].as_str().unwrap().to_string(),
            rows: 2,
            bytes: 10,
            sha256: "a".repeat(64),
        },
        now: 1005,
    })
    .unwrap();
    // Same row/byte counts with different bytes (SHA-256) are rejected.
    let changed = p.apply(Entry::ExportReady {
        operation: op2,
        result: ExportResult {
            file: other["plan"]["file"].as_str().unwrap().to_string(),
            rows: 2,
            bytes: 10,
            sha256: "b".repeat(64),
        },
        now: 1006,
    });
    assert_eq!(changed.unwrap_err(), "CATALOG_VERSION_CHANGED");
    // Direct stage query planning and binding rewrite positional columns.
    let query = "SELECT $1 AS a, $2 FROM @S/in (FILE_FORMAT => 'FF') WHERE $2 = 'x'";
    let planned = p.account.stage_query_plan("admin", query).unwrap();
    assert_eq!(planned["path"], json!("in"));
    let access = shirokuma_contracts::scope::StageAccess {
        id: planned["id"].as_str().unwrap().to_string(),
        revision: planned["revision"].as_str().unwrap().to_string(),
        root: planned["root"].as_str().unwrap().to_string(),
        sources: vec![shirokuma_contracts::scope::StageSource {
            file: shirokuma_contracts::command::CopyFile {
                name: "in/a.csv".into(),
                location: "http://localhost/bucket/key/in/a.csv".into(),
                etag: "\"etag\"".into(),
                size: 3,
            },
            url: "http://localhost/bucket/key/in/a.csv?sig=1".into(),
        }],
    };
    let bound = p
        .account
        .bind_at_stage("admin", query, op2, None, Some(1005), Some(&access))
        .unwrap();
    assert_eq!(bound["kind"], json!("request"));
    let req = &bound["request"];
    assert_eq!(req["stages"].as_array().unwrap().len(), 1);
    assert!(req["bindings"].as_array().unwrap().is_empty());
    assert_eq!(req["stages"][0]["options"]["TYPE"], json!("CSV"));
    assert!(req["sql"].as_str().unwrap().contains("\"$1\""));
    assert!(req["sql"].as_str().unwrap().contains("\"$2\""));
    assert!(!req["sql"].as_str().unwrap().contains("@S/in"));
    let mut wrong = access.clone();
    wrong.revision.push('x');
    let err = p
        .account
        .bind_at_stage("admin", query, op2, None, Some(1005), Some(&wrong))
        .unwrap_err();
    assert_eq!(err.code.as_str(), "CATALOG_VERSION_CHANGED");
}

#[test]
fn ingest_export_replay_revalidates_current_permissions_without_destroying_result() {
    let mut p = setup();
    p.all(
        "CREATE ROLE EXP_READER;
         GRANT ROLE EXP_READER TO USER ADMIN;
         GRANT USAGE ON WAREHOUSE WH TO ROLE EXP_READER;
         GRANT USAGE ON DATABASE D TO ROLE EXP_READER;
         GRANT USAGE ON SCHEMA D.S TO ROLE EXP_READER;
         GRANT SELECT ON TABLE T TO ROLE EXP_READER;
         GRANT READ, WRITE ON STAGE S TO ROLE EXP_READER;
         USE ROLE EXP_READER;
         USE SECONDARY ROLES NONE",
    );
    let op_id = op(2000, 77);
    let sql = "COPY INTO @S/replay FROM T";
    let plan_reply = p
        .apply(Entry::PrepareExport {
            session: "admin".into(),
            operation: op_id,
            sql: sql.into(),
            now: 2000,
        })
        .unwrap();
    let file = plan_reply["plan"]["file"].as_str().unwrap().to_string();
    p.apply(Entry::ExportReady {
        operation: op_id,
        result: ExportResult {
            file,
            rows: 1,
            bytes: 3,
            sha256: "a".repeat(64),
        },
        now: 2001,
    })
    .unwrap();
    let finished = p
        .apply(Entry::FinishExport {
            session: "admin".into(),
            operation: op_id,
            now: 2002,
        })
        .unwrap();
    assert_eq!(finished["kind"], json!("done"));

    p.all("USE ROLE ACCOUNTADMIN");
    p.all("REVOKE WRITE ON STAGE S FROM ROLE EXP_READER");
    p.all("USE ROLE EXP_READER");
    let denied = p.apply(Entry::PrepareExport {
        session: "admin".into(),
        operation: op_id,
        sql: sql.into(),
        now: 2003,
    });
    assert!(denied.is_err());
    // Revoking source SELECT is also checked on replay.
    p.all("USE ROLE ACCOUNTADMIN");
    p.all(
        "GRANT READ, WRITE ON STAGE S TO ROLE EXP_READER;
         REVOKE SELECT ON TABLE T FROM ROLE EXP_READER;
         USE ROLE EXP_READER",
    );
    assert!(
        p.apply(Entry::PrepareExport {
            session: "admin".into(),
            operation: op_id,
            sql: sql.into(),
            now: 2004,
        })
        .is_err()
    );
    p.all("USE ROLE ACCOUNTADMIN");
    p.all(
        "GRANT SELECT ON TABLE T TO ROLE EXP_READER;
         USE ROLE EXP_READER",
    );
    let replay = p
        .apply(Entry::PrepareExport {
            session: "admin".into(),
            operation: op_id,
            sql: sql.into(),
            now: 2005,
        })
        .unwrap();
    assert_eq!(replay, finished);
}

#[test]
fn ingest_export_operation_id_binds_name_resolution_warehouse_and_session_context() {
    let mut p = setup();
    p.all(
        "CREATE TABLE W (ID BIGINT);
         INSERT INTO W VALUES (1), (2);
         CREATE STAGE ST;
         CREATE SCHEMA D.S2;
         CREATE TABLE D.S2.W (ID BIGINT);
         CREATE STAGE D.S2.ST;
         USE SCHEMA D.S",
    );
    let op_id = op(1000, 88);
    let sql = "COPY INTO @ST/out/ FROM W";
    let prepare = |op_id| Entry::PrepareExport {
        session: "admin".into(),
        operation: op_id,
        sql: sql.into(),
        now: 1000,
    };
    let first = p.apply(prepare(op_id)).unwrap();
    assert_eq!(first["kind"], json!("export_state"));
    let plan = first["plan"].clone();

    p.all("USE SCHEMA D.S2");
    let log_len = p.log.len();
    assert_eq!(
        p.apply(prepare(op_id)).unwrap_err(),
        "OPERATION_ID_CONFLICT"
    );
    assert_eq!(p.log.len(), log_len);
    p.all("USE SCHEMA D.S");
    let log_len = p.log.len();
    let replayed = p.apply(prepare(op_id)).unwrap();
    assert_eq!(replayed["plan"], plan);
    assert_eq!(replayed["result"], Json::Null);
    assert_eq!(p.log.len(), log_len);

    p.all("CREATE WAREHOUSE WH2; USE WAREHOUSE WH2");
    assert_eq!(
        p.apply(prepare(op_id)).unwrap_err(),
        "OPERATION_ID_CONFLICT"
    );
    p.all("USE WAREHOUSE WH");
    p.all("ALTER SESSION SET TIMEZONE = 'Asia/Tokyo'");
    assert_eq!(
        p.apply(prepare(op_id)).unwrap_err(),
        "OPERATION_ID_CONFLICT"
    );
    p.all(
        "ALTER SESSION SET TIMEZONE = 'UTC'; ALTER SESSION SET QUERY_TAG = 'not-result-affecting'",
    );
    let replayed = p.apply(prepare(op_id)).unwrap();
    assert_eq!(replayed["plan"], plan);
    assert_eq!(replayed["result"], Json::Null);
    let _ = replay(&p.log);
}

#[test]
fn ingest_pipe_tick_skips_dropped_parent_schema_without_affecting_others() {
    let mut p = setup();
    p.apply(Entry::SetTaskTiming {
        minute_millis: 1000,
    })
    .unwrap();
    p.all(
        "CREATE SCHEMA D.S2;
         USE SCHEMA D.S;
         CREATE PIPE P1 AUTO_INGEST=TRUE AS COPY INTO D.S.T FROM @D.S.S/in/;
         USE SCHEMA D.S2;
         CREATE PIPE P2 AUTO_INGEST=TRUE AS COPY INTO D.S.T FROM @D.S.S/in/;
         USE SCHEMA D.S",
    );
    let ticked = p.apply(Entry::PipeTick { now: 3000 }).unwrap();
    assert_eq!(ticked["runs"].as_array().unwrap().len(), 2);
    // Finish both so the next tick can launch fresh runs.
    for run in ticked["runs"].as_array().unwrap() {
        let id = U128(u128::from_str_radix(&run.as_str().unwrap().replace('-', ""), 16).unwrap());
        p.apply(Entry::PipeStep {
            run: id,
            action: TaskStepAction::Fail {
                code: "TEST".into(),
            },
            now: 3001,
        })
        .unwrap();
    }
    p.all("DROP SCHEMA D.S2");
    let ticked = p.apply(Entry::PipeTick { now: 4000 }).unwrap();
    let runs = ticked["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 1);
    let id = U128(u128::from_str_radix(&runs[0].as_str().unwrap().replace('-', ""), 16).unwrap());
    let get = p.account.pipe_get(&id).unwrap();
    assert_ne!(get["run_id"], get["query_id"]);
}

#[test]
fn ingest_pipe_audit_pending_profile_ack_idempotent_and_replay() {
    let mut p = pipe_owner_setup();
    let run = pipe_tick_run(&mut p, 2000);
    let session = format!("pipe:{:032x}", run.0);
    let sql = "COPY INTO T FROM @S/in";
    let files = copy_files();
    let profile = r#"{"route":"warehouse","access":{"modified":[{"objectDomain":"TABLE","objectName":"D.S.T","columns":[{"columnName":"ID"}]}]}}"#;
    let (pin, epoch) = admit_copy(&mut p, &session, run, sql, 2001, &files);
    let epoch = lease_copy(&mut p, &session, run, epoch, 2004);
    let (body, report) = prepared_copy(run, &files[0], 701, 2005 * 1000);

    let before_profile = p.log.len();
    p.apply(Entry::InsertStep {
        session: session.clone(),
        operation: run,
        epoch,
        action: InsertAction::PipeProfile {
            profile: profile.into(),
        },
        now: 2005,
    })
    .unwrap();
    assert_eq!(p.log.len(), before_profile + 1);
    // The same profile is idempotent; a changed profile is rejected before any journal entry.
    p.apply(Entry::InsertStep {
        session: session.clone(),
        operation: run,
        epoch,
        action: InsertAction::PipeProfile {
            profile: profile.into(),
        },
        now: 2006,
    })
    .unwrap();
    assert_eq!(p.log.len(), before_profile + 1);
    assert_eq!(
        p.apply(Entry::InsertStep {
            session: session.clone(),
            operation: run,
            epoch,
            action: InsertAction::PipeProfile {
                profile: r#"{"route":"warehouse","changed":true}"#.into(),
            },
            now: 2006,
        })
        .unwrap_err(),
        "CATALOG_VERSION_CHANGED"
    );
    assert_eq!(p.log.len(), before_profile + 1);

    p.apply(Entry::InsertStep {
        session: session.clone(),
        operation: run,
        epoch,
        action: InsertAction::Prepared {
            body: Some(body),
            rows: report,
        },
        now: 2006,
    })
    .unwrap();
    let dispatch = p
        .apply(Entry::InsertStep {
            session: session.clone(),
            operation: run,
            epoch,
            action: InsertAction::Claim,
            now: 2007,
        })
        .unwrap();
    assert_eq!(dispatch["send"], json!(true), "{dispatch}");
    assert_eq!(p.account.pipe_pending().unwrap()["audits"], json!([]));
    let proof = copy_proof(&pin, 701);
    let done = p
        .apply(Entry::InsertStep {
            session: session.clone(),
            operation: run,
            epoch,
            action: InsertAction::Proof { proof },
            now: 2008,
        })
        .unwrap();
    assert_eq!(done["state"], json!("COMMITTED"), "{done}");

    let get = p.account.pipe_get(&run).unwrap();
    assert_eq!(get["state"], json!("SUCCEEDED"));
    assert_eq!(get["profile"], json!(profile));
    assert_eq!(get["start_time_ms"], json!(2000));
    assert_eq!(get["end_time_ms"], json!(2008));
    assert_eq!(get["audit_emitted"], json!(false));
    let run_id = get["run_id"].clone();
    let pending = p.account.pipe_pending().unwrap();
    assert_eq!(pending["runs"], json!([]));
    assert_eq!(pending["audits"], json!([run_id]));

    // Restarting from the journal restores the pending audit and its profile.
    let replayed = replay(&p.log);
    assert_eq!(replayed.version(), p.account.version());
    assert_eq!(replayed.pipe_get(&run).unwrap(), get);
    assert_eq!(replayed.pipe_pending().unwrap(), pending);

    // Acknowledgement is durable and idempotent.
    let before_ack = p.log.len();
    p.apply(Entry::InsertStep {
        session: session.clone(),
        operation: run,
        epoch,
        action: InsertAction::PipeAuditAck,
        now: 2009,
    })
    .unwrap();
    assert_eq!(p.log.len(), before_ack + 1);
    let acked = p.account.pipe_get(&run).unwrap();
    assert_eq!(acked["audit_emitted"], json!(true));
    assert_eq!(p.account.pipe_pending().unwrap()["audits"], json!([]));
    p.apply(Entry::InsertStep {
        session,
        operation: run,
        epoch,
        action: InsertAction::PipeAuditAck,
        now: 2010,
    })
    .unwrap();
    assert_eq!(p.log.len(), before_ack + 1);
    let replayed = replay(&p.log);
    assert_eq!(replayed.version(), p.account.version());
    assert_eq!(replayed.pipe_get(&run).unwrap(), acked);
    assert_eq!(
        replayed.pipe_pending().unwrap(),
        p.account.pipe_pending().unwrap()
    );
}

#[test]
fn ingest_pipe_fail_before_dispatch_releases_copy_reservation_and_replays() {
    let mut p = pipe_owner_setup();
    let run = pipe_tick_run(&mut p, 2000);
    let session = format!("pipe:{:032x}", run.0);
    let sql = "COPY INTO T FROM @S/in";
    let files = copy_files();
    let (_pin, epoch) = admit_copy(&mut p, &session, run, sql, 2001, &files);
    let epoch = lease_copy(&mut p, &session, run, epoch, 2004);
    let (body, report) = prepared_copy(run, &files[0], 401, 2005 * 1000);
    p.apply(Entry::InsertStep {
        session: session.clone(),
        operation: run,
        epoch,
        action: InsertAction::Prepared {
            body: Some(body),
            rows: report,
        },
        now: 2005,
    })
    .unwrap();
    // Restart with an admitted, prepared (but never dispatched) operation.
    p.account = replay(&p.log);
    p.all("USE ROLE ACCOUNTADMIN; REVOKE INSERT ON TABLE T FROM ROLE PIPE_OWNER");
    assert_eq!(
        p.account.pipe_prepare(&run).unwrap_err().code.as_str(),
        "INSUFFICIENT_PRIVILEGES"
    );
    assert_eq!(p.account.pipe_recovery(&run).unwrap()["kind"], "continue");
    p.apply(Entry::PipeStep {
        run,
        action: TaskStepAction::Fail {
            code: "INSUFFICIENT_PRIVILEGES".into(),
        },
        now: 2006,
    })
    .unwrap();
    let failed = p.account.pipe_get(&run).unwrap();
    assert_eq!(failed["state"], "FAILED");
    assert_eq!(failed["error_code"], "INSUFFICIENT_PRIVILEGES");
    assert_eq!(failed["start_time_ms"], json!(2000));
    assert_eq!(failed["end_time_ms"], json!(2006));
    assert_eq!(
        p.account.pipe_recovery(&run).unwrap(),
        json!({"kind": "none"})
    );
    let inventory = p.account.gc_inventory(2007).unwrap();
    assert!(inventory.get("busy").is_none(), "{inventory}");
    assert_eq!(inventory["protected_prefixes"], json!([]));
    let replayed = replay(&p.log);
    assert_eq!(replayed.version(), p.account.version());
    assert_eq!(replayed.pipe_get(&run).unwrap(), failed);
    assert_eq!(
        replayed.gc_inventory(2007).unwrap()["protected_prefixes"],
        json!([])
    );

    // Re-grant and process the same stage files under a fresh run.
    p.all("GRANT INSERT ON TABLE T TO ROLE PIPE_OWNER");
    let retry = pipe_tick_run(&mut p, 3000);
    let retry_session = format!("pipe:{:032x}", retry.0);
    let (retry_pin, retry_epoch) = admit_copy(&mut p, &retry_session, retry, sql, 3001, &files);
    let retry_epoch = lease_copy(&mut p, &retry_session, retry, retry_epoch, 3004);
    let (retry_body, retry_report) = prepared_copy(retry, &files[0], 501, 3005 * 1000);
    let prepared = p
        .apply(Entry::InsertStep {
            session: retry_session.clone(),
            operation: retry,
            epoch: retry_epoch,
            action: InsertAction::Prepared {
                body: Some(retry_body),
                rows: retry_report,
            },
            now: 3005,
        })
        .unwrap();
    assert_eq!(prepared["state"], "RUNNING", "{prepared}");
    let dispatch = p
        .apply(Entry::InsertStep {
            session: retry_session.clone(),
            operation: retry,
            epoch: retry_epoch,
            action: InsertAction::Claim,
            now: 3006,
        })
        .unwrap();
    assert_eq!(dispatch["send"], json!(true), "{dispatch}");
    let proof = copy_proof(&retry_pin, 501);
    let done = p
        .apply(Entry::InsertStep {
            session: retry_session,
            operation: retry,
            epoch: retry_epoch,
            action: InsertAction::Proof { proof },
            now: 3007,
        })
        .unwrap();
    assert_eq!(done["state"], json!("COMMITTED"), "{done}");
    let retry_get = p.account.pipe_get(&retry).unwrap();
    assert_eq!(retry_get["state"], "SUCCEEDED");
    assert_eq!(retry_get["end_time_ms"], json!(3007));
    let replayed = replay(&p.log);
    assert_eq!(replayed.version(), p.account.version());
    assert_eq!(replayed.pipe_get(&retry).unwrap(), retry_get);
}

#[test]
fn ingest_pipe_fail_keeps_dispatched_run_reconcilable_and_replays() {
    let mut p = pipe_owner_setup();
    let run = pipe_tick_run(&mut p, 2000);
    let session = format!("pipe:{:032x}", run.0);
    let sql = "COPY INTO T FROM @S/in";
    let files = copy_files();
    let (pin, epoch) = admit_copy(&mut p, &session, run, sql, 2001, &files);
    let epoch = lease_copy(&mut p, &session, run, epoch, 2004);
    let (body, report) = prepared_copy(run, &files[0], 701, 2005 * 1000);
    p.apply(Entry::InsertStep {
        session: session.clone(),
        operation: run,
        epoch,
        action: InsertAction::Prepared {
            body: Some(body),
            rows: report,
        },
        now: 2005,
    })
    .unwrap();
    let dispatch = p
        .apply(Entry::InsertStep {
            session: session.clone(),
            operation: run,
            epoch,
            action: InsertAction::Claim,
            now: 2006,
        })
        .unwrap();
    assert_eq!(dispatch["send"], json!(true), "{dispatch}");
    // Restart after dispatch, then revoke the owner privilege.
    p.account = replay(&p.log);
    p.all("USE ROLE ACCOUNTADMIN; REVOKE INSERT ON TABLE T FROM ROLE PIPE_OWNER");
    assert_eq!(
        p.account.pipe_prepare(&run).unwrap_err().code.as_str(),
        "INSUFFICIENT_PRIVILEGES"
    );
    let before = p.log.len();
    p.apply(Entry::PipeStep {
        run,
        action: TaskStepAction::Fail {
            code: "INSUFFICIENT_PRIVILEGES".into(),
        },
        now: 2007,
    })
    .unwrap();
    assert_eq!(
        p.log.len(),
        before,
        "fail must not overwrite a possibly dispatched run"
    );
    assert_eq!(p.account.pipe_get(&run).unwrap()["state"], "RUNNING");
    let recovery = p.account.pipe_recovery(&run).unwrap();
    assert_eq!(recovery["kind"], "reconcile", "{recovery}");
    assert_eq!(recovery["epoch"], json!(epoch));
    assert_eq!(
        recovery["intent"]["operation"],
        json!(format!("{:032x}", run.0))
    );
    let replayed = replay(&p.log);
    assert_eq!(replayed.version(), p.account.version());
    assert_eq!(replayed.pipe_recovery(&run).unwrap(), recovery);

    // Reconciliation settles the already-dispatched write even after the revocation.
    let proof = copy_proof(&pin, 701);
    let settled = p
        .apply(Entry::InsertStep {
            session,
            operation: run,
            epoch,
            action: InsertAction::Proof { proof },
            now: 2008,
        })
        .unwrap();
    assert_eq!(settled["state"], json!("COMMITTED"), "{settled}");
    let settled_get = p.account.pipe_get(&run).unwrap();
    assert_eq!(settled_get["state"], "SUCCEEDED");
    assert_eq!(settled_get["start_time_ms"], json!(2000));
    assert_eq!(settled_get["end_time_ms"], json!(2008));
    assert_eq!(
        p.account.pipe_recovery(&run).unwrap(),
        json!({"kind": "none"})
    );
    let before = p.log.len();
    p.apply(Entry::PipeStep {
        run,
        action: TaskStepAction::Fail {
            code: "LATE_FAILURE".into(),
        },
        now: 2009,
    })
    .unwrap();
    assert_eq!(p.log.len(), before, "a decided run must not fail again");
    assert_eq!(p.account.pipe_get(&run).unwrap(), settled_get);
    let replayed = replay(&p.log);
    assert_eq!(replayed.version(), p.account.version());
    assert_eq!(replayed.pipe_get(&run).unwrap(), settled_get);
    assert_eq!(
        replayed.gc_inventory(2009).unwrap()["protected_prefixes"],
        json!([])
    );
}

#[test]
fn ingest_pipe_fail_clamps_end_time_and_reapply_preserves_it() {
    let mut p = pipe_owner_setup();
    let run = pipe_tick_run(&mut p, 2000);
    let before = p.log.len();
    p.apply(Entry::PipeStep {
        run,
        action: TaskStepAction::Fail {
            code: "EARLY".into(),
        },
        now: 1999,
    })
    .unwrap();
    assert_eq!(p.log.len(), before + 1);
    let failed = p.account.pipe_get(&run).unwrap();
    assert_eq!(failed["start_time_ms"], json!(2000));
    assert_eq!(failed["end_time_ms"], json!(2000));

    // Re-applying the terminal failure later must neither log nor move the end time.
    let after = p.log.len();
    p.apply(Entry::PipeStep {
        run,
        action: TaskStepAction::Fail {
            code: "LATE_FAILURE".into(),
        },
        now: 2005,
    })
    .unwrap();
    assert_eq!(p.log.len(), after);
    assert_eq!(p.account.pipe_get(&run).unwrap(), failed);
    let replayed = replay(&p.log);
    assert_eq!(replayed.version(), p.account.version());
    assert_eq!(replayed.pipe_get(&run).unwrap(), failed);
}

#[test]
fn ingest_pipe_fail_invalid_run_id_cannot_touch_unrelated_operation() {
    let mut p = pipe_owner_setup();
    let operation = op(2500, 99);
    let sql = "INSERT INTO T (ID) VALUES (1)";
    let inspect = p
        .apply(Entry::AdmitInsert {
            query_id: None,
            session: "admin".into(),
            operation,
            sql: sql.into(),
            pin: None,
            now: 2500,
        })
        .unwrap();
    assert_eq!(inspect["kind"], json!("inspect_insert"), "{inspect}");
    let pin: InsertPin = serde_json::from_value(json!({
        "namespace": inspect["namespace"],
        "table": inspect["table"],
        "table_uuid": "00000000-0000-0000-0000-000000000099",
        "schema_id": 0,
        "snapshot_id": null,
        "prefixes": ["warehouse/data/unrelated-operation"],
    }))
    .unwrap();
    let admitted = p
        .apply(Entry::AdmitInsert {
            query_id: None,
            session: "admin".into(),
            operation,
            sql: sql.into(),
            pin: Some(pin),
            now: 2501,
        })
        .unwrap();
    assert_eq!(admitted["state"], json!("RUNNING"), "{admitted}");
    let epoch = lease_copy(&mut p, "admin", operation, 0, 2502);
    let before = p.log.len();
    let invalid = p.apply(Entry::PipeStep {
        run: operation,
        action: TaskStepAction::Fail {
            code: "INSUFFICIENT_PRIVILEGES".into(),
        },
        now: 2503,
    });
    assert_eq!(invalid.unwrap_err(), "OBJECT_NOT_FOUND");
    assert_eq!(p.log.len(), before);
    // The unrelated operation is still running and can take over its lease.
    let takeover = p
        .apply(Entry::LeaseInsert {
            session: "admin".into(),
            operation,
            epoch,
            now: 2504,
        })
        .unwrap();
    assert_eq!(takeover["kind"], json!("prepare_insert"), "{takeover}");
    let missing = op(2600, 123);
    let before = p.log.len();
    let invalid = p.apply(Entry::PipeStep {
        run: missing,
        action: TaskStepAction::Fail {
            code: "INSUFFICIENT_PRIVILEGES".into(),
        },
        now: 2600,
    });
    assert_eq!(invalid.unwrap_err(), "OBJECT_NOT_FOUND");
    assert_eq!(p.log.len(), before);
    let replayed = replay(&p.log);
    assert_eq!(replayed.version(), p.account.version());
}
