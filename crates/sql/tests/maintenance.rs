//! Manual table maintenance (2-09): parser, access, and warehouse binding.

use std::cell::Cell;

use shirokuma_contracts::capability::{Capabilities, Route};
use shirokuma_contracts::command::{Command, Name};
use shirokuma_contracts::scope::WarehouseRequest;
use shirokuma_core::catalog::{BootstrapConfig, Catalog, FirstAdmin, SystemRoles};
use shirokuma_core::error::{Error, ErrorCode, Result};
use shirokuma_core::id::{ExternalId, IdAllocator, ObjectId, OperationId, Timestamp};
use shirokuma_core::ident::{Ident, ObjectName};
use shirokuma_core::kind::ObjectKind;
use shirokuma_core::session::Session;
use shirokuma_sql::bind::{Bound, bind, bind_guarded};
use shirokuma_sql::control::{Control, Outcome, PendingColumns, PhysicalColumnChange};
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
        fx.rows("USE SECONDARY ROLES NONE");
        fx
    }

    fn try_run(&mut self, sql: &str) -> Result<Bound> {
        let a = parse(sql)?;
        match a.route {
            Route::Control => {
                let Statement::Command(cmd) = &a.statement else {
                    panic!("control route without a command")
                };
                self.ops += 1;
                let mut c = Control {
                    catalog: &mut self.cat,
                    session: &mut self.session,
                    now: Timestamp(1_800_000_100 * Timestamp::MICROS_PER_SECOND),
                    ids: &mut self.ids,
                };
                match c.execute(cmd, OperationId(self.ops))? {
                    Outcome::Done(rows) => Ok(Bound::Done(rows)),
                    Outcome::CreateTable(p) => {
                        let rows = c.publish_table(&p, Some(0))?;
                        Ok(Bound::Done(rows))
                    }
                    Outcome::CreateStream(p) => {
                        let rows =
                            c.publish_stream(&p, "00000000-0000-0000-0000-000000000042", Some(42))?;
                        Ok(Bound::Done(rows))
                    }
                    Outcome::AlterColumns(p) => {
                        let (schema, added) = fake_commit(c.catalog, &p);
                        Ok(Bound::Done(c.publish_columns(&p, schema, added)?))
                    }
                    Outcome::ExecuteTask { rows, .. } => Ok(Bound::Done(rows)),
                }
            }
            Route::Warehouse => bind(&self.cat, &self.session, &a.statement, None),
        }
    }

    fn rows(&mut self, sql: &str) {
        match self.try_run(sql) {
            Ok(Bound::Done(_)) => {}
            Ok(Bound::Request(r)) => panic!("{sql}: routed to the warehouse: {r:?}"),
            Err(e) => panic!("{sql}: {e:?}"),
        }
    }

    fn all(&mut self, script: &str) {
        for sql in script.split(';').map(str::trim).filter(|s| !s.is_empty()) {
            self.rows(sql);
        }
    }

    fn request(&mut self, sql: &str) -> WarehouseRequest {
        match self.try_run(sql) {
            Ok(Bound::Request(r)) => r,
            other => panic!("{sql}: expected a warehouse request: {other:?}"),
        }
    }

    fn err(&mut self, sql: &str) -> ErrorCode {
        match self.try_run(sql) {
            Err(e) => e.code,
            other => panic!("{sql}: expected an error: {other:?}"),
        }
    }

    fn setup(&mut self) {
        self.all(
            "USE ROLE ACCOUNTADMIN;
             CREATE WAREHOUSE wh WITH WAREHOUSE_SIZE = XSMALL;
             USE WAREHOUSE wh;
             CREATE DATABASE sales;
             CREATE SCHEMA sales.raw;
             CREATE TABLE orders (id NUMBER NOT NULL, region VARCHAR, email VARCHAR, payload VARIANT);
             CREATE ROLE analyst;
             GRANT ROLE analyst TO USER admin;
             GRANT USAGE ON WAREHOUSE wh TO ROLE analyst;
             GRANT USAGE ON DATABASE sales TO ROLE analyst;
             GRANT USAGE ON SCHEMA sales.raw TO ROLE analyst;
             GRANT SELECT ON TABLE sales.raw.orders TO ROLE analyst",
        );
    }

    fn table_id(&self) -> ObjectId {
        let p = self.cat.principal(&self.session);
        self.cat
            .resolve(
                &p,
                ObjectKind::Table,
                self.session.name_context(),
                &ObjectName::new(vec![
                    shirokuma_sql::names::ident("SALES").unwrap(),
                    shirokuma_sql::names::ident("RAW").unwrap(),
                    shirokuma_sql::names::ident("ORDERS").unwrap(),
                ])
                .unwrap(),
            )
            .unwrap()
    }
}

