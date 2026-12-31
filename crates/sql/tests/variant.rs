//! VARIANT / OBJECT / ARRAY SQL surface contracts (spec §10.1.1).

use shirokuma_contracts::capability::{Capabilities, Route};
use shirokuma_contracts::result::ResultSet;
use shirokuma_contracts::scope::WarehouseRequest;
use shirokuma_core::catalog::{BootstrapConfig, Catalog, FirstAdmin, SystemRoles};
use shirokuma_core::id::{ExternalId, IdAllocator, ObjectId, OperationId, Timestamp};
use shirokuma_core::ident::Ident;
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
        fx.run("CREATE WAREHOUSE WH");
        fx.run("USE WAREHOUSE WH");
        fx.run("CREATE DATABASE D");
        fx.run("CREATE SCHEMA D.S");
        fx.run("USE SCHEMA D.S");
        fx
    }

    fn try_run(&mut self, sql: &str) -> shirokuma_core::error::Result<ResultSet> {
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
}

#[test]
fn variant_spec_sql_parses_and_is_classified_as_read() {
    let specs = [
        "CREATE TABLE events (id BIGINT, payload VARIANT)",
        "INSERT INTO events VALUES (1, PARSE_JSON('{\"user\":{\"name\":\"Ada\"},\"items\":[10,20]}'))",
        "SELECT payload:user.name::VARCHAR, payload:items[0]::BIGINT FROM events",
        "SELECT e.id, f.index, f.value FROM events e, LATERAL FLATTEN(INPUT => e.payload:items) f ORDER BY f.index",
        "SELECT * FROM TABLE(FLATTEN(INPUT => PARSE_JSON('{\"a\":[1]}')))",
        "SELECT PARSE_JSON('null'), TRY_PARSE_JSON('bad'), TO_JSON(payload), IS_NULL_VALUE(payload) FROM events",
        "SELECT payload:\"a b\".\"Mixed\"[0] FROM events",
    ];
    for sql in specs {
        let analysis = parse(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        if sql.starts_with("SELECT") {
            let caps = analysis
                .capabilities(&shirokuma_sql::classify::NoDefinitions, &Default::default())
                .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
            assert_eq!(caps, Capabilities::READ, "{sql}");
        }
    }
    let bad = parse("SELECT PARSE_JSON('{\"a\":1,\"a\":2}')").unwrap();
    assert!(matches!(bad.statement, Statement::Query(_)));
    // Unknown functions remain rejected by classification.
    assert!(
        parse("SELECT not_a_function(1)")
            .unwrap()
            .capabilities(&shirokuma_sql::classify::NoDefinitions, &Default::default())
            .is_err()
    );
}

#[test]
fn variant_types_policies_and_bindings_keep_logical_metadata() {
    let mut fx = Fx::new();
    let r = fx.run("CREATE TABLE events (id BIGINT, payload VARIANT, obj OBJECT, arr ARRAY)");
    assert_eq!(r.rows.len(), 1);
    let desc = fx.run("DESCRIBE TABLE events");
    let types: Vec<String> = desc
        .rows
        .iter()
        .filter_map(|r| match r.get(1) {
            Some(shirokuma_contracts::result::Value::Text(t)) => Some(t.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(types, ["BIGINT", "VARIANT", "OBJECT", "ARRAY"]);
    fx.run(
        "CREATE MASKING POLICY variant_mask AS (val VARIANT) RETURNS VARIANT -> CASE WHEN IS_ROLE_IN_SESSION('PII_READER') THEN val ELSE PARSE_JSON('\"masked\"') END",
    );
    fx.run("ALTER TABLE events MODIFY COLUMN payload SET MASKING POLICY variant_mask");
    fx.run("CREATE MASKING POLICY object_mask AS (val OBJECT) RETURNS OBJECT -> val");
    // A mismatched policy type is rejected.
    assert!(
        fx.try_run("ALTER TABLE events MODIFY COLUMN obj SET MASKING POLICY variant_mask")
            .is_err()
    );

    let statement =
        parse("SELECT payload:user.name::VARCHAR, payload:items[0]::BIGINT FROM events").unwrap();
    let Bound::Request(WarehouseRequest { sql, bindings, .. }) =
        shirokuma_sql::bind::bind(&fx.cat, &fx.session, &statement.statement, None).unwrap()
    else {
        panic!("not request");
    };
    assert!(sql.contains("\"D\".\"S\".\"EVENTS\""));
    assert!(sql.contains("\"PAYLOAD\""));
    assert_eq!(bindings.len(), 1);
    assert_eq!(
        bindings[0].variant_columns.clone(),
        vec![
            ("PAYLOAD".into(), "VARIANT".into()),
            ("OBJ".into(), "OBJECT".into()),
            ("ARR".into(), "ARRAY".into()),
        ]
    );
    let analysis = parse("SELECT payload:user.name FROM events").unwrap();
    assert_eq!(analysis.route, Route::Warehouse);
    assert_eq!(
        bindings[0].column_types,
        vec![
            ("ID".into(), "BIGINT".into()),
            ("PAYLOAD".into(), "VARIANT".into()),
            ("OBJ".into(), "OBJECT".into()),
            ("ARR".into(), "ARRAY".into()),
        ]
    );

    // Backslashes survive Snowflake string-literal parsing across control/engine.
    let escaped = parse(r#"SELECT PARSE_JSON('{"s":"a\\nb"}') FROM events"#).unwrap();
    let Bound::Request(WarehouseRequest { sql, .. }) =
        shirokuma_sql::bind::bind(&fx.cat, &fx.session, &escaped.statement, None).unwrap()
    else {
        panic!("not request");
    };
    assert!(sql.contains("__lh_text_from_hex"), "{sql}");
}

#[test]
fn variant_types_reject_parameters_and_views_keep_logical_types() {
    use shirokuma_contracts::result::Value;
    let mut fx = Fx::new();
    fx.run("CREATE TABLE events (id BIGINT, payload VARIANT)");
    for sql in [
        "CREATE TABLE bad_v (payload VARIANT(1))",
        "CREATE TABLE bad_o (payload OBJECT(1))",
        "CREATE TABLE bad_a (payload ARRAY(3))",
        "ALTER TABLE events ADD COLUMN bad VARIANT(1)",
        "ALTER TABLE events ALTER COLUMN id SET DATA TYPE VARIANT(1)",
        "CREATE FUNCTION bad_fn(x VARIANT(1)) RETURNS BIGINT AS '1'",
        "CREATE FUNCTION bad_fn2(x BIGINT) RETURNS OBJECT(1) AS '1'",
        "CREATE MASKING POLICY bad_mask AS (v ARRAY(3)) RETURNS VARIANT -> v",
        "CREATE MASKING POLICY bad_mask2 AS (v VARIANT) RETURNS VARIANT(1) -> v",
        "CREATE VIEW bad_view AS SELECT CAST(1 AS VARIANT(1)) AS v",
    ] {
        assert!(fx.try_run(sql).is_err(), "{sql}");
    }
    fx.run(
        "CREATE VIEW json_view AS SELECT TO_JSON(payload) AS txt, payload:user.name AS name, \
         PARSE_JSON('{\"x\":1}') AS made, TRY_PARSE_JSON('bad') AS maybe, payload AS raw FROM events",
    );
    let desc = fx.run("DESCRIBE VIEW json_view");
    let cols: Vec<(String, String)> = desc
        .rows
        .iter()
        .filter_map(|r| match (r.first(), r.get(1)) {
            (Some(Value::Text(n)), Some(Value::Text(t))) => Some((n.clone(), t.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        cols,
        [
            ("TXT".to_string(), "VARCHAR".to_string()),
            ("NAME".to_string(), "VARIANT".to_string()),
            ("MADE".to_string(), "VARIANT".to_string()),
            ("MAYBE".to_string(), "VARIANT".to_string()),
            ("RAW".to_string(), "VARIANT".to_string()),
        ]
    );

    fx.run(
        "CREATE VIEW fn_view AS SELECT \
         DECODE(payload, PARSE_JSON('null'), PARSE_JSON('1'), payload) AS d, \
         IFF(TRUE, payload, PARSE_JSON('null')) AS i, \
         CASE WHEN TRUE THEN payload ELSE NULL END AS c, \
         DATEADD(day, 1, DATE '2025-01-01') AS da, \
         DATEADD('mins', 1, DATE '2025-01-01') AS dmins, \
         DATEADD('MM', 1, DATE '2025-01-01') AS dmon, \
         DATEADD(m, 1, DATE '2025-01-01') AS dm, \
         DATEDIFF(day, DATE '2025-01-01', DATE '2025-01-02') AS dd, \
         RLIKE('abc', 'a.*') AS r FROM events",
    );
    fx.run("CREATE VIEW agg_view AS SELECT LISTAGG(TO_JSON(payload), ',') AS l FROM events");
    let mut type_of = |view: &str| -> Vec<(String, String)> {
        let desc = fx.run(&format!("DESCRIBE VIEW {view}"));
        desc.rows
            .iter()
            .filter_map(|r| match (r.first(), r.get(1)) {
                (Some(Value::Text(n)), Some(Value::Text(t))) => Some((n.clone(), t.clone())),
                _ => None,
            })
            .collect()
    };
    assert_eq!(
        type_of("fn_view"),
        [
            ("D".to_string(), "VARIANT".to_string()),
            ("I".to_string(), "VARIANT".to_string()),
            ("C".to_string(), "VARIANT".to_string()),
            ("DA".to_string(), "DATE".to_string()),
            ("DMINS".to_string(), "TIMESTAMP_NTZ".to_string()),
            ("DMON".to_string(), "DATE".to_string()),
            ("DM".to_string(), "TIMESTAMP_NTZ".to_string()),
            ("DD".to_string(), "BIGINT".to_string()),
            ("R".to_string(), "BOOLEAN".to_string()),
        ]
    );
    assert_eq!(
        type_of("agg_view"),
        [("L".to_string(), "VARCHAR".to_string())]
    );
}
