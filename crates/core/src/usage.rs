//! 費用の上限（仕様書 §6.4。計画1A-03のステップ4）。
//!
//! アカウントで1つ。デプロイの設定で決めた上限（[`Limits`]）と、それに対する使用量を持つ。
//!
//! - **同時に動くインスタンスの数**: ウェアハウスとサイズの組ごとの実体（サイズの変更中の2つ目、待機プールを含む）。
//! - **1日の実行時間**: その日（UTC）にインスタンスが動いた時間の合計。日をまたぐ稼働は、その日の分だけ数える。
//! - **保存量**: コミットが書いたファイルのバイト数の合計と、結果不明の操作のために回収を止めているバイト数
//!   （仕様書 §3.6.6）。上限に達したら新しい書き込みを止める。回収を再開する理由にはしない。
//!
//! 実体の起動の前に [`Usage::start`] で許可を得て、止めたら [`Usage::stop`] を呼ぶ。1日の実行時間は、動いている
//! 実体が [`Grant::renew_at`] に [`Usage::renew`] で確かめ直す（残りの時間を動いている数で割った時刻なので、
//! 確かめ直す前に上限を超えない）。時刻は外から渡す（コアは時計を読まない）。
//!
//! 待機プールのインスタンスは、門の名前を空にした名前（`<スロット>@<サイズ>@`）で数える（識別子は空にならないので、
//! ウェアハウスの門と取り違えない）。ウェアハウスが引き取るときは [`Usage::transfer`] で枠を空けずに付け替える。

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::vec::Vec;

use crate::catalog::{Catalog, Detail};
use crate::id::{ObjectId, Timestamp};
use crate::resource::{
    MICROS_PER_UNIT, MonitorNotification, MonitorObservation, ResourceMonitorAction,
    ResourceMonitorDetail, ResourceMonitorTrigger, strongest_control,
};

/// 1日（マイクロ秒）。
const DAY_MICROS: i64 = 86_400 * 1_000_000;

/// 確かめ直すまでの最短の時間（マイクロ秒）。残りが少ないときに、確かめ直しが続かないようにする。
const MIN_RENEW_MICROS: i64 = 1_000_000;

/// 同時に動く数の上限がないときに、確かめ直すまでの最長の時間（マイクロ秒）。後から起動したインスタンスで残りの
/// 減り方が速くなっても、前からのインスタンスはこの時間のうちに確かめ直す。
const MAX_RENEW_MICROS: i64 = 60 * 1_000_000;

/// 費用の上限。`None` は上限なし。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Limits {
    /// 同時に動くインスタンスの数。
    pub max_instances: Option<u32>,
    /// 1日（UTC）の実行時間の合計（秒）。
    pub daily_run_seconds: Option<u64>,
    /// 保存量（バイト）。
    pub storage_bytes: Option<u64>,
    /// 待機プールのインスタンスの数（既定0）。
    pub warm_pool: u32,
}

/// 上限のどれに当たったか。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Limit {
    Instances,
    DailyRunTime,
    Storage,
}

impl Limit {
    pub const fn as_str(self) -> &'static str {
        match self {
            Limit::Instances => "instances",
            Limit::DailyRunTime => "daily_run_time",
            Limit::Storage => "storage",
        }
    }

    /// 利用者に返すメッセージ。
    pub const fn message(self) -> &'static str {
        match self {
            Limit::Instances => {
                "The account has reached its limit on running warehouse instances. Suspend another warehouse and try again."
            }
            Limit::DailyRunTime => {
                "The account has used up its daily warehouse run time. Warehouses can start again after 00:00 UTC."
            }
            Limit::Storage => {
                "The account has reached its storage limit. New writes are refused until storage is freed or the limit is raised."
            }
        }
    }
}

/// 起動の許可。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Grant {
    /// 1日の実行時間を確かめ直す時刻。上限がなければ `None`。
    pub renew_at: Option<Timestamp>,
}

/// 動いているインスタンス。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Run {
    pub size: String,
    pub since: Timestamp,
}

