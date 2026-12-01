//! TPC-Hの22本を、別の場所のエンジンに流して参照と比べる（段階0の計画06c【本番】）。
//!
//! `tpch.rs` が `SHIROKUMA_TPCH_EXPORT` に書き出した要求（束縛済みの `POST /v1/statements` の本文）を、
//! `SHIROKUMA_ENGINE_URL` のエンジンに送る。Containersでは、ウェアハウスのWorkerの
//! `https://…/v1/warehouses/<name>/engine` を指す（Workerがエンジンへ転送する）。
//!
//! | 変数 | 内容 |
//! |---|---|
//! | `SHIROKUMA_TPCH_REPLAY` | 書き出した要求のディレクトリ（`plain/`・`protected/`）。なければ何もしない |
//! | `SHIROKUMA_TPCH_DIR` | 参照の答え（`answers/qNN.csv`） |
//! | `SHIROKUMA_ENGINE_URL` | エンジンの基底のURL |
//! | `SHIROKUMA_CONTROL_TOKEN` | あれば `Authorization: Bearer` で送る（ウェアハウスのWorker） |
//! | `SHIROKUMA_ACCESS_TOKEN` | あれば `cf-access-token` で送る（Cloudflare Access） |
//! | `SHIROKUMA_TPCH_MODES` | `plain,protected`（既定は両方） |
//! | `SHIROKUMA_TPCH_QUERIES` | 流すクエリ（既定は22本すべて） |
//! | `SHIROKUMA_TPCH_CONCURRENCY` | 並行の数（既定 `2,3,4`。空なら並行を測らない） |
//! | `SHIROKUMA_TPCH_CONCURRENT_QUERIES` | 並行させるクエリ（既定 `1,9,18,21`。保護なしの要求を使う） |
//! | `SHIROKUMA_TPCH_REPORT` | 結果のTSVの出力先（既定は標準エラーだけ） |
//!
//! クエリごとに、送る前に `POST /v1/stats/reset`、返った後に `GET /v1/stats` を呼び、メモリの予約・退避・
//! 常駐メモリの最大値を記録する。時間は、要求を送ってから応答の先頭（`ttfb`）と、本文の最後まで（`total`）。
//!
//! ```bash
//! SHIROKUMA_TPCH_REPLAY=target/tpch/sf10/requests SHIROKUMA_TPCH_DIR=target/tpch/sf10 \
//!   SHIROKUMA_ENGINE_URL=http://127.0.0.1:8080 \
//!   cargo test --release -p shirokuma-server --test tpch_replay -- --nocapture
//! ```

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use datafusion::arrow::array::RecordBatch;
use datafusion::arrow::ipc::reader::StreamReader;
use serde_json::Value;

mod tpch_support;
use tpch_support::{read_csv, rows_of, same_rows};

fn env(k: &str) -> Option<String> {
    std::env::var(k).ok().filter(|v| !v.trim().is_empty())
}

fn numbers(k: &str, default: &str) -> Vec<u32> {
    std::env::var(k)
        .unwrap_or_else(|_| default.into())
        .split(',')
        .filter_map(|n| n.trim().parse().ok())
        .collect()
}

#[derive(Clone)]
struct Target {
    http: reqwest::Client,
    base: String,
    control: Option<String>,
    access: Option<String>,
}

struct Reply {
    status: u16,
    ttfb: Duration,
    total: Duration,
    body: Vec<u8>,
}

impl Target {
    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let mut r = self.http.request(method, format!("{}{path}", self.base));
        if let Some(t) = &self.control {
            r = r.bearer_auth(t);
        }
        if let Some(t) = &self.access {
            r = r.header("cf-access-token", t);
        }
        r
    }

    async fn send(&self, r: reqwest::RequestBuilder) -> Reply {
        let started = Instant::now();
        let resp = r.send().await.expect("request failed");
        let ttfb = started.elapsed();
        let status = resp.status().as_u16();
        let body = resp.bytes().await.expect("body").to_vec();
        Reply {
            status,
            ttfb,
            total: started.elapsed(),
            body,
        }
    }

    async fn stats(&self, reset: bool) -> Value {
        let r = if reset {
            self.request(reqwest::Method::POST, "/v1/stats/reset")
        } else {
            self.request(reqwest::Method::GET, "/v1/stats")
        };
        let reply = self.send(r).await;
        assert_eq!(
            reply.status,
            200,
            "stats: {}",
            String::from_utf8_lossy(&reply.body)
        );
        serde_json::from_slice(&reply.body).unwrap()
    }

    async fn statement(&self, body: &[u8]) -> Reply {
        self.send(
            self.request(reqwest::Method::POST, "/v1/statements")
                .header("content-type", "application/json")
                .body(body.to_vec()),
        )
        .await
    }
}

fn batches(body: &[u8]) -> Vec<RecordBatch> {
    StreamReader::try_new(std::io::Cursor::new(body), None)
        .unwrap()
        .map(|b| b.unwrap())
        .collect()
}

/// 応答を参照と比べる。誤りなら理由を返す。
fn check(reply: &Reply, answers: &Path, n: u32) -> Result<usize, String> {
    if reply.status != 200 {
        return Err(format!(
            "HTTP {}: {}",
            reply.status,
            String::from_utf8_lossy(&reply.body)
        ));
    }
    let got = rows_of(&batches(&reply.body));
    let want = read_csv(&answers.join(format!("answers/q{n:02}.csv")));
    same_rows(&got, &want).map(|()| got.len())
}

