//! HTTPとArrow IPCの結合テスト（段階0の計画03の受け入れ条件）。`SHIROKUMA_CATALOG_URI` がなければ何もしない。

use std::sync::Arc;

use datafusion::arrow::array::{AsArray, RecordBatch};
use datafusion::arrow::datatypes::Int64Type;
use datafusion::arrow::ipc::reader::StreamReader;
use serde_json::{Value, json};
use shirokuma_engine::{Engine, EngineConfig};

async fn start() -> Option<(String, tokio::task::JoinHandle<()>)> {
    if std::env::var("SHIROKUMA_CATALOG_URI").is_err() {
        eprintln!("SHIROKUMA_CATALOG_URI is not set; skipping");
        return None;
    }
    let engine = Arc::new(
        Engine::connect(&EngineConfig::from_env().unwrap())
            .await
            .unwrap(),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        axum::serve(listener, shirokuma_server::router(engine))
            .await
            .unwrap();
    });
    Some((format!("http://{addr}"), handle))
}

fn op() -> String {
    uuid::Uuid::now_v7().to_string()
}

fn decode(bytes: &[u8]) -> Vec<RecordBatch> {
    StreamReader::try_new(std::io::Cursor::new(bytes.to_vec()), None)
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
}

async fn statement(http: &reqwest::Client, base: &str, body: Value) -> reqwest::Response {
    http.post(format!("{base}/v1/statements"))
        .json(&body)
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn create_insert_select_over_http_and_after_a_server_restart() {
    let Some((base, server)) = start().await else {
        return;
    };
    let http = reqwest::Client::new();
    assert_eq!(
        http.get(format!("{base}/healthz"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
        "ok"
    );
    let info: Value = http
        .get(format!("{base}/v1/catalog"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(info["idempotency_key_lifetime"], "PT30M");

    let ns = format!("d_{:032x}", uuid::Uuid::now_v7().as_u128());
    let table = format!("t_{:032x}", uuid::Uuid::now_v7().as_u128());
    let created = http
        .post(format!("{base}/v1/tables"))
        .json(&json!({
            "namespace": ns, "table": table, "operation_id": op(),
            "columns": [{"name": "ID", "logical_type": "BIGINT"}, {"name": "AMOUNT", "logical_type": "NUMBER(10,2)"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 201, "{}", created.text().await.unwrap());

    let bindings = json!([{ "name": "SALES.CORE.ORDERS", "namespace": ns, "table": table }]);
    let ins = statement(
        &http,
        &base,
        json!({
            "sql": "INSERT INTO SALES.CORE.ORDERS VALUES (1, 10.50), (2, 20.25)",
            "bindings": bindings, "operation_id": op()
        }),
    )
    .await;
    assert_eq!(ins.status(), 200, "{}", ins.text().await.unwrap());
    assert!(ins.headers().contains_key("x-shirokuma-committed-snapshot"));
    // 書いたファイルのバイト数（保存量の上限。仕様書 §6.4）。
    let added: u64 = ins.headers()["x-shirokuma-added-bytes"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!(added > 0);

    let sel = statement(
        &http,
        &base,
        json!({
            "sql": "SELECT ID, SUM(ID) AS S FROM SALES.CORE.ORDERS GROUP BY ID ORDER BY ID",
            "bindings": bindings
        }),
    )
    .await;
    if sel.status() != 200 {
        panic!("{}", sel.text().await.unwrap());
    }
    assert_eq!(
        sel.headers()["content-type"],
        shirokuma_server::ARROW_STREAM
    );
    let pinned: Value =
        serde_json::from_str(sel.headers()["x-shirokuma-pinned"].to_str().unwrap()).unwrap();
    assert!(pinned[0]["version"]["snapshot_id"].is_number());
    let batches = decode(&sel.bytes().await.unwrap());
    let ids: Vec<i64> = batches
        .iter()
        .flat_map(|b| b.column(0).as_primitive::<Int64Type>().values().to_vec())
        .collect();
    assert_eq!(ids, vec![1, 2]);
    assert_eq!(
        batches[0].schema().field(1).data_type(),
        &datafusion::arrow::datatypes::DataType::Decimal128(38, 0),
        "SUM(整数) は NUMBER(38,0)"
    );

    // エラーは { code, sqlstate, message }。
    let bad = statement(
        &http,
        &base,
        json!({ "sql": "SELECT 9223372036854775807 + 1" }),
    )
    .await;
    assert_eq!(bad.status(), 400);
    let err: Value = bad.json().await.unwrap();
    assert_eq!(err["code"], "NUMERIC_VALUE_OUT_OF_RANGE");
    assert_eq!(err["sqlstate"], "22003");

    // サーバーを止めて、別のサーバーで読む。
    server.abort();
    let _ = server.await;
    let (base2, server2) = start().await.unwrap();
    let again = statement(
        &http,
        &base2,
        json!({
            "sql": "SELECT ID FROM SALES.CORE.ORDERS ORDER BY ID", "bindings": bindings
        }),
    )
    .await;
    let batches = decode(&again.bytes().await.unwrap());
    let ids: Vec<i64> = batches
        .iter()
        .flat_map(|b| b.column(0).as_primitive::<Int64Type>().values().to_vec())
        .collect();
    assert_eq!(ids, vec![1, 2]);
    server2.abort();
}
