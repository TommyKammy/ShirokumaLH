//! 手書きパーサと振り分け（計画11）。段階0の文がパースでき、振り分け先が仕様書 §9 のとおりになる。

use shirokuma_contracts::capability::Route;
use shirokuma_contracts::command::*;
use shirokuma_core::error::ErrorCode;
use shirokuma_sql::{Statement, parse};

fn command(sql: &str) -> Command {
    let a = parse(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    match a.statement {
        Statement::Command(c) => c,
        Statement::Query(q) => panic!("{sql}: parsed as a query: {q}"),
    }
}

fn route(sql: &str) -> Route {
    parse(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}")).route
}

fn err(sql: &str) -> ErrorCode {
    parse(sql).expect_err(sql).code
}

fn name(parts: &[&str]) -> Name {
    Name(parts.iter().map(|s| s.to_string()).collect())
}

#[test]
fn table_retention() {
    for (clause, days) in [
        ("SET DATA_RETENTION_TIME_IN_DAYS = 0", Some(0)),
        ("UNSET DATA_RETENTION_TIME_IN_DAYS", None),
    ] {
        let sql = format!("ALTER TABLE db.s.t {clause}");
        assert_eq!(route(&sql), Route::Control);
        assert_eq!(
            command(&sql),
            Command::AlterRelation {
                object_type: ObjectType::Table,
                if_exists: false,
                name: name(&["DB", "S", "T"]),
                change: RelationChange::RetentionDays(days),
            }
        );
    }
    for clause in [
        "SET DATA_RETENTION_TIME_IN_DAYS 1",
        "SET DATA_RETENTION_TIME_IN_DAYS = 1.5",
        "UNSET DATA_RETENTION_TIME_IN_DAYS = 0",
    ] {
        assert_eq!(
            err(&format!("ALTER TABLE t {clause}")),
            ErrorCode::SyntaxError
        );
    }
    assert!(parse("ALTER VIEW v SET DATA_RETENTION_TIME_IN_DAYS = 1").is_err());
}

#[test]
fn stream_commands_and_max_extension() {
    assert_eq!(
        command("CREATE STREAM sales.raw.s ON TABLE sales.raw.t APPEND_ONLY = TRUE COMMENT = 'x'"),
        Command::CreateStream {
            mode: CreateMode::Create,
            name: name(&["SALES", "RAW", "S"]),
            source: name(&["SALES", "RAW", "T"]),
            append_only: true,
            comment: Some("x".into()),
        }
    );
    assert_eq!(
        command("CREATE OR REPLACE STREAM s ON TABLE t"),
        Command::CreateStream {
            mode: CreateMode::OrReplace,
            name: name(&["S"]),
            source: name(&["T"]),
            append_only: false,
            comment: None,
        }
    );
    assert_eq!(
        command("DROP STREAM IF EXISTS sales.raw.s"),
        Command::Drop {
            signature: None,
            object_type: ObjectType::Stream,
            if_exists: true,
            name: name(&["SALES", "RAW", "S"]),
        }
    );
    for (clause, days) in [
        ("SET MAX_DATA_EXTENSION_TIME_IN_DAYS = 0", Some(0)),
        ("UNSET MAX_DATA_EXTENSION_TIME_IN_DAYS", None),
    ] {
        let sql = format!("ALTER TABLE db.s.t {clause}");
        assert_eq!(route(&sql), Route::Control);
        assert_eq!(
            command(&sql),
            Command::AlterRelation {
                object_type: ObjectType::Table,
                if_exists: false,
                name: name(&["DB", "S", "T"]),
                change: RelationChange::MaxDataExtensionDays(days),
            }
        );
    }
    assert_eq!(
        parse("SELECT ID, METADATA$ACTION, METADATA$ISUPDATE, METADATA$ROW_ID FROM S")
            .unwrap()
            .route,
        Route::Warehouse
    );
    assert_eq!(
        parse("SELECT SYSTEM$STREAM_HAS_DATA('S')").unwrap().route,
        Route::Warehouse
    );
    assert_eq!(err("CREATE STREAM s t"), ErrorCode::SyntaxError);
    assert_eq!(
        err("CREATE STREAM s ON TABLE t APPEND_ONLY = 1"),
        ErrorCode::SyntaxError
    );
}

#[test]
fn use_statements() {
    assert_eq!(
        command("use role analyst"),
        Command::UseRole {
            name: "ANALYST".into()
        }
    );
    assert_eq!(
        command("USE WAREHOUSE \"my wh\";"),
        Command::UseWarehouse {
            name: "my wh".into()
        }
    );
    assert_eq!(
        command("USE DATABASE d"),
        Command::UseDatabase { name: "D".into() }
    );
    assert_eq!(command("USE d"), Command::UseDatabase { name: "D".into() });
    assert_eq!(
        command("USE SCHEMA s"),
        Command::UseSchema { name: name(&["S"]) }
    );
    assert_eq!(
        command("USE d.s"),
        Command::UseSchema {
            name: name(&["D", "S"])
        }
    );
    assert_eq!(
        command("USE SECONDARY ROLES ALL"),
        Command::UseSecondaryRoles {
            roles: SecondaryRoles::All
        }
    );
    assert_eq!(
        command("use secondary roles none"),
        Command::UseSecondaryRoles {
            roles: SecondaryRoles::None
        }
    );
    assert_eq!(
        command("USE SECONDARY ROLES analyst, \"Mixed\""),
        Command::UseSecondaryRoles {
            roles: SecondaryRoles::Roles(vec!["ANALYST".into(), "Mixed".into()])
        }
    );
    assert_eq!(err("USE SECONDARY ROLES"), ErrorCode::SyntaxError);
    for sql in [
        "USE ROLE r",
        "USE WAREHOUSE w",
        "USE DATABASE d",
        "USE SCHEMA s",
    ] {
        assert_eq!(route(sql), Route::Control, "{sql}");
    }
}

#[test]
fn create_statements() {
    assert_eq!(
        command("CREATE OR REPLACE ROLE analyst COMMENT = 'reads'"),
        Command::CreateRole {
            mode: CreateMode::OrReplace,
            name: "ANALYST".into(),
            comment: Some("reads".into()),
        }
    );
    assert_eq!(
        command(
            "CREATE WAREHOUSE IF NOT EXISTS wh WITH WAREHOUSE_SIZE = 'SMALL' AUTO_SUSPEND = 300 AUTO_RESUME = TRUE INITIALLY_SUSPENDED = TRUE"
        ),
        Command::CreateWarehouse {
            mode: CreateMode::IfNotExists,
            name: "WH".into(),
            options: WarehouseOptions {
                size: Some("SMALL".into()),
                auto_suspend: Some(Some(300)),
                auto_resume: Some(true),
                initially_suspended: Some(true),
                max_concurrency_level: None,
                comment: None,
            },
        }
    );
    assert_eq!(
        command("create warehouse w warehouse_size = xsmall auto_suspend = null"),
        Command::CreateWarehouse {
            mode: CreateMode::Create,
            name: "W".into(),
            options: WarehouseOptions {
                size: Some("XSMALL".into()),
                auto_suspend: Some(None),
                ..WarehouseOptions::default()
            },
        }
    );
    assert_eq!(
        command("CREATE DATABASE sales DATA_RETENTION_TIME_IN_DAYS = 3"),
        Command::CreateDatabase {
            mode: CreateMode::Create,
            name: "SALES".into(),
            data_retention_time_in_days: Some(3),
            comment: None,
        }
    );
    assert_eq!(
        command("CREATE SCHEMA sales.raw WITH MANAGED ACCESS"),
        Command::CreateSchema {
            mode: CreateMode::Create,
            name: name(&["SALES", "RAW"]),
            managed_access: true,
            data_retention_time_in_days: None,
            comment: None,
        }
    );
    assert_eq!(
        err("CREATE OR REPLACE ROLE IF NOT EXISTS r"),
        ErrorCode::SyntaxError
    );
    assert_eq!(
        err("CREATE DATABASE d CLONE e AT(OFFSET=>0)"),
        ErrorCode::FeatureNotSupported
    );
    assert_eq!(err("CREATE USER u"), ErrorCode::InvalidParameterValue);
    assert!(matches!(
        command("CREATE SEQUENCE s"),
        Command::Sequence { .. }
    ));
    assert_eq!(
        err("CREATE TRANSIENT TABLE t (a INT)"),
        ErrorCode::FeatureNotSupported
    );
}

#[test]
fn create_table() {
    let c = command(
        "CREATE TABLE IF NOT EXISTS db.s.\"Orders\" (\n  id NUMBER(38,0) NOT NULL PRIMARY KEY,\n  amount number(10, 2),\n  note varchar COMMENT 'free text',\n  ts TIMESTAMP_NTZ(9) NULL,\n  d double precision,\n  CONSTRAINT pk UNIQUE (id)\n) COMMENT = 'orders'",
    );
    let Command::CreateTable {
        mode,
        name: n,
        columns,
        keys,
        comment,
    } = c
    else {
        panic!("{c:?}")
    };
    assert_eq!(keys.len(), 2);
    assert_eq!(keys[1].name.as_deref(), Some("PK"));
    assert_eq!(mode, CreateMode::IfNotExists);
    assert_eq!(n, name(&["DB", "S", "Orders"]));
    assert_eq!(comment.as_deref(), Some("orders"));
    let got: Vec<_> = columns
        .iter()
        .map(|c| (c.name.as_str(), c.data_type.as_str(), c.nullable))
        .collect();
    assert_eq!(
        got,
        vec![
            ("ID", "NUMBER(38,0)", false),
            ("AMOUNT", "NUMBER(10,2)", true),
            ("NOTE", "VARCHAR", true),
            ("TS", "TIMESTAMP_NTZ(9)", true),
            ("D", "DOUBLE PRECISION", true),
        ]
    );
    assert_eq!(columns[2].comment.as_deref(), Some("free text"));
    let Command::CreateTable { columns, .. } =
        command("CREATE TABLE t (a INT DEFAULT 1 + 2 NOT NULL, b INT DEFAULT (3))")
    else {
        panic!()
    };
    assert_eq!(columns[0].default.as_deref(), Some("1 + 2"));
    assert!(!columns[0].nullable);
    assert_eq!(columns[1].default.as_deref(), Some("(3)"));
    assert_eq!(
        err("CREATE TABLE t (a INT DEFAULT )"),
        ErrorCode::SyntaxError
    );
    assert_eq!(
        err("CREATE TABLE t AS SELECT 1"),
        ErrorCode::FeatureNotSupported
    );
    assert_eq!(err("CREATE TABLE t ()"), ErrorCode::SyntaxError);
    assert_eq!(route("CREATE TABLE t (a INT)"), Route::Control);
}

#[test]
fn create_view_and_policies() {
    assert_eq!(
        command(
            "CREATE OR REPLACE SECURE VIEW v (a, b) COMMENT = 'x' AS SELECT id, amount FROM t WHERE id > 1;"
        ),
        Command::CreateView {
            mode: CreateMode::OrReplace,
            secure: true,
            name: name(&["V"]),
            columns: vec!["A".into(), "B".into()],
            column_comments: vec![None, None],
            query: "SELECT id, amount FROM t WHERE id > 1".into(),
            comment: Some("x".into()),
        }
    );
    // 本体のSELECTはsqlparserで確かめる。
    assert_eq!(
        err("CREATE VIEW v AS SELECT FROM WHERE"),
        ErrorCode::SyntaxError
    );
    assert_eq!(
        err("CREATE VIEW v AS DELETE FROM t"),
        ErrorCode::SyntaxError
    );
    assert_eq!(
        command(
            "CREATE MASKING POLICY mask_email AS (val STRING) RETURNS STRING ->\n  CASE WHEN CURRENT_ROLE() IN ('ADMIN') THEN val ELSE '***' END\n  COMMENT = 'hide'"
        ),
        Command::CreatePolicy {
            policy_type: PolicyType::Masking,
            mode: CreateMode::Create,
            name: name(&["MASK_EMAIL"]),
            args: vec![PolicyArg {
                name: "VAL".into(),
                data_type: "STRING".into()
            }],
            return_type: "STRING".into(),
            body: "CASE WHEN CURRENT_ROLE() IN ('ADMIN') THEN val ELSE '***' END".into(),
            comment: Some("hide".into()),
        }
    );
    let Command::CreatePolicy { body, args, .. } = command(
        "CREATE ROW ACCESS POLICY rap AS (r VARCHAR, n NUMBER) RETURNS BOOLEAN -> EXISTS (SELECT 1 FROM mapping m WHERE m.region = r)",
    ) else {
        panic!()
    };
    assert_eq!(args.len(), 2);
    assert_eq!(body, "EXISTS (SELECT 1 FROM mapping m WHERE m.region = r)");
    assert_eq!(
        err("CREATE ROW ACCESS POLICY p AS (r VARCHAR) RETURNS STRING -> TRUE"),
        ErrorCode::InvalidParameterValue
    );
    assert_eq!(
        err("CREATE MASKING POLICY p AS (v STRING) RETURNS STRING -> CASE WHEN"),
        ErrorCode::SyntaxError
    );
    assert_eq!(
        command("ALTER MASKING POLICY p SET BODY -> 'x'"),
        Command::AlterPolicyBody {
            policy_type: PolicyType::Masking,
            if_exists: false,
            name: name(&["P"]),
            body: "'x'".into(),
        }
    );
}

#[test]
fn step5_grants_policies_and_show_paging() {
    assert_eq!(
        command("REVOKE GRANT OPTION FOR SELECT ON ALL TABLES IN SCHEMA d.s FROM ROLE r CASCADE"),
        Command::Revoke {
            grant_option_for: true,
            privileges: Privileges::List(vec!["SELECT".into()]),
            on: GrantOn::All {
                object_type: ObjectType::Table,
                container: Container::Schema(name(&["D", "S"])),
            },
            from: "R".into(),
            cascade: true,
        }
    );
    assert_eq!(
        command("SHOW FUTURE GRANTS TO ROLE r"),
        Command::ShowGrants {
            target: ShowGrants::FutureToRole("R".into()),
        }
    );
    assert_eq!(
        err("SHOW FUTURE GRANTS TO DATABASE ROLE r"),
        ErrorCode::FeatureNotSupported
    );
    assert_eq!(
        command("ALTER ROW ACCESS POLICY IF EXISTS d.s.p RENAME TO q"),
        Command::Rename {
            object_type: ObjectType::RowAccessPolicy,
            if_exists: true,
            name: name(&["D", "S", "P"]),
            new_name: name(&["D", "S", "Q"]),
        }
    );
    assert_eq!(
        command("ALTER MASKING POLICY p SET COMMENT = 'c'"),
        Command::AlterPolicyComment {
            policy_type: PolicyType::Masking,
            if_exists: false,
            name: name(&["P"]),
            comment: Some("c".into()),
        }
    );
    assert_eq!(
        command("ALTER MASKING POLICY IF EXISTS p UNSET COMMENT"),
        Command::AlterPolicyComment {
            policy_type: PolicyType::Masking,
            if_exists: true,
            name: name(&["P"]),
            comment: None,
        }
    );
    assert_eq!(
        err("ALTER MASKING POLICY p SET TAG t = 'x'"),
        ErrorCode::FeatureNotSupported
    );
    assert_eq!(
        err("ALTER MASKING POLICY p SET OWNER = r"),
        ErrorCode::SyntaxError
    );
    assert_eq!(
        command("SHOW POLICY REFERENCES FOR POLICY d.s.p"),
        Command::ShowPolicyReferences {
            policy: name(&["D", "S", "P"]),
        }
    );
    assert_eq!(
        err("SHOW POLICY REFERENCES FOR TABLE t"),
        ErrorCode::SyntaxError
    );
    assert_eq!(
        command("SHOW USERS LIKE 'a%' STARTS WITH 'A' LIMIT 10 FROM 'AB'"),
        Command::Show {
            history: false,
            kind: ShowKind::Users,
            like: Some("a%".into()),
            scope: ShowIn::Current,
            page: ShowPage {
                terse: false,
                starts_with: Some("A".into()),
                limit: Some(10),
                from: Some("AB".into()),
            },
        }
    );
    assert_eq!(err("SHOW TABLES LIMIT 0"), ErrorCode::InvalidParameterValue);
    assert_eq!(
        err("SHOW TABLES LIMIT 5 STARTS WITH 'A'"),
        ErrorCode::SyntaxError
    );
}

#[test]
fn alter_table_policies() {
    assert_eq!(
        command(
            "ALTER TABLE t MODIFY COLUMN email SET MASKING POLICY mask_email USING (email, region)"
        ),
        Command::AlterColumnMasking {
            table: name(&["T"]),
            column: "EMAIL".into(),
            policy: Some(name(&["MASK_EMAIL"])),
            using: vec!["EMAIL".into(), "REGION".into()],
            force: false,
        }
    );
    assert_eq!(
        command("ALTER TABLE t ALTER COLUMN email UNSET MASKING POLICY"),
        Command::AlterColumnMasking {
            table: name(&["T"]),
            column: "EMAIL".into(),
            policy: None,
            using: vec![],
            force: false,
        }
    );
    assert_eq!(
        command("ALTER VIEW v ADD ROW ACCESS POLICY rap ON (region)"),
        Command::AlterRowAccess {
            action: AddOrDrop::Add,
            object_type: ObjectType::View,
            target: name(&["V"]),
            policy: name(&["RAP"]),
            columns: vec!["REGION".into()],
        }
    );
    assert_eq!(
        command("ALTER TABLE t DROP ROW ACCESS POLICY rap"),
        Command::AlterRowAccess {
            action: AddOrDrop::Drop,
            object_type: ObjectType::Table,
            target: name(&["T"]),
            policy: name(&["RAP"]),
            columns: vec![],
        }
    );
}

#[test]
fn session_and_parameter_statements() {
    assert_eq!(
        command(
            "ALTER SESSION SET timezone = 'Asia/Tokyo', ROWS_PER_RESULTSET = 10 QUOTED_IDENTIFIERS_IGNORE_CASE = TRUE"
        ),
        Command::AlterSession {
            change: ParamChange::Set(vec![
                ("TIMEZONE".into(), ParamLiteral::Str("Asia/Tokyo".into())),
                ("ROWS_PER_RESULTSET".into(), ParamLiteral::Int(10)),
                (
                    "QUOTED_IDENTIFIERS_IGNORE_CASE".into(),
                    ParamLiteral::Bool(true)
                ),
            ])
        }
    );
    assert_eq!(
        command("ALTER SESSION SET ROWS_PER_RESULTSET = -1"),
        Command::AlterSession {
            change: ParamChange::Set(vec![("ROWS_PER_RESULTSET".into(), ParamLiteral::Int(-1))])
        }
    );
    assert_eq!(
        command("ALTER SESSION UNSET TIMEZONE, query_tag;"),
        Command::AlterSession {
            change: ParamChange::Unset(vec!["TIMEZONE".into(), "QUERY_TAG".into()])
        }
    );
    assert_eq!(
        command("ALTER ACCOUNT SET TIMEZONE = 'UTC'"),
        Command::AlterAccount {
            change: ParamChange::Set(vec![("TIMEZONE".into(), ParamLiteral::Str("UTC".into()))])
        }
    );
    assert_eq!(
        command(
            "ALTER USER IF EXISTS bob SET DEFAULT_ROLE = analyst DEFAULT_WAREHOUSE = wh, DEFAULT_NAMESPACE = sales.raw DEFAULT_SECONDARY_ROLES = () TIMEZONE = 'UTC'"
        ),
        Command::AlterUser {
            if_exists: true,
            name: "BOB".into(),
            change: UserChange::Set(vec![
                UserSetting::DefaultRole("ANALYST".into()),
                UserSetting::DefaultWarehouse("WH".into()),
                UserSetting::DefaultNamespace(name(&["SALES", "RAW"])),
                UserSetting::DefaultSecondaryRoles(false),
                UserSetting::Param("TIMEZONE".into(), ParamLiteral::Str("UTC".into())),
            ])
        }
    );
    assert_eq!(
        command("ALTER USER bob SET DEFAULT_SECONDARY_ROLES = ('ALL')"),
        Command::AlterUser {
            if_exists: false,
            name: "BOB".into(),
            change: UserChange::Set(vec![UserSetting::DefaultSecondaryRoles(true)])
        }
    );
    assert_eq!(
        command("ALTER USER bob UNSET DEFAULT_ROLE, TIMEZONE"),
        Command::AlterUser {
            if_exists: false,
            name: "BOB".into(),
            change: UserChange::Unset(vec!["DEFAULT_ROLE".into(), "TIMEZONE".into()])
        }
    );
    assert_eq!(
        command("SHOW PARAMETERS"),
        Command::ShowParameters {
            like: None,
            scope: ParamScope::Session
        }
    );
    assert_eq!(
        command("SHOW PARAMETERS LIKE 'TIME%' IN USER"),
        Command::ShowParameters {
            like: Some("TIME%".into()),
            scope: ParamScope::User(None)
        }
    );
    assert_eq!(
        command("SHOW PARAMETERS IN TABLE sales.raw.orders"),
        Command::ShowParameters {
            like: None,
            scope: ParamScope::Table(name(&["SALES", "RAW", "ORDERS"]))
        }
    );
    for sql in [
        "ALTER SESSION SET TIMEZONE = 'UTC'",
        "ALTER ACCOUNT UNSET TIMEZONE",
        "ALTER USER bob SET TIMEZONE = 'UTC'",
        "SHOW PARAMETERS IN ACCOUNT",
        "USE SECONDARY ROLES NONE",
    ] {
        assert_eq!(route(sql), Route::Control, "{sql}");
    }
    // 外部IDの付け替え（1A-01）。ISSUER と SUBJECT は順を問わず、どちらも必須で、空にできない。
    assert_eq!(
        command("ALTER USER bob SET EXTERNAL_ID = (SUBJECT = 's', ISSUER = 'https://i')"),
        Command::AlterUser {
            if_exists: false,
            name: "BOB".into(),
            change: UserChange::Set(vec![UserSetting::ExternalId {
                issuer: "https://i".into(),
                subject: "s".into(),
            }]),
        }
    );
    for sql in [
        "ALTER USER bob SET EXTERNAL_ID = (ISSUER = 'https://i')",
        "ALTER USER bob SET EXTERNAL_ID = (ISSUER = '', SUBJECT = 's')",
        "ALTER USER bob UNSET EXTERNAL_ID",
    ] {
        assert_eq!(err(sql), ErrorCode::InvalidParameterValue, "{sql}");
    }
    for sql in [
        "ALTER USER bob SET EXTERNAL_ID = 'x'",
        "ALTER USER bob SET EXTERNAL_ID = (ISSUER = 'a', ISSUER = 'b', SUBJECT = 's')",
        "ALTER USER bob SET EXTERNAL_ID = (TENANT = 'a')",
    ] {
        assert_eq!(err(sql), ErrorCode::SyntaxError, "{sql}");
    }
    // 無効化（1A-01）と DROP USER は受け付ける。
    for sql in [
        "ALTER USER bob SET DISABLED = TRUE",
        "DROP USER bob",
        "DROP USER IF EXISTS bob",
    ] {
        assert_eq!(route(sql), Route::Control, "{sql}");
    }
    for sql in [
        "ALTER SESSION SET TIMEZONE 'UTC'",
        "ALTER SESSION TIMEZONE = 'UTC'",
        "ALTER SESSION SET",
        "ALTER USER bob SET DEFAULT_SECONDARY_ROLES = ALL",
        "SHOW PARAMETERS IN VIEW v",
    ] {
        assert_eq!(err(sql), ErrorCode::SyntaxError, "{sql}");
    }
    assert_eq!(
        err("ALTER USER bob SET DEFAULT_SECONDARY_ROLES = ('analyst')"),
        ErrorCode::InvalidParameterValue
    );
}

#[test]
fn grants() {
    assert_eq!(
        command("GRANT ROLE analyst TO ROLE sysadmin"),
        Command::GrantRole {
            role: "ANALYST".into(),
            to: Grantee::Role("SYSADMIN".into()),
        }
    );
    assert_eq!(
        command("REVOKE ROLE analyst FROM USER alice"),
        Command::RevokeRole {
            role: "ANALYST".into(),
            from: Grantee::User("ALICE".into()),
        }
    );
    assert_eq!(
        command("GRANT usage, create  schema ON DATABASE d TO ROLE r WITH GRANT OPTION"),
        Command::Grant {
            privileges: Privileges::List(vec!["USAGE".into(), "CREATE SCHEMA".into()]),
            on: GrantOn::Object {
                signature: None,
                object_type: ObjectType::Database,
                name: name(&["D"]),
            },
            to: "R".into(),
            with_grant_option: true,
        }
    );
    assert_eq!(
        command("GRANT SELECT ON FUTURE TABLES IN SCHEMA d.s TO ROLE r"),
        Command::Grant {
            privileges: Privileges::List(vec!["SELECT".into()]),
            on: GrantOn::Future {
                object_type: ObjectType::Table,
                container: Container::Schema(name(&["D", "S"])),
            },
            to: "R".into(),
            with_grant_option: false,
        }
    );
    assert_eq!(
        command("GRANT ALL PRIVILEGES ON ACCOUNT TO r"),
        Command::Grant {
            privileges: Privileges::All,
            on: GrantOn::Account,
            to: "R".into(),
            with_grant_option: false,
        }
    );
    assert_eq!(
        command("GRANT APPLY MASKING POLICY ON ACCOUNT TO ROLE r"),
        Command::Grant {
            privileges: Privileges::List(vec!["APPLY MASKING POLICY".into()]),
            on: GrantOn::Account,
            to: "R".into(),
            with_grant_option: false,
        }
    );
    assert_eq!(
        command("REVOKE GRANT OPTION FOR SELECT ON TABLE t FROM ROLE r CASCADE"),
        Command::Revoke {
            grant_option_for: true,
            privileges: Privileges::List(vec!["SELECT".into()]),
            on: GrantOn::Object {
                signature: None,
                object_type: ObjectType::Table,
                name: name(&["T"]),
            },
            from: "R".into(),
            cascade: true,
        }
    );
    assert_eq!(
        command("GRANT OWNERSHIP ON TABLE t TO ROLE r COPY CURRENT GRANTS"),
        Command::GrantOwnership {
            on: GrantOn::Object {
                signature: None,
                object_type: ObjectType::Table,
                name: name(&["T"]),
            },
            to: "R".into(),
            current_grants: Some(CurrentGrants::Copy),
        }
    );
    assert_eq!(
        command("SHOW GRANTS ON MASKING POLICY p"),
        Command::ShowGrants {
            target: ShowGrants::On(GrantOn::Object {
                signature: None,
                object_type: ObjectType::MaskingPolicy,
                name: name(&["P"]),
            }),
        }
    );
    assert_eq!(
        command("SHOW GRANTS TO ROLE r"),
        Command::ShowGrants {
            target: ShowGrants::ToRole("R".into()),
        }
    );
    assert_eq!(
        command("show grants"),
        Command::ShowGrants {
            target: ShowGrants::Current,
        }
    );
    assert_eq!(
        err("GRANT SELECT ON TABLE t TO SHARE s"),
        ErrorCode::FeatureNotSupported
    );
    assert_eq!(
        err("GRANT DATABASE ROLE d.r TO ROLE x"),
        ErrorCode::FeatureNotSupported
    );
    assert_eq!(err("GRANT SELECT ON TABLE t"), ErrorCode::SyntaxError);
    for sql in [
        "GRANT ROLE a TO ROLE b",
        "GRANT SELECT ON TABLE t TO ROLE r",
        "SHOW GRANTS",
    ] {
        assert_eq!(route(sql), Route::Control, "{sql}");
    }
}

#[test]
fn show_describe_drop() {
    assert_eq!(
        command("SHOW TABLES LIKE 'ord%' IN SCHEMA d.s"),
        Command::Show {
            history: false,
            kind: ShowKind::Tables,
            like: Some("ord%".into()),
            scope: ShowIn::Schema(name(&["D", "S"])),
            page: ShowPage::default(),
        }
    );
    assert_eq!(
        command("SHOW SCHEMAS IN DATABASE"),
        Command::Show {
            history: false,
            kind: ShowKind::Schemas,
            like: None,
            scope: ShowIn::Database(Name(vec![])),
            page: ShowPage::default(),
        }
    );
    assert_eq!(
        command("SHOW COLUMNS IN TABLE t"),
        Command::Show {
            history: false,
            kind: ShowKind::Columns,
            like: None,
            scope: ShowIn::Table(name(&["T"])),
            page: ShowPage::default(),
        }
    );
    assert_eq!(
        command("SHOW ROW ACCESS POLICIES"),
        Command::Show {
            history: false,
            kind: ShowKind::RowAccessPolicies,
            like: None,
            scope: ShowIn::Current,
            page: ShowPage::default(),
        }
    );
    assert_eq!(
        command("DESC TABLE t"),
        Command::Describe {
            signature: None,
            object_type: ObjectType::Table,
            name: name(&["T"]),
        }
    );
    assert_eq!(
        command("DESCRIBE WAREHOUSE w"),
        Command::Describe {
            signature: None,
            object_type: ObjectType::Warehouse,
            name: name(&["W"]),
        }
    );
    assert_eq!(
        command("DROP ROLE IF EXISTS r"),
        Command::Drop {
            signature: None,
            object_type: ObjectType::Role,
            if_exists: true,
            name: name(&["R"]),
        }
    );
    assert_eq!(err("SHOW USERS IN ACCOUNT"), ErrorCode::SyntaxError);
    assert!(matches!(
        command("SHOW TABLES HISTORY"),
        Command::Show { history: true, .. }
    ));
    assert!(matches!(command("UNDROP TABLE t"), Command::Undrop { .. }));
    assert!(matches!(
        command("CREATE TABLE t CLONE src BEFORE(OFFSET => -60*2) COPY GRANTS"),
        Command::Clone {
            copy_grants: true,
            selector: Some(_),
            ..
        }
    ));
    assert!(matches!(
        command("ALTER DATABASE d SWAP WITH e"),
        Command::Swap { .. }
    ));
    assert_eq!(route("SHOW WAREHOUSES"), Route::Control);
    assert_eq!(route("DESCRIBE TABLE t"), Route::Control);
}

#[test]
fn transactions_and_truncate() {
    assert_eq!(command("BEGIN"), Command::Begin);
    assert_eq!(command("START TRANSACTION"), Command::Begin);
    assert_eq!(command("commit work"), Command::Commit);
    assert_eq!(command("ROLLBACK"), Command::Rollback);
    assert_eq!(
        command("TRUNCATE TABLE IF EXISTS t"),
        Command::Truncate {
            if_exists: true,
            name: name(&["T"]),
        }
    );
    assert_eq!(route("TRUNCATE t"), Route::Warehouse);
    assert_eq!(route("COMMIT"), Route::Control);
}

#[test]
fn queries_go_to_the_warehouse() {
    for sql in [
        "SELECT 1",
        "with x as (select 1 a) select * from x",
        "INSERT INTO t (a) VALUES (1)",
        "UPDATE t SET a = 1 WHERE b = 2",
        "MERGE INTO t USING s ON t.a = s.a WHEN MATCHED THEN DELETE",
        "INSERT OVERWRITE INTO t SELECT 1",
        "DELETE FROM t WHERE a = 1",
        "(SELECT 1)",
        "EXPLAIN SELECT 1",
    ] {
        let a = parse(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        assert_eq!(a.route, Route::Warehouse, "{sql}");
        assert!(matches!(a.statement, Statement::Query(_)), "{sql}");
    }
    // 分類のない文は拒否する。
    assert_eq!(err("SET x = 1"), ErrorCode::FeatureNotSupported);
    assert_eq!(err("CALL proc()"), ErrorCode::FeatureNotSupported);
}

#[test]
fn one_statement_per_request() {
    assert_eq!(err("SELECT 1; SELECT 2"), ErrorCode::SyntaxError);
    assert_eq!(err("USE ROLE a; USE ROLE b"), ErrorCode::SyntaxError);
    assert_eq!(err(""), ErrorCode::SyntaxError);
    assert_eq!(err("-- only a comment"), ErrorCode::SyntaxError);
    assert_eq!(err("SELEC 1"), ErrorCode::SyntaxError);
    assert_eq!(err("USE ROLE 'x'"), ErrorCode::SyntaxError);
    // 識別子に使えない文字（英数字でないUnicodeの文字）は止まらずに拒否する。
    assert_eq!(err("USE ROLE \u{1F600}"), ErrorCode::SyntaxError);
    assert_eq!(err("SELECT \u{1F600}"), ErrorCode::SyntaxError);
    // 引用符なしの識別子はASCIIだけ（仕様書 §3.4）。引用符付きなら使える。
    assert_eq!(err("USE ROLE ロール"), ErrorCode::SyntaxError);
    assert_eq!(
        command("USE ROLE \"ロール\""),
        Command::UseRole {
            name: "ロール".into()
        }
    );
}

#[test]
fn show_operations() {
    assert_eq!(
        command("SHOW OPERATIONS"),
        Command::ShowOperations {
            like: None,
            id: None
        }
    );
    assert_eq!(
        command("show operations like 'GRANT%' id = '0190c3a2-0000-7000-8000-000000000001'"),
        Command::ShowOperations {
            like: Some("GRANT%".into()),
            id: Some("0190c3a2-0000-7000-8000-000000000001".into()),
        }
    );
    assert_eq!(route("SHOW OPERATIONS"), Route::Control);
    for sql in [
        "SHOW OPERATIONS ID 'x'",
        "SHOW OPERATIONS LIKE x",
        "SHOW OPERATIONS ID = 'x' LIKE 'y'",
    ] {
        assert_eq!(err(sql), ErrorCode::SyntaxError, "{sql}");
    }
}

#[test]
fn registration_statements() {
    assert_eq!(command("SHOW REGISTRATIONS"), Command::ShowRegistrations);
    assert_eq!(
        command(
            "CREATE USER kobayashi LOGIN_NAME = 'kobayashi' DEFAULT_ROLE = analyst, \
             DEFAULT_SECONDARY_ROLES = () TIMEZONE = 'Asia/Tokyo' COMMENT = 'new' \
             FROM REGISTRATION '0123456789abcdef0123456789abcdef'"
        ),
        Command::CreateUserFromRegistration {
            name: "KOBAYASHI".into(),
            settings: vec![
                UserSetting::LoginName("kobayashi".into()),
                UserSetting::DefaultRole("ANALYST".into()),
                UserSetting::DefaultSecondaryRoles(false),
                UserSetting::Param("TIMEZONE".into(), ParamLiteral::Str("Asia/Tokyo".into())),
                UserSetting::Comment("new".into()),
            ],
            registration: "0123456789abcdef0123456789abcdef".into(),
        }
    );
    assert_eq!(
        command("CREATE USER u FROM REGISTRATION 'r'"),
        Command::CreateUserFromRegistration {
            name: "U".into(),
            settings: vec![],
            registration: "r".into(),
        }
    );
    for sql in ["SHOW REGISTRATIONS", "CREATE USER u FROM REGISTRATION 'r'"] {
        assert_eq!(route(sql), Route::Control, "{sql}");
    }
    assert_eq!(
        err("CREATE USER u PASSWORD = 'x' FROM REGISTRATION 'r'"),
        ErrorCode::FeatureNotSupported
    );
    for sql in [
        "CREATE USER u",
        "CREATE USER u LOGIN_NAME = 'x'",
        "CREATE USER u EXTERNAL_ID = (ISSUER = 'i' SUBJECT = 's') FROM REGISTRATION 'r'",
    ] {
        assert_eq!(err(sql), ErrorCode::InvalidParameterValue, "{sql}");
    }
    for sql in [
        "CREATE OR REPLACE USER u FROM REGISTRATION 'r'",
        "CREATE USER IF NOT EXISTS u FROM REGISTRATION 'r'",
        "CREATE USER u EXTERNAL_ID = 'x' FROM REGISTRATION 'r'",
    ] {
        assert_eq!(err(sql), ErrorCode::SyntaxError, "{sql}");
    }
    for sql in [
        "CREATE USER u FROM REGISTRATION",
        "CREATE USER u FROM REGISTRATION 'r' extra",
    ] {
        assert_eq!(err(sql), ErrorCode::SyntaxError, "{sql}");
    }
}

#[test]
fn user_and_role_statements() {
    // 外部IDを直接与える作成（1A-02の1）。`,` は省ける。
    assert_eq!(
        command(
            "CREATE OR REPLACE USER kato EXTERNAL_ID = (ISSUER = 'https://i' SUBJECT = 's') \
             DISPLAY_NAME = 'Kato' EMAIL = 'kato@example.com' DEFAULT_ROLE = analyst"
        ),
        Command::CreateUser {
            mode: CreateMode::OrReplace,
            name: "KATO".into(),
            settings: vec![
                UserSetting::ExternalId {
                    issuer: "https://i".into(),
                    subject: "s".into(),
                },
                UserSetting::DisplayName("Kato".into()),
                UserSetting::Email("kato@example.com".into()),
                UserSetting::DefaultRole("ANALYST".into()),
            ],
        }
    );
    assert!(matches!(
        command("CREATE USER IF NOT EXISTS kato EXTERNAL_ID = (SUBJECT = 's', ISSUER = 'i')"),
        Command::CreateUser {
            mode: CreateMode::IfNotExists,
            ..
        }
    ));
    // ALTER USER の識別の属性と改名。
    assert_eq!(
        command(
            "ALTER USER bob SET LOGIN_NAME = 'b' DISPLAY_NAME = 'Bob', EMAIL = 'b@example.com' COMMENT = 'x'"
        ),
        Command::AlterUser {
            if_exists: false,
            name: "BOB".into(),
            change: UserChange::Set(vec![
                UserSetting::LoginName("b".into()),
                UserSetting::DisplayName("Bob".into()),
                UserSetting::Email("b@example.com".into()),
                UserSetting::Comment("x".into()),
            ]),
        }
    );
    assert_eq!(
        command("ALTER USER bob UNSET LOGIN_NAME, DISPLAY_NAME, EMAIL, COMMENT, DISABLED"),
        Command::AlterUser {
            if_exists: false,
            name: "BOB".into(),
            change: UserChange::Unset(vec![
                "LOGIN_NAME".into(),
                "DISPLAY_NAME".into(),
                "EMAIL".into(),
                "COMMENT".into(),
                "DISABLED".into(),
            ]),
        }
    );
    for (sql, object_type, if_exists) in [
        ("ALTER USER bob RENAME TO carol", ObjectType::User, false),
        (
            "ALTER ROLE IF EXISTS bob RENAME TO carol",
            ObjectType::Role,
            true,
        ),
    ] {
        assert_eq!(
            command(sql),
            Command::Rename {
                object_type,
                if_exists,
                name: name(&["BOB"]),
                new_name: name(&["CAROL"]),
            },
            "{sql}"
        );
    }
    assert_eq!(
        err("ALTER ROLE r SET COMMENT = 'x'"),
        ErrorCode::SyntaxError
    );
    assert_eq!(err("ALTER USER bob RENAME TO a.b"), ErrorCode::SyntaxError);
    // SHOW USERS・SHOW ROLES・DESCRIBE USER。
    for (sql, kind) in [
        ("SHOW USERS LIKE 'k%'", ShowKind::Users),
        ("SHOW ROLES LIKE 'k%'", ShowKind::Roles),
    ] {
        assert_eq!(
            command(sql),
            Command::Show {
                history: false,
                kind,
                like: Some("k%".into()),
                scope: ShowIn::Current,
                page: ShowPage::default(),
            },
            "{sql}"
        );
    }
    assert_eq!(
        command("SHOW TASKS IN ACCOUNT"),
        Command::Show {
            history: false,
            kind: ShowKind::Tasks,
            like: None,
            scope: ShowIn::Account,
            page: ShowPage::default(),
        }
    );
    assert_eq!(
        command("SHOW PIPES IN ACCOUNT"),
        Command::Show {
            history: false,
            kind: ShowKind::Pipes,
            like: None,
            scope: ShowIn::Account,
            page: ShowPage::default(),
        }
    );
    assert_eq!(
        command("DESCRIBE USER bob"),
        Command::Describe {
            signature: None,
            object_type: ObjectType::User,
            name: name(&["BOB"]),
        }
    );
    for sql in [
        "CREATE USER u EXTERNAL_ID = (ISSUER = 'i' SUBJECT = 's')",
        "ALTER USER u RENAME TO v",
        "ALTER ROLE r RENAME TO s",
        "SHOW USERS",
        "SHOW ROLES",
        "DESCRIBE USER u",
    ] {
        assert_eq!(route(sql), Route::Control, "{sql}");
    }
}

#[test]
fn alter_warehouse_statements() {
    assert_eq!(
        command(
            "ALTER WAREHOUSE IF EXISTS wh SET WAREHOUSE_SIZE = SMALL AUTO_SUSPEND = 120, \
             STATEMENT_TIMEOUT_IN_SECONDS = 30 COMMENT = 'c' MAX_CONCURRENCY_LEVEL = 4"
        ),
        Command::AlterWarehouse {
            if_exists: true,
            name: "WH".into(),
            change: WarehouseChange::Set {
                options: WarehouseOptions {
                    size: Some("SMALL".into()),
                    auto_suspend: Some(Some(120)),
                    max_concurrency_level: Some(4),
                    comment: Some("c".into()),
                    ..WarehouseOptions::default()
                },
                params: vec![("STATEMENT_TIMEOUT_IN_SECONDS".into(), ParamLiteral::Int(30))],
            },
        }
    );
    assert_eq!(
        command("ALTER WAREHOUSE wh UNSET AUTO_SUSPEND, COMMENT, STATEMENT_TIMEOUT_IN_SECONDS"),
        Command::AlterWarehouse {
            if_exists: false,
            name: "WH".into(),
            change: WarehouseChange::Unset(vec![
                "AUTO_SUSPEND".into(),
                "COMMENT".into(),
                "STATEMENT_TIMEOUT_IN_SECONDS".into(),
            ]),
        }
    );
    assert_eq!(
        command("ALTER WAREHOUSE wh RENAME TO wh2"),
        Command::Rename {
            object_type: ObjectType::Warehouse,
            if_exists: false,
            name: name(&["WH"]),
            new_name: name(&["WH2"]),
        }
    );
    // 起動・停止（計画1A-03のステップ1）。中断はステップ2で入れる。
    for (sql, change) in [
        ("ALTER WAREHOUSE wh SUSPEND", WarehouseChange::Suspend),
        (
            "ALTER WAREHOUSE wh RESUME",
            WarehouseChange::Resume {
                if_suspended: false,
            },
        ),
        (
            "ALTER WAREHOUSE IF EXISTS wh RESUME IF SUSPENDED",
            WarehouseChange::Resume { if_suspended: true },
        ),
        (
            "ALTER WAREHOUSE wh ABORT ALL QUERIES",
            WarehouseChange::AbortAllQueries,
        ),
    ] {
        let Command::AlterWarehouse { change: got, .. } = command(sql) else {
            panic!("{sql}")
        };
        assert_eq!(got, change, "{sql}");
        assert_eq!(route(sql), Route::Control, "{sql}");
    }
    for sql in [
        "ALTER WAREHOUSE wh ABORT ALL",
        "ALTER WAREHOUSE wh ABORT ALL QUERIES NOW",
        "ALTER WAREHOUSE wh SET",
        "ALTER WAREHOUSE wh SUSPEND NOW",
        "ALTER WAREHOUSE wh RESUME IF",
        "ALTER WAREHOUSE wh",
    ] {
        assert_eq!(err(sql), ErrorCode::SyntaxError, "{sql}");
    }
    assert_eq!(
        route("ALTER WAREHOUSE wh SET AUTO_RESUME = FALSE"),
        Route::Control
    );
}

#[test]
fn alter_database_and_schema_statements() {
    assert_eq!(
        command("ALTER DATABASE IF EXISTS sales SET DATA_RETENTION_TIME_IN_DAYS = 3 COMMENT = 'c'"),
        Command::AlterContainer {
            object_type: ObjectType::Database,
            if_exists: true,
            name: name(&["SALES"]),
            change: ContainerChange::Set {
                comment: Some("c".into()),
                params: vec![("DATA_RETENTION_TIME_IN_DAYS".into(), ParamLiteral::Int(3))],
            },
        }
    );
    assert_eq!(
        command("ALTER SCHEMA sales.raw UNSET COMMENT, DATA_RETENTION_TIME_IN_DAYS"),
        Command::AlterContainer {
            object_type: ObjectType::Schema,
            if_exists: false,
            name: name(&["SALES", "RAW"]),
            change: ContainerChange::Unset(vec![
                "COMMENT".into(),
                "DATA_RETENTION_TIME_IN_DAYS".into(),
            ]),
        }
    );
    for (sql, on) in [
        ("ALTER SCHEMA raw ENABLE MANAGED ACCESS", true),
        ("ALTER SCHEMA raw DISABLE MANAGED ACCESS", false),
    ] {
        assert_eq!(
            command(sql),
            Command::AlterContainer {
                object_type: ObjectType::Schema,
                if_exists: false,
                name: name(&["RAW"]),
                change: ContainerChange::ManagedAccess(on),
            },
            "{sql}"
        );
    }
    assert_eq!(
        command("ALTER DATABASE sales RENAME TO sales2"),
        Command::Rename {
            object_type: ObjectType::Database,
            if_exists: false,
            name: name(&["SALES"]),
            new_name: name(&["SALES2"]),
        }
    );
    assert_eq!(
        command("ALTER SCHEMA IF EXISTS sales.raw RENAME TO sales.landing"),
        Command::Rename {
            object_type: ObjectType::Schema,
            if_exists: true,
            name: name(&["SALES", "RAW"]),
            new_name: name(&["SALES", "LANDING"]),
        }
    );
    assert_eq!(
        command("ALTER SCHEMA sales.raw RENAME TO landing"),
        Command::Rename {
            object_type: ObjectType::Schema,
            if_exists: false,
            name: name(&["SALES", "RAW"]),
            new_name: name(&["SALES", "LANDING"]),
        }
    );
    for sql in [
        "ALTER DATABASE sales SET",
        "ALTER DATABASE sales",
        "ALTER DATABASE sales ENABLE MANAGED ACCESS",
        "ALTER DATABASE sales.x SET COMMENT = 'c'",
        "ALTER SCHEMA raw ENABLE MANAGED",
        "ALTER SCHEMA raw ENABLE MANAGED ACCESS NOW",
    ] {
        assert_eq!(err(sql), ErrorCode::SyntaxError, "{sql}");
    }
    assert_eq!(
        route("ALTER SCHEMA raw ENABLE MANAGED ACCESS"),
        Route::Control
    );
}

#[test]
fn alter_table_and_view_catalog_statements() {
    assert_eq!(
        command("ALTER TABLE IF EXISTS sales.raw.orders RENAME TO orders2"),
        Command::Rename {
            object_type: ObjectType::Table,
            if_exists: true,
            name: name(&["SALES", "RAW", "ORDERS"]),
            new_name: name(&["SALES", "RAW", "ORDERS2"]),
        }
    );
    // 新しい名前のスキーマは使い、データベースだけを元の名前から補う。
    assert_eq!(
        command("ALTER TABLE sales.raw.orders RENAME TO mart.orders"),
        Command::Rename {
            object_type: ObjectType::Table,
            if_exists: false,
            name: name(&["SALES", "RAW", "ORDERS"]),
            new_name: name(&["SALES", "MART", "ORDERS"]),
        }
    );
    assert_eq!(
        command("ALTER VIEW v RENAME TO w"),
        Command::Rename {
            object_type: ObjectType::View,
            if_exists: false,
            name: name(&["V"]),
            new_name: name(&["W"]),
        }
    );
    for (sql, change) in [
        (
            "ALTER VIEW IF EXISTS v SET SECURE",
            RelationChange::Secure(true),
        ),
        (
            "ALTER VIEW IF EXISTS v UNSET SECURE",
            RelationChange::Secure(false),
        ),
        (
            "ALTER VIEW IF EXISTS v SET COMMENT = 'c'",
            RelationChange::Comment(Some("c".into())),
        ),
        (
            "ALTER VIEW IF EXISTS v UNSET COMMENT",
            RelationChange::Comment(None),
        ),
    ] {
        assert_eq!(
            command(sql),
            Command::AlterRelation {
                object_type: ObjectType::View,
                if_exists: true,
                name: name(&["V"]),
                change,
            },
            "{sql}"
        );
    }
    for (sql, comment) in [
        (
            "ALTER TABLE t ALTER COLUMN c COMMENT 'x'",
            Some("x".to_string()),
        ),
        ("ALTER TABLE t MODIFY c UNSET COMMENT", None),
    ] {
        assert_eq!(
            command(sql),
            Command::AlterRelation {
                object_type: ObjectType::Table,
                if_exists: false,
                name: name(&["T"]),
                change: RelationChange::ColumnComment {
                    column: "C".into(),
                    comment,
                },
            },
            "{sql}"
        );
    }
    assert_eq!(
        command("CREATE OR REPLACE TABLE t2 LIKE sales.raw.orders"),
        Command::CreateTableLike {
            mode: CreateMode::OrReplace,
            name: name(&["T2"]),
            source: name(&["SALES", "RAW", "ORDERS"]),
        }
    );
    assert_eq!(
        command("CREATE VIEW v (a COMMENT 'first', b) AS SELECT 1, 2"),
        Command::CreateView {
            mode: CreateMode::Create,
            secure: false,
            name: name(&["V"]),
            columns: vec!["A".into(), "B".into()],
            column_comments: vec![Some("first".into()), None],
            query: "SELECT 1, 2".into(),
            comment: None,
        }
    );
    for sql in [
        "CREATE TABLE t2 LIKE t COPY GRANTS",
        "ALTER VIEW v SET CHANGE_TRACKING = TRUE",
    ] {
        assert_eq!(err(sql), ErrorCode::FeatureNotSupported, "{sql}");
    }
    for sql in [
        "ALTER TABLE IF EXISTS t SET SECURE",
        "ALTER TABLE IF EXISTS t ALTER COLUMN c COMMENT 'x'",
        "ALTER VIEW v RENAME TO",
        "CREATE TABLE t2 LIKE",
    ] {
        assert_eq!(err(sql), ErrorCode::SyntaxError, "{sql}");
    }
}

#[test]
fn alter_table_column_structure_statements() {
    let col = |name: &str, data_type: &str, nullable: bool, comment: Option<&str>| ColumnDef {
        name: name.into(),
        data_type: data_type.into(),
        nullable,
        default: None,
        comment: comment.map(Into::into),
        masking: None,
    };
    for (sql, change) in [
        (
            "ALTER TABLE t ADD COLUMN IF NOT EXISTS note VARCHAR(10) COMMENT 'n'",
            ColumnAlteration::Add {
                keys: Vec::new(),
                if_not_exists: true,
                column: col("NOTE", "VARCHAR(10)", true, Some("n")),
            },
        ),
        (
            "ALTER TABLE t ADD c NUMBER NOT NULL",
            ColumnAlteration::Add {
                keys: Vec::new(),
                if_not_exists: false,
                column: col("C", "NUMBER", false, None),
            },
        ),
        (
            "ALTER TABLE t DROP COLUMN IF EXISTS a, b",
            ColumnAlteration::Drop {
                if_exists: true,
                columns: vec!["A".into(), "B".into()],
            },
        ),
        (
            "ALTER TABLE t DROP a",
            ColumnAlteration::Drop {
                if_exists: false,
                columns: vec!["A".into()],
            },
        ),
        (
            "ALTER TABLE t RENAME COLUMN a TO b",
            ColumnAlteration::Rename {
                from: "A".into(),
                to: "B".into(),
            },
        ),
        (
            "ALTER TABLE t ALTER COLUMN a SET DATA TYPE NUMBER(20,2)",
            ColumnAlteration::SetType {
                column: "A".into(),
                data_type: "NUMBER(20,2)".into(),
            },
        ),
        (
            "ALTER TABLE t MODIFY a TYPE VARCHAR(50)",
            ColumnAlteration::SetType {
                column: "A".into(),
                data_type: "VARCHAR(50)".into(),
            },
        ),
        (
            "ALTER TABLE t ALTER COLUMN a SET NOT NULL",
            ColumnAlteration::SetNotNull("A".into()),
        ),
        (
            "ALTER TABLE t ALTER a DROP NOT NULL",
            ColumnAlteration::DropNotNull("A".into()),
        ),
    ] {
        assert_eq!(
            command(sql),
            Command::AlterColumns {
                table: name(&["T"]),
                change,
            },
            "{sql}"
        );
    }
    // 行アクセスポリシーの ADD・DROP は従来どおり。
    assert!(matches!(
        command("ALTER TABLE t DROP ROW ACCESS POLICY rap"),
        Command::AlterRowAccess { .. }
    ));
    for sql in [
        "ALTER TABLE t ADD COLUMN",
        "ALTER TABLE t DROP COLUMN",
        "ALTER TABLE t RENAME COLUMN a",
        "ALTER TABLE t ALTER COLUMN a SET DATA TYPE",
    ] {
        assert_eq!(err(sql), ErrorCode::SyntaxError, "{sql}");
    }
}

#[test]
fn create_table_column_masking() {
    let Command::CreateTable { columns, .. } = command(
        "CREATE TABLE t (email VARCHAR WITH MASKING POLICY m USING (email, region) NOT NULL, \
         region VARCHAR MASKING POLICY db.s.m2, n NUMBER DEFAULT 1 WITH MASKING POLICY m3)",
    ) else {
        panic!("not CREATE TABLE")
    };
    assert_eq!(
        columns[0].masking,
        Some(ColumnMasking {
            policy: name(&["M"]),
            using: vec!["EMAIL".into(), "REGION".into()],
        })
    );
    assert!(!columns[0].nullable);
    assert_eq!(
        columns[1].masking,
        Some(ColumnMasking {
            policy: name(&["DB", "S", "M2"]),
            using: vec![],
        })
    );
    assert_eq!(columns[2].default.as_deref(), Some("1"));
    assert_eq!(
        columns[2].masking.as_ref().map(|m| m.policy.clone()),
        Some(name(&["M3"]))
    );
    assert_eq!(
        err("CREATE TABLE t (a VARCHAR WITH MASKING POLICY)"),
        ErrorCode::SyntaxError
    );
}

#[test]
fn durable_delete_requires_a_single_target() {
    for sql in [
        "DELETE FROM t",
        "DELETE FROM t WHERE id IN (SELECT id FROM u)",
    ] {
        assert!(parse(sql).unwrap().is_simple_delete());
    }
    for sql in [
        "DELETE FROM t USING u WHERE t.id = u.id",
        "DELETE FROM t RETURNING id",
        "UPDATE t SET id = 1",
    ] {
        assert!(!parse(sql).unwrap().is_simple_delete());
    }
}

#[test]
fn durable_update_is_single_target_only() {
    assert!(
        parse("UPDATE t SET a = b, b = a WHERE id IN (SELECT id FROM u)")
            .unwrap()
            .is_simple_update()
    );
    for sql in [
        "UPDATE t SET a = u.b FROM u WHERE t.id = u.id",
        "UPDATE t SET a = 1 RETURNING a",
        "DELETE FROM t",
    ] {
        assert!(!parse(sql).unwrap().is_simple_update());
    }
}

#[test]
fn ctas_uses_the_dedicated_warehouse_parser() {
    use shirokuma_sql::parser::parse_ctas;
    for (prefix, mode) in [
        ("CREATE TABLE", CreateMode::Create),
        ("CREATE OR REPLACE TABLE", CreateMode::OrReplace),
        ("CREATE TABLE IF NOT EXISTS", CreateMode::IfNotExists),
    ] {
        let sql = format!("{prefix} d.s.t AS SELECT id FROM src");
        let (actual, target, query) = parse_ctas(&sql).unwrap();
        assert_eq!(actual, mode);
        assert_eq!(target, name(&["D", "S", "T"]));
        assert_eq!(query, "SELECT id FROM src");
    }
    for invalid in [
        "CREATE OR REPLACE TABLE IF NOT EXISTS t AS SELECT 1",
        "CREATE TABLE t AS DELETE FROM src",
        "CREATE TABLE t AS SELECT 1; SELECT 2",
    ] {
        assert!(parse_ctas(invalid).is_err(), "{invalid}");
    }
}

#[test]
fn stage_files_are_control_statements_with_explicit_capabilities() {
    use shirokuma_contracts::capability::Capabilities;
    for sql in [
        "LIST @stage",
        "LS @db.sc.st/2026/01 PATTERN='.*csv'",
        "GET @s/file.csv file:///tmp/out/",
    ] {
        let cmd = command(sql);
        assert_eq!(cmd.route(), Route::Control);
        assert_eq!(cmd.capabilities(), Capabilities::READ);
    }
    for sql in [
        "PUT file:///tmp/data.csv @s/dir AUTO_COMPRESS=FALSE OVERWRITE=TRUE",
        "RM @s/sub/",
        "REMOVE @s",
    ] {
        assert_eq!(command(sql).capabilities(), Capabilities::WRITE);
    }
    assert!(
        matches!(command("GET @\"Db\".s.st/dir/'a b.csv' 'file:///my files/'"),Command::StageFiles{name: n,path,local:Some(dest),..}
        if n==name(&["Db","S","ST"]) && path=="dir/a b.csv" && dest=="/my files/")
    );
}

#[test]
fn stage_paths_cannot_escape_or_silently_shorten_a_prefix() {
    for sql in [
        "RM @s//path",
        "REMOVE @s/a//b",
        "RM @s/a--more",
        "RM @s/*x*/",
        "RM @s/..",
        "RM @s/a/../b",
        "RM @s/%2e%2e",
        "PUT file:///tmp/ @s",
        "GET @s file:///tmp/",
        "PUT file:///tmp/a @s AUTO_COMPRESS=TRUE",
        "CREATE STAGE x URL='s3://bucket/path'",
        "CREATE STAGE x CREDENTIALS=(AWS_KEY_ID='id' AWS_SECRET_KEY='secret')",
        "CREATE FILE FORMAT f TYPE=XML",
        "ALTER FILE FORMAT f SET UNKNOWN=TRUE",
    ] {
        assert!(parse(sql).is_err(), "{sql}");
    }
    assert!(
        !parse("CREATE STAGE ext CREDENTIALS=(AWS_KEY_ID=HIDDEN)")
            .unwrap_err()
            .message
            .contains("HIDDEN")
    );
}

#[test]
fn copy_into_parses_paths_and_requires_write() {
    use shirokuma_contracts::capability::Capabilities;
    let cmd = command(
        "COPY INTO t FROM @db.s.st/dir FILES=('a.csv','b.csv') FILE_FORMAT=(FORMAT_NAME='db.s.f') ON_ERROR='continue' FORCE=true",
    );
    assert_eq!(cmd.route(), Route::Warehouse);
    assert_eq!(cmd.capabilities(), Capabilities::WRITE);
    let Command::CopyInto { spec } = cmd else {
        panic!()
    };
    assert_eq!(spec.stage, name(&["DB", "S", "ST"]));
    assert_eq!(spec.format, Some(name(&["DB", "S", "F"])));
    assert_eq!(spec.path, "dir");
    assert_eq!(spec.files, ["a.csv", "b.csv"]);
    assert_eq!(spec.on_error, "CONTINUE");
    assert_eq!(spec.match_by, "NONE");
    assert!(spec.force);
    for sql in [
        "COPY INTO t FROM @s FILES=('a','a')",
        "COPY INTO t FROM @s FILES=('../x')",
        "COPY INTO t FROM @s FILES=('a') PATTERN='.*'",
        "COPY INTO t FROM @s ON_ERROR=IGNORE",
        "COPY INTO t FROM @s FORCE=FALSE FORCE=TRUE",
        "COPY INTO t (x) FROM @s MATCH_BY_COLUMN_NAME=CASE_SENSITIVE",
    ] {
        assert_eq!(err(sql), ErrorCode::SyntaxError, "{sql}");
    }
    assert_eq!(
        command("COPY INTO @s FROM t").capabilities(),
        shirokuma_contracts::capability::Capabilities::READ
            .union(shirokuma_contracts::capability::Capabilities::WRITE)
    );
    assert!(matches!(
        command("COPY INTO @s FROM t"),
        Command::CopyExport { .. }
    ));
}

#[test]
fn task_commands_and_validation() {
    assert!(matches!(
        command(
            "CREATE TASK sync WAREHOUSE = wh AS MERGE INTO dst t USING changes s ON t.id=s.id WHEN MATCHED THEN DELETE"
        ),
        Command::CreateTask { .. }
    ));
    assert!(shirokuma_sql::parse("CREATE TASK sync WAREHOUSE = wh AS DELETE FROM dst USING changes WHERE dst.id=changes.id").is_err());
    assert_eq!(
        command(
            "CREATE TASK collect WAREHOUSE = wh SCHEDULE = '5 MINUTES' WHEN SYSTEM$STREAM_HAS_DATA('changes') AS INSERT INTO dst SELECT id FROM changes"
        ),
        Command::CreateTask {
            mode: CreateMode::Create,
            name: name(&["COLLECT"]),
            warehouse: name(&["WH"]),
            schedule_minutes: Some(5),
            after: None,
            when_stream: Some(name(&["CHANGES"])),
            body: "INSERT INTO dst SELECT id FROM changes".into(),
            comment: None,
        }
    );
    assert_eq!(
        command("CREATE TASK child WAREHOUSE = wh AFTER parent AS INSERT INTO counts VALUES (1)"),
        Command::CreateTask {
            mode: CreateMode::Create,
            name: name(&["CHILD"]),
            warehouse: name(&["WH"]),
            schedule_minutes: None,
            after: Some(name(&["PARENT"])),
            when_stream: None,
            body: "INSERT INTO counts VALUES (1)".into(),
            comment: None,
        }
    );
    assert_eq!(
        command("ALTER TASK IF EXISTS sales.raw.t RESUME"),
        Command::AlterTask {
            if_exists: true,
            name: name(&["SALES", "RAW", "T"]),
            action: TaskAction::Resume,
        }
    );
    assert_eq!(
        command("ALTER TASK t SUSPEND"),
        Command::AlterTask {
            if_exists: false,
            name: name(&["T"]),
            action: TaskAction::Suspend,
        }
    );
    assert_eq!(
        command("EXECUTE TASK sales.raw.t"),
        Command::ExecuteTask {
            name: name(&["SALES", "RAW", "T"]),
        }
    );
    assert_eq!(
        command("DROP TASK IF EXISTS sales.raw.t"),
        Command::Drop {
            signature: None,
            object_type: ObjectType::Task,
            if_exists: true,
            name: name(&["SALES", "RAW", "T"]),
        }
    );
    for sql in [
        "EXECUTE TASK t",
        "ALTER TASK t RESUME",
        "DROP TASK t",
        "CREATE TASK t WAREHOUSE = w AS INSERT INTO d SELECT 1",
    ] {
        assert_eq!(route(sql), Route::Control, "{sql}");
    }
    for (sql, expected) in [
        (
            "CREATE TASK t WAREHOUSE = w SCHEDULE = '0 MINUTES' AS INSERT INTO d VALUES (1)",
            ErrorCode::InvalidParameterValue,
        ),
        (
            "CREATE TASK t WAREHOUSE = w SCHEDULE = '60 SECONDS' AS INSERT INTO d VALUES (1)",
            ErrorCode::InvalidParameterValue,
        ),
        (
            "CREATE TASK t WAREHOUSE = w SCHEDULE = '* * * * *' AS INSERT INTO d VALUES (1)",
            ErrorCode::InvalidParameterValue,
        ),
        (
            "CREATE TASK t WAREHOUSE = w SCHEDULE = '1 MINUTES' AFTER p AS INSERT INTO d VALUES (1)",
            ErrorCode::InvalidParameterValue,
        ),
        (
            "CREATE TASK t AFTER p AS INSERT INTO d VALUES (1)",
            ErrorCode::SyntaxError,
        ),
        (
            "CREATE TASK t WAREHOUSE = w WHEN TRUE AS INSERT INTO d VALUES (1)",
            ErrorCode::FeatureNotSupported,
        ),
        (
            "CREATE TASK t WAREHOUSE = w AS SELECT 1",
            ErrorCode::FeatureNotSupported,
        ),
        (
            "CREATE TASK t WAREHOUSE = w AS DELETE FROM d",
            ErrorCode::FeatureNotSupported,
        ),
        (
            "CREATE TASK t WAREHOUSE = w AS INSERT INTO d VALUES (1); INSERT INTO d VALUES (2)",
            ErrorCode::SyntaxError,
        ),
        ("ALTER TASK t SET WAREHOUSE = w", ErrorCode::SyntaxError),
        ("EXECUTE TASK", ErrorCode::SyntaxError),
    ] {
        assert_eq!(err(sql), expected, "{sql}");
    }
}

#[test]
fn type_aliases_parse_and_keep_declared_names() {
    let Command::CreateTable { columns, .. } = command(
        "CREATE TABLE t (a DEC, b CHAR VARYING(4), c CHARACTER VARYING, d DATETIME, e TIMESTAMP, f DOUBLE PRECISION)",
    ) else {
        panic!("expected CREATE TABLE")
    };
    assert_eq!(
        columns
            .iter()
            .map(|c| (c.name.as_str(), c.data_type.as_str()))
            .collect::<Vec<_>>(),
        vec![
            ("A", "DEC"),
            ("B", "CHAR VARYING(4)"),
            ("C", "CHARACTER VARYING"),
            ("D", "DATETIME"),
            ("E", "TIMESTAMP"),
            ("F", "DOUBLE PRECISION"),
        ]
    );
}

#[test]
fn joined_changes_only_lower_cross_table_equality() {
    for sql in [
        "UPDATE t SET a=u.b FROM u WHERE t.id=u.id",
        "DELETE FROM t x USING u y WHERE y.id=x.id",
    ] {
        assert!(parse(sql).unwrap().is_merge());
    }
    for sql in [
        "UPDATE t SET a=u.b FROM u WHERE t.id=t.id",
        "DELETE FROM t USING u WHERE t.id>u.id",
        "DELETE FROM t USING u",
    ] {
        assert!(!parse(sql).is_ok_and(|p| p.is_merge()));
    }
}

#[test]
fn closed_insert_transaction() {
    let s = "BEGIN TRANSACTION; INSERT INTO t VALUES (1,'x;y'); INSERT INTO t VALUES (2,'z'); ";
    let Statement::Query(stmt) = parse(&format!("{s}COMMIT;")).unwrap().statement else {
        panic!()
    };
    assert_eq!(
        stmt.to_string(),
        "INSERT INTO t VALUES (1, 'x;y'), (2, 'z')"
    );
    assert_eq!(command(&format!("{s}ROLLBACK")), Command::Rollback);
    for modifier in ["IGNORE", "OVERWRITE"] {
        assert!(
            parse(&format!(
                "BEGIN; INSERT {modifier} INTO t VALUES (1); COMMIT"
            ))
            .is_err()
        );
    }
    for tail in [
        "",
        "DELETE FROM t; COMMIT",
        "INSERT INTO t SELECT 1; COMMIT",
        "INSERT INTO u VALUES(2); COMMIT",
        "COMMIT; SELECT 1",
        "INSERT INTO t VALUES (1+1); COMMIT",
    ] {
        assert!(parse(&format!("{s}{tail}")).is_err(), "{tail}");
    }
}
