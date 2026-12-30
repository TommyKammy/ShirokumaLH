//! 実行の資源（計画06c）。メモリの上限、上限を超えたときのディスクへの退避（spill）、その最大値の記録。
//!
//! プロセスに1つの [`RuntimeEnv`] を、すべてのセッションで共有する。設定は環境変数で、最初に使うときに読む。
//!
//! | 変数 | 内容 |
//! |---|---|
//! | `SHIROKUMA_MEMORY_LIMIT` | クエリが使うメモリの上限（`8G`、`512M`、バイト数）。なければ上限なし（従来どおり） |
//! | `SHIROKUMA_SPILL_DIR` | 退避の置き場所。なければOSの一時ディレクトリ |
//! | `SHIROKUMA_SPILL_COMPRESSION` | 退避データの圧縮（uncompressed、lz4_frame、zstd）。既定は無圧縮 |
//! | `SHIROKUMA_SPILL_LIMIT` | 退避の上限（同じ書き方）。なければDataFusionの既定（100 GiB） |
//! | `SHIROKUMA_TARGET_PARTITIONS` | 並列度。なければCPUの数。Containerでは、割り当てより多いホストのCPUの数が見えることがある |
//! | `SHIROKUMA_MAX_CONCURRENT_STATEMENTS` | 同時に実行する文の数の上限。超えた文は順に待つ（[`admit`]）。なければ上限なし |
//!
//! 文の待ち行列: DataFusion 54 のハッシュ結合の構築側は退避できないので、重い結合を同時に流すとメモリの上限で
//! 失敗する（`standard-4` の上限 8 GiB で、SF10 の Q18・Q21 を2本同時に流すと失敗した）。失敗させずに待たせる。
//!
//! [`stats`] は、上限・現在の値・最大値（メモリと退避）と、Linuxではプロセスの常駐メモリ（`VmRSS`・`VmHWM`）を返す。
//! [`reset_peaks`] で最大値を数え直す（クエリごとに測るため）。

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use datafusion::common::Result;
use datafusion::execution::disk_manager::{DiskManager, DiskManagerBuilder, DiskManagerMode};
use datafusion::execution::memory_pool::{
    FairSpillPool, MemoryConsumer, MemoryLimit, MemoryPool, MemoryReservation, UnboundedMemoryPool,
};
use datafusion::execution::runtime_env::{RuntimeEnv, RuntimeEnvBuilder};
use serde::Serialize;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// 下の [`MemoryPool`] に任せ、予約の最大値と、その時点の退避の最大値を数える。
#[derive(Debug)]
struct PeakPool {
    inner: Arc<dyn MemoryPool>,
    peak: AtomicUsize,
    peak_spill: AtomicU64,
    disk: OnceLock<Arc<DiskManager>>,
}

impl PeakPool {
    fn observe(&self) {
        self.peak
            .fetch_max(self.inner.reserved(), Ordering::Relaxed);
        if let Some(d) = self.disk.get() {
            self.peak_spill
                .fetch_max(d.used_disk_space(), Ordering::Relaxed);
        }
    }
}

impl std::fmt::Display for PeakPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.inner)
    }
}

impl MemoryPool for PeakPool {
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn register(&self, consumer: &MemoryConsumer) {
        self.inner.register(consumer)
    }
    fn unregister(&self, consumer: &MemoryConsumer) {
        self.inner.unregister(consumer)
    }
    fn grow(&self, reservation: &MemoryReservation, additional: usize) {
        self.inner.grow(reservation, additional);
        self.observe();
    }
    fn shrink(&self, reservation: &MemoryReservation, shrink: usize) {
        // 縮める前に退避が増えていることが多い（退避してから予約を返す）ので、ここでも数える。
        self.observe();
        self.inner.shrink(reservation, shrink)
    }
    fn try_grow(&self, reservation: &MemoryReservation, additional: usize) -> Result<()> {
        let r = self.inner.try_grow(reservation, additional);
        self.observe();
        r
    }
    fn reserved(&self) -> usize {
        self.inner.reserved()
    }
    fn memory_limit(&self) -> MemoryLimit {
        self.inner.memory_limit()
    }
}

