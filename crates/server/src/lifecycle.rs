//! サーバーの寿命（計画06b、`docs/ops/cloudflare-cost-guard.md` §3.3）。
//!
//! Containerの中では、WorkersやDurable ObjectsがBlock usageで止まっても課金が続かないように、
//! エンジン自身が起動からの時間を数え、`--max-lifetime <秒>` が経ったら処理中のクエリを打ち切って終了する。
//! 終了は待たない（グレースフルな停止は、処理中の要求が終わるまで課金を延ばしうるため）。
//!
//! Containerではエンジンが PID 1 で動くので、SIGTERM（`Container.stop()` と `sleepAfter`）も明示的に受ける。

use std::future::Future;
use std::time::Duration;

use axum::Router;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::get;
use serde_json::json;

/// 起動の引数。
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Options {
    /// 起動からこの時間が経ったら、処理中の要求を打ち切って終了する。
    pub max_lifetime: Option<Duration>,
}

fn lifetime_from_value(value: &str) -> Result<Duration, String> {
    let secs: u64 = value
        .parse()
        .map_err(|_| format!("--max-lifetime must be a positive integer (seconds): {value}"))?;
    if secs == 0 {
        return Err("--max-lifetime must be at least 1 second".into());
    }
    Ok(Duration::from_secs(secs))
}

/// `--gc-http` の後ろに付ける保守専用の寿命を読む。
///
/// 引数なしは従来の外部経路（寿命なし）のまま互換とし、`--max-lifetime <秒>` または
/// `--max-lifetime=<秒>` を1回だけ受ける。それ以外の引数・値・重複は拒否する。
pub fn parse_maintenance_args<I, S>(args: I) -> Result<Option<Duration>, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut it = args.into_iter();
    let mut lifetime = None;
    while let Some(arg) = it.next() {
        let arg = arg.as_ref();
        let value = if arg == "--max-lifetime" {
            match it.next() {
                Some(v) => v.as_ref().to_string(),
                None => return Err("--max-lifetime needs a value in seconds".into()),
            }
        } else if let Some(v) = arg.strip_prefix("--max-lifetime=") {
            v.to_string()
        } else {
            return Err(format!("unknown argument: {arg}"));
        };
        if lifetime.is_some() {
            return Err("--max-lifetime may be given only once".into());
        }
        lifetime = Some(lifetime_from_value(&value)?);
    }
    Ok(lifetime)
}

/// 引数を読む（プログラム名を除いたもの）。`--max-lifetime <秒>` と `--max-lifetime=<秒>` を受ける。
pub fn parse_args<I, S>(args: I) -> Result<Options, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut opts = Options::default();
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        let arg = arg.as_ref();
        let value = if arg == "--max-lifetime" {
            match it.next() {
                Some(v) => v.as_ref().to_string(),
                None => return Err("--max-lifetime needs a value in seconds".into()),
            }
        } else if let Some(v) = arg.strip_prefix("--max-lifetime=") {
            v.to_string()
        } else {
            return Err(format!("unknown argument: {arg}"));
        };
        opts.max_lifetime = Some(lifetime_from_value(&value)?);
    }
    Ok(opts)
}

/// サーバーが終わった理由。
#[derive(Debug, PartialEq, Eq)]
pub enum Exit {
    /// SIGINT・SIGTERMを受け、処理中の要求を終えてから止まった。
    Signal,
    /// `--max-lifetime` が来た。処理中の要求は打ち切った。
    LifetimeExpired,
}

impl Exit {
    /// プロセスの終了コード。どちらも0にする。
    ///
    /// ローカルのContainers（workerd）は `restart=on-failure`（回数の上限なし）でContainerを起動するので、
    /// 0以外で終わると再起動され、寿命で止めたことにならない。理由はログで区別する。
    pub fn code(&self) -> i32 {
        0
    }
}

/// SIGINTかSIGTERMを待つ。
pub async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {}
        _ = term => {}
    }
}

/// `router` を `listener` で動かす。`shutdown` が来たらグレースフルに止め、`max_lifetime` が来たら待たずに返す。
///
/// `LifetimeExpired` が返った時点で処理中の接続のタスクは残りうるので、呼び出し側はすぐにプロセスを終える。
pub async fn serve<F>(
    listener: tokio::net::TcpListener,
    router: Router,
    max_lifetime: Option<Duration>,
    shutdown: F,
) -> std::io::Result<Exit>
where
    F: Future<Output = ()> + Send + 'static,
{
    let server = axum::serve(listener, router).with_graceful_shutdown(shutdown);
    match max_lifetime {
        None => server.await.map(|_| Exit::Signal),
        Some(limit) => {
            tokio::select! {
                r = server => r.map(|_| Exit::Signal),
                _ = tokio::time::sleep(limit) => Ok(Exit::LifetimeExpired),
            }
        }
    }
}

/// カタログが設定されていないときのルーター。生存確認だけに答え、ほかは503を返す。
///
/// 計画06bでは、Containerの起動・停止と寿命を、カタログなしで確かめる。
pub fn standby_router() -> Router {
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .fallback(|| async {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                axum::Json(json!({
                    "code": "catalog_not_configured",
                    "sqlstate": "08001",
                    "message": "the engine was started without SHIROKUMA_CATALOG_URI",
                    "query_id": null,
                })),
            )
                .into_response()
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_max_lifetime() {
        assert_eq!(parse_args(Vec::<String>::new()), Ok(Options::default()));
        assert_eq!(
            parse_args(["--max-lifetime", "1200"]).unwrap().max_lifetime,
            Some(Duration::from_secs(1200))
        );
        assert_eq!(
            parse_args(["--max-lifetime=5"]).unwrap().max_lifetime,
            Some(Duration::from_secs(5))
        );
    }

    #[test]
    fn rejects_bad_arguments() {
        assert!(parse_args(["--max-lifetime"]).is_err());
        assert!(parse_args(["--max-lifetime", "0"]).is_err());
        assert!(parse_args(["--max-lifetime", "-1"]).is_err());
        assert!(parse_args(["--max-lifetime", "1.5"]).is_err());
        assert!(parse_args(["--verbose"]).is_err());
    }

    #[test]
    fn parses_maintenance_lifetime() {
        assert_eq!(parse_maintenance_args(Vec::<String>::new()), Ok(None));
        assert_eq!(
            parse_maintenance_args(["--max-lifetime", "60"]),
            Ok(Some(Duration::from_secs(60)))
        );
        assert_eq!(
            parse_maintenance_args(["--max-lifetime=60"]),
            Ok(Some(Duration::from_secs(60)))
        );
    }

    #[test]
    fn rejects_bad_maintenance_arguments() {
        for args in [
            vec!["--max-lifetime"],
            vec!["--max-lifetime", "0"],
            vec!["--max-lifetime", "-1"],
            vec!["--max-lifetime", "1.5"],
            vec!["--max-lifetime", "seconds"],
            vec!["--max-lifetime=0"],
            vec!["--max-lifetime", "60", "--max-lifetime", "61"],
            vec!["--max-lifetime=60", "--max-lifetime=61"],
            vec!["--max-lifetime", "60", "--verbose"],
            vec!["--gc-http"],
        ] {
            assert!(
                parse_maintenance_args(args.clone()).is_err(),
                "must reject {args:?}"
            );
        }
    }
}
