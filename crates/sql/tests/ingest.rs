//! Stage expansion, storage integrations, pipes, and export contracts (spec §9.8.1).

use shirokuma_contracts::capability::{Capabilities, Route};
use shirokuma_contracts::command::{Command, CopyFile, ObjectType, StageKind};
use shirokuma_contracts::result::{ResultSet, Value};
use shirokuma_contracts::scope::{StageBinding, StageSource, WarehouseRequest};
use shirokuma_core::catalog::{
    BootstrapConfig, Catalog, CloneSpec, CreateMode, CreateOutcome, FirstAdmin, SystemRoles,
};
use shirokuma_core::error::{ErrorCode, Result};
use shirokuma_core::id::{ExternalId, IdAllocator, ObjectId, OperationId, Timestamp};
use shirokuma_core::ident::{Ident, ObjectName};
use shirokuma_core::kind::ObjectKind;
use shirokuma_core::session::Session;
use shirokuma_sql::bind::Bound;
use shirokuma_sql::control::{Control, Outcome};
use shirokuma_sql::{Statement, parse};

struct Ids(u128);
impl IdAllocator for Ids {
    fn allocate(&mut self) -> ObjectId {
        self.0 += 1;
        ObjectId(self.0)
    }
}

struct Fx {
    cat: Catalog,
    session: Session,
    ids: Ids,
    ops: u128,
}

impl Fx {
    fn new() -> Fx {
        let now = Timestamp(1_800_000_000 * Timestamp::MICROS_PER_SECOND);
        let cat = Catalog::bootstrap(BootstrapConfig {
            account_name: Ident::unquoted("ACME").unwrap(),
            system_roles: SystemRoles {
                accountadmin: ObjectId(1),
                securityadmin: ObjectId(2),
                useradmin: ObjectId(3),
                sysadmin: ObjectId(4),
                public: ObjectId(5),
            },
            first_admin: FirstAdmin::ExternalId {
                user_id: ObjectId(10),
                name: Ident::unquoted("ADMIN").unwrap(),
                external_id: ExternalId::new("https://idp.example.test", "admin"),
            },
            registration_limit: 100,
            now,
        })
        .unwrap();
        let session = cat.open_session(ObjectId(10)).unwrap();
        let mut fx = Fx {
            cat,
            session,
            ids: Ids(1000),
            ops: 0,
        };
        fx.run("USE ROLE ACCOUNTADMIN");
        fx.run("USE SECONDARY ROLES NONE");
        fx
    }

    fn run(&mut self, sql: &str) -> ResultSet {
        let a = parse(sql).unwrap();
        match a.statement {
            Statement::Command(ref cmd) if a.route == Route::Control => {
                self.ops += 1;
                let mut c = Control {
                    catalog: &mut self.cat,
                    session: &mut self.session,
                    now: Timestamp(1_800_000_100 * Timestamp::MICROS_PER_SECOND),
                    ids: &mut self.ids,
                };
                match c.execute(cmd, OperationId(self.ops)).unwrap() {
                    Outcome::Done(r) => r,
                    Outcome::CreateTable(p) => c.publish_table(&p, Some(1)).unwrap(),
                    other => panic!("unexpected outcome {other:?}"),
                }
            }
            _ => panic!("not control: {sql}"),
        }
    }

    fn try_run(&mut self, sql: &str) -> Result<ResultSet> {
        let a = parse(sql)?;
        let Statement::Command(ref cmd) = a.statement else {
            panic!("not command");
        };
        self.ops += 1;
        let mut c = Control {
            catalog: &mut self.cat,
            session: &mut self.session,
            now: Timestamp(1_800_000_100 * Timestamp::MICROS_PER_SECOND),
            ids: &mut self.ids,
        };
        match c.execute(cmd, OperationId(self.ops))? {
            Outcome::Done(r) => Ok(r),
            Outcome::CreateTable(p) => c.publish_table(&p, Some(1)),
            other => panic!("unexpected outcome {other:?}"),
        }
    }
}