/// 使用量。記録の再生で作り直す（時刻は記録に含まれる）。
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct Usage {
    limits: Limits,
    /// インスタンスの名前（`<ウェアハウス>@<サイズ>` など）ごとの稼働。
    running: BTreeMap<String, Run>,
    /// `finished_micros` を数えている日（UTCの1970-01-01からの日数）。
    day: i64,
    /// その日に止まった稼働が、その日に動いた時間の合計。
    finished_micros: i64,
    /// コミットが書いたファイルのバイト数の合計。
    storage_bytes: u64,
    /// 結果不明の操作のために回収を止めているバイト数（操作の台帳がAccount DOに入る1A-04で数える）。
    quarantined_bytes: u64,
    /// Resource Monitor の当日の計測と発火状態（仕様書 §9.13.3）。
    monitors: MonitorMeters,
}

#[derive(Clone, PartialEq, Eq, Debug)]
struct ActiveSegment {
    monitor: ObjectId,
    start: Timestamp,
    weight: u64,
}

#[derive(Clone, PartialEq, Eq, Debug)]
struct MonitorDay {
    day: i64,
    /// 当日止まった稼働の重み付きマイクロ秒。
    finished: i128,
    fired: BTreeSet<ResourceMonitorTrigger>,
}

#[derive(Clone, PartialEq, Eq, Debug, Default)]
struct MonitorMeters {
    /// ウェアハウスID →Resource Monitor ID。解除したものは含まない。
    assignments: BTreeMap<ObjectId, ObjectId>,
    /// 稼働中のインスタンス（`<ウェアハウスID>@<サイズ>@<門>`）→計測中の区間。
    active: BTreeMap<String, ActiveSegment>,
    days: BTreeMap<ObjectId, MonitorDay>,
    notifications: Vec<MonitorNotification>,
}

fn day_of(t: Timestamp) -> i64 {
    t.0.div_euclid(DAY_MICROS)
}

impl Usage {
    pub fn limits(&self) -> Limits {
        self.limits
    }

    /// 上限を変える（デプロイの設定が変わった）。変わったら真。
    pub fn set_limits(&mut self, limits: Limits) -> bool {
        if self.limits == limits {
            return false;
        }
        self.limits = limits;
        true
    }

    /// 動いているインスタンス。
    pub fn running(&self) -> impl Iterator<Item = (&str, &Run)> {
        self.running.iter().map(|(k, v)| (k.as_str(), v))
    }

    pub fn is_running(&self, instance: &str) -> bool {
        self.running.contains_key(instance)
    }

    /// ウェアハウスの Resource Monitor の割り当てを、いまのカタログに合わせる。
    /// 付け替え・解除の時点までの使用量を元の Monitor に残し、新しい割り当ての計測はその時点から始める。
    /// 稼働中に割り当てた場合も、その時点から加算する。
    pub fn sync_resource_monitors(
        &mut self,
        assignments: &BTreeMap<ObjectId, Option<ObjectId>>,
        now: Timestamp,
    ) -> bool {
        let next: BTreeMap<ObjectId, ObjectId> = assignments
            .iter()
            .filter_map(|(warehouse, monitor)| monitor.map(|m| (*warehouse, m)))
            .collect();
        let mut changed = next != self.monitors.assignments;
        self.monitors.assignments = next;
        // 稼働中のインスタンスの割り当てを合わせる。割り当てが変わった区間はそこで締める。
        let running: Vec<(String, ObjectId, Option<String>, String)> = self
            .running
            .iter()
            .filter_map(|(key, run)| {
                let warehouse = crate::resource::instance_warehouse(key)?;
                Some((
                    key.clone(),
                    warehouse,
                    crate::resource::instance_size(key),
                    run.size.clone(),
                ))
            })
            .collect();
        let active_keys: Vec<String> = self.monitors.active.keys().cloned().collect();
        let running_map: BTreeMap<&str, (ObjectId, &str)> = running
            .iter()
            .map(|(key, w, size, run_size)| {
                (
                    key.as_str(),
                    (*w, size.as_deref().unwrap_or(run_size.as_str())),
                )
            })
            .collect();
        // 消えた稼働・割り当てが変わった稼働の区間を締める。
        for key in active_keys {
            let Some(segment) = self.monitors.active.get(&key).cloned() else {
                continue;
            };
            let desired = running_map
                .get(key.as_str())
                .and_then(|(warehouse, _)| self.monitors.assignments.get(warehouse).copied());
            if desired != Some(segment.monitor)
                && let Some(old) = self.monitors.active.remove(&key)
            {
                changed |= Self::fold_segment(
                    &mut self.monitors.days,
                    old.monitor,
                    old.start,
                    now,
                    old.weight,
                );
            }
        }
        // 新しく割り当てられた稼働（割り当て前に動いていたものを含む）の区間を始める。
        for (key, warehouse, size, run_size) in running {
            if self.monitors.active.contains_key(&key) {
                continue;
            }
            let Some(monitor) = self.monitors.assignments.get(&warehouse).copied() else {
                continue;
            };
            let size = size.as_deref().unwrap_or(run_size.as_str());
            let weight = crate::resource::size_multiplier(size);
            if weight == 0 {
                continue;
            }
            self.monitors.active.insert(
                key,
                ActiveSegment {
                    monitor,
                    start: now,
                    weight,
                },
            );
            changed = true;
        }
        changed
    }