/// 環境変数から読んだ設定。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RuntimeSettings {
    pub memory_limit: Option<usize>,
    pub spill_dir: Option<String>,
    pub spill_limit: Option<u64>,
    pub target_partitions: Option<usize>,
    pub max_concurrent_statements: Option<usize>,
}

impl RuntimeSettings {
    pub fn from_env() -> std::result::Result<RuntimeSettings, String> {
        let get = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
        let size = |k: &str| -> std::result::Result<Option<u64>, String> {
            get(k)
                .map(|v| parse_size(&v).ok_or_else(|| format!("{k}: cannot read size {v:?}")))
                .transpose()
        };
        let positive = |k: &str| -> std::result::Result<Option<usize>, String> {
            get(k)
                .map(|v| {
                    v.trim()
                        .parse::<usize>()
                        .ok()
                        .filter(|n| *n > 0)
                        .ok_or_else(|| format!("{k}: {v:?}"))
                })
                .transpose()
        };
        Ok(RuntimeSettings {
            memory_limit: size("SHIROKUMA_MEMORY_LIMIT")?.map(|v| v as usize),
            spill_dir: get("SHIROKUMA_SPILL_DIR"),
            spill_limit: size("SHIROKUMA_SPILL_LIMIT")?,
            target_partitions: positive("SHIROKUMA_TARGET_PARTITIONS")?,
            max_concurrent_statements: positive("SHIROKUMA_MAX_CONCURRENT_STATEMENTS")?,
        })
    }
}

/// `8G`・`512M`・`64K`・`1024`（1024倍の単位。`GiB`・`GB` も同じに扱う）。
pub fn parse_size(s: &str) -> Option<u64> {
    let s = s.trim();
    let digits = s
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(s.len());
    let (num, unit) = s.split_at(digits);
    let n: f64 = num.parse().ok()?;
    let mult: u64 = match unit.trim().to_ascii_uppercase().as_str() {
        "" | "B" => 1,
        "K" | "KB" | "KIB" => 1 << 10,
        "M" | "MB" | "MIB" => 1 << 20,
        "G" | "GB" | "GIB" => 1 << 30,
        "T" | "TB" | "TIB" => 1 << 40,
        _ => return None,
    };
    (n >= 0.0).then_some((n * mult as f64) as u64)
}

struct Runtime {
    compression: datafusion::config::SpillCompression,
    env: Arc<RuntimeEnv>,
    pool: Arc<PeakPool>,
    settings: RuntimeSettings,
    queue: Arc<Queue>,
}

/// 文の待ち行列。
#[derive(Debug, Default)]
struct Queue {
    slots: Option<Arc<Semaphore>>,
    running: AtomicUsize,
    waiting: AtomicUsize,
    waiting_peak: AtomicUsize,
    admitted: AtomicU64,
    /// 待った時間の合計（ミリ秒）。
    waited_ms: AtomicU64,
}

/// 実行の許可。落とすと次の文が始まる。
#[derive(Debug)]
pub struct Ticket {
    queue: Arc<Queue>,
    _slot: Option<OwnedSemaphorePermit>,
}

impl Drop for Ticket {
    fn drop(&mut self) {
        self.queue.running.fetch_sub(1, Ordering::Relaxed);
    }
}

/// 試験用の独立した待ち行列。プロセスの共有設定に触れずに上限を確かめる。
#[cfg(test)]
#[derive(Clone)]
pub(crate) struct TestQueue(Arc<Queue>);

#[cfg(test)]
impl TestQueue {
    pub(crate) fn new(limit: usize) -> TestQueue {
        TestQueue(Arc::new(Queue {
            slots: Some(Arc::new(Semaphore::new(limit))),
            ..Default::default()
        }))
    }

    pub(crate) async fn admit(&self) -> Ticket {
        self.0.admit().await
    }

    pub(crate) fn running(&self) -> usize {
        self.0.running.load(Ordering::Relaxed)
    }

