//! ネイティブ版のエンジンサーバー（段階0の計画03）。設定は環境変数（`deploy/native/env.sh` を参照）。
//!
//! `SHIROKUMA_LISTEN`（既定 `127.0.0.1:8080`）で待ち受ける。
//!
//! 引数（計画06b）:
//! - `--max-lifetime <秒>`: 起動からこの時間が経ったら、処理中のクエリを打ち切って終了する（終了コード0。lifecycle::Exit::code）。
//! - `--gc-http [--max-lifetime <秒>]`: 保守専用HTTPプロセス。寿命を渡すと起動待ち・処理中でも期限でプロセスを終了する（終了コード0）。
//!   寿命なしの `--gc-http` は従来の外部経路として互換のまま。
//!
//! `SHIROKUMA_CATALOG_URI` がなければ、生存確認だけに答える待機の状態で起動する（Containerの起動の確認用）。

mod gc;
use std::sync::Arc;
use std::time::Instant;

use shirokuma_engine::{Engine, EngineConfig};
use shirokuma_server::lifecycle;

async fn clone_once() -> Result<(), Box<dyn std::error::Error>> {
    let engine = Engine::connect(&EngineConfig::from_env()?).await?;
    let step = serde_json::from_reader(std::io::stdin())?;
    println!("{}", engine.clone_reply(step).await);
    Ok(())
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("--clone") {
        if clone_once().await.is_err() {
            std::process::exit(1);
        }
        return;
    }
    if let Some(mode) = args.first().map(String::as_str)
        && matches!(mode, "--gc-worker" | "--gc-http" | "--task-worker")
    {
        let started = Instant::now();
        let lifetime = if mode == "--gc-http" {
            match lifecycle::parse_maintenance_args(&args[1..]) {
                Ok(lifetime) => lifetime,
                Err(e) => {
                    eprintln!("shirokuma-server: {e}");
                    std::process::exit(2);
                }
            }
        } else {
            if let Some(arg) = args.get(1) {
                eprintln!("shirokuma-server: unknown argument: {arg}");
                std::process::exit(2);
            }
            None
        };
        // 保守専用の独立寿命。待受前の接続待ちでも処理中の要求でも、期限でプロセスを終える。
        if let Some(limit) = lifetime {
            let remaining = limit.saturating_sub(started.elapsed());
            tokio::spawn(async move {
                tokio::time::sleep(remaining).await;
                eprintln!(
                    "shirokuma-server: maintenance max lifetime reached after {}s; exiting",
                    limit.as_secs()
                );
                std::process::exit(lifecycle::Exit::LifetimeExpired.code());
            });
        }
        let result = if mode == "--task-worker" {
            gc::task_worker().await
        } else {
            gc::run(mode == "--gc-http").await
        };
        if let Err(e) = result {
            eprintln!("Maintenance worker stopped: {e}");
            std::process::exit(1);
        }
        return;
    }
    let started = Instant::now();
    let opts = match lifecycle::parse_args(args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("shirokuma-server: {e}");
            std::process::exit(2);
        }
    };
    // カタログへの接続など、待ち受けを始める前の待ちも寿命に含める。接続が返らなくても期限で終わる。
    if let Some(limit) = opts.max_lifetime {
        tokio::spawn(async move {
            tokio::time::sleep(limit).await;
            eprintln!("shirokuma-server: max lifetime reached during startup; exiting");
            std::process::exit(lifecycle::Exit::LifetimeExpired.code());
        });
    }
    // メモリの上限などの設定の誤りを、最初のクエリではなく起動で見つける（計画06c）。
    if let Err(e) = shirokuma_engine::runtime::init() {
        eprintln!("shirokuma-server: {e}");
        std::process::exit(2);
    }
    let router = if std::env::var("SHIROKUMA_CATALOG_URI").is_ok_and(|v| !v.is_empty()) {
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
        shirokuma_server::router(engine)
    } else {
        eprintln!("shirokuma-server: SHIROKUMA_CATALOG_URI is not set; serving /healthz only");
        lifecycle::standby_router()
    };
    let listen = std::env::var("SHIROKUMA_LISTEN").unwrap_or_else(|_| "127.0.0.1:8080".into());
    let listener = tokio::net::TcpListener::bind(&listen)
        .await
        .unwrap_or_else(|e| {
            eprintln!("shirokuma-server: cannot listen on {listen}: {e}");
            std::process::exit(1);
        });
    // 寿命は起動の時点から数える（カタログへの接続の時間も含める）。
    let remaining = opts
        .max_lifetime
        .map(|l| l.saturating_sub(started.elapsed()));
    eprintln!(
        "shirokuma-server {} listening on {listen}{}",
        shirokuma_core::VERSION,
        match opts.max_lifetime {
            Some(l) => format!(" (max lifetime {}s)", l.as_secs()),
            None => String::new(),
        }
    );
    let exit =
        match lifecycle::serve(listener, router, remaining, lifecycle::shutdown_signal()).await {
            Ok(exit) => exit,
            Err(e) => {
                eprintln!("shirokuma-server: {e}");
                std::process::exit(1);
            }
        };
    if exit == lifecycle::Exit::LifetimeExpired {
        eprintln!(
            "shirokuma-server: max lifetime reached after {}s; aborting in-flight requests",
            started.elapsed().as_secs()
        );
    }
    std::process::exit(exit.code());
}
