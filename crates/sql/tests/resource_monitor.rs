//! Resource Monitor の SQL 解析・制御プレーン（仕様書 §9.13.3）。
use shirokuma_contracts::command::{
    Command, ObjectType, ResourceMonitorAction, ResourceMonitorTrigger, ShowKind, WarehouseChange,
};
use shirokuma_contracts::result::ResultSet;
use shirokuma_core::catalog::{BootstrapConfig, Catalog, FirstAdmin, SystemRoles};
use shirokuma_core::error::{ErrorCode, Result};
use shirokuma_core::id::{ExternalId, IdAllocator, ObjectId, OperationId, Timestamp};
use shirokuma_core::ident::Ident;
use shirokuma_core::session::Session;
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
        fx.ok("USE SECONDARY ROLES NONE");
        fx
    }

    fn run(&mut self, sql: &str) -> Result<ResultSet> {
        let analysis = parse(sql)?;
        let Statement::Command(cmd) = &analysis.statement else {
            panic!("expected control statement: {sql}");
        };
        self.ops += 1;
        let mut c = Control {
            catalog: &mut self.cat,
            session: &mut self.session,
            now: Timestamp(1_800_000_100 * Timestamp::MICROS_PER_SECOND),
            ids: &mut self.ids,
        };
        match c.execute(cmd, OperationId(self.ops))? {
            Outcome::Done(rows) => Ok(rows),
            other => panic!("unexpected outcome for {sql}: {other:?}"),
        }
    }

    fn ok(&mut self, sql: &str) -> ResultSet {
        self.run(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
    }

    fn err(&mut self, sql: &str) -> ErrorCode {
        self.run(sql)
            .err()
            .unwrap_or_else(|| panic!("{sql}: expected an error"))
            .code
    }
}

