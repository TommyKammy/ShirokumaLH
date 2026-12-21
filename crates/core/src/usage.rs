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

use alloc::collections::BTreeMap;
use alloc::string::String;

use crate::id::Timestamp;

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
            self.running.insert(String::from(to), run);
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
