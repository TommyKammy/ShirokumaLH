//! 文の中断（計画1A-03のステップ2。`ABORT ALL QUERIES` と `STATEMENT_TIMEOUT_IN_SECONDS`）。
//!
//! DataFusionの処理は、葉（表の読み込み）を読むときにしか譲らない（協調的なスケジューリング）。小さな表の直積のように、
//! 葉をほとんど読まずに長く計算する計画は、タスクを止めても（abort）次に譲るまで走り続ける。そこで、文を [`scope`]
//! の中で実行すると、物理計画のすべてのノードを [`CancelExec`] で包み、各ノードが1つのバッチを渡すたびに中断を
//! 確かめる。中断したら、バッチの代わりにエラーを返して計算を終える。
//!
//! 包むのは実行の直前（物理計画を作った後）で、`EXPLAIN ANALYZE` の表示には出さない（[`unwrap`]）。

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use datafusion::common::tree_node::{Transformed, TreeNode};
use datafusion::common::{DataFusionError, Result, Statistics};
use datafusion::execution::{SendableRecordBatchStream, TaskContext};
use datafusion::physical_plan::stream::RecordBatchStreamAdapter;
use datafusion::physical_plan::{DisplayAs, DisplayFormatType, ExecutionPlan, PlanProperties};
use futures::StreamExt;

/// 1つの文の中断の印と、エンジンの待ち行列を出たことの知らせ。
#[derive(Debug, Default)]
pub struct Cancel {
    cancelled: AtomicBool,
    admitted: tokio::sync::Notify,
}

impl Cancel {
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    /// 文がエンジンの待ち行列（[`crate::runtime::admit`]）を出るまで待つ。待つのは1か所だけ（サーバーの時間の上限）。
    pub async fn admitted(&self) {
        self.admitted.notified().await;
    }
}

/// [`scope`] の中の文が、エンジンの待ち行列を出た（実行の時間の上限は、ここから数える）。
pub fn admitted() {
    let _ = CURRENT.try_with(|c| c.admitted.notify_one());
}

tokio::task_local! {
    static CURRENT: Arc<Cancel>;
}

/// `f` の中で作る物理計画を、`cancel` で中断できるようにする。
pub async fn scope<F: std::future::Future>(cancel: Arc<Cancel>, f: F) -> F::Output {
    CURRENT.scope(cancel, f).await
}

/// 中断のエラー（受け取る側は、すでに中断・時間切れの応答を返している）。
pub const CANCELLED: &str = "the statement was cancelled";

/// [`scope`] の中なら、計画のすべてのノードを包む。外ならそのまま返す。
pub fn wrap(plan: Arc<dyn ExecutionPlan>) -> Result<Arc<dyn ExecutionPlan>> {
    let Ok(cancel) = CURRENT.try_with(Arc::clone) else {
        return Ok(plan);
    };
    plan.transform_up(|node| {
        if node.as_ref().downcast_ref::<CancelExec>().is_some() {
            return Ok(Transformed::no(node));
        }
        Ok(Transformed::yes(
            Arc::new(CancelExec::new(node, Arc::clone(&cancel))) as Arc<dyn ExecutionPlan>,
        ))
    })
    .map(|t| t.data)
}

/// 包みを外したノード（表示用）。包みでなければそのまま。
pub fn unwrap(plan: &Arc<dyn ExecutionPlan>) -> &Arc<dyn ExecutionPlan> {
    match plan.as_ref().downcast_ref::<CancelExec>() {
        Some(c) => &c.input,
        None => plan,
    }
}

/// Iceberg が返した Arrow バッチの行数とバッファのバイト数。圧縮したファイルの転送量とは異なる。
#[derive(Debug, Default)]
struct ScanStats {
    rows: AtomicU64,
    bytes: AtomicU64,
}

pub(crate) fn scan_stats(plan: &Arc<dyn ExecutionPlan>) -> Option<(u64, u64)> {
    let stats = plan.as_ref().downcast_ref::<CancelExec>()?.scan.as_ref()?;
    Some((
        stats.rows.load(Ordering::Relaxed),
        stats.bytes.load(Ordering::Relaxed),
    ))
}

