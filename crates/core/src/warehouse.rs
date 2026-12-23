//! 仮想ウェアハウスの属性と状態機械（仕様書 §6）。
//!
//! 実体（Container・プロセス）はComputeLauncherのポートが扱う。コアは状態の遷移だけを決める。

use alloc::format;

use crate::error::{Error, ErrorCode, Result};
use crate::id::{ObjectId, Timestamp};
use crate::resource::ResourceMonitorBlock;

/// ウェアハウスのサイズ（仕様書 §6.2）。パースはすべて受け付け、使えるかは別に判定する。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum WarehouseSize {
    XSmall,
    Small,
    Medium,
    Large,
    XLarge,
    X2Large,
    X3Large,
    X4Large,
    X5Large,
    X6Large,
}

impl WarehouseSize {
    pub const ALL: &'static [WarehouseSize] = &[
        WarehouseSize::XSmall,
        WarehouseSize::Small,
        WarehouseSize::Medium,
        WarehouseSize::Large,
        WarehouseSize::XLarge,
        WarehouseSize::X2Large,
        WarehouseSize::X3Large,
        WarehouseSize::X4Large,
        WarehouseSize::X5Large,
        WarehouseSize::X6Large,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            WarehouseSize::XSmall => "XSMALL",
            WarehouseSize::Small => "SMALL",
            WarehouseSize::Medium => "MEDIUM",
            WarehouseSize::Large => "LARGE",
            WarehouseSize::XLarge => "XLARGE",
            WarehouseSize::X2Large => "XXLARGE",
            WarehouseSize::X3Large => "XXXLARGE",
            WarehouseSize::X4Large => "X4LARGE",
            WarehouseSize::X5Large => "X5LARGE",
            WarehouseSize::X6Large => "X6LARGE",
        }
    }

    /// Snowflakeの別名（`X-SMALL`、`2X-LARGE` など）も受け付ける。
    pub fn from_name(name: &str) -> Option<WarehouseSize> {
        let mut key = [0u8; 16];
        let mut len = 0;
        for b in name.bytes().filter(|b| *b != b'-' && *b != b'_') {
            if len == key.len() {
                return None;
            }
            key[len] = b.to_ascii_uppercase();
            len += 1;
        }
        let key = &key[..len];
        let size = match key {
            b"XSMALL" => WarehouseSize::XSmall,
            b"SMALL" => WarehouseSize::Small,
            b"MEDIUM" => WarehouseSize::Medium,
            b"LARGE" => WarehouseSize::Large,
            b"XLARGE" => WarehouseSize::XLarge,
            b"XXLARGE" | b"2XLARGE" => WarehouseSize::X2Large,
            b"XXXLARGE" | b"3XLARGE" => WarehouseSize::X3Large,
            b"X4LARGE" | b"4XLARGE" => WarehouseSize::X4Large,
            b"X5LARGE" | b"5XLARGE" => WarehouseSize::X5Large,
            b"X6LARGE" | b"6XLARGE" => WarehouseSize::X6Large,
            _ => return None,
        };
        Some(size)
    }

    /// 使えるサイズか。`LARGE` 以上は作成時にエラー（仕様書 §6.2）。
    pub const fn available(self) -> bool {
        matches!(
            self,
            WarehouseSize::XSmall | WarehouseSize::Small | WarehouseSize::Medium
        )
    }

    pub fn ensure_available(self) -> Result<()> {
        if self.available() {
            Ok(())
        } else {
            Err(Error::new(
                ErrorCode::WarehouseSizeNotAvailable,
                format!("Warehouse size {} is not available.", self.name()),
            ))
        }
    }
}

/// ウェアハウスの状態（`SHOW WAREHOUSES` の `state`）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WarehouseState {
    Suspended,
    Resuming,
    Started,
    Suspending,
    Resizing,
}

impl WarehouseState {
    pub const fn name(self) -> &'static str {
        match self {
            WarehouseState::Suspended => "SUSPENDED",
            WarehouseState::Resuming => "RESUMING",
            WarehouseState::Started => "STARTED",
            WarehouseState::Suspending => "SUSPENDING",
            WarehouseState::Resizing => "RESIZING",
        }
    }
}