    fn fold_segment(
        days: &mut BTreeMap<ObjectId, MonitorDay>,
        monitor: ObjectId,
        start: Timestamp,
        end: Timestamp,
        weight: u64,
    ) -> bool {
        if weight == 0 || end.0 <= start.0 {
            return false;
        }
        let day = day_of(end);
        let day_start = day.saturating_mul(DAY_MICROS);
        let from = start.0.max(day_start);
        if end.0 <= from {
            return false;
        }
        let add = i128::from(end.0 - from) * i128::from(weight);
        let entry = days.entry(monitor).or_insert_with(|| MonitorDay {
            day,
            finished: 0,
            fired: BTreeSet::new(),
        });
        let mut changed = false;
        if entry.day < day {
            changed = !entry.fired.is_empty() || entry.finished != 0;
            *entry = MonitorDay {
                day,
                finished: 0,
                fired: BTreeSet::new(),
            };
        } else if entry.day > day {
            return false;
        }
        if add > 0 {
            entry.finished = entry.finished.saturating_add(add);
            changed = true;
        }
        changed
    }

    fn start_monitor_segment(&mut self, instance: &str, size: &str, now: Timestamp) -> bool {
        let Some(warehouse) = crate::resource::instance_warehouse(instance) else {
            return false;
        };
        let Some(monitor) = self.monitors.assignments.get(&warehouse).copied() else {
            return false;
        };
        let weight = crate::resource::size_multiplier(size);
        if weight == 0 {
            return false;
        }
        self.monitors.active.insert(
            String::from(instance),
            ActiveSegment {
                monitor,
                start: now,
                weight,
            },
        );
        true
    }

    fn stop_monitor_segment(&mut self, instance: &str, now: Timestamp) -> bool {
        let Some(segment) = self.monitors.active.remove(instance) else {
            return false;
        };
        Self::fold_segment(
            &mut self.monitors.days,
            segment.monitor,
            segment.start,
            now,
            segment.weight,
        )
    }

    /// 当日の使用量（重み付きマイクロ秒）。秒未満の端数を保つ。
    pub fn monitor_usage_micros(&self, monitor: ObjectId, now: Timestamp) -> i128 {
        let day = day_of(now);
        let day_start = day.saturating_mul(DAY_MICROS);
        let finished = self
            .monitors
            .days
            .get(&monitor)
            .filter(|d| d.day == day)
            .map_or(0, |d| d.finished);
        let active: i128 = self
            .monitors
            .active
            .values()
            .filter(|segment| segment.monitor == monitor)
            .map(|segment| {
                let from = segment.start.0.max(day_start);
                if now.0 > from {
                    i128::from(now.0 - from) * i128::from(segment.weight)
                } else {
                    0
                }
            })
            .sum();
        finished.saturating_add(active)
    }

