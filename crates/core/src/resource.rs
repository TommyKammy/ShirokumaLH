//! Resource Monitor（仕様書 §9.13.3、§6.4）。
//!
//! 1単位は XSMALL の稼働1秒。SMALL は毎秒2、MEDIUM は毎秒4単位として数える。期間は UTC 日次で、
//! 当日の使用量と発火状態は [`crate::usage::Usage`] が持つ。ここでは定義・検証・閾値の計算と、
//! 発火した動作の型だけを持つ。

use alloc::collections::BTreeSet;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::error::{Error, ErrorCode, Result};
use crate::id::{ObjectId, Timestamp};

/// 1単位（XSMALL 1秒）のマイクロ秒。
pub const MICROS_PER_UNIT: i128 = 1_000_000;

/// 停止・中断の配送に失敗したときに、もう一度確かめる間隔（マイクロ秒）。
pub const MONITOR_RETRY_MICROS: i64 = 1_000_000;

/// ウェアハウスのサイズごとの、毎秒の単位。使えないサイズは 0。
pub fn size_multiplier(size: &str) -> u64 {
    if size.eq_ignore_ascii_case("XSMALL") {
        1
    } else if size.eq_ignore_ascii_case("SMALL") {
        2
    } else if size.eq_ignore_ascii_case("MEDIUM") {
        4
    } else {
        0
    }
}

/// インスタンスの名前（`<ウェアハウスID>@<サイズ>@<門>`）からウェアハウスのIDを読む。
/// 待機プールのスロットなど、ウェアハウスIDでない名前は `None`。
pub fn instance_warehouse(instance: &str) -> Option<ObjectId> {
    let (warehouse, _) = instance.split_once('@')?;
    if warehouse.len() != 32 || !warehouse.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u128::from_str_radix(warehouse, 16).ok().map(ObjectId)
}

/// インスタンスの名前からサイズを読む。
pub fn instance_size(instance: &str) -> Option<String> {
    let (_, rest) = instance.split_once('@')?;
    let (size, _) = rest.split_once('@')?;
    Some(String::from(size))
}

/// Resource Monitor の動作。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum ResourceMonitorAction {
    Notify,
    Suspend,
    SuspendImmediate,
}

impl ResourceMonitorAction {
    pub const fn name(self) -> &'static str {
        match self {
            ResourceMonitorAction::Notify => "NOTIFY",
            ResourceMonitorAction::Suspend => "SUSPEND",
            ResourceMonitorAction::SuspendImmediate => "SUSPEND_IMMEDIATE",
        }
    }
}

/// 閾値と動作の組。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct ResourceMonitorTrigger {
    pub percent: u32,
    pub action: ResourceMonitorAction,
}

impl ResourceMonitorTrigger {
    pub fn display(self) -> String {
        format!("{}@{}", self.action.name(), self.percent)
    }
}

/// Resource Monitor の定義（`Detail::ResourceMonitor`）。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ResourceMonitorDetail {
    /// 費用の上限（単位）。正の整数。
    pub credit_quota: u64,
    pub triggers: Vec<ResourceMonitorTrigger>,
}

impl ResourceMonitorDetail {
    /// 定義の検証（仕様書 §9.13.3）。重複・不正値・上限超過を黙って受け付けない。
    pub fn validate(&self) -> Result<()> {
        let invalid = |message: &str| {
            Err(Error::new(
                ErrorCode::InvalidParameterValue,
                String::from(message),
            ))
        };
        if self.credit_quota == 0 {
            return invalid("CREDIT_QUOTA must be a positive integer.");
        }
        if self.triggers.is_empty() {
            return invalid("A resource monitor needs at least one trigger.");
        }
        let mut thresholds = BTreeSet::new();
        let (mut notify, mut suspend, mut immediate) = (0usize, 0usize, 0usize);
        for trigger in &self.triggers {
            if trigger.percent == 0 {
                return invalid("Trigger thresholds must be positive integers.");
            }
            if !thresholds.insert(trigger.percent) {
                return Err(Error::new(
                    ErrorCode::InvalidParameterValue,
                    format!(
                        "Trigger threshold {} PERCENT is specified more than once.",
                        trigger.percent
                    ),
                ));
            }
            match trigger.action {
                ResourceMonitorAction::Notify => notify += 1,
                ResourceMonitorAction::Suspend => suspend += 1,
                ResourceMonitorAction::SuspendImmediate => immediate += 1,
            }
        }
        if notify > 5 {
            return invalid("A resource monitor can have at most 5 NOTIFY triggers.");
        }
        if suspend > 1 {
            return invalid("A resource monitor can have at most one SUSPEND trigger.");
        }
        if immediate > 1 {
            return invalid("A resource monitor can have at most one SUSPEND_IMMEDIATE trigger.");
        }
        Ok(())
    }