fn command(sql: &str) -> Command {
    let analysis = parse(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    match analysis.statement {
        Statement::Command(cmd) => cmd,
        _ => panic!("not a command: {sql}"),
    }
}

#[test]
fn resource_monitor_parses_statements_and_rejects_invalid_values() {
    assert_eq!(
        command(
            "CREATE RESOURCE MONITOR daily_compute WITH CREDIT_QUOTA = 3600 \
             TRIGGERS ON 75 PERCENT DO NOTIFY ON 100 PERCENT DO SUSPEND \
             ON 110 PERCENT DO SUSPEND_IMMEDIATE"
        ),
        Command::CreateResourceMonitor {
            mode: shirokuma_contracts::command::CreateMode::Create,
            name: "DAILY_COMPUTE".into(),
            credit_quota: 3600,
            triggers: vec![
                ResourceMonitorTrigger {
                    percent: 75,
                    action: ResourceMonitorAction::Notify,
                },
                ResourceMonitorTrigger {
                    percent: 100,
                    action: ResourceMonitorAction::Suspend,
                },
                ResourceMonitorTrigger {
                    percent: 110,
                    action: ResourceMonitorAction::SuspendImmediate,
                },
            ],
        }
    );
    assert!(matches!(
        command(
            "CREATE OR REPLACE RESOURCE MONITOR m WITH CREDIT_QUOTA = 1 TRIGGERS ON 1 PERCENT DO NOTIFY"
        ),
        Command::CreateResourceMonitor {
            mode: shirokuma_contracts::command::CreateMode::OrReplace,
            ..
        }
    ));
    assert_eq!(
        command("ALTER WAREHOUSE wh SET RESOURCE_MONITOR = daily_compute"),
        Command::AlterWarehouse {
            if_exists: false,
            name: "WH".into(),
            change: WarehouseChange::SetResourceMonitor {
                name: "DAILY_COMPUTE".into(),
            },
        }
    );
    assert_eq!(
        command("ALTER WAREHOUSE IF EXISTS wh UNSET RESOURCE_MONITOR"),
        Command::AlterWarehouse {
            if_exists: true,
            name: "WH".into(),
            change: WarehouseChange::UnsetResourceMonitor,
        }
    );
    assert!(matches!(
        command("SHOW RESOURCE MONITORS"),
        Command::Show {
            kind: ShowKind::ResourceMonitors,
            ..
        }
    ));
    assert!(matches!(
        command("DROP RESOURCE MONITOR daily_compute"),
        Command::Drop {
            object_type: ObjectType::ResourceMonitor,
            if_exists: false,
            ..
        }
    ));
    assert!(matches!(
        command("ALTER RESOURCE MONITOR IF EXISTS daily_compute RENAME TO compute2"),
        Command::Rename {
            object_type: ObjectType::ResourceMonitor,
            if_exists: true,
            ..
        }
    ));
    for (sql, code) in [
        (
            "CREATE RESOURCE MONITOR m WITH CREDIT_QUOTA = 0 TRIGGERS ON 100 PERCENT DO NOTIFY",
            ErrorCode::InvalidParameterValue,
        ),
        (
            "CREATE RESOURCE MONITOR m WITH CREDIT_QUOTA = 1 TRIGGERS ON 0 PERCENT DO NOTIFY",
            ErrorCode::InvalidParameterValue,
        ),
        (
            "CREATE RESOURCE MONITOR m WITH CREDIT_QUOTA = 1 TRIGGERS ON 50 PERCENT DO NOTIFY ON 50 PERCENT DO NOTIFY",
            ErrorCode::InvalidParameterValue,
        ),
        (
            "CREATE RESOURCE MONITOR m WITH CREDIT_QUOTA = 1 TRIGGERS ON 100 PERCENT DO SUSPEND ON 110 PERCENT DO SUSPEND",
            ErrorCode::InvalidParameterValue,
        ),
        (
            "CREATE RESOURCE MONITOR m WITH CREDIT_QUOTA = 1 TRIGGERS ON 100 PERCENT DO NOTIFY FREQUENCY = DAILY",
            ErrorCode::SyntaxError,
        ),
        (
            "CREATE RESOURCE MONITOR m WITH CREDIT_QUOTA = 1",
            ErrorCode::SyntaxError,
        ),
        (
            "ALTER WAREHOUSE wh SET RESOURCE_MONITOR = a, COMMENT = 'x'",
            ErrorCode::SyntaxError,
        ),
    ] {
        assert_eq!(parse(sql).unwrap_err().code, code, "{sql}");
    }
}

#[test]
fn resource_monitor_control_creates_assigns_shows_authorizes_and_drops() {
    let mut fx = Fx::new();
    fx.ok(
        "CREATE RESOURCE MONITOR daily_compute WITH CREDIT_QUOTA = 3600 \
         TRIGGERS ON 75 PERCENT DO NOTIFY ON 100 PERCENT DO SUSPEND \
         ON 110 PERCENT DO SUSPEND_IMMEDIATE",
    );
    fx.ok("CREATE WAREHOUSE wh");
    let show = fx.ok("SHOW RESOURCE MONITORS");
    let names: Vec<String> = show
        .column("name")
        .unwrap()
        .into_iter()
        .filter_map(|v| match v {
            shirokuma_contracts::result::Value::Text(s) => Some(s.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(names, ["DAILY_COMPUTE"]);
    let quota = show.column("credit_quota").unwrap()[0].clone();
    assert_eq!(quota, shirokuma_contracts::result::Value::Int(3600));
    let triggers = show.column("triggers").unwrap()[0].clone();
    assert_eq!(
        triggers,
        shirokuma_contracts::result::Value::Text(
            "NOTIFY@75,SUSPEND@100,SUSPEND_IMMEDIATE@110".into()
        )
    );

    fx.ok("ALTER WAREHOUSE wh SET RESOURCE_MONITOR = daily_compute");
    let warehouses = fx.ok("SHOW WAREHOUSES LIKE 'WH'");
    assert_eq!(
        *warehouses.column("resource_monitor").unwrap()[0],
        shirokuma_contracts::result::Value::Text("DAILY_COMPUTE".into())
    );
    assert_eq!(
        fx.err("DROP RESOURCE MONITOR daily_compute"),
        ErrorCode::ObjectHasDependents
    );

    // Renaming the monitor keeps the assignment by object ID and updates the displayed name.
    fx.ok("ALTER RESOURCE MONITOR daily_compute RENAME TO compute_renamed");
    assert_eq!(
        *fx.ok("SHOW WAREHOUSES LIKE 'WH'")
            .column("resource_monitor")
            .unwrap()[0],
        shirokuma_contracts::result::Value::Text("COMPUTE_RENAMED".into())
    );
    assert_eq!(
        *fx.ok("SHOW RESOURCE MONITORS").column("name").unwrap()[0],
        shirokuma_contracts::result::Value::Text("COMPUTE_RENAMED".into())
    );

    // A role with MONITOR can see it, but assignment/unassignment remains ACCOUNTADMIN-only.
    fx.ok("CREATE ROLE watcher");
    fx.ok("GRANT ROLE watcher TO USER admin");
    fx.ok("GRANT MONITOR ON RESOURCE MONITOR compute_renamed TO ROLE watcher");
    fx.ok("GRANT USAGE ON WAREHOUSE wh TO ROLE watcher");
    fx.ok("USE ROLE watcher");
    let visible = fx.ok("SHOW RESOURCE MONITORS");
    assert_eq!(visible.rows.len(), 1);
    assert_eq!(
        fx.err("ALTER WAREHOUSE wh SET RESOURCE_MONITOR = compute_renamed"),
        ErrorCode::InsufficientPrivileges
    );
    fx.ok("USE ROLE ACCOUNTADMIN");
    fx.ok("ALTER WAREHOUSE wh UNSET RESOURCE_MONITOR");
    let warehouses = fx.ok("SHOW WAREHOUSES LIKE 'WH'");
    assert_eq!(
        *warehouses.column("resource_monitor").unwrap()[0],
        shirokuma_contracts::result::Value::Null
    );
    fx.ok("DROP RESOURCE MONITOR compute_renamed");
    assert_eq!(fx.ok("SHOW RESOURCE MONITORS").rows.len(), 0);

    // Different stop actions at distinct thresholds above 100% are valid.
    fx.ok("CREATE RESOURCE MONITOR burst WITH CREDIT_QUOTA = 1 \
         TRIGGERS ON 100 PERCENT DO SUSPEND ON 120 PERCENT DO SUSPEND_IMMEDIATE");
    fx.ok("DROP RESOURCE MONITOR burst");
    assert_eq!(
        fx.err("ALTER WAREHOUSE wh SET RESOURCE_MONITOR = missing"),
        ErrorCode::ObjectNotFound
    );
    // IF EXISTS only covers the warehouse; a missing referenced monitor still fails.
    assert_eq!(
        fx.err("ALTER WAREHOUSE IF EXISTS wh SET RESOURCE_MONITOR = missing"),
        ErrorCode::ObjectNotFound
    );
    fx.ok("CREATE RESOURCE MONITOR extra WITH CREDIT_QUOTA = 1 TRIGGERS ON 100 PERCENT DO NOTIFY");
    fx.ok("ALTER WAREHOUSE IF EXISTS missing SET RESOURCE_MONITOR = extra");
    fx.ok("ALTER WAREHOUSE IF EXISTS missing UNSET RESOURCE_MONITOR");
    fx.ok("DROP RESOURCE MONITOR extra");
}