    pub(crate) fn waiting(&self) -> usize {
        self.0.waiting.load(Ordering::Relaxed)
    }

    pub(crate) fn admitted(&self) -> u64 {
        self.0.admitted.load(Ordering::Relaxed)
    }
}

impl Queue {
    async fn admit(self: &Arc<Self>) -> Ticket {
        let slot = match &self.slots {
            None => None,
            Some(slots) => {
                let now = self.waiting.fetch_add(1, Ordering::Relaxed) + 1;
                self.waiting_peak.fetch_max(now, Ordering::Relaxed);
                // 待つ間に文が中断・時間切れで捨てられても（計画1A-03のステップ2）、数を戻す。
                let _waiting = Waiting {
                    queue: self,
                    started: std::time::Instant::now(),
                };
                // 閉じないセマフォなので、失敗しない。
                Arc::clone(slots).acquire_owned().await.ok()
            }
        };
        self.running.fetch_add(1, Ordering::Relaxed);
        self.admitted.fetch_add(1, Ordering::Relaxed);
        Ticket {
            queue: Arc::clone(self),
            _slot: slot,
        }
    }
}

/// 待っている文の数を、待ち終えたとき（捨てられたときも）に戻す。
struct Waiting<'a> {
    queue: &'a Queue,
    started: std::time::Instant,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.queue.waiting.fetch_sub(1, Ordering::Relaxed);
        self.queue
            .waited_ms
            .fetch_add(self.started.elapsed().as_millis() as u64, Ordering::Relaxed);
    }
}

static RUNTIME: OnceLock<Runtime> = OnceLock::new();

fn build(settings: RuntimeSettings) -> Result<Runtime> {
    let inner: Arc<dyn MemoryPool> = match settings.memory_limit {
        Some(limit) => Arc::new(FairSpillPool::new(limit)),
        None => Arc::new(UnboundedMemoryPool::default()),
    };
    let pool = Arc::new(PeakPool {
        inner,
        peak: AtomicUsize::new(0),
        peak_spill: AtomicU64::new(0),
        disk: OnceLock::new(),
    });
    let mut disk = DiskManagerBuilder::default();
    if let Some(dir) = &settings.spill_dir {
        std::fs::create_dir_all(dir)?;
        disk = disk.with_mode(DiskManagerMode::Directories(vec![dir.into()]));
    }
    if let Some(limit) = settings.spill_limit {
        disk = disk.with_max_temp_directory_size(limit);
    }
    let env = RuntimeEnvBuilder::new()
        .with_memory_pool(Arc::clone(&pool) as Arc<dyn MemoryPool>)
        .with_disk_manager_builder(disk)
        .build_arc()?;
    let _ = pool.disk.set(Arc::clone(&env.disk_manager));
    let queue = Arc::new(Queue {
        slots: settings
            .max_concurrent_statements
            .map(|n| Arc::new(Semaphore::new(n))),
        ..Default::default()
    });
    Ok(Runtime {
        compression: Default::default(),
        env,
        pool,
        settings,
        queue,
    })
}

fn build_env() -> std::result::Result<Runtime, String> {
    let mut rt = build(RuntimeSettings::from_env()?).map_err(|e| e.to_string())?;
    let value = match std::env::var("SHIROKUMA_SPILL_COMPRESSION") {
        Ok(v) => v,
        Err(std::env::VarError::NotPresent) => String::new(),
        Err(_) => return Err("SHIROKUMA_SPILL_COMPRESSION: invalid encoding".into()),
    };
    rt.compression = value
        .trim()
        .parse::<datafusion::config::SpillCompression>()
        .map_err(|e| format!("SHIROKUMA_SPILL_COMPRESSION: {e}"))?;
    Ok(rt)
}

fn runtime() -> &'static Runtime {
    RUNTIME.get_or_init(|| build_env().unwrap_or_else(|e| panic!("shirokuma-engine: runtime: {e}")))
}

pub(crate) fn spill_compression() -> datafusion::config::SpillCompression {
    runtime().compression
}