    /// 当日すでに発火しているトリガー。日付が変わっていれば空。
    pub fn monitor_fired(&self, monitor: ObjectId, now: Timestamp) -> Vec<ResourceMonitorTrigger> {
        let day = day_of(now);
        self.monitors
            .days
            .get(&monitor)
            .filter(|d| d.day == day)
            .map(|d| d.fired.iter().copied().collect())
            .unwrap_or_default()
    }

    /// この Monitor の通知の記録（古い順）。
    pub fn monitor_notifications(&self, monitor: ObjectId) -> Vec<&MonitorNotification> {
        self.monitors
            .notifications
            .iter()
            .filter(|n| n.monitor == monitor)
            .collect()
    }

    /// 稼働中のインスタンスの、この Monitor の毎秒の単位（重みの合計）。
    pub fn monitor_rate(&self, monitor: ObjectId) -> u64 {
        self.monitors
            .active
            .values()
            .filter(|segment| segment.monitor == monitor)
            .fold(0u64, |sum, segment| sum.saturating_add(segment.weight))
    }

    /// そのウェアハウスの稼働（停止の知らせがまだ閉じていない実体）が残っているか。
    pub fn has_running_warehouse(&self, warehouse: ObjectId) -> bool {
        self.running
            .keys()
            .any(|key| crate::resource::instance_warehouse(key) == Some(warehouse))
    }

    /// ある Monitor を、いまの時刻で評価する。日付が変わっていれば使用量と発火状態を戻す。
    /// 閾値以上で当日1回だけ発火し、NOTIFY は通知の記録を残す。
    pub fn evaluate_resource_monitor(
        &mut self,
        monitor: ObjectId,
        detail: &ResourceMonitorDetail,
        now: Timestamp,
    ) -> MonitorObservation {
        let day = day_of(now);
        let mut changed = false;
        match self.monitors.days.get_mut(&monitor) {
            None => {
                self.monitors.days.insert(
                    monitor,
                    MonitorDay {
                        day,
                        finished: 0,
                        fired: BTreeSet::new(),
                    },
                );
            }
            Some(entry) if entry.day < day => {
                changed |= !entry.fired.is_empty();
                *entry = MonitorDay {
                    day,
                    finished: 0,
                    fired: BTreeSet::new(),
                };
            }
            _ => {}
        }
        let usage = self.monitor_usage_micros(monitor, now);
        let mut newly = Vec::new();
        let mut notifications = Vec::new();
        for trigger in &detail.triggers {
            let already = self
                .monitors
                .days
                .get(&monitor)
                .is_some_and(|d| d.day == day && d.fired.contains(trigger));
            if !already && detail.fires_at(usage, trigger.percent) {
                if let Some(entry) = self.monitors.days.get_mut(&monitor) {
                    entry.fired.insert(*trigger);
                }
                newly.push(*trigger);
                if trigger.action == ResourceMonitorAction::Notify {
                    notifications.push(MonitorNotification {
                        monitor,
                        at: now,
                        percent: trigger.percent,
                        usage_micros: usage,
                    });
                }
            }
        }
        if !newly.is_empty() {
            changed = true;
            self.monitors.notifications.extend(notifications);
        }
        let fired = self.monitor_fired(monitor, now);
        MonitorObservation {
            usage_micros: usage,
            newly_fired: newly,
            control: strongest_control(&fired),
            fired,
            changed,
        }
    }