/// バッチを渡すたびに中断を確かめるノード。
#[derive(Debug)]
pub struct CancelExec {
    scan: Option<Arc<ScanStats>>,
    input: Arc<dyn ExecutionPlan>,
    cancel: Arc<Cancel>,
}

impl CancelExec {
    fn new(input: Arc<dyn ExecutionPlan>, cancel: Arc<Cancel>) -> Self {
        let scan = matches!(input.name(), "IcebergTableScan" | "ParallelIcebergScan")
            .then(|| Arc::new(ScanStats::default()));
        CancelExec {
            input,
            cancel,
            scan,
        }
    }
}

impl DisplayAs for CancelExec {
    fn fmt_as(&self, _t: DisplayFormatType, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("CancelExec")
    }
}

impl ExecutionPlan for CancelExec {
    fn name(&self) -> &str {
        "CancelExec"
    }

    fn properties(&self) -> &Arc<PlanProperties> {
        self.input.properties()
    }

    fn children(&self) -> Vec<&Arc<dyn ExecutionPlan>> {
        vec![&self.input]
    }

    fn maintains_input_order(&self) -> Vec<bool> {
        vec![true]
    }

    fn with_new_children(
        self: Arc<Self>,
        mut children: Vec<Arc<dyn ExecutionPlan>>,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        Ok(Arc::new(CancelExec::new(
            children.swap_remove(0),
            Arc::clone(&self.cancel),
        )))
    }

    fn execute(
        &self,
        partition: usize,
        context: Arc<TaskContext>,
    ) -> Result<SendableRecordBatchStream> {
        if self.cancel.is_cancelled() {
            return Err(DataFusionError::Execution(CANCELLED.to_string()));
        }
        let stream = self.input.execute(partition, context)?;
        let schema = stream.schema();
        let cancel = Arc::clone(&self.cancel);
        let scan = self.scan.clone();
        Ok(Box::pin(RecordBatchStreamAdapter::new(
            schema,
            stream.map(move |r| {
                if cancel.is_cancelled() {
                    Err(DataFusionError::Execution(CANCELLED.to_string()))
                } else {
                    if let (Some(stats), Ok(batch)) = (&scan, &r) {
                        stats
                            .rows
                            .fetch_add(batch.num_rows() as u64, Ordering::Relaxed);
                        let bytes = batch
                            .columns()
                            .iter()
                            .map(|c| c.get_buffer_memory_size() as u64)
                            .sum();
                        stats.bytes.fetch_add(bytes, Ordering::Relaxed);
                    }
                    r
                }
            }),
        )))
    }

    fn partition_statistics(&self, partition: Option<usize>) -> Result<Arc<Statistics>> {
        self.input.partition_statistics(partition)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// 葉をほとんど読まない重い計画（小さな表の直積）も、中断の印で止まる。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cross_join_of_small_tables_stops_when_cancelled() {
        let values = format!(
            "(VALUES {})",
            (0..100)
                .map(|i| format!("({i})"))
                .collect::<Vec<_>>()
                .join(", ")
        );
        let sql = format!(
            "SELECT SUM(a.x + b.x + c.x + d.x + e.x) FROM {v} AS a (x), {v} AS b (x), {v} AS c (x), {v} AS d (x), {v} AS e (x)",
            v = values
        );
        let cancel = Arc::new(Cancel::default());
        // 文は別のランタイムで実行する（crates/server と同じ。重い計画がこのテストのワーカーを埋めない）。
        let statements = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let task = statements.spawn(scope(Arc::clone(&cancel), async move {
            let ctx = crate::engine::session(&[]).unwrap();
            ctx.sql(&sql).await?.collect().await
        }));
        tokio::time::sleep(Duration::from_millis(300)).await;
        let t = Instant::now();
        cancel.cancel();
        let r = tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .expect("the statement did not stop")
            .unwrap();
        assert!(r.unwrap_err().to_string().contains(CANCELLED));
        assert!(t.elapsed() < Duration::from_secs(5));
        statements.shutdown_background();
    }
}
