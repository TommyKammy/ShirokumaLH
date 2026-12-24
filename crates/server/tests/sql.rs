//! SQL文の振り分けと実行（段階0の計画11の受け入れ条件）。`SHIROKUMA_CATALOG_URI` がなければ何もしない。
//!
//! ネイティブ版で `CREATE WAREHOUSE` → `USE WAREHOUSE` → `CREATE DATABASE` → `CREATE SCHEMA` →
//! `CREATE TABLE` → `GRANT` → `SHOW GRANTS` → `SELECT` が通る。

use std::sync::Arc;

use datafusion::arrow::array::{Array, AsArray, RecordBatch};
use datafusion::arrow::datatypes::{DataType, Decimal128Type};
use datafusion::arrow::ipc::reader::StreamReader;
use serde_json::{Value, json};
use shirokuma_engine::{Engine, EngineConfig};
use shirokuma_server::control::{ControlConfig, ControlPlane};

async fn start() -> Option<String> {
    if std::env::var("SHIROKUMA_CATALOG_URI").is_err() {
        eprintln!("SHIROKUMA_CATALOG_URI is not set; skipping");
        return None;
    }
    let engine = Arc::new(
        Engine::connect(&EngineConfig::from_env().unwrap())
            .await
            .unwrap(),
    );
    let control = Arc::new(
        ControlPlane::bootstrap(&ControlConfig {
            account: "TEST".into(),
            admin_user: "ADMIN".into(),
        })
        .unwrap(),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, shirokuma_server::router_with(engine, control))
            .await
            .unwrap();
    });
    Some(format!("http://{addr}"))
}

struct Client {
    http: reqwest::Client,
    base: String,
    session: String,
}

struct Reply {
    status: u16,
    route: Option<String>,
    capabilities: Option<String>,
    batches: Vec<RecordBatch>,
    error: Option<Value>,
}

impl Reply {
    fn ok(self, sql: &str) -> Reply {
        assert_eq!(self.status, 200, "{sql}: {:?}", self.error);
        self
    }

    /// 文字列の列の値（すべてのバッチ）。
    fn texts(&self, column: &str) -> Vec<Option<String>> {
        let mut out = Vec::new();
        for b in &self.batches {
            let i = b.schema().index_of(column).unwrap();
            let a = b.column(i);
            let a = a.as_string::<i32>();
            for r in 0..a.len() {
                out.push(a.is_valid(r).then(|| a.value(r).to_string()));
            }
        }
        out
    }

    fn rows(&self) -> usize {
        self.batches.iter().map(|b| b.num_rows()).sum()
    }
}