fn mib(v: &Value, k: &str) -> String {
    v.get(k)
        .and_then(Value::as_u64)
        .map_or_else(String::new, |b| (b >> 20).to_string())
}

#[tokio::test(flavor = "multi_thread")]
async fn tpch_replay_matches_the_reference() {
    let Some(requests) = env("SHIROKUMA_TPCH_REPLAY").map(PathBuf::from) else {
        eprintln!("SHIROKUMA_TPCH_REPLAY is not set; skipping");
        return;
    };
    let answers = PathBuf::from(env("SHIROKUMA_TPCH_DIR").expect("SHIROKUMA_TPCH_DIR"));
    let target = Target {
        http: reqwest::Client::builder()
            .timeout(Duration::from_secs(1800))
            .build()
            .unwrap(),
        base: env("SHIROKUMA_ENGINE_URL")
            .expect("SHIROKUMA_ENGINE_URL")
            .trim_end_matches('/')
            .to_string(),
        control: env("SHIROKUMA_CONTROL_TOKEN"),
        access: env("SHIROKUMA_ACCESS_TOKEN"),
    };
    let mut report: Box<dyn std::io::Write> = match env("SHIROKUMA_TPCH_REPORT") {
        Some(p) => Box::new(std::fs::File::create(p).unwrap()),
        None => Box::new(std::io::sink()),
    };
    let mut line = |cols: &[String]| {
        let l = cols.join("\t");
        eprintln!("{l}");
        writeln!(report, "{l}").unwrap();
    };
    line(
        &[
            "kind",
            "mode",
            "query",
            "http",
            "rows",
            "ttfb_s",
            "total_s",
            "mem_peak_mib",
            "spill_peak_mib",
            "rss_peak_mib",
            "result",
        ]
        .map(String::from),
    );

    let modes: Vec<String> = env("SHIROKUMA_TPCH_MODES")
        .unwrap_or_else(|| "plain,protected".into())
        .split(',')
        .map(|m| m.trim().to_string())
        .collect();
    let queries = numbers(
        "SHIROKUMA_TPCH_QUERIES",
        &(1..=22)
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join(","),
    );
    let mut failures = Vec::new();

    for mode in &modes {
        for &n in &queries {
            let body = std::fs::read(requests.join(mode).join(format!("q{n:02}.json")))
                .unwrap_or_else(|e| panic!("{mode} q{n:02}: {e}"));
            target.stats(true).await;
            let reply = target.statement(&body).await;
            let stats = target.stats(false).await;
            let (rows, result) = match check(&reply, &answers, n) {
                Ok(rows) => (rows.to_string(), "ok".to_string()),
                Err(e) => {
                    failures.push(format!("{mode} q{n:02}: {e}"));
                    (
                        String::new(),
                        format!("MISMATCH {}", e.chars().take(200).collect::<String>()),
                    )
                }
            };
            line(&[
                "query".into(),
                mode.clone(),
                format!("q{n:02}"),
                reply.status.to_string(),
                rows,
                format!("{:.3}", reply.ttfb.as_secs_f64()),
                format!("{:.3}", reply.total.as_secs_f64()),
                mib(&stats, "memory_peak"),
                mib(&stats, "spill_peak"),
                mib(&stats, "rss_peak"),
                result,
            ]);
        }
    }

    // 並行: 同じクエリを c 本同時に送る。時間はそれぞれの要求の往復と、全体の経過。
    let concurrency = numbers("SHIROKUMA_TPCH_CONCURRENCY", "2,3,4");
    for &c in &concurrency {
        for n in numbers("SHIROKUMA_TPCH_CONCURRENT_QUERIES", "1,9,18,21") {
            let body = std::fs::read(requests.join("plain").join(format!("q{n:02}.json"))).unwrap();
            target.stats(true).await;
            let started = Instant::now();
            let handles: Vec<_> = (0..c)
                .map(|_| {
                    let t = target.clone();
                    let b = body.clone();
                    tokio::spawn(async move { t.statement(&b).await })
                })
                .collect();
            let mut slowest = Duration::ZERO;
            let mut result = "ok".to_string();
            for h in handles {
                let reply = h.await.unwrap();
                slowest = slowest.max(reply.total);
                if let Err(e) = check(&reply, &answers, n) {
                    failures.push(format!("x{c} q{n:02}: {e}"));
                    result = format!("MISMATCH {}", e.chars().take(200).collect::<String>());
                }
            }
            let wall = started.elapsed();
            let stats = target.stats(false).await;
            line(&[
                format!("concurrent_x{c}"),
                "plain".into(),
                format!("q{n:02}"),
                String::new(),
                String::new(),
                String::new(),
                format!("{:.3}", wall.as_secs_f64()),
                mib(&stats, "memory_peak"),
                mib(&stats, "spill_peak"),
                mib(&stats, "rss_peak"),
                format!("{result} (slowest {:.3}s)", slowest.as_secs_f64()),
            ]);
        }
    }

    assert!(
        failures.is_empty(),
        "{} queries failed:\n{}",
        failures.len(),
        failures.join("\n")
    );
}