#[test]
fn ingest_parser_accepts_implicit_stages_integration_pipe_and_export() {
    let command = |sql: &str| match parse(sql).unwrap().statement {
        Statement::Command(c) => c,
        _ => panic!("not a command: {sql}"),
    };
    for sql in [
        "LIST @~/in",
        "PUT file:///tmp/a @~/in AUTO_COMPRESS=FALSE",
        "GET @~/in/a file:///tmp/",
        "REMOVE @~/in/a",
        "COPY INTO T FROM @%orders/in FILES=('a.csv')",
    ] {
        let c = command(sql);
        match c {
            Command::StageFiles { stage_kind, .. } => assert_eq!(stage_kind, StageKind::User),
            Command::CopyInto { spec } => {
                assert_eq!(spec.stage_kind, StageKind::Table);
                assert_eq!(spec.stage.0, ["ORDERS"]);
            }
            _ => panic!("{sql}"),
        }
    }
    assert_eq!(
        command("SHOW INTEGRATIONS").capabilities(),
        Capabilities::READ
    );
    assert_eq!(command("SHOW PIPES").capabilities(), Capabilities::READ);
    assert_eq!(command("SHOW TASKS").capabilities(), Capabilities::READ);
    assert_eq!(
        command("SHOW TASKS IN ACCOUNT").capabilities(),
        Capabilities::READ
    );
    let integration = command(
        "CREATE STORAGE INTEGRATION S3_CONN TYPE=EXTERNAL_STAGE STORAGE_PROVIDER='S3' ENABLED=TRUE STORAGE_ALLOWED_LOCATIONS=('s3://bucket/allowed/')",
    );
    match integration {
        Command::CreateStorageIntegration {
            provider,
            enabled,
            allowed_locations,
            ..
        } => {
            assert_eq!(provider, "S3");
            assert!(enabled);
            assert_eq!(allowed_locations, ["s3://bucket/allowed/"]);
        }
        _ => panic!("not integration"),
    }
    match command("ALTER STORAGE INTEGRATION S3_CONN SET ENABLED=FALSE") {
        Command::AlterStorageIntegration { enabled, .. } => assert_eq!(enabled, Some(false)),
        _ => panic!("not alter integration"),
    }
    match command(
        "ALTER STORAGE INTEGRATION S3_CONN SET STORAGE_ALLOWED_LOCATIONS=('s3://bucket/new/')",
    ) {
        Command::AlterStorageIntegration {
            allowed_locations: Some(locations),
            ..
        } => assert_eq!(locations, ["s3://bucket/new/"]),
        _ => panic!("not alter integration locations"),
    }
    match command("DROP STORAGE INTEGRATION S3_CONN") {
        Command::Drop { object_type, .. } => {
            assert_eq!(object_type, ObjectType::StorageIntegration)
        }
        _ => panic!("not drop integration"),
    }
    match command("CREATE STAGE ST URL='s3://bucket/allowed/x' STORAGE_INTEGRATION=S3_CONN") {
        Command::Storage { settings, .. } => {
            assert!(settings.integration.is_some());
            assert!(settings.credentials.is_none());
        }
        _ => panic!("not stage"),
    }
    match command("CREATE PIPE P AUTO_INGEST=TRUE AS COPY INTO T FROM @ST/in") {
        Command::CreatePipe {
            auto_ingest, body, ..
        } => {
            assert!(auto_ingest);
            assert_eq!(body, "COPY INTO T FROM @ST/in");
        }
        _ => panic!("not pipe"),
    }
    match command("ALTER PIPE P SET PIPE_EXECUTION_PAUSED = TRUE") {
        Command::AlterPipe { paused, .. } => assert!(paused),
        _ => panic!("not alter pipe"),
    }
    match command("COPY INTO @ST/out FROM T") {
        Command::CopyExport { spec } => {
            assert_eq!(spec.stage_kind, StageKind::Named);
            assert_eq!(spec.from_table.unwrap().0, ["T"]);
            assert_eq!(spec.path, "out");
        }
        _ => panic!("not export"),
    }
    match command("COPY INTO @~/out FROM (SELECT id FROM T) FILE_FORMAT=(TYPE=CSV)") {
        Command::CopyExport { spec } => {
            assert_eq!(spec.stage_kind, StageKind::User);
            assert!(spec.query.unwrap().contains("SELECT id FROM T"));
            assert!(spec.format.is_none());
            assert_eq!(spec.options.get("TYPE").map(String::as_str), Some("CSV"));
        }
        _ => panic!("not export"),
    }
    for bad in [
        "CREATE PIPE P AUTO_INGEST=TRUE AS COPY INTO T FROM @ST/in FORCE=TRUE",
        "CREATE PIPE P AUTO_INGEST=TRUE AS COPY INTO T FROM @~/in",
        "COPY INTO @ST/out FROM T OVERWRITE=TRUE",
        "CREATE STAGE ST URL='s3://bucket/x' STORAGE_INTEGRATION=I CREDENTIALS=(AWS_KEY_ID='a' AWS_SECRET_KEY='b')",
    ] {
        assert!(parse(bad).is_err(), "{bad}");
    }
    let stage = parse("SELECT $1 AS a FROM @ST/in (FILE_FORMAT => 'FF') WHERE $2 = 'x'").unwrap();
    let Statement::Query(stmt) = stage.statement else {
        panic!("not query");
    };
    let spec = shirokuma_sql::stage::inspect_stage_query(&stmt)
        .unwrap()
        .unwrap();
    assert_eq!(spec.kind, StageKind::Named);
    assert_eq!(spec.name.0, ["ST"]);
    assert_eq!(spec.path, "in");
    assert_eq!(spec.max_column, 2);
    let from_user = parse("SELECT COUNT(*) FROM @~/in").unwrap();
    let Statement::Query(stmt) = from_user.statement else {
        panic!("not query");
    };
    assert_eq!(
        shirokuma_sql::stage::inspect_stage_query(&stmt)
            .unwrap()
            .unwrap()
            .kind,
        StageKind::User
    );
}

#[test]
fn ingest_control_integration_and_pipe_lifecycle() {
    let mut fx = Fx::new();
    fx.run("CREATE WAREHOUSE WH");
    fx.run("USE WAREHOUSE WH");
    fx.run("CREATE DATABASE D");
    fx.run("CREATE SCHEMA D.S");
    fx.run("USE SCHEMA D.S");
    fx.run("CREATE TABLE T (ID BIGINT)");
    fx.run("CREATE STAGE S");
    fx.run(
        "CREATE STORAGE INTEGRATION INT1 TYPE=EXTERNAL_STAGE STORAGE_PROVIDER='S3' ENABLED=TRUE STORAGE_ALLOWED_LOCATIONS=('s3://bucket/allowed/')",
    );
    let shown = fx.run("SHOW INTEGRATIONS");
    assert_eq!(shown.rows.len(), 1);
    let desc = fx.run("DESCRIBE STORAGE INTEGRATION INT1");
    assert!(
        desc.rows
            .iter()
            .any(|r| format!("{:?}", r).contains("ENABLED") && format!("{:?}", r).contains("true"))
    );
    fx.run("CREATE STAGE EXT URL='s3://bucket/allowed/path' STORAGE_INTEGRATION=INT1");
    assert_eq!(
        fx.try_run("DROP STORAGE INTEGRATION INT1")
            .unwrap_err()
            .code,
        ErrorCode::ObjectHasDependents
    );
    fx.run("ALTER STORAGE INTEGRATION INT1 SET ENABLED=FALSE");
    let err = shirokuma_sql::stage::resolve_stage(
        &fx.cat,
        &fx.session,
        StageKind::Named,
        &shirokuma_contracts::command::Name(vec!["EXT".into()]),
        "",
        shirokuma_sql::stage::StagePrivilege::Read,
    )
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::InsufficientPrivileges);
    fx.run("ALTER STORAGE INTEGRATION INT1 SET ENABLED=TRUE");
    let resolved = shirokuma_sql::stage::resolve_stage(
        &fx.cat,
        &fx.session,
        StageKind::Named,
        &shirokuma_contracts::command::Name(vec!["EXT".into()]),
        "",
        shirokuma_sql::stage::StagePrivilege::Read,
    )
    .unwrap();
    assert!(resolved.external);
    fx.run("CREATE PIPE P AUTO_INGEST=TRUE AS COPY INTO T FROM @S/in");
    let pipes = fx.run("SHOW PIPES");
    assert_eq!(pipes.rows.len(), 1);
    let first = &pipes.rows[0];
    assert_eq!(
        first[1],
        shirokuma_contracts::result::Value::Text("P".into())
    );
    assert_eq!(first[7], shirokuma_contracts::result::Value::Bool(false));
    fx.run("ALTER PIPE P SET PIPE_EXECUTION_PAUSED = TRUE");
    let pipes = fx.run("SHOW PIPES");
    assert_eq!(
        pipes.rows[0][7],
        shirokuma_contracts::result::Value::Bool(true)
    );
    fx.run("DROP PIPE P");
    assert_eq!(fx.run("SHOW PIPES").rows.len(), 0);
    fx.run("DROP STAGE EXT");
    fx.run("DROP STORAGE INTEGRATION INT1");
}