    /// 次に Resource Monitor を確かめる時刻（UTC の日付変更を含む）。予定がなければ `None`。
    pub fn resource_deadline(&self, catalog: &Catalog, now: Timestamp) -> Option<Timestamp> {
        let day = day_of(now);
        let next_day = Timestamp(day.saturating_add(1).saturating_mul(DAY_MICROS));
        let monitors: BTreeMap<ObjectId, &ResourceMonitorDetail> = catalog
            .objects()
            .filter(|o| o.is_active() && o.kind == crate::kind::ObjectKind::ResourceMonitor)
            .filter_map(|o| match &o.detail {
                Detail::ResourceMonitor(detail) => Some((o.id, detail)),
                _ => None,
            })
            .collect();
        let mut best: Option<Timestamp> = None;
        let mut consider = |at: Timestamp| {
            best = Some(match best {
                Some(cur) if cur <= at => cur,
                _ => at,
            });
        };
        let mut seen = BTreeSet::new();
        for o in catalog.objects() {
            if !o.is_active() || o.kind != crate::kind::ObjectKind::Warehouse {
                continue;
            }
            let Detail::Warehouse(warehouse) = &o.detail else {
                continue;
            };
            let Some(monitor) = warehouse.resource_monitor else {
                continue;
            };
            let Some(detail) = monitors.get(&monitor).copied() else {
                continue;
            };
            let fired = self.monitor_fired(monitor, now);
            if warehouse.monitor_block.is_some() {
                // 停止・中断の配送が gate に届いていない間は、対象の全ウェアハウスを確かめて
                // 短い間隔で知らせ直す。停止済みと確認できたら日付変更まで待つ。
                let pending = warehouse.state != crate::warehouse::WarehouseState::Suspended
                    || self.has_running_warehouse(o.id);
                if pending {
                    consider(Timestamp(
                        now.0.saturating_add(crate::resource::MONITOR_RETRY_MICROS),
                    ));
                } else if strongest_control(&fired).is_none() {
                    // 日付が変わって前日の停止 block だけが残った（当日の発火なし・全台停止済み）。
                    // 直ちに観測して解消する。block が外れれば以降は即時期限を返さない。
                    consider(now);
                }
            }
            // 閾値の計算は Monitor ごとに一度だけ行う。
            if !seen.insert(monitor) {
                continue;
            }
            let usage = self.monitor_usage_micros(monitor, now);
            let rate = self.monitor_rate(monitor);
            if !fired.is_empty() || rate > 0 {
                consider(next_day);
            }
            for trigger in &detail.triggers {
                if fired.contains(trigger) {
                    continue;
                }
                let threshold = detail.threshold_micros(trigger.percent);
                if usage >= threshold {
                    consider(now);
                    continue;
                }
                if rate == 0 {
                    continue;
                }
                let remaining = threshold.saturating_sub(usage);
                let r = i128::from(rate);
                let micros = remaining.saturating_add(r - 1) / r;
                let delta = i64::try_from(micros).unwrap_or(i64::MAX);
                let at = Timestamp(now.0.saturating_add(delta));
                consider(if at.0 > next_day.0 { next_day } else { at });
            }
        }
        best
    }

    /// 端数のない表示用のクレジット（マイクロ秒を切り捨て）。
    pub fn monitor_used_credits(usage_micros: i128) -> i64 {
        i64::try_from(usage_micros / MICROS_PER_UNIT).unwrap_or(i64::MAX)
    }

    /// 日が変わっていたら、その日の数え方に切り替える。
    fn roll(&mut self, now: Timestamp) {
        let day = day_of(now);
        if day > self.day {
            self.day = day;
            self.finished_micros = 0;
        }
    }

    fn day_start(&self, now: Timestamp) -> i64 {
        day_of(now) * DAY_MICROS
    }

    /// `now` の日（UTC）にインスタンスが動いた時間（マイクロ秒）。
    pub fn run_micros_today(&self, now: Timestamp) -> i64 {
        let start = self.day_start(now);
        let finished = if self.day == day_of(now) {
            self.finished_micros
        } else {
            0
        };
        let running: i64 = self
            .running
            .values()
            .map(|r| (now.0 - r.since.0.max(start)).max(0))
            .sum();
        finished + running
    }

    /// 1日の実行時間の残り（マイクロ秒）。上限がなければ `None`。
    fn remaining_micros(&self, now: Timestamp) -> Option<i64> {
        let limit = self.limits.daily_run_seconds?;
        let limit = i64::try_from(limit)
            .unwrap_or(i64::MAX / 1_000_000)
            .saturating_mul(1_000_000);
        Some(limit - self.run_micros_today(now))
    }