/// すべてのセッションで共有する実行の資源。
pub fn env() -> Arc<RuntimeEnv> {
    Arc::clone(&runtime().env)
}

/// 文を実行してよくなるまで待つ（`SHIROKUMA_MAX_CONCURRENT_STATEMENTS`）。返した許可を、実行が終わるまで持つ。
pub async fn admit() -> Ticket {
    runtime().queue.admit().await
}

pub(crate) fn group_budget() -> usize {
    runtime().settings.memory_limit.unwrap_or(usize::MAX)
}

/// 並列度の設定（なければ `None`、DataFusionの既定のCPUの数）。
pub fn target_partitions() -> Option<usize> {
    runtime().settings.target_partitions
}

/// 起動の時点で設定を確かめる（誤りを、最初のクエリではなく起動で見つける）。
pub fn init() -> std::result::Result<(), String> {
    if RUNTIME.get().is_some() {
        return Ok(());
    }
    install(build_env()?)
}

/// 環境変数を読まずに設定する（テスト用）。すでに設定されていれば、何もせず誤りを返す。
pub fn init_with(settings: RuntimeSettings) -> std::result::Result<(), String> {
    install(build(settings).map_err(|e| e.to_string())?)
}

fn install(rt: Runtime) -> std::result::Result<(), String> {
    RUNTIME
        .set(rt)
        .map_err(|_| "the runtime is already initialized".to_string())
}

#[derive(Debug, Clone, Serialize)]
pub struct RuntimeStats {
    pub memory_limit: Option<usize>,
    pub memory_reserved: usize,
    pub memory_peak: usize,
    pub spill_limit: u64,
    pub spill_used: u64,
    pub spill_peak: u64,
    pub spill_files: usize,
    pub target_partitions: usize,
    /// Linuxの `/proc/self/status` の `VmRSS`（バイト）。他のOSでは `None`。
    pub rss: Option<u64>,
    /// 同じく `VmHWM`（常駐メモリの最大値）。プロセスの起動からの値で、[`reset_peaks`] では戻らない。
    pub rss_peak: Option<u64>,
    /// 同時に実行する文の上限（なければ上限なし）。
    pub max_concurrent_statements: Option<usize>,
    pub statements_running: usize,
    pub statements_waiting: usize,
    /// 待っていた文の数の最大値（[`reset_peaks`] で戻る）。
    pub statements_waiting_peak: usize,
    /// 起動からの、実行を始めた文の数と、待った時間の合計（ミリ秒）。
    pub statements_admitted: u64,
    pub statements_waited_ms: u64,
}

pub fn stats() -> RuntimeStats {
    let rt = runtime();
    rt.pool.observe();
    let disk = &rt.env.disk_manager;
    let progress = disk.spilling_progress();
    let (rss, rss_peak) = proc_status();
    RuntimeStats {
        memory_limit: rt.settings.memory_limit,
        memory_reserved: rt.pool.reserved(),
        memory_peak: rt.pool.peak.load(Ordering::Relaxed),
        spill_limit: disk.max_temp_directory_size(),
        spill_used: progress.current_bytes,
        spill_peak: rt.pool.peak_spill.load(Ordering::Relaxed),
        spill_files: progress.active_files_count,
        target_partitions: rt.settings.target_partitions.unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1)
        }),
        rss,
        rss_peak,
        max_concurrent_statements: rt.settings.max_concurrent_statements,
        statements_running: rt.queue.running.load(Ordering::Relaxed),
        statements_waiting: rt.queue.waiting.load(Ordering::Relaxed),
        statements_waiting_peak: rt.queue.waiting_peak.load(Ordering::Relaxed),
        statements_admitted: rt.queue.admitted.load(Ordering::Relaxed),
        statements_waited_ms: rt.queue.waited_ms.load(Ordering::Relaxed),
    }
}

/// メモリと退避の最大値を、現在の値に戻す。
pub fn reset_peaks() {
    let rt = runtime();
    rt.pool.peak.store(rt.pool.reserved(), Ordering::Relaxed);
    rt.pool
        .peak_spill
        .store(rt.env.disk_manager.used_disk_space(), Ordering::Relaxed);
    rt.queue
        .waiting_peak
        .store(rt.queue.waiting.load(Ordering::Relaxed), Ordering::Relaxed);
}

