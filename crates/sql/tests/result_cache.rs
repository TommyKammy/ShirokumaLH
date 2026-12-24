//! 結果キャッシュの候補条件・依存データの版・非決定性の判定（仕様書 §9.12.1）。
use shirokuma_contracts::result::ResultSet;
use shirokuma_core::catalog::{BootstrapConfig, Catalog, FirstAdmin, SystemRoles};
use shirokuma_core::error::Result;
use shirokuma_core::id::{ExternalId, IdAllocator, ObjectId, OperationId, Timestamp};
use shirokuma_core::ident::{Ident, ObjectName};
use shirokuma_core::kind::ObjectKind;
use shirokuma_core::session::Session;
use shirokuma_sql::bind::{Bound, bind, bind_with_history};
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

    fn rows(&mut self, sql: &str) -> ResultSet {
        self.try_run(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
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

    fn setup(&mut self) {
        self.all(
            "USE ROLE ACCOUNTADMIN;
             CREATE WAREHOUSE WH;
             USE WAREHOUSE WH;
             CREATE DATABASE DB;
             CREATE SCHEMA DB.S;
             USE SCHEMA DB.S;
             CREATE TABLE T (ID BIGINT, V VARCHAR, RANDOM BIGINT);
             CREATE TABLE MAP (V BIGINT);
             CREATE VIEW V AS SELECT ID FROM T",
        );
        let t = self.table_id("DB.S.T");
        let map = self.table_id("DB.S.MAP");
        self.cat
            .register_table_data(t, "00000000-0000-0000-0000-0000000000a1", None)
            .unwrap();
        self.cat
            .register_table_data(map, "00000000-0000-0000-0000-0000000000b2", None)
            .unwrap();
    }
}

#[test]
fn result_cache_metadata_lists_direct_view_and_mapping_tables_with_lossless_versions() {
    let mut fx = Fx::new();
    fx.setup();
    let a = fx.bind_request("SELECT ID FROM T");
    let cache = a.result_cache.expect("result cache metadata");
    assert!(cache.enabled);
    assert!(cache.eligible);
    assert_eq!(cache.tables.len(), 1);
    let t = fx.table_id("DB.S.T");
    assert_eq!(cache.tables[0].table, format!("t_{:032x}", t.0));
    assert_eq!(
        cache.tables[0].table_uuid,
        "00000000-0000-0000-0000-0000000000a1"
    );
    assert_eq!(cache.tables[0].snapshot_id, None);
    assert_eq!(cache.tables[0].generation, 0);
    assert_eq!(
        cache.params.get("TIMEZONE").map(String::as_str),
        Some("UTC")
    );
    assert_eq!(
        cache.params.get("ROWS_PER_RESULTSET").map(String::as_str),
        Some("0")
    );

    // ビューの下にある元表も依存先に入る。
    let v = fx.bind_request("SELECT ID FROM V");
    let cache = v.result_cache.unwrap();
    assert!(cache.eligible);
    assert!(
        cache
            .tables
            .iter()
            .any(|pin| pin.table == format!("t_{:032x}", t.0))
    );

    // 保護用のマッピングテーブルも、ポリシー本体の参照として依存先に入る。
    fx.all(
        "CREATE ROW ACCESS POLICY RP AS (n BIGINT) RETURNS BOOLEAN ->
           EXISTS (SELECT 1 FROM MAP M WHERE M.V = n);
         ALTER TABLE T ADD ROW ACCESS POLICY RP ON (ID)",
    );
    let mapped = fx.bind_request("SELECT ID FROM T");
    let cache = mapped.result_cache.unwrap();
    assert!(cache.eligible, "policy and mapping table remain cacheable");
    let map = fx.table_id("DB.S.MAP");
    assert!(
        cache
            .tables
            .iter()
            .any(|pin| pin.table == format!("t_{:032x}", map.0))
    );
    assert!(
        cache
            .tables
            .iter()
            .any(|pin| pin.table == format!("t_{:032x}", t.0))
    );

    // 64ビットの版と世代の更新がそのまま次の束縛へ反映される。
    let huge = 9_007_199_254_740_993_i64;
    fx.cat
        .observe_table_commit(
            Some(t),
            "00000000-0000-0000-0000-0000000000a1",
            Some(huge),
            None,
            Some(10),
        )
        .unwrap();
    let updated = fx.bind_request("SELECT ID FROM T").result_cache.unwrap();
    let pin = updated
        .tables
        .iter()
        .find(|p| p.table_uuid.ends_with("a1"))
        .unwrap();
    assert_eq!(pin.snapshot_id, Some(huge));
    assert_eq!(pin.generation, 1);

    // セッションの結果に関わる実効値も候補の条件になる。
    fx.rows("ALTER SESSION SET ROWS_PER_RESULTSET = 10, TIMEZONE = 'Asia/Tokyo'");
    let context = fx.bind_request("SELECT ID FROM T").result_cache.unwrap();
    assert_eq!(
        context.params.get("ROWS_PER_RESULTSET").map(String::as_str),
        Some("10")
    );
    assert_eq!(
        context.params.get("TIMEZONE").map(String::as_str),
        Some("Asia/Tokyo")
    );
}

#[test]
fn result_cache_session_database_and_schema_ids_distinguish_fully_qualified_queries() {
    let mut fx = Fx::new();
    fx.setup();
    let sql = "SELECT ID FROM DB.S.T";
    let before = fx.bind_request(sql).result_cache.unwrap();
    let database = fx.session.database.expect("database");
    let schema = fx.session.schema.expect("schema");
    assert_eq!(before.database_id, Some(format!("{:032x}", database.0)));
    assert_eq!(before.schema_id, Some(format!("{:032x}", schema.0)));

    fx.all("CREATE SCHEMA DB.S2; USE SCHEMA DB.S2");
    let switched = fx.bind_request(sql).result_cache.unwrap();
    let schema2 = fx.session.schema.expect("schema");
    assert_eq!(switched.database_id, before.database_id);
    assert_eq!(switched.schema_id, Some(format!("{:032x}", schema2.0)));
    assert_ne!(switched.schema_id, before.schema_id);
    assert_eq!(switched.tables, before.tables);

    fx.all("CREATE DATABASE DB2; USE DATABASE DB2");
    let other = fx.bind_request(sql).result_cache.unwrap();
    let database2 = fx.session.database.expect("database");
    assert_eq!(other.database_id, Some(format!("{:032x}", database2.0)));
    assert_ne!(other.database_id, before.database_id);
    assert_eq!(other.schema_id, None);
    assert_eq!(other.tables, before.tables);
}

#[test]
fn result_cache_detects_nondeterminism_in_ast_and_expansions_but_not_literals() {
    let mut fx = Fx::new();
    fx.setup();
    // 文字列リテラルや列名にRANDOMと書いてあっても、関数呼び出しではないので対象に残る。
    assert!(
        fx.bind_request("SELECT 'RANDOM()' AS S FROM T")
            .result_cache
            .unwrap()
            .eligible
    );
    assert!(
        fx.bind_request("SELECT RANDOM FROM T")
            .result_cache
            .unwrap()
            .eligible
    );
    for sql in [
        "SELECT RANDOM() FROM T",
        "SELECT CURRENT_TIMESTAMP() FROM T",
        "SELECT CURRENT_TIMESTAMP FROM T",
        "SELECT CURRENT_DATE() FROM T",
        "SELECT CURRENT_DATE FROM T",
        "SELECT UUID_STRING() FROM T",
        "SELECT SYSDATE FROM T",
        "SELECT LOCALTIMESTAMP FROM T",
        "SELECT AI_COMPLETE('x', 'y')",
        "SELECT 1 FROM T WHERE RANDOM() >= 0",
    ] {
        assert!(
            !fx.bind_request(sql).result_cache.unwrap().eligible,
            "{sql} must be ineligible"
        );
    }

    // ビュー・SQL UDF・ポリシーの中の非決定的な関数も展開先で判定する。
    fx.all(
        "CREATE VIEW V_RAND AS SELECT RANDOM() AS X;
         CREATE FUNCTION F_RAND() RETURNS DOUBLE AS 'RANDOM()';
         CREATE ROW ACCESS POLICY RP_RAND AS (n BIGINT) RETURNS BOOLEAN -> RANDOM() >= 0;
         ALTER TABLE T ADD ROW ACCESS POLICY RP_RAND ON (ID)",
    );
    for sql in [
        "SELECT X FROM V_RAND",
        "SELECT F_RAND()",
        "SELECT ID FROM T",
    ] {
        assert!(
            !fx.bind_request(sql).result_cache.unwrap().eligible,
            "{sql} must be ineligible"
        );
    }

    // シーケンスのNEXTVALも直接・ビュー経由のどちらも除外する。
    fx.all("ALTER TABLE T DROP ROW ACCESS POLICY RP_RAND; CREATE SEQUENCE SEQ");
    assert!(
        !fx.bind_request("SELECT SEQ.NEXTVAL")
            .result_cache
            .unwrap()
            .eligible
    );
    fx.all("CREATE VIEW V_SEQ AS SELECT SEQ.NEXTVAL AS N");
    assert!(
        !fx.bind_request("SELECT N FROM V_SEQ")
            .result_cache
            .unwrap()
            .eligible
    );
}

#[test]
fn result_cache_excludes_non_targets_and_honors_use_cached_result() {
    let mut fx = Fx::new();
    fx.setup();
    let t = fx.table_id("DB.S.T");
    let cache = fx.bind_request("SELECT ID FROM T").result_cache.unwrap();
    assert!(cache.enabled);
    assert!(cache.eligible);

    // 既定はTRUE、FALSEで入口を止め、UNSETで既定に戻す。
    fx.rows("ALTER SESSION SET USE_CACHED_RESULT = FALSE");
    let disabled = fx.bind_request("SELECT ID FROM T").result_cache.unwrap();
    assert!(!disabled.enabled);
    assert!(disabled.eligible);
    fx.rows("ALTER SESSION UNSET USE_CACHED_RESULT");
    assert!(
        fx.bind_request("SELECT ID FROM T")
            .result_cache
            .unwrap()
            .enabled
    );

    // EXPLAIN・書き込み・システムメタデータ・履歴関数は候補にしない。
    let explain = parse("EXPLAIN SELECT ID FROM T").unwrap();
    let Statement::Query(stmt) = &explain.statement else {
        panic!("expected sqlparser statement");
    };
    match bind(&fx.cat, &fx.session, &explain.statement, None).unwrap() {
        Bound::Request(r) => assert!(r.result_cache.is_none(), "EXPLAIN: {stmt}"),
        Bound::Done(_) => {}
    }
    let insert = parse("INSERT INTO T VALUES (1, 'x')").unwrap();
    match bind(
        &fx.cat,
        &fx.session,
        &insert.statement,
        Some("00000000-0000-0000-0000-000000000001".into()),
    )
    .unwrap()
    {
        Bound::Request(r) => assert!(r.result_cache.is_none()),
        Bound::Done(_) => {}
    }
    for sql in [
        "SELECT * FROM INFORMATION_SCHEMA.TABLES",
        "SELECT * FROM TABLE(RESULT_SCAN('00000000-0000-0000-0000-000000000001'))",
    ] {
        assert!(
            !fx.bind_request(sql).result_cache.unwrap().eligible,
            "{sql}"
        );
    }

    // ストリームとTime Travelは対象外。Time Travelは古い時点の束縛が成功しても除外する。
    fx.all("CREATE STREAM ST ON TABLE T");
    assert!(
        !fx.bind_request("SELECT ID FROM ST")
            .result_cache
            .unwrap()
            .eligible
    );
    let travel = parse("SELECT ID FROM T AT(OFFSET => 0)").unwrap();
    let bound = bind_with_history(
        &fx.cat,
        &fx.session,
        &travel.statement,
        None,
        &|_| Ok(()),
        &|_, _| {
            Ok(shirokuma_contracts::scope::HistoricalRead {
                started_ms: 1000,
                earliest_ms: 0,
                created_ms: 0,
                before: false,
                point: shirokuma_contracts::scope::HistoryPoint::Offset { seconds: 0 },
                schema_timeline: Vec::new(),
                snapshot_visibility: Vec::new(),
                pending_snapshots: Vec::new(),
            })
        },
        Some(1000),
    )
    .unwrap();
    match bound {
        Bound::Request(r) => {
            let cache = r.result_cache.expect("cache metadata");
            assert!(!cache.eligible);
        }
        Bound::Done(_) => panic!("Time Travel unexpectedly completed in bind"),
    }

    // 版が不明なテーブル（旧い記録）は再利用しない。
    fx.all("CREATE TABLE LEGACY (ID BIGINT)");
    assert!(
        !fx.bind_request("SELECT ID FROM LEGACY")
            .result_cache
            .unwrap()
            .eligible
    );
    let _ = t;
}