    /// パーセントの閾値に相当する、重み付きマイクロ秒（残数を保持する整数）。
    pub fn threshold_micros(&self, percent: u32) -> i128 {
        i128::from(self.credit_quota)
            .saturating_mul(i128::from(percent))
            .saturating_mul(MICROS_PER_UNIT / 100)
    }

    /// `usage_micros`（重み付きマイクロ秒）が閾値以上か。整数だけで比べる。
    pub fn fires_at(&self, usage_micros: i128, percent: u32) -> bool {
        usage_micros >= self.threshold_micros(percent)
    }

    pub fn notify_limit(&self) -> usize {
        self.triggers
            .iter()
            .filter(|t| t.action == ResourceMonitorAction::Notify)
            .count()
    }
}

/// 停止動作（発火したもののうち強いもの）。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum ResourceMonitorBlock {
    Suspend,
    SuspendImmediate,
}

impl ResourceMonitorBlock {
    pub const fn name(self) -> &'static str {
        match self {
            ResourceMonitorBlock::Suspend => "SUSPEND",
            ResourceMonitorBlock::SuspendImmediate => "SUSPEND_IMMEDIATE",
        }
    }

    pub const fn message(self) -> &'static str {
        match self {
            ResourceMonitorBlock::Suspend => {
                "The warehouse is suspended because its resource monitor reached the SUSPEND threshold."
            }
            ResourceMonitorBlock::SuspendImmediate => {
                "The warehouse is suspended because its resource monitor reached the SUSPEND_IMMEDIATE threshold."
            }
        }
    }

    pub fn from_action(action: ResourceMonitorAction) -> Option<ResourceMonitorBlock> {
        match action {
            ResourceMonitorAction::Suspend => Some(ResourceMonitorBlock::Suspend),
            ResourceMonitorAction::SuspendImmediate => Some(ResourceMonitorBlock::SuspendImmediate),
            ResourceMonitorAction::Notify => None,
        }
    }
}

/// 発火した通知の記録。管理者が `SHOW RESOURCE MONITORS` で確認する。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct MonitorNotification {
    pub monitor: ObjectId,
    pub at: Timestamp,
    pub percent: u32,
    pub usage_micros: i128,
}

/// 1回の評価の結果。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct MonitorObservation {
    /// 当日の使用量（重み付きマイクロ秒）。
    pub usage_micros: i128,
    /// この評価で新しく閾値に達したトリガー。
    pub newly_fired: Vec<ResourceMonitorTrigger>,
    /// 当日すでに発火しているトリガー（今回の分を含む）。
    pub fired: Vec<ResourceMonitorTrigger>,
    /// 発火している停止動作のうち最も強いもの。
    pub control: Option<ResourceMonitorBlock>,
    /// 日付の切り替えで発火状態を消したか、新しく発火したか。
    pub changed: bool,
}

/// 発火しているトリガーから最も強い停止動作を選ぶ。
pub fn strongest_control(fired: &[ResourceMonitorTrigger]) -> Option<ResourceMonitorBlock> {
    if fired
        .iter()
        .any(|t| t.action == ResourceMonitorAction::SuspendImmediate)
    {
        Some(ResourceMonitorBlock::SuspendImmediate)
    } else if fired
        .iter()
        .any(|t| t.action == ResourceMonitorAction::Suspend)
    {
        Some(ResourceMonitorBlock::Suspend)
    } else {
        None
    }
}
