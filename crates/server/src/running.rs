//! 実行中の文の中断（計画1A-03のステップ2。仕様書 §6.3の `ABORT ALL QUERIES` と §5.3の `STATEMENT_TIMEOUT_IN_SECONDS`）。
//!
//! ウェアハウスのDO（門）は、文ごとに問い合わせID（`query_id`）を付けて送り、中断するときは
//! `POST /v1/statements/{query_id}/cancel` を送る。中断の要求が文より先に着いた場合（送った直後の中断）に備え、
//! 中断したIDを少しの間覚えておき、後から着いた文はすぐに `QUERY_CANCELLED` にする。
//!
//! 文は [`statements`] のランタイムで実行する。

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, OnceLock};

use std::sync::Arc;
use std::time::Duration;

use shirokuma_core::ErrorCode;
use shirokuma_engine::EngineError;
use shirokuma_engine::cancel::Cancel;
use tokio::sync::oneshot;

/// 覚えておく、中断したIDの数。
const REMEMBERED: usize = 4096;

/// 文を実行するランタイム。HTTPのランタイムと分ける（重い計画がワーカーを埋めても、中断の要求・時間の上限・
/// ほかの応答が止まらない）。スレッドの数は並列度（`SHIROKUMA_TARGET_PARTITIONS`）にそろえ、ウェアハウスのサイズの
/// CPUの上限にする（ネイティブ版はサイズごとにプロセスを起動する。計画1A-03のステップ3）。なければCPUの数。
pub fn statements() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        let mut builder = tokio::runtime::Builder::new_multi_thread();
        if let Some(n) = shirokuma_engine::runtime::target_partitions() {
            builder.worker_threads(n);
        }
        builder
            .thread_name("statements")
            // Planning a chain of 64 checked updates recursively formats
            // DataFusion schema names, especially deep in debug builds.
            .thread_stack_size(if cfg!(debug_assertions) {
                16 << 20
            } else {
                8 << 20
            })
            .enable_all()
            .build()
            .unwrap_or_else(|e| panic!("cannot start the statement runtime: {e}"))
    })
}

/// 文の時間の上限。エンジンの待ち行列で待つ間はキューの上限（`queue_ms`。QUEUE_TIMEOUT）で、出てから実行の上限
/// （`run_ms`。STATEMENT_TIMEOUT）で数える（待ち行列で待った時間を実行の時間に数えない）。0か `None` は無制限。
/// 上限に達したら、そのエラーを返す（達しなければ終わらない）。
pub async fn limits(stop: Arc<Cancel>, queue_ms: Option<u64>, run_ms: Option<u64>) -> EngineError {
    let admitted = stop.admitted();
    match queue_ms {
        Some(ms) if ms > 0 => {
            if tokio::time::timeout(Duration::from_millis(ms), admitted)
                .await
                .is_err()
            {
                return EngineError::new(
                    ErrorCode::QueueTimeout,
                    "The statement waited in the warehouse queue longer than STATEMENT_QUEUED_TIMEOUT_IN_SECONDS and was cancelled.".to_string(),
                );
            }
        }
        _ => admitted.await,
    }
    match run_ms {
        Some(ms) if ms > 0 => tokio::time::sleep(Duration::from_millis(ms)).await,
        _ => std::future::pending().await,
    }
    EngineError::new(
        ErrorCode::StatementTimeout,
        "The statement reached STATEMENT_TIMEOUT_IN_SECONDS and was cancelled.".to_string(),
    )
}

/// 文の中断の理由（手動の `ABORT ALL QUERIES` か Resource Monitor の即時停止）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CancelReason {
    Abort,
    Monitor,
}

impl CancelReason {
    pub const fn message(self) -> &'static str {
        match self {
            CancelReason::Abort => {
                "The statement was cancelled (ALTER WAREHOUSE ... ABORT ALL QUERIES)."
            }
            CancelReason::Monitor => {
                "The statement was cancelled (resource monitor SUSPEND_IMMEDIATE)."
            }
        }
    }
}

#[derive(Default)]
pub struct Running {
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    active: HashMap<String, oneshot::Sender<CancelReason>>,
    cancelled: HashMap<String, CancelReason>,
    order: VecDeque<String>,
}

impl Running {
    /// 文を実行中として登録する。すでに中断されていれば、その理由を返す。
    pub fn register(&self, id: &str) -> Result<oneshot::Receiver<CancelReason>, CancelReason> {
        let mut inner = self.lock();
        if let Some(reason) = inner.cancelled.get(id) {
            return Err(*reason);
        }
        let (tx, rx) = oneshot::channel();
        inner.active.insert(id.to_string(), tx);
        Ok(rx)
    }

    /// 文が終わった（中断の対象から外す）。
    pub fn finish(&self, id: &str) {
        self.lock().active.remove(id);
    }

    /// 文を中断する。実行中なら真。まだ着いていない文のために、IDと理由を覚えておく。
    pub fn cancel(&self, id: &str, reason: CancelReason) -> bool {
        let mut inner = self.lock();
        if !inner.cancelled.contains_key(id) {
            inner.cancelled.insert(id.to_string(), reason);
            inner.order.push_back(id.to_string());
            while inner.order.len() > REMEMBERED {
                if let Some(old) = inner.order.pop_front() {
                    inner.cancelled.remove(&old);
                }
            }
        }
        match inner.active.remove(id) {
            Some(tx) => {
                let _ = tx.send(reason);
                true
            }
            None => false,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancel_wakes_a_running_statement_and_rejects_a_late_one() {
        let r = Running::default();
        let rx = r.register("a").unwrap();
        assert!(r.cancel("a", CancelReason::Abort));
        assert_eq!(rx.await.unwrap(), CancelReason::Abort);
        // 中断の要求が先に着いた文は、登録できない（理由を返してすぐに QUERY_CANCELLED）。
        assert!(!r.cancel("b", CancelReason::Monitor));
        assert_eq!(r.register("b").unwrap_err(), CancelReason::Monitor);
        // 終わった文の中断は何もしない。
        let _rx = r.register("c").unwrap();
        r.finish("c");
        assert!(!r.cancel("c", CancelReason::Abort));
    }

    #[tokio::test]
    async fn the_queue_limit_applies_until_admission_and_the_run_limit_after() {
        // 待ち行列を出なければ QUEUE_TIMEOUT。
        let stop = Arc::new(Cancel::default());
        let e = limits(Arc::clone(&stop), Some(20), Some(10)).await;
        assert_eq!(e.code, ErrorCode::QueueTimeout);
        // 出た後は、出た時点から実行の上限を数える（待ち行列の時間は数えない）。
        let stop = Arc::new(Cancel::default());
        let started = std::time::Instant::now();
        let waiting = tokio::spawn(limits(Arc::clone(&stop), Some(1_000), Some(30)));
        tokio::time::sleep(Duration::from_millis(50)).await;
        shirokuma_engine::cancel::scope(Arc::clone(&stop), async {
            shirokuma_engine::cancel::admitted();
        })
        .await;
        let e = waiting.await.unwrap();
        assert_eq!(e.code, ErrorCode::StatementTimeout);
        assert!(started.elapsed() >= Duration::from_millis(80));
    }

    #[test]
    fn remembers_a_bounded_number_of_cancelled_ids() {
        let r = Running::default();
        for i in 0..=REMEMBERED {
            r.cancel(&i.to_string(), CancelReason::Abort);
        }
        assert!(r.register("0").is_ok());
        assert!(r.register(&REMEMBERED.to_string()).is_err());
    }
}
