//! `--max-lifetime` の結合テスト（計画06b、`docs/ops/cloudflare-cost-guard.md` §3.3）。カタログは要らない。

use std::time::{Duration, Instant};

use axum::Router;
use axum::routing::get;
use shirokuma_server::lifecycle::{self, Exit};

async fn listener() -> (tokio::net::TcpListener, String) {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    (l, format!("http://{addr}"))
}

#[tokio::test]
async fn lifetime_expiry_aborts_in_flight_requests() {
    let (l, base) = listener().await;
    // 終わらないクエリの代わり。グレースフルな停止ならこの要求を待ってしまう。
    let router = Router::new().route(
        "/slow",
        get(|| async {
            tokio::time::sleep(Duration::from_secs(30)).await;
            "done"
        }),
    );
    let started = Instant::now();
    let server = tokio::spawn(lifecycle::serve(
        l,
        router,
        Some(Duration::from_millis(500)),
        std::future::pending(),
    ));
    let client = tokio::spawn(async move { reqwest::get(format!("{base}/slow")).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!client.is_finished(), "the slow request must be in flight");

    let exit = server.await.unwrap().unwrap();
    assert_eq!(exit, Exit::LifetimeExpired);
    // 0以外だと、restart=on-failure で再起動される（lifecycle::Exit::code）
    assert_eq!(exit.code(), 0);
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn signal_stops_gracefully_before_the_lifetime() {
    let (l, base) = listener().await;
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(lifecycle::serve(
        l,
        lifecycle::standby_router(),
        Some(Duration::from_secs(60)),
        async {
            let _ = rx.await;
        },
    ));
    let health = reqwest::get(format!("{base}/healthz")).await.unwrap();
    assert_eq!(health.text().await.unwrap(), "ok");
    let other = reqwest::get(format!("{base}/v1/sql")).await.unwrap();
    assert_eq!(other.status(), 503);

    tx.send(()).unwrap();
    let exit = tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(exit, Exit::Signal);
    assert_eq!(exit.code(), 0);
}

#[tokio::test]
async fn lifetime_covers_a_catalog_that_never_answers() {
    // 接続は受けるが応答しないカタログ。起動時の接続で止まっても、寿命で終わる。
    let catalog = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let uri = format!("http://{}/catalog", catalog.local_addr().unwrap());
    let hold = tokio::spawn(async move {
        let mut conns = Vec::new();
        loop {
            let (c, _) = catalog.accept().await.unwrap();
            conns.push(c);
        }
    });
    let started = Instant::now();
    let out = tokio::process::Command::new(env!("CARGO_BIN_EXE_shirokuma-server"))
        .args(["--max-lifetime", "2"])
        .env("SHIROKUMA_CATALOG_URI", uri)
        .env("SHIROKUMA_LISTEN", "127.0.0.1:0")
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(Duration::from_secs(20), out)
        .await
        .expect("the server must exit by its lifetime")
        .unwrap();
    hold.abort();
    assert_eq!(out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&out.stderr).contains("max lifetime reached during startup"));
    assert!(started.elapsed() >= Duration::from_secs(2));
}
