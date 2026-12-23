//! Stage expansion, storage integration, pipe and export journal coverage.
use serde_json::{Value as Json, json};
use shirokuma_adapters_cloudflare::account::{
    Account, Entry, ExportResult, LOG_FORMAT, TaskStepAction, U128,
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