/// 状態を変える出来事。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WarehouseEvent {
    /// `ALTER WAREHOUSE ... RESUME`。
    Resume,
    /// 停止中にクエリかDMLが来た（自動起動）。
    QueryArrived,
    /// インスタンスの準備ができた。
    Ready,
    /// `ALTER WAREHOUSE ... SUSPEND`。
    Suspend,
    /// `AUTO_SUSPEND` の時間が過ぎた。
    AutoSuspend,
    /// 実行中のクエリがすべて終わった。
    Drained,
    /// `ALTER WAREHOUSE ... SET WAREHOUSE_SIZE`。
    Resize(WarehouseSize),
    /// 新しいサイズのインスタンスの準備ができた（前のサイズのインスタンスは止めてある）。
    ///
    /// サイズの出来事は、実体が起動したサイズを持つ（`resize_ready:SMALL`）。今の変更先と違えば、その後に別のサイズへの
    /// 変更が来たので何もしない（古い知らせで新しい変更を消さない）。`None` はサイズを持たない古い記録で、今の変更先に当てる。
    ResizeReady(Option<WarehouseSize>),
    /// 新しいサイズのインスタンスの準備ができ、新しいクエリをそちらへ送り始めた。前のサイズのインスタンスは、実行中の
    /// クエリが終わるまで動き続ける（2つのインスタンスが同時に動く。仕様書 §6.2）。
    ResizeSwitched(Option<WarehouseSize>),
    /// 前のサイズのインスタンスがすべて止まった（同時に動く時間の終わり）。
    PreviousStopped,
    /// 新しいサイズのインスタンスを起動できなかった（費用の上限で許されないサイズなど）。元のサイズのまま動く。
    ResizeFailed(Option<WarehouseSize>),
    /// インスタンスを起動できなかった（費用の上限、Containerの失敗など）。
    StartFailed,
}

impl WarehouseEvent {
    /// 実体（ウェアハウスのDO）が知らせる出来事の名前（記録の `event`）。文の出来事（`Resume` など）は `None`。
    pub fn from_report(name: &str) -> Option<WarehouseEvent> {
        if let Some((event, size)) = name.split_once(':') {
            let size = Some(WarehouseSize::from_name(size)?);
            return Some(match event {
                "resize_ready" => WarehouseEvent::ResizeReady(size),
                "resize_switched" => WarehouseEvent::ResizeSwitched(size),
                "resize_failed" => WarehouseEvent::ResizeFailed(size),
                _ => return None,
            });
        }
        Some(match name {
            "query_arrived" => WarehouseEvent::QueryArrived,
            "ready" => WarehouseEvent::Ready,
            "auto_suspend" => WarehouseEvent::AutoSuspend,
            "drained" => WarehouseEvent::Drained,
            "resize_ready" => WarehouseEvent::ResizeReady(None),
            "resize_switched" => WarehouseEvent::ResizeSwitched(None),
            "previous_stopped" => WarehouseEvent::PreviousStopped,
            "resize_failed" => WarehouseEvent::ResizeFailed(None),
            "start_failed" => WarehouseEvent::StartFailed,
            _ => return None,
        })
    }
}

/// 作成時の属性（仕様書 §6.1）。`None` は既定値。
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct WarehouseOptions {
    pub size: Option<WarehouseSize>,
    /// `Some(None)` は `AUTO_SUSPEND = NULL`（自動停止しない）。
    pub auto_suspend: Option<Option<u32>>,
    pub auto_resume: Option<bool>,
    pub initially_suspended: Option<bool>,
    pub max_concurrency_level: Option<u32>,
}

