//! WAP の内部エンジン HTTP 経路（仕様書 §9.13.4）。
//! `SHIROKUMA_CATALOG_URI` が設定されていなければ何もしない。
use std::sync::Arc;

use serde_json::{Value, json};
use shirokuma_engine::{Engine, EngineConfig};

async fn start() -> Option<(String, tokio::task::JoinHandle<()>)> {
    if std::env::var("SHIROKUMA_CATALOG_URI").is_err() {
        eprintln!("SHIROKUMA_CATALOG_URI is not set; skipping WAP server tests");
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

#[tokio::test]
async fn wap_engine_endpoints_inspect_reconcile_and_validate_bodies() {
    let Some((base, server)) = start().await else {
        return;
    };
    let http = reqwest::Client::new();
    let ns = format!("d_{:032x}", uuid::Uuid::now_v7().as_u128());
    let table = format!("t_{:032x}", uuid::Uuid::now_v7().as_u128());
    let create = http
        .post(format!("{base}/v1/tables"))
        .json(&json!({
            "namespace": ns,
            "table": table,
            "operation_id": op(),
            "columns": [{"name": "ID", "logical_type": "BIGINT"}, {"name": "V", "logical_type": "VARCHAR"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(create.status(), 201, "{}", create.text().await.unwrap());

    let operation = op();
    let inspect = http
        .post(format!("{base}/v1/operations/insert"))
        .json(&json!({
            "stage": "inspect",
            "operation": operation,
            "namespace": ns,
            "table": table
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(inspect.status(), 200);
    let pin: Value = inspect.json().await.unwrap();
    let table_uuid = pin["table_uuid"].as_str().unwrap().to_string();
    assert!(!table_uuid.is_empty());
    assert!(pin["snapshot_id"].is_null());
    assert!(!pin["prefixes"].as_array().unwrap().is_empty());

    let branch = format!("wap_{:032x}", uuid::Uuid::now_v7().as_u128());
    let reconcile = http
        .post(format!("{base}/v1/operations/insert"))
        .json(&json!({
            "stage": "reconcile_wap",
            "kind": "write",
            "operation": operation,
            "namespace": ns,
            "table": table,
            "table_uuid": table_uuid,
            "branch": branch,
            "base_snapshot": null
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        reconcile.status(),
        200,
        "{}",
        reconcile.text().await.unwrap_or_default()
    );
    let reply: Value = reconcile.json().await.unwrap();
    let proof: Value = serde_json::from_str(reply["proof"].as_str().unwrap()).unwrap();
    assert_eq!(proof["kind"], "unknown");

    // A body without the required WAP table assertion and snapshot evidence is refused.
    let bad_send = http
        .post(format!("{base}/v1/operations/insert"))
        .json(&json!({
            "stage": "send_wap",
            "operation": operation,
            "kind": "write",
            "namespace": ns,
            "table": table,
            "table_uuid": table_uuid,
            "branch": branch,
            "body": "{\"requirements\":[],\"updates\":[]}"
        }))
        .send()
        .await
        .unwrap();
    assert!(!bad_send.status().is_success());

    let wrong_uuid = http
        .post(format!("{base}/v1/operations/insert"))
        .json(&json!({
            "stage": "prepare_wap_discard",
            "operation": operation,
            "namespace": ns,
            "table": table,
            "table_uuid": "00000000-0000-4000-8000-000000000000",
            "branch": branch,
            "candidate_snapshot": "100"
        }))
        .send()
        .await
        .unwrap();
    assert!(!wrong_uuid.status().is_success());

    let missing_branch = http
        .post(format!("{base}/v1/operations/insert"))
        .json(&json!({
            "stage": "audit_wap",
            "operation": operation,
            "namespace": ns,
            "table": table,
            "table_uuid": table_uuid,
            "branch": branch,
            "snapshot_id": "100"
        }))
        .send()
        .await
        .unwrap();
    assert!(!missing_branch.status().is_success());

    server.abort();
}
