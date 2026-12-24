//! VECTOR(FLOAT, n) の宣言・SQL 面・列型の伝達（仕様書 2-23）。

use shirokuma_contracts::capability::{Capabilities, Route};
use shirokuma_contracts::command::{ColumnAlteration, Command};
use shirokuma_contracts::result::{ResultSet, Value};
use shirokuma_contracts::scope::WarehouseRequest;
use shirokuma_core::catalog::{BootstrapConfig, Catalog, FirstAdmin, SystemRoles};
use shirokuma_core::error::{ErrorCode, Result};
use shirokuma_core::id::{ExternalId, IdAllocator, ObjectId, OperationId, Timestamp};
use shirokuma_core::ident::Ident;
use shirokuma_core::session::Session;
use shirokuma_sql::bind::{Bound, bind};
use shirokuma_sql::classify::NoDefinitions;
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
        fx.run("CREATE WAREHOUSE WH");
        fx.run("USE WAREHOUSE WH");
        fx.run("CREATE DATABASE D");
        fx.run("CREATE SCHEMA D.S");
        fx.run("USE SCHEMA D.S");
        fx
    }

    fn try_run(&mut self, sql: &str) -> Result<ResultSet> {
        let a = parse(sql)?;
        let Statement::Command(ref cmd) = a.statement else {
            panic!("not command: {sql}");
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

    fn run(&mut self, sql: &str) -> ResultSet {
        self.try_run(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
    }

    fn bind_request(&self, sql: &str) -> WarehouseRequest {
        let a = parse(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        match bind(&self.cat, &self.session, &a.statement, None)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"))
        {
            Bound::Request(r) => r,
            Bound::Done(r) => panic!("{sql}: bound as done: {r:?}"),
        }
    }
}

fn command(sql: &str) -> Command {
    match parse(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"))
        .statement
    {
        Statement::Command(c) => c,
        Statement::Query(q) => panic!("{sql}: parsed as a query: {q}"),
    }
}

fn describe_types(fx: &mut Fx, sql: &str) -> Vec<String> {
    fx.run(sql)
        .rows
        .iter()
        .filter_map(|r| match r.get(1) {
            Some(Value::Text(t)) => Some(t.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn vector_ddl_validates_and_normalizes_declarations() {
    let Command::CreateTable { columns, .. } = command(
        "CREATE TABLE docs (id BIGINT, embedding vector(float, 3), \
         wide VECTOR( FLOAT , 4096 ))",
    ) else {
        panic!("expected CREATE TABLE");
    };
    let types: Vec<&str> = columns.iter().map(|c| c.data_type.as_str()).collect();
    assert_eq!(types, ["BIGINT", "VECTOR(FLOAT,3)", "VECTOR(FLOAT,4096)"]);

    let Command::AlterColumns {
        change: ColumnAlteration::Add { column, .. },
        ..
    } = command("ALTER TABLE docs ADD COLUMN added vector(float, 1)")
    else {
        panic!("expected ALTER TABLE ADD COLUMN");
    };
    assert_eq!(column.data_type, "VECTOR(FLOAT,1)");
    let Command::AlterColumns {
        change: ColumnAlteration::SetType { data_type, .. },
        ..
    } = command("ALTER TABLE docs ALTER COLUMN embedding SET DATA TYPE VECTOR(FLOAT,4)")
    else {
        panic!("expected ALTER TABLE SET DATA TYPE");
    };
    assert_eq!(data_type, "VECTOR(FLOAT,4)");

    let syntax = ErrorCode::SyntaxError;
    let argument = ErrorCode::InvalidParameterValue;
    for (sql, code) in [
        ("CREATE TABLE bad (v VECTOR)", syntax),
        ("CREATE TABLE bad (v VECTOR())", syntax),
        ("CREATE TABLE bad (v VECTOR(3))", syntax),
        ("CREATE TABLE bad (v VECTOR(FLOAT))", syntax),
        ("CREATE TABLE bad (v VECTOR(FLOAT,3,4))", syntax),
        ("CREATE TABLE bad (v VECTOR(FLOAT,3.5))", syntax),
        ("CREATE TABLE bad (v VECTOR(FLOAT,-3))", syntax),
        ("CREATE TABLE bad (v VECTOR(DOUBLE,3))", argument),
        ("CREATE TABLE bad (v VECTOR(FLOAT,0))", argument),
        ("CREATE TABLE bad (v VECTOR(FLOAT,4097))", argument),
        (
            "ALTER TABLE docs ADD COLUMN bad VECTOR(FLOAT,4097)",
            argument,
        ),
        (
            "ALTER TABLE docs ALTER COLUMN embedding SET DATA TYPE VECTOR(DOUBLE,3)",
            argument,
        ),
    ] {
        assert_eq!(parse(sql).expect_err(sql).code, code, "{sql}");
    }
}

#[test]
fn vector_insert_select_operations_and_casts_pass_sql_and_bind() {
    let mut fx = Fx::new();
    fx.run("CREATE TABLE docs (id BIGINT, embedding VECTOR(FLOAT,3))");
    fx.run("CREATE TABLE src (id BIGINT, embedding VECTOR(FLOAT,3))");
    assert_eq!(
        describe_types(&mut fx, "DESCRIBE TABLE docs"),
        ["BIGINT", "VECTOR(FLOAT,3)"]
    );

    let w = Capabilities::WRITE;
    let r = Capabilities::READ;
    let insert_values_cast = "INSERT INTO docs VALUES (1, CAST('[1,0,0]' AS VECTOR(FLOAT,3)))";
    let insert_values_colon = "INSERT INTO docs VALUES (1, '[1,0,0]'::VECTOR(FLOAT,3))";
    let insert_select = "INSERT INTO docs SELECT id, embedding FROM src";
    let insert_select_cast =
        "INSERT INTO docs SELECT id, CAST('[1,0,0]' AS VECTOR(FLOAT,3)) FROM src";
    let select_ops = "SELECT id, \
         VECTOR_INNER_PRODUCT(embedding, CAST('[1,0,0]' AS VECTOR(FLOAT,3))) AS dot, \
         VECTOR_L2_DISTANCE(embedding, '[1,0,0]'::VECTOR(FLOAT,3)) AS dist, \
         VECTOR_COSINE_SIMILARITY(embedding, CAST('[1,0,0]' AS VECTOR(FLOAT,3))) AS cos \
         FROM docs WHERE embedding IS NOT NULL ORDER BY id LIMIT 5";

    for (sql, caps) in [
        (insert_values_cast, w),
        (insert_values_colon, w),
        (insert_select, w.union(r)),
        (insert_select_cast, w.union(r)),
        (select_ops, r),
    ] {
        let analysis = parse(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        assert_eq!(analysis.route, Route::Warehouse, "{sql}");
        assert_eq!(
            analysis
                .capabilities(&NoDefinitions, &Default::default())
                .unwrap_or_else(|e| panic!("{sql}: {e:?}")),
            caps,
            "{sql}"
        );
        let request = fx.bind_request(sql);
        assert!(
            request
                .bindings
                .iter()
                .any(|b| b.column_types.iter().any(|(name, ty)| {
                    (name == "EMBEDDING" || name == "embedding") && ty == "VECTOR(FLOAT,3)"
                })),
            "{sql}: {:?}",
            request.bindings
        );
    }
}

#[test]
fn vector_view_columns_keep_normalized_logical_types() {
    let mut fx = Fx::new();
    fx.run("CREATE TABLE docs (id BIGINT, embedding VECTOR(FLOAT,3))");
    fx.run("CREATE VIEW picked AS SELECT id, embedding FROM docs");
    assert_eq!(
        describe_types(&mut fx, "DESCRIBE VIEW picked"),
        ["BIGINT", "VECTOR(FLOAT,3)"]
    );
    fx.run(
        "CREATE VIEW casted AS SELECT \
         CAST('[1,0,0]' AS VECTOR(FLOAT,3)) AS a, \
         '[0,1,0]'::vector(float, 3) AS b FROM docs",
    );
    assert_eq!(
        describe_types(&mut fx, "DESCRIBE VIEW casted"),
        ["VECTOR(FLOAT,3)", "VECTOR(FLOAT,3)"]
    );
    let request = fx.bind_request("SELECT a FROM casted");
    assert_eq!(
        request.views[0].column_types,
        vec![
            ("A".into(), "VECTOR(FLOAT,3)".into()),
            ("B".into(), "VECTOR(FLOAT,3)".into())
        ]
    );

    for sql in [
        "CREATE VIEW bad AS SELECT CAST(1 AS VECTOR) AS v",
        "CREATE VIEW bad AS SELECT CAST(1 AS VECTOR(FLOAT,0)) AS v",
        "CREATE VIEW bad AS SELECT CAST(1 AS VECTOR(DOUBLE,3)) AS v",
    ] {
        assert!(fx.try_run(sql).is_err(), "{sql}");
    }
}