/// ウェアハウスの属性と状態。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Warehouse {
    pub size: WarehouseSize,
    /// サイズ変更中の新しいサイズ。
    pub target_size: Option<WarehouseSize>,
    pub state: WarehouseState,
    /// 自動停止までの秒数。`None` は自動停止しない。
    pub auto_suspend: Option<u32>,
    pub auto_resume: bool,
    pub initially_suspended: bool,
    pub max_concurrency_level: u32,
    /// サイズの変更で、前のサイズのインスタンスと新しいサイズのインスタンスが同時に動き始めた時刻。前のサイズの
    /// インスタンスがすべて止まるまで（`SHOW WAREHOUSES` の独自の列。仕様書 §6.2）。
    pub overlap_since: Option<Timestamp>,
    /// 最後のサイズの変更で、2つのインスタンスが同時に動いた時間（マイクロ秒）。
    pub last_overlap_micros: Option<i64>,
    /// 割り当てられた Resource Monitor（オブジェクトID）。名前の変更では変わらない。
    pub resource_monitor: Option<ObjectId>,
    /// Resource Monitor の停止動作で止めている（日付が変わるか解除されるまで新規実行・再開を拒否する）。
    pub monitor_block: Option<ResourceMonitorBlock>,
}

impl Warehouse {
    pub const DEFAULT_AUTO_SUSPEND: u32 = 60;
    pub const MIN_AUTO_SUSPEND: u32 = 60;
    pub const DEFAULT_MAX_CONCURRENCY_LEVEL: u32 = 8;

    pub fn new(options: &WarehouseOptions) -> Result<Warehouse> {
        let size = options.size.unwrap_or(WarehouseSize::XSmall);
        size.ensure_available()?;
        let auto_suspend = normalize_auto_suspend(
            options
                .auto_suspend
                .unwrap_or(Some(Self::DEFAULT_AUTO_SUSPEND)),
        )?;
        let max_concurrency_level = options
            .max_concurrency_level
            .unwrap_or(Self::DEFAULT_MAX_CONCURRENCY_LEVEL);
        if max_concurrency_level == 0 {
            return Err(Error::new(
                ErrorCode::InvalidParameterValue,
                "MAX_CONCURRENCY_LEVEL must be at least 1.",
            ));
        }
        let initially_suspended = options.initially_suspended.unwrap_or(false);
        Ok(Warehouse {
            size,
            target_size: None,
            state: if initially_suspended {
                WarehouseState::Suspended
            } else {
                WarehouseState::Resuming
            },
            auto_suspend,
            auto_resume: options.auto_resume.unwrap_or(true),
            initially_suspended,
            max_concurrency_level,
            overlap_since: None,
            last_overlap_micros: None,
            resource_monitor: None,
            monitor_block: None,
        })
    }

    /// 実体が知らせる出来事を、知らせた時刻とともに適用する（同時に動く時間を数える）。状態が変わったら `true`。
    pub fn apply_at(&mut self, event: WarehouseEvent, now: Timestamp) -> Result<bool> {
        use WarehouseEvent as E;
        let before = self.clone();
        match event {
            E::ResizeSwitched(size) => {
                if self.state == WarehouseState::Resizing && self.targets(size) {
                    self.apply(E::ResizeReady(size))?;
                    // 続けてサイズを変えたときは、最初に重なり始めた時刻から数える。
                    self.overlap_since.get_or_insert(now);
                }
            }
            E::PreviousStopped => self.end_overlap(now),
            _ => {
                self.apply(event)?;
                // 止まったら、前のサイズのインスタンスも止まっている。
                if self.state == WarehouseState::Suspended {
                    self.end_overlap(now);
                }
            }
        }
        Ok(*self != before)
    }

    /// 実体が知らせたサイズが、今の変更先か（`None` はサイズを持たない古い記録）。
    fn targets(&self, size: Option<WarehouseSize>) -> bool {
        size.is_none() || size == self.target_size
    }

    fn end_overlap(&mut self, now: Timestamp) {
        if let Some(since) = self.overlap_since.take() {
            self.last_overlap_micros = Some(now.0.saturating_sub(since.0).max(0));
        }
    }

