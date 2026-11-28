//! ネイティブ版のエンジンサーバー（段階0の計画03）。設定は環境変数（`deploy/native/env.sh` を参照）。
//!
//! `SHIROKUMA_LISTEN`（既定 `127.0.0.1:8080`）で待ち受ける。

use std::sync::Arc;

use shirokuma_engine::{Engine, EngineConfig};

#[tokio::main]
async fn main() {
    let config = match EngineConfig::from_env() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("shirokuma-server: {e}");
            std::process::exit(2);
        }
    };
    let engine = match Engine::connect(&config).await {
        Ok(e) => Arc::new(e),
        Err(e) => {
            eprintln!("shirokuma-server: cannot connect to the catalog: {e}");
            std::process::exit(1);
        }
    };
    let listen = std::env::var("SHIROKUMA_LISTEN").unwrap_or_else(|_| "127.0.0.1:8080".into());
    let listener = tokio::net::TcpListener::bind(&listen)
        .await
        .unwrap_or_else(|e| {
            eprintln!("shirokuma-server: cannot listen on {listen}: {e}");
            std::process::exit(1);
        });
    eprintln!(
        "shirokuma-server {} listening on {listen}",
        shirokuma_core::VERSION
    );
    axum::serve(listener, shirokuma_server::router(engine))
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
        .unwrap_or_else(|e| eprintln!("shirokuma-server: {e}"));
}