#[test]
fn pipe_ownership_change_and_role_drop_pause_until_resume() {
    let mut fx = Fx::new();
    fx.run("CREATE WAREHOUSE WH");
    fx.run("USE WAREHOUSE WH");
    fx.run("CREATE DATABASE D");
    fx.run("CREATE SCHEMA D.S");
    fx.run("USE SCHEMA D.S");
    fx.run("CREATE TABLE T (ID BIGINT)");
    fx.run("CREATE STAGE ST");
    fx.run("CREATE PIPE P AUTO_INGEST=TRUE AS COPY INTO T FROM @ST/in");
    fx.run("CREATE ROLE R_OWN");
    fx.run("GRANT ROLE R_OWN TO USER ADMIN");
    fx.run("GRANT USAGE ON DATABASE D TO ROLE R_OWN");
    fx.run("GRANT USAGE ON SCHEMA D.S TO ROLE R_OWN");
    fx.run("GRANT USAGE ON WAREHOUSE WH TO ROLE R_OWN");
    let pipe = fx
        .cat
        .objects()
        .find(|o| o.kind == ObjectKind::Pipe && o.name == Ident::unquoted("P").unwrap())
        .unwrap()
        .id;
    let due = fx.cat.pipe_detail(pipe).unwrap().next_check_at.unwrap();
    fx.run("GRANT OWNERSHIP ON PIPE P TO ROLE R_OWN");
    let detail = fx.cat.pipe_detail(pipe).unwrap().clone();
    assert!(detail.paused);
    assert_eq!(detail.next_check_at, None);
    assert_eq!(
        fx.cat.object(pipe).unwrap().owner,
        fx.cat
            .lookup(ObjectKind::Role, None, &Ident::unquoted("R_OWN").unwrap())
            .unwrap()
    );
    assert!(fx.cat.pipe_tick(due).unwrap().is_empty());
    assert!(
        fx.try_run("ALTER PIPE P SET PIPE_EXECUTION_PAUSED = FALSE")
            .is_err()
    );

    // 新所有者の明示再開でのみ予約と実行が再開する。
    fx.run("USE ROLE R_OWN");
    fx.run("ALTER PIPE P SET PIPE_EXECUTION_PAUSED = FALSE");
    let due = fx.cat.pipe_detail(pipe).unwrap().next_check_at.unwrap();
    let launched = fx.cat.pipe_tick(due).unwrap();
    assert_eq!(launched.len(), 1);
    assert_eq!(
        fx.cat.pipe_run(launched[0]).unwrap().owner,
        fx.cat
            .lookup(ObjectKind::Role, None, &Ident::unquoted("R_OWN").unwrap())
            .unwrap()
    );

    // ロール削除で所有が戻っても停止し、再承認が要る。
    fx.run("USE ROLE ACCOUNTADMIN");
    fx.run("DROP ROLE R_OWN");
    let detail = fx.cat.pipe_detail(pipe).unwrap().clone();
    assert!(detail.paused);
    assert_eq!(detail.next_check_at, None);
    assert_eq!(
        fx.cat.object(pipe).unwrap().owner,
        fx.cat.system_roles().accountadmin
    );
    assert!(
        fx.cat
            .pipe_tick(Timestamp(due.0.saturating_add(60_000_000)))
            .unwrap()
            .is_empty()
    );
    fx.run("ALTER PIPE P SET PIPE_EXECUTION_PAUSED = FALSE");
    let detail = fx.cat.pipe_detail(pipe).unwrap();
    assert!(!detail.paused);
    assert!(detail.next_check_at.is_some());
}