    /// 出来事を適用する。状態が変わったら `true`。
    pub fn apply(&mut self, event: WarehouseEvent) -> Result<bool> {
        use WarehouseEvent as E;
        use WarehouseState as S;
        let invalid = |state: WarehouseState, what: &str| {
            Err(Error::new(
                ErrorCode::InvalidState,
                format!(
                    "Invalid state. Warehouse is {} and cannot {what}.",
                    state.name()
                ),
            ))
        };
        let before = self.clone();
        match (self.state, event) {
            (S::Suspended, E::Resume) => self.state = S::Resuming,
            (S::Suspended, E::QueryArrived) => {
                if !self.auto_resume {
                    return Err(Error::new(
                        ErrorCode::WarehouseSuspended,
                        "Warehouse is suspended and AUTO_RESUME is FALSE.",
                    ));
                }
                self.state = S::Resuming;
            }
            (S::Suspended, E::Resize(size)) => {
                size.ensure_available()?;
                self.size = size;
            }
            (S::Suspended, E::Suspend) => return invalid(self.state, "be suspended"),
            (S::Suspended | S::Suspending, E::AutoSuspend | E::Drained) => {
                self.state = S::Suspended;
            }

            (S::Resuming, E::Ready) => {
                if let Some(size) = self.target_size.take() {
                    self.size = size;
                }
                self.state = S::Started;
            }
            (S::Resuming, E::Resize(size)) => {
                size.ensure_available()?;
                self.size = size;
                self.target_size = None;
            }

            (S::Started, E::Resize(size)) => {
                size.ensure_available()?;
                if size != self.size {
                    self.target_size = Some(size);
                    self.state = S::Resizing;
                }
            }

            (S::Resizing, E::ResizeReady(size)) if self.targets(size) => {
                if let Some(size) = self.target_size.take() {
                    self.size = size;
                }
                self.state = S::Started;
            }
            (S::Resizing, E::ResizeFailed(size)) if self.targets(size) => {
                self.target_size = None;
                self.state = S::Started;
            }
            (S::Resizing, E::Resize(size)) => {
                size.ensure_available()?;
                if size == self.size {
                    self.target_size = None;
                    self.state = S::Started;
                } else {
                    self.target_size = Some(size);
                }
            }

            (S::Resuming | S::Started | S::Resizing, E::Suspend | E::AutoSuspend) => {
                if let Some(size) = self.target_size.take() {
                    self.size = size;
                }
                self.state = S::Suspending;
            }
            (S::Resuming | S::Started | S::Resizing, E::QueryArrived) => {}
            (S::Resuming | S::Started | S::Resizing, E::Resume) => {
                return invalid(self.state, "be resumed");
            }
            (S::Suspending, E::QueryArrived) => {
                // 止める途中も停止中と同じく、自動起動しないなら止めるのを取り消さない。
                if !self.auto_resume {
                    return Err(Error::new(
                        ErrorCode::WarehouseSuspended,
                        "Warehouse is suspending and AUTO_RESUME is FALSE.",
                    ));
                }
                self.state = S::Resuming;
            }
            (S::Suspending, E::Resume) => return invalid(self.state, "be resumed"),
            (S::Suspending, E::Suspend) => return invalid(self.state, "be suspended"),
            (S::Suspending, E::Resize(size)) => {
                size.ensure_available()?;
                self.size = size;
            }
            (S::Resuming, E::StartFailed) => {
                self.target_size = None;
                self.state = S::Suspended;
            }
            // 実体が知らせる事実は、遅れて届くことがある（停止の後に届いた準備完了など）。いまの状態に当てはまら
            // なければ何もしない（実体の側は、知らせた後にカタログの状態を読み直して合わせる）。
            (
                _,
                E::Ready
                | E::ResizeReady(_)
                | E::ResizeSwitched(_)
                | E::PreviousStopped
                | E::ResizeFailed(_)
                | E::Drained
                | E::StartFailed,
            ) => {}
        }
        Ok(*self != before)
    }

    pub fn set_auto_suspend(&mut self, value: Option<u32>) -> Result<()> {
        self.auto_suspend = normalize_auto_suspend(value)?;
        Ok(())
    }
}

/// `AUTO_SUSPEND`: `NULL` か0で自動停止しない。それ以外は60秒以上（仕様書 §6.1）。
fn normalize_auto_suspend(value: Option<u32>) -> Result<Option<u32>> {
    match value {
        None | Some(0) => Ok(None),
        Some(n) if n < Warehouse::MIN_AUTO_SUSPEND => Err(Error::new(
            ErrorCode::InvalidParameterValue,
            format!(
                "AUTO_SUSPEND must be 0, NULL, or at least {} seconds.",
                Warehouse::MIN_AUTO_SUSPEND
            ),
        )),
        Some(n) => Ok(Some(n)),
    }
}
