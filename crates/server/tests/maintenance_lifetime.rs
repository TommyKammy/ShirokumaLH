//! `--gc-http` の保守専用ライフタイムの結合試験。
//!
//! 外部には接続せず、ループバックの模擬カタログと実バイナリだけを使う。

use std::process::Stdio;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};

use axum::{
    Json, Router,
    extract::State,
    response::{IntoResponse, Response},
};
use serde_json::json;
use tokio::{
    net::TcpListener,
    sync::{Notify, oneshot},
};

const TOKEN: &str = "0123456789abcdef0123456789abcdef01234567";
/// macOS の初回起動を含む、バイナリが起動待ちへ到達するまでの上限。
const STARTUP_LIMIT: Duration = Duration::from_secs(20);

fn command(args: &[&str], catalog_uri: &str) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_shirokuma-server"));
    cmd.args(args)
        .env_clear()
        .env("SHIROKUMA_CATALOG_URI", catalog_uri)
        .env("SHIROKUMA_GC_BUCKET", "warehouse")
        .env("SHIROKUMA_GC_TOKEN", TOKEN)
        .env("SHIROKUMA_S3_ACCESS_KEY_ID", "test-access")
        .env("SHIROKUMA_S3_SECRET_ACCESS_KEY", "test-secret")
        .env("SHIROKUMA_S3_ENDPOINT", "http://127.0.0.1:9")
        .env("SHIROKUMA_S3_PATH_STYLE", "true")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    cmd
}

struct HangingCatalog {
    uri: String,
    connected: oneshot::Receiver<Instant>,
    task: tokio::task::JoinHandle<()>,
}

/// 接続は受けるが応答しないローカルの模擬カタログ。初回接続時刻を通知する。
async fn hanging_catalog() -> HangingCatalog {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (connected_tx, connected_rx) = oneshot::channel();
    let task = tokio::spawn(async move {
        let mut held = Vec::new();
        let mut connected_tx = Some(connected_tx);
        loop {
            let Ok((conn, _)) = listener.accept().await else {
                break;
            };
            if let Some(tx) = connected_tx.take() {
                let _ = tx.send(Instant::now());
            }
            held.push(conn);
        }
    });
    HangingCatalog {
        uri: format!("http://{addr}/catalog"),
        connected: connected_rx,
        task,
    }
}

#[tokio::test]
async fn startup_wait_is_hard_stopped_by_maintenance_lifetime() {
    let HangingCatalog {
        uri,
        connected,
        task,
    } = hanging_catalog().await;
    let mut cmd = command(&["--gc-http", "--max-lifetime", "1"], &uri);
    cmd.stdout(Stdio::null()).stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    // 初回バイナリ起動の待ちは寿命の計測に混ぜず、接続待ちへの到達を別の上限で確認する。
    let connected_at = tokio::time::timeout(STARTUP_LIMIT, connected)
        .await
        .expect(
            "the maintenance process must reach the catalog connection within the startup limit",
        )
        .expect("the mock catalog must observe the connection");
    assert!(
        child.try_wait().unwrap().is_none(),
        "the maintenance process exited as soon as it reached the catalog connection"
    );
    let out = tokio::time::timeout(Duration::from_secs(5), child.wait_with_output())
        .await
        .expect("the maintenance process must exit by its lifetime")
        .unwrap();
    let exited_at = Instant::now();
    task.abort();
    assert_eq!(out.status.code(), Some(0));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("maintenance max lifetime reached"),
        "{stderr}"
    );
    // 接続待ちに到達した後、1秒設定ですぐ終わらず、期限どおりに終了することを接続時刻から測る。
    let waited = exited_at.duration_since(connected_at);
    assert!(
        waited >= Duration::from_millis(500),
        "the maintenance process exited too early after reaching the startup wait: {waited:?}"
    );
    assert!(
        waited < Duration::from_secs(3),
        "the maintenance process was not stopped by its 1s lifetime: {waited:?}"
    );
}

#[tokio::test]
async fn standalone_gc_http_without_lifetime_remains_compatible() {
    let HangingCatalog {
        uri,
        connected,
        task,
    } = hanging_catalog().await;
    let mut cmd = command(&["--gc-http"], &uri);
    cmd.stdout(Stdio::null()).stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    tokio::time::timeout(STARTUP_LIMIT, connected)
        .await
        .expect("standalone --gc-http must reach the catalog connection within the startup limit")
        .expect("the mock catalog must observe the connection");
    tokio::time::sleep(Duration::from_millis(500)).await;
    let status = child.try_wait().unwrap();
    if status.is_none() {
        child.start_kill().unwrap();
        let _ = child.wait().await;
    }
    task.abort();
    assert!(
        status.is_none(),
        "standalone --gc-http must keep waiting without a lifetime: {status:?}"
    );
}