    /// 確かめ直す時刻: 残りの時間を、動いている数で割った後。日が変わる時刻より後にはしない（日が変わると残りが戻る）。
    ///
    /// 同時に動く数の上限があれば、残りをその数で割る（後からほかが起動しても、上限の数が同時に動いて使い切る時刻より
    /// 前に、どのインスタンスも確かめ直す）。上限がなければ、動いている数で割り、[`MAX_RENEW_MICROS`] より先にしない。
    fn renew_at(&self, now: Timestamp) -> Option<Timestamp> {
        let remaining = self.remaining_micros(now)?;
        let running = self.running.len().max(1);
        let (n, cap) = match self.limits.max_instances {
            Some(max) => (
                running.max(usize::try_from(max).unwrap_or(usize::MAX)),
                i64::MAX,
            ),
            None => (running, MAX_RENEW_MICROS),
        };
        let n = i64::try_from(n).unwrap_or(i64::MAX);
        let next_day = self.day_start(now) + DAY_MICROS;
        let at = now.0 + (remaining / n).min(cap).max(MIN_RENEW_MICROS);
        Some(Timestamp(at.min(next_day.max(now.0 + MIN_RENEW_MICROS))))
    }

    /// 起動してよいか（状態は変えない）。
    ///
    /// 1日の実行時間を使い切っていたら、動いているもの（止める途中のもの）の起動し直しも断る（使い切って止める途中の
    /// ウェアハウスを、新しいクエリで起動し直させない）。
    pub fn check_start(&self, instance: &str, now: Timestamp) -> Result<(), Limit> {
        if let Some(remaining) = self.remaining_micros(now)
            && remaining <= 0
        {
            return Err(Limit::DailyRunTime);
        }
        if self.running.contains_key(instance) {
            return Ok(());
        }
        if let Some(max) = self.limits.max_instances
            && self.running.len() >= usize::try_from(max).unwrap_or(usize::MAX)
        {
            return Err(Limit::Instances);
        }
        Ok(())
    }

    /// インスタンスの起動を許可し、稼働を記録する。すでに動いていれば、記録を変えずに許可する。
    /// 戻り値の真偽は、状態が変わったか。
    pub fn start(
        &mut self,
        instance: &str,
        size: &str,
        now: Timestamp,
    ) -> Result<(Grant, bool), Limit> {
        self.check_start(instance, now)?;
        self.roll(now);
        let changed = !self.running.contains_key(instance);
        if changed {
            self.running.insert(
                String::from(instance),
                Run {
                    size: String::from(size),
                    since: now,
                },
            );
            self.start_monitor_segment(instance, size, now);
        }
        Ok((
            Grant {
                renew_at: self.renew_at(now),
            },
            changed,
        ))
    }

    /// 動いているインスタンスが続けてよいか（状態は変えない）。止まっているもの（記録がない）にも、上限に
    /// 達していなければ許可を返す（呼び出し側は起動し直すときに [`Usage::start`] を通す）。
    pub fn renew(&self, now: Timestamp) -> Result<Grant, Limit> {
        if let Some(remaining) = self.remaining_micros(now)
            && remaining <= 0
        {
            return Err(Limit::DailyRunTime);
        }
        Ok(Grant {
            renew_at: self.renew_at(now),
        })
    }

    /// インスタンスの停止を記録する。動いていなければ何もしない（偽）。
    pub fn stop(&mut self, instance: &str, now: Timestamp) -> bool {
        let Some(run) = self.running.remove(instance) else {
            return false;
        };
        self.roll(now);
        let start = self.day_start(now);
        self.finished_micros += (now.0 - run.since.0.max(start)).max(0);
        self.stop_monitor_segment(instance, now);
        true
    }

    /// 稼働の名前を、同じ実体のまま付け替える（`CREATE OR REPLACE` で、動いている実体を新しいオブジェクトIDの
    /// ウェアハウスが使い続ける）。枠を空けずに移すので、ほかのウェアハウスに取られない。`from` が動いていなければ
    /// 何もしない（`None`。呼び出し側は [`Usage::start`] で許可を求める）。`to` がすでに動いていれば `from` を閉じる。
    /// 戻り値は許可（同じ実体なので断らない。1日の実行時間は `renew_at` に確かめ直す）と、状態が変わったか。
    pub fn transfer(&mut self, from: &str, to: &str, now: Timestamp) -> Option<(Grant, bool)> {
        if from == to || !self.running.contains_key(from) {
            return None;
        }
        if self.running.contains_key(to) {
            self.stop(from, now);
        } else if let Some(run) = self.running.remove(from) {
            self.stop_monitor_segment(from, now);
            let size = run.size.clone();
            self.running.insert(String::from(to), run);
            self.start_monitor_segment(to, &size, now);
        }
        Some((
            Grant {
                renew_at: self.renew_at(now),
            },
            true,
        ))
    }