fn fake_commit(cat: &Catalog, p: &PendingColumns) -> (i32, Option<u32>) {
    let added = matches!(p.change, PhysicalColumnChange::Add(_)).then(|| {
        cat.object(p.table)
            .and_then(|o| o.detail.columns())
            .and_then(|cs| cs.iter().map(|c| c.field_id).max())
            .unwrap_or(0)
            + 1
    });
    (p.expected_schema.unwrap_or(0) + 1, added)
}

fn command(sql: &str) -> Command {
    match parse(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"))
        .statement
    {
        Statement::Command(c) => c,
        Statement::Query(_) => panic!("{sql}: parsed as a query"),
    }
}

fn name(parts: &[&str]) -> Name {
    Name(parts.iter().map(|s| s.to_string()).collect())
}

#[test]
fn parses_maintenance_commands_route_and_capabilities() {
    assert_eq!(
        command("ALTER TABLE db.s.t CLUSTER BY (region, id)"),
        Command::ClusterBy {
            table: name(&["DB", "S", "T"]),
            columns: vec!["REGION".into(), "ID".into()],
        }
    );
    assert_eq!(
        command(r#"ALTER TABLE t CLUSTER BY ("Mixed", ID)"#),
        Command::ClusterBy {
            table: name(&["T"]),
            columns: vec!["Mixed".into(), "ID".into()],
        }
    );
    assert_eq!(
        command("ALTER TABLE t DROP CLUSTERING KEY"),
        Command::DropClusteringKey {
            table: name(&["T"])
        }
    );
    assert_eq!(
        command("ALTER TABLE t COMPACT"),
        Command::Compact {
            table: name(&["T"])
        }
    );
    for sql in [
        "ALTER TABLE t CLUSTER BY (id)",
        "ALTER TABLE t DROP CLUSTERING KEY",
        "ALTER TABLE t COMPACT",
    ] {
        let a = parse(sql).unwrap();
        assert_eq!(a.route, Route::Warehouse, "{sql}");
        let Statement::Command(cmd) = &a.statement else {
            panic!("{sql}: expected command");
        };
        assert_eq!(cmd.capabilities(), Capabilities::ADMIN, "{sql}");
        assert!(a.is_maintenance(), "{sql}");
    }
    let cluster = parse("ALTER TABLE t CLUSTER BY (id)").unwrap();
    assert_eq!(cluster.maintenance_action(), Some("cluster"));
    assert_eq!(cluster.maintenance_statement(), Some("CLUSTER BY"));
    let drop = parse("ALTER TABLE t DROP CLUSTERING KEY").unwrap();
    assert_eq!(drop.maintenance_action(), Some("uncluster"));
    assert_eq!(drop.maintenance_statement(), Some("DROP CLUSTERING KEY"));
    let compact = parse("ALTER TABLE t COMPACT").unwrap();
    assert_eq!(compact.maintenance_action(), Some("compact"));
    assert_eq!(compact.maintenance_statement(), Some("COMPACT"));
}

#[test]
fn rejects_invalid_maintenance_syntax_and_raw_internal_sql() {
    for sql in [
        "ALTER TABLE t CLUSTER BY ()",
        "ALTER TABLE t CLUSTER BY id",
        "ALTER TABLE t CLUSTER BY (id ASC)",
        "ALTER TABLE t CLUSTER BY (id + 1)",
        "ALTER TABLE t CLUSTER BY (t.id)",
        "ALTER TABLE IF EXISTS t CLUSTER BY (id)",
        "ALTER TABLE IF EXISTS t DROP CLUSTERING KEY",
        "ALTER TABLE IF EXISTS t COMPACT",
        "ALTER TABLE t CLUSTER BY (id) trailing",
        "ALTER TABLE t COMPACT trailing",
        "CREATE TABLE t (id NUMBER) CLUSTER BY (id)",
    ] {
        assert!(parse(sql).is_err(), "{sql}");
    }
    for sql in [
        r#"SHIROKUMA_MAINTAIN {"table":"SALES.RAW.ORDERS","action":"compact","fields":[]}"#,
        r#"  -- leading comment
        SHIROKUMA_MAINTAIN {"table":"T","action":"cluster","fields":[1]}"#,
        r#"shiROKUMA_maintain {"table":"T","action":"uncluster","fields":[]}"#,
    ] {
        assert_eq!(
            parse(sql).unwrap_err().code,
            ErrorCode::SyntaxError,
            "{sql}"
        );
    }
    // A table or column named SHIROKUMA_MAINTAIN in a normal statement is unaffected.
    assert!(parse("SELECT SHIROKUMA_MAINTAIN FROM t").is_ok());
}

#[test]
fn binds_cluster_to_ordered_field_ids() {
    let mut fx = Fx::new();
    fx.setup();
    let req = fx.request("ALTER TABLE sales.raw.orders CLUSTER BY (region, id)");
    assert_eq!(
        req.sql,
        r#"SHIROKUMA_MAINTAIN {"table":"SALES.RAW.ORDERS","action":"cluster","fields":[2,1]}"#
    );
    assert_eq!(req.bindings.len(), 1);
    assert_eq!(req.bindings[0].name, "SALES.RAW.ORDERS");
    assert!(req.bindings[0].namespace.starts_with("d_"));
    assert!(req.bindings[0].table.starts_with("t_"));
    assert!(req.stages.is_empty());
    assert!(req.streams.is_empty());
    assert!(req.views.is_empty());

    let quoted = fx.request(r#"ALTER TABLE sales.raw.orders CLUSTER BY ("REGION")"#);
    assert_eq!(
        quoted.sql,
        r#"SHIROKUMA_MAINTAIN {"table":"SALES.RAW.ORDERS","action":"cluster","fields":[2]}"#
    );
}

#[test]
fn binds_uncluster_and_compact_with_empty_fields() {
    let mut fx = Fx::new();
    fx.setup();
    let drop = fx.request("ALTER TABLE orders DROP CLUSTERING KEY");
    assert_eq!(
        drop.sql,
        r#"SHIROKUMA_MAINTAIN {"table":"SALES.RAW.ORDERS","action":"uncluster","fields":[]}"#
    );
    assert_eq!(drop.bindings.len(), 1);
    let compact = fx.request("ALTER TABLE orders COMPACT");
    assert_eq!(
        compact.sql,
        r#"SHIROKUMA_MAINTAIN {"table":"SALES.RAW.ORDERS","action":"compact","fields":[]}"#
    );
    assert_eq!(compact.bindings.len(), 1);
}

#[test]
fn rejects_invalid_cluster_columns_without_weakening_ownership() {
    let mut fx = Fx::new();
    fx.setup();
    assert_eq!(
        fx.err("ALTER TABLE orders CLUSTER BY (id, id)"),
        ErrorCode::InvalidParameterValue
    );
    assert_eq!(
        fx.err("ALTER TABLE orders CLUSTER BY (missing)"),
        ErrorCode::ObjectNotFound
    );
    assert_eq!(
        fx.err("ALTER TABLE orders CLUSTER BY (__shirokuma_row)"),
        ErrorCode::ObjectNotFound
    );
    assert_eq!(
        fx.err("ALTER TABLE orders CLUSTER BY (METADATA$ACTION)"),
        ErrorCode::ObjectNotFound
    );
    assert_eq!(
        fx.err("ALTER TABLE orders CLUSTER BY (payload)"),
        ErrorCode::FeatureNotSupported
    );
    assert_eq!(
        fx.err("ALTER TABLE orders CLUSTER BY (id, payload)"),
        ErrorCode::FeatureNotSupported
    );
    assert_eq!(
        fx.err("ALTER TABLE missing CLUSTER BY (id)"),
        ErrorCode::ObjectNotFound
    );

    // SELECT/USAGE are not enough: maintenance requires OWNERSHIP of the table.
    fx.rows("USE ROLE analyst");
    for sql in [
        "ALTER TABLE orders CLUSTER BY (id)",
        "ALTER TABLE orders DROP CLUSTERING KEY",
        "ALTER TABLE orders COMPACT",
    ] {
        assert_eq!(fx.err(sql), ErrorCode::InsufficientPrivileges, "{sql}");
    }
}

#[test]
fn maintenance_binding_runs_check_write_and_keeps_operation_id() {
    let mut fx = Fx::new();
    fx.setup();
    let table = fx.table_id();
    let sql = "ALTER TABLE orders CLUSTER BY (id)";
    let analysis = parse(sql).unwrap();
    let calls = Cell::new(0);
    let target = Cell::new(None);
    let bound = bind_guarded(
        &fx.cat,
        &fx.session,
        &analysis.statement,
        Some("00000000-0000-7000-8000-000000000001".into()),
        &|id| {
            calls.set(calls.get() + 1);
            target.set(Some(id));
            Ok(())
        },
    )
    .unwrap();
    let Bound::Request(req) = bound else {
        panic!("expected request");
    };
    assert_eq!(calls.get(), 1);
    assert_eq!(target.get(), Some(table));
    assert_eq!(
        req.sql,
        r#"SHIROKUMA_MAINTAIN {"table":"SALES.RAW.ORDERS","action":"cluster","fields":[1]}"#
    );
    assert_eq!(
        req.operation_id.as_deref(),
        Some("00000000-0000-7000-8000-000000000001")
    );

    let blocked = bind_guarded(&fx.cat, &fx.session, &analysis.statement, None, &|_| {
        Err(Error::new(ErrorCode::CatalogVersionChanged, "blocked"))
    });
    assert_eq!(blocked.unwrap_err().code, ErrorCode::CatalogVersionChanged);
}

#[test]
fn clustering_rejects_direct_and_tag_masked_columns_and_keeps_compaction_binding() {
    let mut fx = Fx::new();
    fx.setup();
    fx.all(
        "CREATE MASKING POLICY m_text AS (val VARCHAR) RETURNS VARCHAR -> '***';
         CREATE MASKING POLICY m_num AS (val NUMBER) RETURNS NUMBER -> 0;
         ALTER TABLE orders MODIFY COLUMN email SET MASKING POLICY m_text;
         CREATE TAG t_text;
         ALTER TABLE orders SET TAG t_text = 'internal';
         ALTER TAG t_text SET MASKING POLICY m_text;
         ALTER TABLE orders RENAME COLUMN email TO contact",
    );
    // 直接付与も、タグ由来の実効マスクも、クラスタキーにできない。
    assert_eq!(
        fx.err("ALTER TABLE orders CLUSTER BY (contact)"),
        ErrorCode::PolicyViolation
    );
    assert_eq!(
        fx.err("ALTER TABLE orders CLUSTER BY (region)"),
        ErrorCode::PolicyViolation
    );
    // 型の合わないタグは別の列にマスクを掛けない。
    fx.request("ALTER TABLE orders CLUSTER BY (id)");
    // タグに合う型のポリシーを追加すると、その列もクラスタキーにできない。
    fx.all(
        "CREATE TAG t_num;
         ALTER TAG t_num SET MASKING POLICY m_num;
         ALTER TABLE orders SET TAG t_num = 'x'",
    );
    assert_eq!(
        fx.err("ALTER TABLE orders CLUSTER BY (id)"),
        ErrorCode::PolicyViolation
    );
    // 保護された表でも COMPACT とキー解除の束縛は利用でき、現在のポリシーを保つ。
    let compact = fx.request("ALTER TABLE orders COMPACT");
    let compact_policies = compact.bindings[0].policies.as_ref().expect("policies");
    assert!(
        compact_policies
            .masks
            .iter()
            .any(|m| m.column == "CONTACT" && m.policy == "SALES.RAW.M_TEXT")
    );
    assert!(
        compact_policies
            .masks
            .iter()
            .any(|m| m.column == "REGION" && m.policy == "SALES.RAW.M_TEXT")
    );
    assert!(
        compact_policies
            .masks
            .iter()
            .any(|m| m.column == "ID" && m.policy == "SALES.RAW.M_NUM")
    );
    let drop = fx.request("ALTER TABLE orders DROP CLUSTERING KEY");
    assert_eq!(drop.bindings.len(), 1);
    assert!(drop.bindings[0].policies.is_some());

    // 保護を外した列だけ、再びクラスタキーにできる。
    fx.all(
        "ALTER TABLE orders UNSET TAG t_num;
         ALTER TABLE orders UNSET TAG t_text;
         ALTER TABLE orders MODIFY COLUMN contact UNSET MASKING POLICY",
    );
    fx.request("ALTER TABLE orders CLUSTER BY (contact)");
    // 非所有者は保護された表の保守もできない。
    fx.all("USE ROLE analyst");
    assert_eq!(
        fx.err("ALTER TABLE orders CLUSTER BY (contact)"),
        ErrorCode::InsufficientPrivileges
    );
}

#[test]
fn maintenance_requires_a_usable_warehouse() {
    let mut fx = Fx::new();
    fx.setup();
    fx.all(
        "CREATE ROLE nobody;
         GRANT ROLE nobody TO USER admin;
         GRANT OWNERSHIP ON TABLE orders TO ROLE nobody COPY CURRENT GRANTS;
         USE ROLE nobody",
    );
    assert_eq!(
        fx.err("ALTER TABLE sales.raw.orders COMPACT"),
        ErrorCode::NoCurrentWarehouse
    );
    assert_eq!(
        fx.err("ALTER TABLE sales.raw.orders CLUSTER BY (id)"),
        ErrorCode::NoCurrentWarehouse
    );
    assert_eq!(
        fx.err("ALTER TABLE sales.raw.orders DROP CLUSTERING KEY"),
        ErrorCode::NoCurrentWarehouse
    );
}