#[tokio::test]
async fn rejects_malformed_maintenance_lifetime_arguments() {
    for args in [
        vec!["--gc-http", "--max-lifetime"],
        vec!["--gc-http", "--max-lifetime", "0"],
        vec!["--gc-http", "--max-lifetime", "-1"],
        vec!["--gc-http", "--max-lifetime", "1.5"],
        vec!["--gc-http", "--max-lifetime", "seconds"],
        vec!["--gc-http", "--max-lifetime=0"],
        vec!["--gc-http", "--max-lifetime", "60", "--extra"],
        vec!["--gc-http", "--max-lifetime", "60", "--max-lifetime", "61"],
        vec!["--gc-http", "unexpected"],
        vec!["--gc-worker", "--max-lifetime", "60"],
        vec!["--task-worker", "--max-lifetime", "60"],
        vec!["--max-lifetime", "60", "--gc-http"],
    ] {
        let mut cmd = command(&args, "http://127.0.0.1:1");
        cmd.stdout(Stdio::null()).stderr(Stdio::piped());
        let out = cmd.output().await.unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {stderr}");
        assert!(!stderr.contains("Maintenance worker stopped"), "{stderr}");
    }
}

struct CatalogState {
    requests: AtomicUsize,
    reached: Notify,
}

/// 最初の `/v1/config` だけ応答し、次のカタログ要求は保留して返さない模擬カタログ。
async fn configured_catalog(State(state): State<Arc<CatalogState>>) -> Response {
    if state.requests.fetch_add(1, Ordering::SeqCst) == 0 {
        Json(json!({"overrides": {}, "defaults": {}})).into_response()
    } else {
        state.reached.notify_one();
        std::future::pending::<Response>().await
    }
}

#[tokio::test]
async fn in_flight_gc_request_is_hard_stopped_by_maintenance_lifetime() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let catalog_addr = listener.local_addr().unwrap();
    let state = Arc::new(CatalogState {
        requests: AtomicUsize::new(0),
        reached: Notify::new(),
    });
    let app = Router::new()
        .fallback(configured_catalog)
        .with_state(state.clone());
    let catalog_task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let catalog_uri = format!("http://{catalog_addr}");

    let gc_port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let listen = format!("127.0.0.1:{gc_port}");
    let mut cmd = command(&["--gc-http", "--max-lifetime", "2"], &catalog_uri);
    cmd.env("SHIROKUMA_GC_LISTEN", &listen)
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let child = cmd.spawn().unwrap();

    let deadline = Instant::now() + STARTUP_LIMIT;
    loop {
        if tokio::net::TcpStream::connect(&listen).await.is_ok() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the maintenance server did not listen"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let ready_at = Instant::now();

    let body = json!({
        "stage": "plan",
        "inventory": {
            "generation": 1,
            "targets": [{
                "namespace": format!("d_{}", "0".repeat(32)),
                "table": format!("t_{}", "0".repeat(32)),
                "identity": "00000000-0000-0000-0000-000000000001",
                "retired": false,
                "cutoff_ms": null,
                "retain_zero": false,
                "pins": []
            }],
            "roots": [],
            "protected_prefixes": []
        }
    });
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let request_task = tokio::spawn({
        let url = format!("http://{listen}/gc");
        let token = TOKEN.to_string();
        async move {
            client
                .post(&url)
                .header("authorization", format!("Bearer {token}"))
                .json(&body)
                .send()
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(5), state.reached.notified())
        .await
        .expect("the gc handler must wait on the catalog");
    assert!(state.requests.load(Ordering::SeqCst) >= 2);

    let out = tokio::time::timeout(Duration::from_secs(6), child.wait_with_output())
        .await
        .expect("the maintenance process must exit by its lifetime")
        .unwrap();
    let exited_at = Instant::now();
    request_task.abort();
    catalog_task.abort();
    assert_eq!(out.status.code(), Some(0));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("maintenance max lifetime reached"),
        "{stderr}"
    );
    // 待受開始（起動完了）から測り、処理中の2秒設定が早期にも遅延にもならないことを確認する。
    let waited = exited_at.duration_since(ready_at);
    assert!(
        waited >= Duration::from_secs(1),
        "the maintenance process exited too early during processing: {waited:?}"
    );
    assert!(
        waited < Duration::from_secs(4),
        "the maintenance process was not stopped by its 2s lifetime during processing: {waited:?}"
    );
}
