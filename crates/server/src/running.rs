//! 実行中の文の中断（計画1A-03のステップ2。仕様書 §6.3の `ABORT ALL QUERIES` と §5.3の `STATEMENT_TIMEOUT_IN_SECONDS`）。
//!
//! ウェアハウスのDO（門）は、文ごとに問い合わせID（`query_id`）を付けて送り、中断するときは
//! `POST /v1/statements/{query_id}/cancel` を送る。中断の要求が文より先に着いた場合（送った直後の中断）に備え、
//! 中断したIDを少しの間覚えておき、後から着いた文はすぐに `QUERY_CANCELLED` にする。
//!
//! 文は [`statements`] のランタイムで実行する。

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Mutex, OnceLock};

use tokio::sync::oneshot;

/// 覚えておく、中断したIDの数。
const REMEMBERED: usize = 4096;

/// 文を実行するランタイム。HTTPのランタイムと分ける（重い計画がワーカーを埋めても、中断の要求・時間の上限・
/// ほかの応答が止まらない）。
pub fn statements() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .thread_name("statements")
            .enable_all()
            .build()
            .unwrap_or_else(|e| panic!("cannot start the statement runtime: {e}"))
    })
}

#[derive(Default)]
pub struct Running {
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    active: HashMap<String, oneshot::Sender<()>>,
    cancelled: HashSet<String>,
    order: VecDeque<String>,
}

impl Running {
    /// 文を実行中として登録する。すでに中断されていれば `None`。
    pub fn register(&self, id: &str) -> Option<oneshot::Receiver<()>> {
        let mut inner = self.lock();
        if inner.cancelled.contains(id) {
            return None;
        }
        let (tx, rx) = oneshot::channel();
        inner.active.insert(id.to_string(), tx);
        Some(rx)
    }

    /// 文が終わった（中断の対象から外す）。
    pub fn finish(&self, id: &str) {
        self.lock().active.remove(id);
    }

    /// 文を中断する。実行中なら真。まだ着いていない文のために、IDを覚えておく。
    pub fn cancel(&self, id: &str) -> bool {
        let mut inner = self.lock();
        if inner.cancelled.insert(id.to_string()) {
            inner.order.push_back(id.to_string());
            while inner.order.len() > REMEMBERED {
                if let Some(old) = inner.order.pop_front() {
                    inner.cancelled.remove(&old);
                }
            }
        }
        match inner.active.remove(id) {
            Some(tx) => {
                let _ = tx.send(());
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
        assert!(r.cancel("a"));
        rx.await.unwrap();
        // 中断の要求が先に着いた文は、登録できない（すぐに QUERY_CANCELLED）。
        assert!(!r.cancel("b"));
        assert!(r.register("b").is_none());
        // 終わった文の中断は何もしない。
        let _rx = r.register("c").unwrap();
        r.finish("c");
        assert!(!r.cancel("c"));
    }

    #[test]
    fn remembers_a_bounded_number_of_cancelled_ids() {
        let r = Running::default();
        for i in 0..=REMEMBERED {
            r.cancel(&i.to_string());
        }
        assert!(r.register("0").is_some());
        assert!(r.register(&REMEMBERED.to_string()).is_none());
    }
}
