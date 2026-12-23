//! WAP の SQL 文法・認可・束縛（仕様書 §9.13.4）。
use shirokuma_contracts::capability::{Capabilities, Route};
use shirokuma_contracts::command::Name;
use shirokuma_contracts::result::{ResultSet, Value};
use shirokuma_core::catalog::{BootstrapConfig, Catalog, FirstAdmin, SystemRoles};
use shirokuma_core::error::{ErrorCode, Result};
use shirokuma_core::id::{ExternalId, IdAllocator, ObjectId, OperationId, Timestamp};
use shirokuma_core::ident::Ident;
use shirokuma_core::kind::ObjectKind;
use shirokuma_core::session::Session;
use shirokuma_core::wap::branch_name;
use shirokuma_sql::classify::{NameScope, NoDefinitions};
use shirokuma_sql::control::{Control, Outcome};
use shirokuma_sql::wap::{authorize_table, bind_insert, check_supported_table};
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
        fx.all("USE SECONDARY ROLES NONE");
        fx
    }

    fn try_run(&mut self, sql: &str) -> Result<ResultSet> {
        let a = parse(sql)?;
        let Statement::Command(cmd) = &a.statement else {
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
            Outcome::CreateTable(p) => c.publish_table(&p, Some(0)),
            other => panic!("unexpected control outcome for {sql}: {other:?}"),
        }
    }

    fn all(&mut self, sql: &str) {
        for part in sql.split(';') {
            let part = part.trim();
            if !part.is_empty() {
                self.try_run(part)
                    .unwrap_or_else(|e| panic!("{part}: {e:?}"));
            }
        }
    }

    fn rows(&mut self, sql: &str) -> ResultSet {
        self.try_run(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
    }

    fn setup(&mut self) {
        self.all(
            "USE ROLE ACCOUNTADMIN;
             CREATE WAREHOUSE WH;
             USE WAREHOUSE WH;
             CREATE DATABASE DB;
             CREATE SCHEMA DB.S;
             USE SCHEMA DB.S;
             CREATE TABLE T (ID BIGINT, V VARCHAR)",
        );
    }

    fn table_id(&self, name: &str) -> ObjectId {
        let p = self.cat.principal(&self.session);
        self.cat
            .resolve(
                &p,
                ObjectKind::Table,
                self.session.name_context(),
                &shirokuma_sql::names::object_name(&Name(vec![name.into()])).unwrap(),
            )
            .unwrap()
    }
}

fn state(rows: &ResultSet) -> Vec<(String, String)> {
    rows.rows
        .iter()
        .map(|r| match (&r[0], &r[1]) {
            (Value::Text(a), Value::Text(b)) => (a.clone(), b.clone()),
            other => panic!("unexpected WAP row: {other:?}"),
        })
        .collect()
}

