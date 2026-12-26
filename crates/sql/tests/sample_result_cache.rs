//! SAMPLE 句を含む文・ビュー・副問合せを結果キャッシュの再利用対象にしないことの回帰試験。
use shirokuma_contracts::result::ResultSet;
use shirokuma_core::catalog::{BootstrapConfig, Catalog, FirstAdmin, SystemRoles};
use shirokuma_core::error::Result;
use shirokuma_core::id::{ExternalId, IdAllocator, ObjectId, OperationId, Timestamp};
use shirokuma_core::ident::{Ident, ObjectName};
use shirokuma_core::kind::ObjectKind;
use shirokuma_core::session::Session;
use shirokuma_sql::bind::{Bound, bind};
use shirokuma_sql::control::{Control, Outcome, PhysicalColumnChange};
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
            Outcome::CreateStream(p) => {
                c.publish_stream(&p, "00000000-0000-0000-0000-000000000042", Some(42))
            }
            Outcome::AlterColumns(p) => {
                let added = matches!(p.change, PhysicalColumnChange::Add(_)).then(|| {
                    c.catalog
                        .object(p.table)
                        .and_then(|o| o.detail.columns())
                        .and_then(|cs| cs.iter().map(|c| c.field_id).max())
                        .unwrap_or(0)
                        + 1
                });
                let schema = p.expected_schema.unwrap_or(0) + 1;
                c.publish_columns(&p, schema, added)
            }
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

    fn table_id(&self, name: &str) -> ObjectId {
        let p = self.cat.principal(&self.session);
        self.cat
            .resolve(
                &p,
                ObjectKind::Table,
                self.session.name_context(),
                &ObjectName::parse(name, false).unwrap(),
            )
            .unwrap()
    }

    fn bind_request(&self, sql: &str) -> shirokuma_contracts::scope::WarehouseRequest {
        let a = parse(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        match bind(&self.cat, &self.session, &a.statement, None)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"))
        {
            Bound::Request(r) => r,
            Bound::Done(r) => panic!("{sql}: bound as done: {r:?}"),
        }
    }

    fn cache_eligible(&self, sql: &str) -> bool {
        self.bind_request(sql)
            .result_cache
            .expect("result cache metadata")
            .eligible
    }

    fn setup(&mut self) {
        self.all(
            "USE ROLE ACCOUNTADMIN;
             CREATE WAREHOUSE WH;
             USE WAREHOUSE WH;
             CREATE DATABASE DB;
             CREATE SCHEMA DB.S;
             USE SCHEMA DB.S;
             CREATE TABLE T (ID BIGINT);
             CREATE VIEW V AS SELECT ID FROM T",
        );
        let t = self.table_id("DB.S.T");
        self.cat
            .register_table_data(t, "00000000-0000-0000-0000-0000000000a1", None)
            .unwrap();
    }
}

#[test]
fn sample_clause_direct_query_is_not_cacheable() {
    let mut fx = Fx::new();
    fx.setup();
    assert!(fx.cache_eligible("SELECT ID FROM T"));
    for sql in [
        "SELECT ID FROM T SAMPLE (0)",
        "SELECT ID FROM T SAMPLE (10)",
        "SELECT ID FROM T SAMPLE (100)",
        "SELECT X.ID FROM T AS X SAMPLE (10)",
    ] {
        let cache = fx.bind_request(sql).result_cache.unwrap();
        assert!(!cache.eligible, "{sql} must be ineligible");
    }
    // SAMPLE のない通常の文は従来どおり再利用対象に残る。
    assert!(fx.cache_eligible("SELECT ID FROM T"));
}

#[test]
fn sample_in_views_is_not_cacheable() {
    let mut fx = Fx::new();
    fx.setup();
    fx.all(
        "CREATE VIEW V_PLAIN AS SELECT ID FROM T;
         CREATE VIEW V_PLAIN_NESTED AS SELECT ID FROM V_PLAIN;
         CREATE VIEW V_SAMPLE AS SELECT ID FROM T SAMPLE (10);
         CREATE VIEW V_SAMPLE_NESTED AS SELECT ID FROM V_SAMPLE;
         CREATE VIEW V_SAMPLE_SUBQUERY AS SELECT ID FROM (SELECT ID FROM T SAMPLE (25)) AS S;
         CREATE SECURE VIEW V_SECURE_SAMPLE AS SELECT ID FROM T SAMPLE (50)",
    );
    assert!(fx.cache_eligible("SELECT ID FROM V_PLAIN"));
    assert!(fx.cache_eligible("SELECT ID FROM V_PLAIN_NESTED"));
    for sql in [
        "SELECT ID FROM V_SAMPLE",
        "SELECT ID FROM V_SAMPLE_NESTED",
        "SELECT ID FROM V_SAMPLE_SUBQUERY",
        "SELECT ID FROM V_SECURE_SAMPLE",
        "SELECT ID FROM (SELECT ID FROM V_SAMPLE) AS S",
        "SELECT ID FROM T WHERE ID IN (SELECT ID FROM V_SAMPLE)",
    ] {
        let cache = fx.bind_request(sql).result_cache.unwrap();
        assert!(!cache.eligible, "{sql} must be ineligible");
    }
}

#[test]
fn sample_in_subqueries_is_not_cacheable() {
    let mut fx = Fx::new();
    fx.setup();
    assert!(fx.cache_eligible("SELECT ID FROM (SELECT ID FROM T) AS S"));
    assert!(fx.cache_eligible("WITH S AS (SELECT ID FROM T) SELECT ID FROM S"));
    for sql in [
        "SELECT ID FROM (SELECT ID FROM T SAMPLE (10)) AS S",
        "WITH S AS (SELECT ID FROM T SAMPLE (10)) SELECT ID FROM S",
        "SELECT (SELECT COUNT(*) FROM T SAMPLE (10)) AS C",
        "SELECT ID FROM T WHERE ID IN (SELECT ID FROM T SAMPLE (10))",
        "SELECT ID FROM (SELECT ID FROM T) AS S SAMPLE (10)",
    ] {
        let cache = fx.bind_request(sql).result_cache.unwrap();
        assert!(!cache.eligible, "{sql} must be ineligible");
    }
}