#[test]
fn show_pipes_reports_state_schedule_history_permissions_and_clone_source() {
    let mut fx = Fx::new();
    fx.run("CREATE WAREHOUSE WH");
    fx.run("USE WAREHOUSE WH");
    fx.run("CREATE DATABASE D");
    fx.run("CREATE SCHEMA D.S");
    fx.run("USE SCHEMA D.S");
    fx.run("CREATE TABLE T (ID BIGINT)");
    fx.run("CREATE STAGE ST");
    fx.run("CREATE PIPE P AUTO_INGEST=TRUE AS COPY INTO T FROM @ST/in");
    let pipe = fx
        .cat
        .objects()
        .find(|o| o.kind == ObjectKind::Pipe && o.name.as_str() == "P")
        .unwrap()
        .id;
    let wh = fx
        .cat
        .lookup(ObjectKind::Warehouse, None, &Ident::unquoted("WH").unwrap())
        .unwrap();
    let warehouse_before = fx.cat.object(wh).unwrap().clone();
    let runs_before = fx.cat.pipe_runs().count();
    let r = fx.run("SHOW PIPES IN ACCOUNT");
    assert_eq!(fx.cat.object(wh).unwrap(), &warehouse_before);
    assert_eq!(fx.cat.pipe_runs().count(), runs_before);
    assert_eq!(
        r.columns
            .iter()
            .map(|c| c.name.as_str())
            .collect::<Vec<_>>(),
        [
            "created_on",
            "name",
            "database_name",
            "schema_name",
            "definition",
            "owner",
            "comment",
            "pipe_execution_paused",
            "state",
            "next_scheduled_time",
            "last_state",
            "last_scheduled_time",
            "last_error_code",
            "can_operate",
            "clone_source",
            "run_counts_utc",
        ]
    );
    assert_eq!(r.rows.len(), 1);
    let row = &r.rows[0];
    assert_eq!(row[1], Value::Text("P".into()));
    assert_eq!(row[2], Value::Text("D".into()));
    assert_eq!(row[3], Value::Text("S".into()));
    assert_eq!(row[5], Value::Text("ACCOUNTADMIN".into()));
    assert_eq!(row[7], Value::Bool(false));
    assert_eq!(row[8], Value::Text("STARTED".into()));
    let next = fx.cat.pipe_detail(pipe).unwrap().next_check_at.unwrap();
    assert_eq!(row[9], Value::Int(next.0));
    assert_eq!(row[10], Value::Null);
    assert_eq!(row[11], Value::Null);
    assert_eq!(row[12], Value::Null);
    assert_eq!(row[13], Value::Bool(true));
    assert_eq!(row[14], Value::Null);
    assert_eq!(row[15], Value::Text("{}".into()));

    // 停止で次回予定は NULL、再開で実値に戻る。履歴は停止中も保つ。
    fx.run("ALTER PIPE P SET PIPE_EXECUTION_PAUSED = TRUE");
    let r = fx.run("SHOW PIPES IN ACCOUNT");
    let row = &r.rows[0];
    assert_eq!(row[7], Value::Bool(true));
    assert_eq!(row[8], Value::Text("SUSPENDED".into()));
    assert_eq!(row[9], Value::Null);
    assert_eq!(row[10], Value::Null);
    fx.run("ALTER PIPE P SET PIPE_EXECUTION_PAUSED = FALSE");
    let next = fx.cat.pipe_detail(pipe).unwrap().next_check_at.unwrap();
    let r = fx.run("SHOW PIPES IN ACCOUNT");
    let row = &r.rows[0];
    assert_eq!(row[7], Value::Bool(false));
    assert_eq!(row[8], Value::Text("STARTED".into()));
    assert_eq!(row[9], Value::Int(next.0));
    let launched = fx.cat.pipe_tick(next).unwrap();
    assert_eq!(launched.len(), 1);
    let run = fx.cat.pipe_run(launched[0]).unwrap().clone();
    let r = fx.run("SHOW PIPES IN ACCOUNT");
    let row = &r.rows[0];
    assert_eq!(row[10], Value::Text("RUNNING".into()));
    assert_eq!(row[11], Value::Int(run.scheduled_at.0));
    assert_eq!(row[12], Value::Null);
    fx.cat
        .pipe_fail(run.run_id, "PIPE_BROKEN", Timestamp(next.0 + 1))
        .unwrap();
    let r = fx.run("SHOW PIPES IN ACCOUNT");
    let row = &r.rows[0];
    assert_eq!(row[10], Value::Text("FAILED".into()));
    assert_eq!(row[11], Value::Int(run.scheduled_at.0));
    assert_eq!(row[12], Value::Text("PIPE_BROKEN".into()));
    assert_eq!(row[15], Value::Text(r#"{"2027-01-15":1}"#.into()));

    // 権限別の表示。MONITOR は閲覧できるが操作できない。
    fx.run("CREATE ROLE p_obs");
    fx.run("GRANT ROLE p_obs TO USER ADMIN");
    fx.run("GRANT USAGE ON DATABASE D TO ROLE p_obs");
    fx.run("GRANT USAGE ON SCHEMA D.S TO ROLE p_obs");
    fx.run("GRANT MONITOR ON PIPE D.S.P TO ROLE p_obs");
    fx.run("CREATE ROLE p_nobody");
    fx.run("GRANT ROLE p_nobody TO USER ADMIN");
    fx.run("GRANT USAGE ON DATABASE D TO ROLE p_nobody");
    fx.run("GRANT USAGE ON SCHEMA D.S TO ROLE p_nobody");
    fx.run("USE ROLE p_obs");
    let r = fx.run("SHOW PIPES IN ACCOUNT");
    assert_eq!(r.rows.len(), 1);
    assert_eq!(r.rows[0][1], Value::Text("P".into()));
    assert_eq!(r.rows[0][10], Value::Text("FAILED".into()));
    assert_eq!(r.rows[0][12], Value::Text("PIPE_BROKEN".into()));
    assert_eq!(r.rows[0][13], Value::Bool(false));
    assert_eq!(r.rows[0][15], Value::Text(r#"{"2027-01-15":1}"#.into()));
    fx.run("USE ROLE p_nobody");
    let r = fx.run("SHOW PIPES IN ACCOUNT");
    assert!(r.rows.is_empty());
    assert_eq!(r.columns.len(), 16);
    fx.run("USE ROLE ACCOUNTADMIN");

    // CLONE した Pipe は停止・次回確認なし・履歴なしで、複製元を表示する。
    let source_before = fx.cat.pipe_detail(pipe).unwrap().clone();
    let admin = fx.cat.principal(&fx.session);
    let ctx = fx.session.name_context();
    let spec = CloneSpec {
        kind: ObjectKind::Schema,
        source: ObjectName::parse("D.S", false).unwrap(),
        target: ObjectName::parse("D.S2", false).unwrap(),
        mode: CreateMode::Create,
        copy_grants: false,
    };
    let now = Timestamp(1_800_000_200 * Timestamp::MICROS_PER_SECOND);
    let outcome = fx
        .cat
        .clone_object(&admin, ctx, None, &spec, &mut fx.ids, now)
        .unwrap();
    assert!(matches!(outcome, CreateOutcome::Created(_)));
    assert_eq!(fx.cat.pipe_detail(pipe).unwrap(), &source_before);
    let db = fx
        .cat
        .lookup(ObjectKind::Database, None, &Ident::unquoted("D").unwrap())
        .unwrap();
    let schema = fx
        .cat
        .lookup(
            ObjectKind::Schema,
            Some(db),
            &Ident::unquoted("S2").unwrap(),
        )
        .unwrap();
    let cloned = fx
        .cat
        .lookup(
            ObjectKind::Pipe,
            Some(schema),
            &Ident::unquoted("P").unwrap(),
        )
        .unwrap();
    let cloned_detail = fx.cat.pipe_detail(cloned).unwrap();
    assert!(cloned_detail.paused);
    assert_eq!(cloned_detail.next_check_at, None);
    let r = fx.run("SHOW PIPES IN ACCOUNT");
    let col = |name: &str| r.columns.iter().position(|c| c.name == name).unwrap();
    let cloned_row = r
        .rows
        .iter()
        .find(|row| row[col("schema_name")] == Value::Text("S2".into()))
        .unwrap();
    assert_eq!(cloned_row[col("pipe_execution_paused")], Value::Bool(true));
    assert_eq!(cloned_row[col("state")], Value::Text("SUSPENDED".into()));
    assert_eq!(cloned_row[col("next_scheduled_time")], Value::Null);
    assert_eq!(cloned_row[col("last_state")], Value::Null);
    assert_eq!(cloned_row[col("last_scheduled_time")], Value::Null);
    assert_eq!(cloned_row[col("last_error_code")], Value::Null);
    assert_eq!(cloned_row[col("can_operate")], Value::Bool(true));
    assert_eq!(cloned_row[col("clone_source")], Value::Text("D.S.P".into()));
    assert_eq!(cloned_row[col("run_counts_utc")], Value::Text("{}".into()));
    let source_row = r
        .rows
        .iter()
        .find(|row| row[col("schema_name")] == Value::Text("S".into()))
        .unwrap();
    assert_eq!(source_row[col("clone_source")], Value::Null);
    assert_eq!(source_row[col("last_state")], Value::Text("FAILED".into()));

    // 複製元が見えないロールには、複製先だけを見せ、複製元名を返さない。
    fx.run("CREATE ROLE p_target_obs");
    fx.run("GRANT ROLE p_target_obs TO USER ADMIN");
    fx.run("GRANT USAGE ON DATABASE D TO ROLE p_target_obs");
    fx.run("GRANT USAGE ON SCHEMA D.S2 TO ROLE p_target_obs");
    fx.run("GRANT MONITOR ON PIPE D.S2.P TO ROLE p_target_obs");
    fx.run("USE ROLE p_target_obs");
    let r = fx.run("SHOW PIPES IN ACCOUNT");
    assert_eq!(r.rows.len(), 1);
    let row = &r.rows[0];
    assert_eq!(row[1], Value::Text("P".into()));
    assert_eq!(row[3], Value::Text("S2".into()));
    assert_eq!(row[10], Value::Null);
    assert_eq!(row[13], Value::Bool(false));
    assert_eq!(row[14], Value::Null);
    fx.run("USE ROLE ACCOUNTADMIN");
    fx.run("GRANT OPERATE ON PIPE D.S2.P TO ROLE p_target_obs");
    fx.run("USE ROLE p_target_obs");
    let r = fx.run("SHOW PIPES IN ACCOUNT");
    assert_eq!(r.rows[0][13], Value::Bool(true));

    // 複製先の再開は次回確認を作るが、複製元の履歴は引き継がない。
    fx.run("USE ROLE ACCOUNTADMIN");
    fx.run("USE SCHEMA D.S2");
    fx.run("ALTER PIPE P SET PIPE_EXECUTION_PAUSED = FALSE");
    let cloned_next = fx.cat.pipe_detail(cloned).unwrap().next_check_at.unwrap();
    let r = fx.run("SHOW PIPES IN ACCOUNT");
    let col = |name: &str| r.columns.iter().position(|c| c.name == name).unwrap();
    let cloned_row = r
        .rows
        .iter()
        .find(|row| row[col("schema_name")] == Value::Text("S2".into()))
        .unwrap();
    assert_eq!(cloned_row[col("pipe_execution_paused")], Value::Bool(false));
    assert_eq!(cloned_row[col("state")], Value::Text("STARTED".into()));
    assert_eq!(
        cloned_row[col("next_scheduled_time")],
        Value::Int(cloned_next.0)
    );
    assert_eq!(cloned_row[col("last_state")], Value::Null);
    assert_eq!(cloned_row[col("last_error_code")], Value::Null);

    // 複製元を消すと複製元名は出せず、同名で作り直した Pipe に古い履歴は付かない。
    fx.run("USE SCHEMA D.S");
    fx.run("DROP PIPE P");
    fx.run("CREATE PIPE P AUTO_INGEST=TRUE AS COPY INTO T FROM @ST/in");
    let r = fx.run("SHOW PIPES IN ACCOUNT");
    let col = |name: &str| r.columns.iter().position(|c| c.name == name).unwrap();
    let cloned_row = r
        .rows
        .iter()
        .find(|row| row[col("schema_name")] == Value::Text("S2".into()))
        .unwrap();
    assert_eq!(cloned_row[col("clone_source")], Value::Null);
    let recreated = r
        .rows
        .iter()
        .find(|row| row[col("schema_name")] == Value::Text("S".into()))
        .unwrap();
    assert_eq!(recreated[col("state")], Value::Text("STARTED".into()));
    assert_eq!(recreated[col("last_state")], Value::Null);
    assert_eq!(recreated[col("last_scheduled_time")], Value::Null);
    assert_eq!(recreated[col("last_error_code")], Value::Null);
    assert_eq!(recreated[col("run_counts_utc")], Value::Text("{}".into()));

    // UTC 日付ごとの件数。状態を問わず、記録のある日だけ、直近28暦日に限る。
    let admin = fx.cat.principal(&fx.session);
    let ctx = fx.session.name_context();
    let pipe_name = ObjectName::parse("D.S2.P", false).unwrap();
    let day0 = 1_800_000_000 * Timestamp::MICROS_PER_SECOND;
    let today_start = day0.div_euclid(Timestamp::MICROS_PER_DAY) * Timestamp::MICROS_PER_DAY;
    let times = [
        (
            Timestamp(today_start - 28 * Timestamp::MICROS_PER_DAY),
            true,
        ),
        (
            Timestamp(today_start - 27 * Timestamp::MICROS_PER_DAY),
            false,
        ),
        (Timestamp(today_start - 1), true),
        (Timestamp(today_start), false),
        (
            Timestamp(today_start + 100 * Timestamp::MICROS_PER_SECOND - 1),
            false,
        ),
    ];
    for (at, fail) in times {
        assert!(
            fx.cat
                .alter_pipe_paused(&admin, ctx, &pipe_name, true, false, at)
                .unwrap()
        );
        assert!(
            fx.cat
                .alter_pipe_paused(&admin, ctx, &pipe_name, false, false, at)
                .unwrap()
        );
        let launched = fx.cat.pipe_tick_selected(at, Some(&[cloned])).unwrap();
        assert_eq!(launched.len(), 1);
        if fail {
            assert!(fx.cat.pipe_fail(launched[0], "PIPE_COUNT_ERR", at).unwrap());
        } else {
            assert!(fx.cat.pipe_succeed(launched[0], at).unwrap());
        }
    }
    let r = fx.run("SHOW PIPES IN ACCOUNT");
    let col = |name: &str| r.columns.iter().position(|c| c.name == name).unwrap();
    let cloned_row = r
        .rows
        .iter()
        .find(|row| row[col("schema_name")] == Value::Text("S2".into()))
        .unwrap();
    assert_eq!(
        cloned_row[col("run_counts_utc")],
        Value::Text(r#"{"2026-12-19":1,"2027-01-14":1,"2027-01-15":2}"#.into())
    );
}

#[test]
fn ingest_stage_binding_requires_matching_access_and_rewrites_columns() {
    let mut fx = Fx::new();
    fx.run("CREATE WAREHOUSE WH");
    fx.run("USE WAREHOUSE WH");
    fx.run("CREATE DATABASE D");
    fx.run("CREATE SCHEMA D.S");
    fx.run("USE SCHEMA D.S");
    fx.run("CREATE STAGE S");
    let sql = "SELECT $1 AS a, $2 FROM @S/in WHERE $2 = 'x'";
    let a = parse(sql).unwrap();
    let Statement::Query(stmt) = &a.statement else {
        panic!("not query");
    };
    let spec = shirokuma_sql::stage::inspect_stage_query(stmt)
        .unwrap()
        .unwrap();
    let resolved = shirokuma_sql::stage::resolve_stage_query(&fx.cat, &fx.session, &spec).unwrap();
    let access = shirokuma_contracts::scope::StageAccess {
        id: format!("{:032x}", resolved.stage.id.0),
        revision: resolved.revision.clone(),
        root: resolved.stage.root.clone(),
        sources: vec![shirokuma_contracts::scope::StageSource {
            file: shirokuma_contracts::command::CopyFile {
                name: "in/a.csv".into(),
                location: "http://localhost/bucket/stages/x/in/a.csv".into(),
                etag: "\"e\"".into(),
                size: 3,
            },
            url: "http://localhost/bucket/stages/x/in/a.csv?sig=1".into(),
        }],
    };
    let Statement::Query(stmt) = a.statement else {
        panic!("not query");
    };
    let Bound::Request(req) = shirokuma_sql::bind::bind_with_history_stage(
        &fx.cat,
        &fx.session,
        &Statement::Query(stmt),
        None,
        &|_| Ok(()),
        &|_, _| {
            Err(shirokuma_core::Error::new(
                ErrorCode::FeatureNotSupported,
                "No Time Travel",
            ))
        },
        Some(1),
        Some(&access),
    )
    .unwrap() else {
        panic!("not request");
    };
    assert_eq!(req.stages.len(), 1);
    assert_eq!(req.stages[0].min_columns, 2);
    assert!(req.sql.contains("\"$1\""));
    assert!(req.sql.contains("\"$2\""));
    assert!(!req.sql.contains("@S/in"));
    let mut wrong = access.clone();
    wrong.revision.push('x');
    let Statement::Query(stmt) = parse(sql).unwrap().statement else {
        panic!("not query");
    };
    assert_eq!(
        shirokuma_sql::bind::bind_with_history_stage(
            &fx.cat,
            &fx.session,
            &Statement::Query(stmt),
            None,
            &|_| Ok(()),
            &|_, _| unreachable!(),
            Some(1),
            Some(&wrong),
        )
        .unwrap_err()
        .code,
        ErrorCode::CatalogVersionChanged
    );
}

#[test]
fn ingest_warehouse_request_keeps_stage_binding_round_trip() {
    let request = WarehouseRequest {
        profile_owners: Default::default(),
        sql: "SELECT \"$1\" FROM \"__SHIROKUMA_STAGE_0\"".into(),
        bindings: vec![],
        streams: vec![],
        stages: vec![StageBinding {
            name: "__SHIROKUMA_STAGE_0".into(),
            options: [("TYPE".into(), "CSV".into())].into_iter().collect(),
            min_columns: 2,
            sources: vec![StageSource {
                file: CopyFile {
                    name: "in/a.csv".into(),
                    location: "http://localhost/bucket/key/in/a.csv".into(),
                    etag: "\"etag\"".into(),
                    size: 3,
                },
                url: "http://localhost/bucket/key/in/a.csv?sig=1".into(),
            }],
        }],
        views: vec![],
        security: Default::default(),
        operation_id: None,
        child_id: 0,
        rows_per_resultset: 0,
        result_authorization: None,
        result_cache: None,
    };
    let json = serde_json::to_value(&request).unwrap();
    let decoded: WarehouseRequest = serde_json::from_value(json.clone()).unwrap();
    assert_eq!(decoded, request);
    assert_eq!(json["stages"].as_array().unwrap().len(), 1);
    assert_eq!(json["stages"][0]["min_columns"], 2);
}

#[test]
fn ingest_stage_parse_and_top_level_query_boundaries() {
    use shirokuma_contracts::command::Command;
    // `@~` without a slash accepts following options, while adjacent junk is rejected.
    let put = parse("PUT 'file:///tmp/a' @~ AUTO_COMPRESS=FALSE").unwrap();
    assert!(matches!(
        put.statement,
        Statement::Command(Command::StageFiles {
            stage_kind: StageKind::User,
            path: ref p,
            ..
        }) if p.is_empty()
    ));
    assert!(parse("PUT 'file:///tmp/a' @~junk").is_err());
    assert!(parse("LIST @%T").is_ok());
    let from_table = parse("SELECT $1 FROM @%T/in").unwrap();
    let Statement::Query(stmt) = from_table.statement else {
        panic!("not query");
    };
    let spec = shirokuma_sql::stage::inspect_stage_query(&stmt)
        .unwrap()
        .unwrap();
    assert_eq!(spec.kind, StageKind::Table);
    assert_eq!(spec.name.0, ["T"]);
    assert_eq!(spec.path, "in");

    // DML that merely contains a stage in a subquery must not become a direct stage query.
    let dml = parse("INSERT INTO T SELECT $1 FROM @S/in").unwrap();
    let Statement::Query(stmt) = dml.statement else {
        panic!("not query wrapper");
    };
    assert!(
        shirokuma_sql::stage::inspect_stage_query(&stmt)
            .unwrap()
            .is_none()
    );
}

#[test]
fn ingest_stage_permissions_roots_and_integration_boundaries() {
    use shirokuma_contracts::command::Name;
    use shirokuma_core::ident::Ident;
    use shirokuma_core::session::SecondaryRoles;
    use shirokuma_sql::stage::{StagePrivilege, integration_allows, resolve_stage};

    let mut fx = Fx::new();
    fx.run("CREATE WAREHOUSE WH");
    fx.run("USE WAREHOUSE WH");
    fx.run("CREATE DATABASE D");
    fx.run("CREATE SCHEMA D.S");
    fx.run("USE SCHEMA D.S");
    fx.run("CREATE ROLE R_OWN");
    fx.run("GRANT USAGE ON DATABASE D TO ROLE R_OWN");
    fx.run("GRANT USAGE ON SCHEMA D.S TO ROLE R_OWN");
    fx.run("GRANT CREATE TABLE ON SCHEMA D.S TO ROLE R_OWN");
    fx.run("GRANT ROLE R_OWN TO USER ADMIN");
    fx.run("USE ROLE R_OWN");
    fx.run("CREATE TABLE T (ID BIGINT)");
    let table_stage_name = Name(vec!["T".into()]);
    let resolved = resolve_stage(
        &fx.cat,
        &fx.session,
        StageKind::Table,
        &table_stage_name,
        "in",
        StagePrivilege::Read,
    )
    .unwrap();
    assert!(resolved.root.starts_with("stages/tables/"));
    let root = resolved.root.clone();
    fx.run("ALTER TABLE T RENAME TO T2");
    let renamed = resolve_stage(
        &fx.cat,
        &fx.session,
        StageKind::Table,
        &Name(vec!["T2".into()]),
        "in",
        StagePrivilege::Read,
    )
    .unwrap();
    assert_eq!(renamed.root, root);
    fx.run("DROP TABLE T2");
    fx.run("CREATE TABLE T (ID BIGINT)");
    let recreated = resolve_stage(
        &fx.cat,
        &fx.session,
        StageKind::Table,
        &table_stage_name,
        "in",
        StagePrivilege::Read,
    )
    .unwrap();
    assert_ne!(recreated.root, root);

    // Revoking parent USAGE makes the table stage unavailable to its owner.
    fx.run("USE ROLE ACCOUNTADMIN");
    assert!(
        resolve_stage(
            &fx.cat,
            &fx.session,
            StageKind::Table,
            &table_stage_name,
            "in",
            StagePrivilege::Read,
        )
        .is_err()
    );
    fx.run("REVOKE USAGE ON SCHEMA D.S FROM ROLE R_OWN");
    fx.run("USE ROLE R_OWN");
    assert_eq!(
        resolve_stage(
            &fx.cat,
            &fx.session,
            StageKind::Table,
            &table_stage_name,
            "in",
            StagePrivilege::Read,
        )
        .unwrap_err()
        .code,
        ErrorCode::ObjectNotFound
    );

    // User stages are isolated by immutable user id and denied to role-only sessions.
    fx.run("USE ROLE ACCOUNTADMIN");
    let user_name = Name(Vec::new());
    let admin_user = resolve_stage(
        &fx.cat,
        &fx.session,
        StageKind::User,
        &user_name,
        "",
        StagePrivilege::Read,
    )
    .unwrap();
    assert!(admin_user.root.starts_with("stages/users/"));
    let mut role_only = fx.session.clone();
    role_only.role_only = true;
    assert_eq!(
        resolve_stage(
            &fx.cat,
            &role_only,
            StageKind::User,
            &user_name,
            "",
            StagePrivilege::Read,
        )
        .unwrap_err()
        .code,
        ErrorCode::ObjectNotFound
    );
    let other = Ident::parse("OTHER_U", false).unwrap();
    fx.run("CREATE USER OTHER_U EXTERNAL_ID=(ISSUER='https://ingest.test' SUBJECT='other') DEFAULT_ROLE=PUBLIC DEFAULT_SECONDARY_ROLES=()");
    let other_id = fx.cat.lookup(ObjectKind::User, None, &other).unwrap();
    let other_session = Session {
        user: other_id,
        primary_role: fx.cat.system_roles().public,
        secondary_roles: SecondaryRoles::None,
        warehouse: fx.session.warehouse,
        database: fx.session.database,
        schema: fx.session.schema,
        params: Default::default(),
        role_only: false,
        fixed_role: false,
        read_only: false,
    };
    let other_user = resolve_stage(
        &fx.cat,
        &other_session,
        StageKind::User,
        &user_name,
        "",
        StagePrivilege::Read,
    )
    .unwrap();
    assert_ne!(other_user.root, admin_user.root);

    let allowed = vec!["s3://bucket/allowed/".to_string()];
    assert!(integration_allows(&allowed, "s3://bucket/allowed"));
    assert!(integration_allows(
        &allowed,
        "s3://bucket/allowed/path/file"
    ));
    assert!(!integration_allows(
        &allowed,
        "s3://bucket/allowedness/file"
    ));
    assert!(!integration_allows(
        &allowed,
        "s3://bucket/allowed/../other"
    ));
    assert!(!integration_allows(&allowed, "s3://other/allowed/file"));
    assert!(integration_allows(
        &["s3://bucket/".to_string()],
        "s3://bucket/anything"
    ));
}

#[test]
fn ingest_stage_query_preserves_dotted_paths_case_and_options() {
    fn spec(sql: &str) -> shirokuma_sql::stage::StageQuerySpec {
        let a = parse(sql).unwrap_or_else(|e| panic!("parse {sql}: {e:?}"));
        let Statement::Query(stmt) = a.statement else {
            panic!("not query: {sql}");
        };
        shirokuma_sql::stage::inspect_stage_query(&stmt)
            .unwrap_or_else(|e| panic!("inspect {sql}: {e:?}"))
            .unwrap_or_else(|| panic!("not a stage query: {sql}"))
    }

    let named = spec("SELECT COUNT(*) FROM @ST/landing/Events.CSV");
    assert_eq!(named.kind, StageKind::Named);
    assert_eq!(named.name.0, ["ST"]);
    assert_eq!(named.path, "landing/Events.CSV");

    let alias = spec("SELECT $1 AS v FROM @ST/landing/events.csv AS e");
    assert_eq!(alias.path, "landing/events.csv");

    let bare_alias = spec("SELECT $1 AS v FROM @ST/landing/events.csv e");
    assert_eq!(bare_alias.path, "landing/events.csv");

    let with_format = spec("SELECT $1 AS v FROM @ST/landing/events.file.csv (FILE_FORMAT => 'FF')");
    assert_eq!(with_format.path, "landing/events.file.csv");
    assert_eq!(with_format.format.unwrap().0, ["FF"]);
    assert_eq!(with_format.max_column, 1);

    let user = spec("SELECT $1 FROM @~/in/event-file.csv");
    assert_eq!(user.kind, StageKind::User);
    assert_eq!(user.path, "in/event-file.csv");

    let table = spec("SELECT $1 FROM @%T/in/a.csv");
    assert_eq!(table.kind, StageKind::Table);
    assert_eq!(table.name.0, ["T"]);
    assert_eq!(table.path, "in/a.csv");

    let qualified = spec("SELECT $1 FROM @DB.S.ST/in/Events.CSV");
    assert_eq!(qualified.kind, StageKind::Named);
    assert_eq!(qualified.name.0, ["DB", "S", "ST"]);
    assert_eq!(qualified.path, "in/Events.CSV");

    for sql in [
        "SELECT $1 FROM @ST/landing/../events.csv",
        "SELECT $1 FROM @ST/landing/./events.csv",
        "SELECT $1 FROM @ST/%2e%2e/events.csv",
        "SELECT $1 FROM @~/../events.csv",
        "SELECT $1 FROM @%T/a/../b.csv",
    ] {
        let rejected = match parse(sql) {
            Err(_) => true,
            Ok(a) => match a.statement {
                Statement::Query(stmt) => match shirokuma_sql::stage::inspect_stage_query(&stmt) {
                    Err(e) => {
                        assert_eq!(e.code, ErrorCode::SyntaxError, "{sql}");
                        true
                    }
                    Ok(_) => false,
                },
                _ => false,
            },
        };
        assert!(rejected, "{sql}");
    }

    for sql in [
        "SELECT $1 FROM NORMAL_TABLE",
        "SELECT $1 FROM \"Normal.Table\"",
        "SELECT '@ST/landing/events.csv' AS \"@ST/alias\" FROM NORMAL_TABLE",
        "SELECT $1 AS \"@ST/landing/events.csv\" FROM NORMAL_TABLE",
    ] {
        let a = parse(sql).unwrap();
        let Statement::Query(stmt) = a.statement else {
            panic!("not query: {sql}");
        };
        assert!(
            shirokuma_sql::stage::inspect_stage_query(&stmt)
                .unwrap()
                .is_none(),
            "{sql}"
        );
    }
}

#[test]
fn ingest_stage_binding_handles_dotted_case_sensitive_path() {
    let mut fx = Fx::new();
    fx.run("CREATE WAREHOUSE WH");
    fx.run("USE WAREHOUSE WH");
    fx.run("CREATE DATABASE D");
    fx.run("CREATE SCHEMA D.S");
    fx.run("USE SCHEMA D.S");
    fx.run("CREATE STAGE ST");
    fx.run("CREATE FILE FORMAT FF TYPE=CSV");
    let sql = "SELECT $1 AS v FROM @D.S.ST/landing/Events.CSV (FILE_FORMAT => 'FF')";
    let a = parse(sql).unwrap();
    let Statement::Query(stmt) = &a.statement else {
        panic!("not query");
    };
    let spec = shirokuma_sql::stage::inspect_stage_query(stmt)
        .unwrap()
        .unwrap();
    assert_eq!(spec.kind, StageKind::Named);
    assert_eq!(spec.name.0, ["D", "S", "ST"]);
    assert_eq!(spec.path, "landing/Events.CSV");
    assert_eq!(spec.format.as_ref().unwrap().0, ["FF"]);
    let resolved = shirokuma_sql::stage::resolve_stage_query(&fx.cat, &fx.session, &spec).unwrap();
    assert_eq!(resolved.spec.path, "landing/Events.CSV");
    let access = shirokuma_contracts::scope::StageAccess {
        id: format!("{:032x}", resolved.stage.id.0),
        revision: resolved.revision.clone(),
        root: resolved.stage.root.clone(),
        sources: vec![shirokuma_contracts::scope::StageSource {
            file: shirokuma_contracts::command::CopyFile {
                name: "landing/Events.CSV".into(),
                location: "http://localhost/bucket/stages/x/landing/Events.CSV".into(),
                etag: "\"e\"".into(),
                size: 3,
            },
            url: "http://localhost/bucket/stages/x/landing/Events.CSV?sig=1".into(),
        }],
    };
    let Statement::Query(stmt) = a.statement else {
        panic!("not query");
    };
    let Bound::Request(req) = shirokuma_sql::bind::bind_with_history_stage(
        &fx.cat,
        &fx.session,
        &Statement::Query(stmt),
        None,
        &|_| Ok(()),
        &|_, _| {
            Err(shirokuma_core::Error::new(
                ErrorCode::FeatureNotSupported,
                "No Time Travel",
            ))
        },
        Some(1),
        Some(&access),
    )
    .unwrap() else {
        panic!("not request");
    };
    assert_eq!(req.stages.len(), 1);
    assert_eq!(req.stages[0].min_columns, 1);
    assert_eq!(req.stages[0].sources[0].file.name, "landing/Events.CSV");
    assert_eq!(
        req.stages[0].options.get("TYPE").map(String::as_str),
        Some("CSV")
    );
    assert!(req.sql.contains("\"$1\""));
    assert!(!req.sql.contains("@D.S.ST/landing/Events.CSV"));
    assert!(!req.sql.contains("FILE_FORMAT"));
}