#[test]
fn wap_statements_parse_with_expected_fields_and_capabilities() {
    let a = parse("WRITE WAP batch1 AS INSERT INTO DB.S.T VALUES (3, 'new')").unwrap();
    let Statement::Command(cmd) = &a.statement else {
        panic!("expected command");
    };
    assert_eq!(a.route, Route::Control);
    match cmd {
        shirokuma_contracts::command::Command::WapWrite { name, table, sql } => {
            assert_eq!(name, "BATCH1");
            assert_eq!(table.0, ["DB", "S", "T"]);
            assert_eq!(sql, "INSERT INTO DB.S.T VALUES (3, 'new')");
        }
        other => panic!("unexpected: {other:?}"),
    }
    assert_eq!(
        a.capabilities(
            &NoDefinitions,
            &NameScope {
                database: Some("DB".into()),
                schema: Some("S".into()),
            }
        )
        .unwrap(),
        Capabilities::WRITE
    );

    let quoted = parse(r#"WRITE WAP "batch1" AS INSERT INTO "Mixed"."T" VALUES (1, 'x')"#).unwrap();
    let Statement::Command(cmd) = &quoted.statement else {
        panic!("expected command");
    };
    match cmd {
        shirokuma_contracts::command::Command::WapWrite { name, table, .. } => {
            assert_eq!(name, "batch1");
            assert_eq!(table.0, ["Mixed", "T"]);
        }
        other => panic!("unexpected: {other:?}"),
    }

    for (sql, expected) in [
        (
            "SHOW WAPS ON DB.S.T",
            shirokuma_contracts::command::Command::ShowWaps {
                table: Name(vec!["DB".into(), "S".into(), "T".into()]),
            },
        ),
        (
            "AUDIT WAP batch1 ON T EXPECT ROWS = 3",
            shirokuma_contracts::command::Command::WapAudit {
                name: "BATCH1".into(),
                table: Name(vec!["T".into()]),
                expected_rows: 3,
            },
        ),
        (
            "PUBLISH WAP batch1 ON T",
            shirokuma_contracts::command::Command::WapPublish {
                name: "BATCH1".into(),
                table: Name(vec!["T".into()]),
            },
        ),
        (
            "DISCARD WAP batch2 ON T",
            shirokuma_contracts::command::Command::WapDiscard {
                name: "BATCH2".into(),
                table: Name(vec!["T".into()]),
            },
        ),
    ] {
        let a = parse(sql).unwrap();
        let Statement::Command(cmd) = &a.statement else {
            panic!("expected command");
        };
        assert_eq!(cmd, &expected, "{sql}");
        assert_eq!(
            a.capabilities(
                &NoDefinitions,
                &NameScope {
                    database: Some("DB".into()),
                    schema: Some("S".into()),
                }
            )
            .unwrap(),
            match &expected {
                shirokuma_contracts::command::Command::ShowWaps { .. } => Capabilities::READ,
                shirokuma_contracts::command::Command::WapAudit { .. } => {
                    Capabilities::READ.union(Capabilities::WRITE)
                }
                _ => Capabilities::WRITE,
            },
            "{sql}"
        );
    }
}

#[test]
fn wap_invalid_statements_are_rejected() {
    let parse_err = |sql: &str| {
        parse(sql)
            .err()
            .unwrap_or_else(|| panic!("{sql} parsed"))
            .code
    };
    for sql in [
        "WRITE WAP b AS SELECT 1",
        "WRITE WAP b AS UPDATE T SET ID = 1",
        "WRITE WAP b AS INSERT INTO T SELECT ID, V FROM T",
        "WRITE WAP b AS INSERT OVERWRITE T VALUES (1, 'x')",
        "WRITE WAP b AS INSERT INTO T VALUES (1, 'x'",
        "WRITE WAP b INSERT INTO T VALUES (1, 'x')",
        "AUDIT WAP b ON T EXPECT ROWS = -1",
        "AUDIT WAP b ON T EXPECT ROWS = 1.5",
        "AUDIT WAP b ON T EXPECT ROWS = nope",
        "PUBLISH WAP b T",
        "DISCARD WAP b T",
        "SHOW WAPS T",
        "SHOW WAPS ON T EXTRA",
        "WRITE WAP b AS INSERT INTO T VALUES (1, 'x'); SELECT 1",
    ] {
        let code = parse_err(sql);
        assert!(
            matches!(
                code,
                ErrorCode::SyntaxError | ErrorCode::InvalidParameterValue
            ),
            "{sql}: {code:?}"
        );
    }
    assert_eq!(
        parse_err("AUDIT WAP b ON T EXPECT ROWS = -1"),
        ErrorCode::InvalidParameterValue
    );
}

#[test]
fn wap_authorization_checks_ownership_parent_usage_and_warehouse() {
    let mut fx = Fx::new();
    fx.setup();
    fx.all(
        "CREATE ROLE R_OWNER;
         CREATE ROLE R_OTHER;
         GRANT USAGE ON WAREHOUSE WH TO ROLE R_OWNER;
         GRANT USAGE ON DATABASE DB TO ROLE R_OWNER;
         GRANT USAGE ON SCHEMA DB.S TO ROLE R_OWNER;
         GRANT OWNERSHIP ON TABLE T TO ROLE R_OWNER;
         GRANT USAGE ON WAREHOUSE WH TO ROLE R_OTHER;
         GRANT USAGE ON DATABASE DB TO ROLE R_OTHER;
         GRANT USAGE ON SCHEMA DB.S TO ROLE R_OTHER;
         GRANT ROLE R_OWNER TO USER ADMIN;
         GRANT ROLE R_OTHER TO USER ADMIN",
    );
    let name = Name(vec!["T".into()]);
    fx.all("USE ROLE R_OWNER");
    let (id, principal) = authorize_table(&fx.cat, &fx.session, &name).unwrap();
    assert_eq!(id, fx.table_id("T"));
    assert_eq!(
        principal,
        fx.cat.principal(&fx.session),
        "authorization uses the current role principal"
    );
    let req = bind_insert(
        &fx.cat,
        &fx.session,
        OperationId(77),
        "INSERT INTO T VALUES (1, 'x')",
    )
    .unwrap();
    assert_eq!(req.bindings.len(), 1);
    assert_eq!(
        req.bindings[0].table,
        shirokuma_sql::control::physical_table(id)
    );
    assert_eq!(
        req.bindings[0].namespace,
        shirokuma_sql::control::physical_namespace(fx.cat.table_database(id).unwrap())
    );
    assert!(req.operation_id.is_some());

    // Another role cannot see or own the table without a grant on it.
    fx.all("USE ROLE R_OTHER");
    assert_eq!(
        authorize_table(&fx.cat, &fx.session, &name)
            .unwrap_err()
            .code,
        ErrorCode::ObjectNotFound
    );
    assert_eq!(
        fx.try_run("SHOW WAPS ON T").unwrap_err().code,
        ErrorCode::ObjectNotFound
    );
    // With SELECT the table is visible, but WAP still requires OWNERSHIP.
    fx.all(
        "USE ROLE ACCOUNTADMIN;
         GRANT SELECT ON TABLE T TO ROLE R_OTHER;
         USE ROLE R_OTHER",
    );
    assert_eq!(
        authorize_table(&fx.cat, &fx.session, &name)
            .unwrap_err()
            .code,
        ErrorCode::InsufficientPrivileges
    );
    assert_eq!(
        fx.try_run("SHOW WAPS ON T").unwrap_err().code,
        ErrorCode::InsufficientPrivileges
    );
    // Losing parent schema USAGE hides the table even from its owner.
    fx.all(
        "USE ROLE ACCOUNTADMIN;
         REVOKE USAGE ON SCHEMA DB.S FROM ROLE R_OWNER;
         USE ROLE R_OWNER",
    );
    assert_eq!(
        authorize_table(&fx.cat, &fx.session, &name)
            .unwrap_err()
            .code,
        ErrorCode::ObjectNotFound
    );
    assert_eq!(
        fx.try_run("SHOW WAPS ON T").unwrap_err().code,
        ErrorCode::ObjectNotFound
    );
    fx.all(
        "USE ROLE ACCOUNTADMIN;
         GRANT USAGE ON SCHEMA DB.S TO ROLE R_OWNER;
         REVOKE USAGE ON WAREHOUSE WH FROM ROLE R_OWNER;
         USE ROLE R_OWNER",
    );
    assert_eq!(
        authorize_table(&fx.cat, &fx.session, &name)
            .unwrap_err()
            .code,
        ErrorCode::NoCurrentWarehouse
    );
    // SHOW WAPS は Warehouse を使わないため、USAGE がなくても候補を照会できる。
    assert!(fx.try_run("SHOW WAPS ON T").unwrap().rows.is_empty());

    // Non-VALUES INSERT is not accepted as WAP WRITE.
    fx.all(
        "USE ROLE ACCOUNTADMIN;
         GRANT USAGE ON WAREHOUSE WH TO ROLE R_OWNER;
         USE ROLE R_OWNER",
    );
    for sql in [
        "INSERT INTO T SELECT ID, V FROM T",
        "INSERT OVERWRITE T VALUES (1, 'x')",
        "UPDATE T SET ID = 1",
        "SELECT 1",
    ] {
        assert_eq!(
            bind_insert(&fx.cat, &fx.session, OperationId(78), sql)
                .unwrap_err()
                .code,
            ErrorCode::FeatureNotSupported,
            "{sql}"
        );
    }
}

#[test]
fn wap_policy_tables_are_rejected_but_show_waps_remains_available() {
    let mut fx = Fx::new();
    fx.setup();
    fx.all(
        "CREATE TABLE RAP_T (ID BIGINT, V VARCHAR);
         CREATE TABLE MASK_T (ID BIGINT, V VARCHAR);
         CREATE ROW ACCESS POLICY RAP AS (arg BIGINT) RETURNS BOOLEAN -> arg > 0;
         CREATE MASKING POLICY MP AS (val VARCHAR) RETURNS VARCHAR -> '***';
         ALTER TABLE RAP_T ADD ROW ACCESS POLICY RAP ON (ID);
         ALTER TABLE MASK_T MODIFY COLUMN V SET MASKING POLICY MP",
    );
    let rap = fx.table_id("RAP_T");
    let mask = fx.table_id("MASK_T");
    assert!(fx.cat.table_has_access_policies(rap));
    assert!(fx.cat.table_has_access_policies(mask));
    assert_eq!(
        check_supported_table(&fx.cat, rap).unwrap_err().code,
        ErrorCode::FeatureNotSupported
    );
    assert_eq!(
        check_supported_table(&fx.cat, mask).unwrap_err().code,
        ErrorCode::FeatureNotSupported
    );
    let name = Name(vec!["RAP_T".into()]);
    authorize_table(&fx.cat, &fx.session, &name).unwrap();
    // SHOW WAPS is still allowed on the owned table, at least while no candidate exists.
    let rows = fx.rows("SHOW WAPS ON RAP_T");
    assert_eq!(rows.columns.len(), 2);
    assert!(rows.rows.is_empty());
}

#[test]
fn wap_show_lists_candidates_for_the_table() {
    let mut fx = Fx::new();
    fx.setup();
    let id = fx.table_id("T");
    let op = OperationId(500);
    fx.cat.reserve_wap(id, "BATCH1", op).unwrap();
    fx.cat
        .commit_wap_write(
            id,
            "BATCH1",
            op,
            "uuid-1",
            0,
            None,
            &branch_name(op),
            55,
            &["ID".into(), "V".into()],
        )
        .unwrap();
    let rows = fx.rows("SHOW WAPS ON T");
    assert_eq!(
        rows.columns
            .iter()
            .map(|c| c.name.as_str())
            .collect::<Vec<_>>(),
        ["name", "state"]
    );
    assert_eq!(state(&rows), [("BATCH1".into(), "WRITTEN".into())]);

    assert!(fx.cat.wap_audit(id, "BATCH1", 2, 2).unwrap());
    assert_eq!(
        state(&fx.rows("SHOW WAPS ON DB.S.T")),
        [("BATCH1".into(), "AUDITED".into())]
    );
    fx.cat.wap_discarded(id, "BATCH1").unwrap();
    assert_eq!(
        state(&fx.rows("SHOW WAPS ON T")),
        [("BATCH1".into(), "DISCARDED".into())]
    );
}