impl Client {
    async fn new(base: &str) -> Client {
        let http = reqwest::Client::new();
        let r: Value = http
            .post(format!("{base}/v1/sessions"))
            .json(&json!({ "user": "admin" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        Client {
            http,
            base: base.into(),
            session: r["session_id"].as_str().unwrap().to_string(),
        }
    }

    async fn sql_with(&self, sql: &str, scope: Option<Value>) -> Reply {
        let mut body = json!({ "session_id": self.session, "sql": sql });
        if let Some(s) = scope {
            body["scope"] = s;
        }
        let resp = self
            .http
            .post(format!("{}/v1/sql", self.base))
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = resp.status().as_u16();
        let header = |n: &str| {
            resp.headers()
                .get(n)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        };
        let route = header("x-shirokuma-route");
        let capabilities = header("x-shirokuma-capabilities");
        let bytes = resp.bytes().await.unwrap();
        if status != 200 {
            return Reply {
                status,
                route,
                capabilities,
                batches: vec![],
                error: serde_json::from_slice(&bytes).ok(),
            };
        }
        let batches = StreamReader::try_new(std::io::Cursor::new(bytes.to_vec()), None)
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        Reply {
            status,
            route,
            capabilities,
            batches,
            error: None,
        }
    }

    async fn sql(&self, sql: &str) -> Reply {
        self.sql_with(sql, None).await.ok(sql)
    }
}

#[tokio::test]
async fn stage0_statements_over_http() {
    let Some(base) = start().await else {
        return;
    };
    let c = Client::new(&base).await;

    let r = c.sql("USE ROLE ACCOUNTADMIN").await;
    assert_eq!(r.route.as_deref(), Some("control"));
    assert_eq!(
        r.texts("status"),
        [Some("Statement executed successfully.".into())]
    );

    let r = c
        .sql("CREATE WAREHOUSE wh WITH WAREHOUSE_SIZE = XSMALL")
        .await;
    assert_eq!(
        r.texts("status"),
        [Some("Warehouse WH successfully created.".into())]
    );
    assert_eq!(r.capabilities.as_deref(), Some("admin"));
    c.sql("USE WAREHOUSE wh").await;
    c.sql("CREATE DATABASE sales").await;
    c.sql("CREATE SCHEMA sales.raw").await;
    let r = c
        .sql("CREATE TABLE orders (id NUMBER NOT NULL, region VARCHAR, email VARCHAR)")
        .await;
    assert_eq!(
        r.texts("status"),
        [Some("Table ORDERS successfully created.".into())]
    );
    c.sql("CREATE ROLE analyst").await;
    c.sql("GRANT ROLE analyst TO USER admin").await;
    c.sql("GRANT USAGE ON WAREHOUSE wh TO ROLE analyst").await;
    c.sql("GRANT USAGE ON DATABASE sales TO ROLE analyst").await;
    c.sql("GRANT USAGE ON SCHEMA sales.raw TO ROLE analyst")
        .await;
    c.sql("GRANT SELECT ON TABLE sales.raw.orders TO ROLE analyst")
        .await;

    let r = c.sql("SHOW GRANTS ON TABLE orders").await;
    assert_eq!(r.route.as_deref(), Some("control"));
    assert_eq!(
        r.texts("privilege"),
        [Some("OWNERSHIP".into()), Some("SELECT".into())]
    );
    assert_eq!(
        r.texts("grantee_name"),
        [Some("ACCOUNTADMIN".into()), Some("ANALYST".into())]
    );
    assert_eq!(
        r.batches[0]
            .schema()
            .field_with_name("created_on")
            .unwrap()
            .data_type(),
        &DataType::Timestamp(
            datafusion::arrow::datatypes::TimeUnit::Microsecond,
            Some("UTC".into())
        )
    );

    let r = c
        .sql("insert into orders (id, region, email) values (1, 'east', 'a@example.com'), (2, 'west', 'b@example.com')")
        .await;
    assert_eq!(r.route.as_deref(), Some("warehouse"));
    assert_eq!(r.capabilities.as_deref(), Some("write"));

    let r = c.sql("SELECT id, region FROM orders ORDER BY id").await;
    assert_eq!(r.route.as_deref(), Some("warehouse"));
    assert_eq!(r.capabilities.as_deref(), Some("read"));
    assert_eq!(r.rows(), 2);
    assert_eq!(
        r.texts("REGION"),
        [Some("east".into()), Some("west".into())]
    );
    let ids = r.batches[0].column(0).as_primitive::<Decimal128Type>();
    assert_eq!(ids.value(0), 1);

    // SHOW・DESCRIBE はウェアハウスを使わない。
    let r = c.sql("SHOW TABLES").await;
    assert_eq!(r.route.as_deref(), Some("control"));
    assert_eq!(r.texts("name"), [Some("ORDERS".into())]);
    // 宣言した列の名前でビューを読める。
    c.sql("CREATE VIEW renamed (ident, area) AS SELECT id, region FROM orders")
        .await;
    let r = c.sql("SELECT area FROM renamed WHERE ident = 2").await;
    assert_eq!(r.texts("AREA"), [Some("west".into())]);
    c.sql("CREATE VIEW counted (n) AS SELECT * FROM (SELECT count(*) FROM orders) AS x")
        .await;
    let r = c.sql("SELECT n FROM counted").await;
    assert_eq!(r.rows(), 1);
    let r = c
        .sql("SELECT CURRENT_DATABASE() AS d, CURRENT_SCHEMA() AS s")
        .await;
    assert_eq!(r.texts("D"), [Some("SALES".into())]);
    assert_eq!(r.texts("S"), [Some("RAW".into())]);
    // 主ロールが取り消されても、`USE ROLE` で別のロールへ切り替えられる。
    c.sql("CREATE ROLE temp_role").await;
    c.sql("GRANT ROLE temp_role TO USER admin").await;
    c.sql("USE ROLE temp_role").await;
    let other = Client {
        http: reqwest::Client::new(),
        base: c.base.clone(),
        session: Client::new(&c.base).await.session,
    };
    other.sql("USE ROLE ACCOUNTADMIN").await;
    other.sql("REVOKE ROLE temp_role FROM USER admin").await;
    c.sql("USE ROLE ACCOUNTADMIN").await;
    let r = c.sql("DESCRIBE TABLE orders").await;
    assert_eq!(
        r.texts("name"),
        [
            Some("ID".into()),
            Some("REGION".into()),
            Some("EMAIL".into())
        ]
    );
}

#[tokio::test]
async fn policies_views_and_token_scope_over_http() {
    let Some(base) = start().await else {
        return;
    };
    let c = Client::new(&base).await;
    for sql in [
        "USE ROLE ACCOUNTADMIN",
        "CREATE WAREHOUSE wh",
        "CREATE DATABASE d",
        "CREATE SCHEMA d.s",
        "CREATE TABLE people (id INT, region VARCHAR, email VARCHAR)",
        "INSERT INTO people VALUES (1, 'east', 'a@example.com'), (2, 'west', 'b@example.com')",
        "CREATE TABLE region_map (role_name VARCHAR, region VARCHAR)",
        "INSERT INTO region_map VALUES ('ANALYST', 'east')",
        "CREATE MASKING POLICY mask_email AS (val VARCHAR) RETURNS VARCHAR -> CASE WHEN CURRENT_ROLE() = 'ACCOUNTADMIN' THEN val ELSE '***' END",
        "CREATE ROW ACCESS POLICY by_region AS (r VARCHAR) RETURNS BOOLEAN -> CURRENT_ROLE() = 'ACCOUNTADMIN' OR EXISTS (SELECT 1 FROM region_map m WHERE m.role_name = CURRENT_ROLE() AND m.region = r)",
        "ALTER TABLE people MODIFY COLUMN email SET MASKING POLICY mask_email",
        "ALTER TABLE people ADD ROW ACCESS POLICY by_region ON (region)",
        "CREATE VIEW people_v AS SELECT id, email FROM people",
        "CREATE ROLE analyst",
        "GRANT ROLE analyst TO USER admin",
        "GRANT USAGE ON WAREHOUSE wh TO ROLE analyst",
        "GRANT USAGE ON DATABASE d TO ROLE analyst",
        "GRANT USAGE ON SCHEMA d.s TO ROLE analyst",
        "GRANT SELECT ON VIEW people_v TO ROLE analyst",
    ] {
        c.sql(sql).await;
    }
    let r = c.sql("SELECT email FROM people ORDER BY id").await;
    assert_eq!(
        r.texts("EMAIL"),
        [Some("a@example.com".into()), Some("b@example.com".into())]
    );
    // 分析者はビュー越しに読む。マスクと行アクセスは分析者のロールで評価する。
    c.sql("USE ROLE analyst").await;
    let r = c.sql("SELECT id, email FROM people_v").await;
    assert_eq!(r.rows(), 1);
    assert_eq!(r.texts("EMAIL"), [Some("***".into())]);

    // トークンのスコープ（計画08）: 読取だけのスコープでは、書込・管理の文を拒否する。
    let read_only = Some(json!(["read"]));
    let r = c
        .sql_with("SELECT id FROM people_v", read_only.clone())
        .await;
    assert_eq!(r.status, 200, "{:?}", r.error);
    let r = c
        .sql_with(
            "INSERT INTO people VALUES (3, 'east', 'c')",
            read_only.clone(),
        )
        .await;
    assert_eq!(r.status, 403);
    assert_eq!(r.error.unwrap()["code"], "INSUFFICIENT_PRIVILEGES");
    let r = c.sql_with("CREATE ROLE r2", read_only.clone()).await;
    assert_eq!(r.status, 403);
    let r = c.sql_with("SHOW TABLES", read_only).await;
    assert_eq!(r.status, 200);
    // 分類のない文は拒否する。
    let r = c.sql_with("CALL p()", None).await;
    assert_eq!(r.status, 501);
}

#[tokio::test]
async fn stream_sql_over_http() {
    let Some(base) = start().await else {
        return;
    };
    let c = Client::new(&base).await;
    for sql in [
        "USE ROLE ACCOUNTADMIN",
        "CREATE WAREHOUSE wh",
        "CREATE DATABASE d",
        "CREATE SCHEMA d.s",
        "CREATE TABLE src (id BIGINT, v VARCHAR)",
        "CREATE TABLE dst (id BIGINT, v VARCHAR)",
        "INSERT INTO src VALUES (1, 'a')",
        "CREATE STREAM s ON TABLE src APPEND_ONLY = TRUE",
    ] {
        c.sql(sql).await;
    }
    let r = c.sql("SELECT SYSTEM$STREAM_HAS_DATA('s')").await;
    assert_eq!(r.rows(), 1);
    assert!(!r.batches[0].column(0).as_boolean().value(0));
    assert_eq!(c.sql("SELECT v FROM s").await.rows(), 0);

    c.sql("INSERT INTO src VALUES (2, 'b')").await;
    c.sql("UPDATE src SET v = 'bb' WHERE id = 2").await;
    let r = c
        .sql("SELECT v, METADATA$ACTION, METADATA$ISUPDATE FROM s")
        .await;
    assert_eq!(r.texts("V"), [Some("b".into())]);
    assert_eq!(r.texts("METADATA$ACTION"), [Some("INSERT".into())]);
    assert!(!r.batches[0].column(2).as_boolean().value(0));
    let r = c.sql("SELECT SYSTEM$STREAM_HAS_DATA('s')").await;
    assert!(r.batches[0].column(0).as_boolean().value(0));

    let r = c.sql("INSERT INTO dst SELECT id, v FROM s").await;
    assert_eq!(r.route.as_deref(), Some("warehouse"));
    let r = c.sql("SELECT v FROM dst").await;
    assert_eq!(r.texts("V"), [Some("b".into())]);
    assert_eq!(c.sql("SELECT v FROM s").await.rows(), 0);
    let r = c.sql("SELECT SYSTEM$STREAM_HAS_DATA('s')").await;
    assert!(!r.batches[0].column(0).as_boolean().value(0));
}

#[tokio::test]
async fn variant_sql_over_http() {
    let Some(base) = start().await else {
        return;
    };
    let c = Client::new(&base).await;
    for sql in [
        "USE ROLE ACCOUNTADMIN",
        "USE SECONDARY ROLES NONE",
        "CREATE WAREHOUSE vwh",
        "USE WAREHOUSE vwh",
        "CREATE DATABASE vdb",
        "CREATE SCHEMA vdb.s",
        "USE SCHEMA vdb.s",
        "CREATE TABLE events (id BIGINT, payload VARIANT)",
        "INSERT INTO events VALUES (1, PARSE_JSON('{\"user\":{\"name\":\"Ada\"},\"items\":[10,20]}'))",
    ] {
        c.sql(sql).await.ok(sql);
    }
    let r = c
        .sql("SELECT payload:user.name::VARCHAR AS name, payload:items[0]::BIGINT AS first FROM events")
        .await
        .ok("variant path");
    assert_eq!(r.texts("NAME"), [Some("Ada".into())]);
    assert_eq!(
        r.batches[0]
            .column(1)
            .as_any()
            .downcast_ref::<datafusion::arrow::array::Int64Array>()
            .unwrap()
            .value(0),
        10
    );
    let r = c
        .sql("SELECT f.index, f.value FROM events e, LATERAL FLATTEN(INPUT => e.payload:items) f ORDER BY f.index")
        .await
        .ok("variant flatten");
    assert_eq!(r.rows(), 2);
    assert_eq!(r.texts("VALUE"), [Some("10".into()), Some("20".into())]);
    let r = c
        .sql("SELECT TRY_PARSE_JSON('{bad') AS x, IS_NULL_VALUE(PARSE_JSON('null')) AS n")
        .await
        .ok("variant functions");
    assert!(r.batches[0].column(1).as_boolean().value(0));
}