fn proc_status() -> (Option<u64>, Option<u64>) {
    let Ok(text) = std::fs::read_to_string("/proc/self/status") else {
        return (None, None);
    };
    let field = |name: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(name))
            .and_then(|rest| rest.trim().strip_suffix("kB"))
            .and_then(|n| n.trim().parse::<u64>().ok())
            .map(|kb| kb * 1024)
    };
    (field("VmRSS:"), field("VmHWM:"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(parse_size("1024"), Some(1024));
        assert_eq!(parse_size("8G"), Some(8 << 30));
        assert_eq!(parse_size("8GiB"), Some(8 << 30));
        assert_eq!(parse_size("512m"), Some(512 << 20));
        assert_eq!(parse_size("1.5G"), Some(3 << 29));
        assert_eq!(parse_size("8X"), None);
        assert_eq!(parse_size(""), None);
        assert_eq!(parse_size("G"), None);
    }

    #[test]
    fn the_pool_records_its_peak_and_enforces_the_limit() {
        let rt = build(RuntimeSettings {
            memory_limit: Some(1 << 20),
            ..Default::default()
        })
        .unwrap();
        let pool: Arc<dyn MemoryPool> = rt.pool.clone();
        let r = MemoryConsumer::new("t")
            .with_can_spill(true)
            .register(&pool);
        r.try_grow(600 << 10).unwrap();
        r.shrink(500 << 10);
        assert_eq!(rt.pool.reserved(), 100 << 10);
        assert_eq!(rt.pool.peak.load(Ordering::Relaxed), 600 << 10);
        assert!(r.try_grow(2 << 20).is_err(), "over the limit");
    }

    #[tokio::test]
    async fn the_queue_runs_one_statement_at_a_time() {
        let q = Arc::new(Queue {
            slots: Some(Arc::new(Semaphore::new(1))),
            ..Default::default()
        });
        let first = q.admit().await;
        let q2 = Arc::clone(&q);
        let second = tokio::spawn(async move { q2.admit().await });
        tokio::task::yield_now().await;
        while q.waiting.load(Ordering::Relaxed) == 0 {
            tokio::task::yield_now().await;
        }
        assert_eq!(q.running.load(Ordering::Relaxed), 1);
        assert_eq!(q.waiting_peak.load(Ordering::Relaxed), 1);
        assert!(!second.is_finished());
        drop(first);
        let second = second.await.unwrap();
        assert_eq!(q.running.load(Ordering::Relaxed), 1);
        assert_eq!(q.waiting.load(Ordering::Relaxed), 0);
        drop(second);
        assert_eq!(q.running.load(Ordering::Relaxed), 0);
        assert_eq!(q.admitted.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn a_waiter_dropped_before_admission_is_no_longer_counted() {
        let q = Arc::new(Queue {
            slots: Some(Arc::new(Semaphore::new(1))),
            ..Default::default()
        });
        let first = q.admit().await;
        let q2 = Arc::clone(&q);
        let waiter = tokio::spawn(async move { q2.admit().await });
        while q.waiting.load(Ordering::Relaxed) == 0 {
            tokio::task::yield_now().await;
        }
        // 中断・時間切れで、待っている文のタスクを捨てる。
        waiter.abort();
        assert!(waiter.await.unwrap_err().is_cancelled());
        assert_eq!(q.waiting.load(Ordering::Relaxed), 0);
        drop(first);
        assert_eq!(q.running.load(Ordering::Relaxed), 0);
        assert_eq!(q.admitted.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn without_a_limit_nothing_waits() {
        let q = Arc::new(Queue::default());
        let a = q.admit().await;
        let b = q.admit().await;
        assert_eq!(q.running.load(Ordering::Relaxed), 2);
        assert_eq!(q.waiting_peak.load(Ordering::Relaxed), 0);
        drop((a, b));
    }
}