    /// 名前（`<ウェアハウス>@<サイズ>@<門>`）を分ける。サイズとオブジェクトIDに `@` は入らない。門の名前（引用符付きの
    /// 識別子）には入りうる。
    fn parts(name: &str) -> Option<(&str, &str, &str)> {
        let (warehouse, rest) = name.split_once('@')?;
        let (size, gate) = rest.split_once('@')?;
        Some((warehouse, size, gate))
    }

    fn stop_where(&mut self, now: Timestamp, keep: impl Fn(&str, &str, &str) -> bool) -> bool {
        let names: alloc::vec::Vec<String> = self
            .running
            .keys()
            .filter(|k| Self::parts(k).is_some_and(|(w, s, g)| keep(w, s, g)))
            .cloned()
            .collect();
        let mut changed = false;
        for name in names {
            changed |= self.stop(&name, now);
        }
        changed
    }

    /// ウェアハウス `warehouse`（オブジェクトID）の、門 `gate` のインスタンスの停止をすべて記録する（ウェアハウスが
    /// 止まったのに、止めた知らせが届かなかった稼働を閉じる）。`gate` が `None` なら、そのウェアハウスのすべて。
    /// 1つでも閉じたら真。
    ///
    /// 改名の直後は前の名前の門と新しい名前の門が別の実体を動かすので、止まったと知らせた門の分だけ閉じる。
    pub fn stop_warehouse(&mut self, warehouse: &str, gate: Option<&str>, now: Timestamp) -> bool {
        self.stop_where(now, |w, _, g| {
            w == warehouse && gate.is_none_or(|gate| gate == g)
        })
    }

    /// 門 `gate` の、サイズ `size` の実体を止めた（どのオブジェクトIDで記録したか門が覚えていない。門が作り直された
    /// 後や、ウェアハウスが削除された後）。門とサイズが同じ稼働は同じ実体なので、オブジェクトIDによらず閉じる。
    pub fn stop_gate(&mut self, gate: &str, size: &str, now: Timestamp) -> bool {
        self.stop_where(now, |_, s, g| s == size && g == gate)
    }

    /// 待機プールのインスタンス（門の名前が空）のうち、動いているものの数。
    pub fn pool_instances(&self) -> usize {
        self.running
            .keys()
            .filter(|k| Self::parts(k).is_some_and(|(_, _, g)| g.is_empty()))
            .count()
    }

    /// コミットが書いたバイト数を足す。
    pub fn add_storage(&mut self, bytes: u64) -> bool {
        if bytes == 0 {
            return false;
        }
        self.storage_bytes = self.storage_bytes.saturating_add(bytes);
        true
    }

    /// 結果不明の操作のために回収を止めているバイト数（1A-04で台帳から数える）。
    pub fn set_quarantined(&mut self, bytes: u64) -> bool {
        if self.quarantined_bytes == bytes {
            return false;
        }
        self.quarantined_bytes = bytes;
        true
    }

    /// Unique live data and delete files after a completed, fenced sweep.
    pub fn reconcile_storage(&mut self, bytes: u64) {
        self.storage_bytes = bytes;
    }

    pub fn storage_bytes(&self) -> u64 {
        self.storage_bytes
    }

    pub fn quarantined_bytes(&self) -> u64 {
        self.quarantined_bytes
    }

    /// 保存量の上限に照らした、上限を数える保存量（書いたバイト数と、回収を止めているバイト数）。
    pub fn counted_storage(&self) -> u64 {
        self.storage_bytes.saturating_add(self.quarantined_bytes)
    }

    /// 新しい書き込みを始めてよいか。
    pub fn check_write(&self) -> Result<(), Limit> {
        match self.limits.storage_bytes {
            Some(limit) if self.counted_storage() >= limit => Err(Limit::Storage),
            _ => Ok(()),
        }
    }
}
