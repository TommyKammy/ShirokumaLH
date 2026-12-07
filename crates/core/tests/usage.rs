//! 費用の上限（仕様書 §6.4。計画1A-03のステップ4）。
use shirokuma_core::id::Timestamp;
use shirokuma_core::usage::{Limit, Limits, Usage};

const S: i64 = 1_000_000;
const DAY: i64 = 86_400 * S;

fn at(seconds: i64) -> Timestamp {
    // 適当な日の00:00 UTC から数える。
    Timestamp(20_000 * DAY + seconds * S)
}

fn usage(limits: Limits) -> Usage {
    let mut u = Usage::default();
    u.set_limits(limits);
    u
}

#[test]
fn no_limits_allow_everything() {
    let mut u = Usage::default();
    for i in 0..10 {
        let (g, changed) = u.start(&format!("W{i}@XSMALL"), "XSMALL", at(0)).unwrap();
        assert!(changed);
        assert_eq!(g.renew_at, None);
    }
    assert!(u.check_write().is_ok());
}

#[test]
fn the_instance_limit_counts_running_instances() {
    let mut u = usage(Limits {
        max_instances: Some(2),
        ..Limits::default()
    });
    u.start("A@XSMALL", "XSMALL", at(0)).unwrap();
    u.start("A@SMALL", "SMALL", at(1)).unwrap();
    assert_eq!(u.start("B@XSMALL", "XSMALL", at(2)), Err(Limit::Instances));
    // 動いているものの起動し直しは数え直さない。
    assert_eq!(
        u.start("A@SMALL", "SMALL", at(3)).map(|(_, c)| c),
        Ok(false)
    );
    assert!(u.stop("A@XSMALL", at(4)));
    assert!(!u.stop("A@XSMALL", at(5)));
    assert!(u.start("B@XSMALL", "XSMALL", at(6)).is_ok());
}

#[test]
fn the_daily_run_time_adds_up_running_and_finished_instances() {
    let mut u = usage(Limits {
        daily_run_seconds: Some(100),
        ..Limits::default()
    });
    // 同時に動く数の上限がなければ、残りを動いている数で割り、60秒より先にはしない。
    let (g, _) = u.start("A@XSMALL", "XSMALL", at(0)).unwrap();
    assert_eq!(g.renew_at, Some(at(60)));
    let (g, _) = u.start("B@XSMALL", "XSMALL", at(20)).unwrap();
    assert_eq!(g.renew_at, Some(at(60)));
    assert_eq!(u.run_micros_today(at(20)), 20 * S);
    u.stop("A@XSMALL", at(30));
    assert_eq!(u.run_micros_today(at(40)), 30 * S + 20 * S);
    assert_eq!(u.renew(at(40)).unwrap().renew_at, Some(at(90)));
    // 上限に達したら、続けることも、新しく起動することも、動いているものの起動し直しもできない。
    assert_eq!(u.renew(at(90)), Err(Limit::DailyRunTime));
    assert_eq!(
        u.start("C@XSMALL", "XSMALL", at(90)),
        Err(Limit::DailyRunTime)
    );
    assert_eq!(
        u.start("B@XSMALL", "XSMALL", at(91)),
        Err(Limit::DailyRunTime)
    );
}

#[test]
fn later_starts_cannot_overrun_earlier_grants() {
    // 同時に動く数の上限があれば、残りをその数で割る。後から起動したものがあっても、どれも使い切る前に確かめ直す。
    let mut u = usage(Limits {
        max_instances: Some(2),
        daily_run_seconds: Some(100),
        ..Limits::default()
    });
    let (a, _) = u.start("A@XSMALL", "XSMALL", at(0)).unwrap();
    assert_eq!(a.renew_at, Some(at(50)));
    let (b, _) = u.start("B@XSMALL", "XSMALL", at(10)).unwrap();
    assert_eq!(b.renew_at, Some(at(55)));
    // A が確かめ直す（50秒の時点で使ったのは 50 + 40 秒）。
    assert_eq!(u.renew(at(50)).unwrap().renew_at, Some(at(55)));
    assert_eq!(u.run_micros_today(at(55)), 100 * S);
    assert_eq!(u.renew(at(55)), Err(Limit::DailyRunTime));
}

#[test]
fn the_daily_run_time_starts_over_at_midnight_utc() {
    let mut u = usage(Limits {
        daily_run_seconds: Some(1800),
        ..Limits::default()
    });
    u.start("A@XSMALL", "XSMALL", at(DAY / S - 3600)).unwrap();
    assert_eq!(u.renew(at(DAY / S - 1)), Err(Limit::DailyRunTime));
    // 日をまたいだ稼働は、次の日には0時からの分だけ数える。
    let next = at(DAY / S + 600);
    assert_eq!(u.run_micros_today(next), 600 * S);
    assert!(u.renew(next).is_ok());
    u.stop("A@XSMALL", next);
    assert_eq!(u.run_micros_today(next), 600 * S);
    // 確かめ直しは、日が変わる時刻より後にしない。
    let mut u = usage(Limits {
        daily_run_seconds: Some(86_400),
        ..Limits::default()
    });
    let (g, _) = u.start("A@XSMALL", "XSMALL", at(DAY / S - 10)).unwrap();
    assert_eq!(g.renew_at, Some(at(DAY / S)));
}

#[test]
fn the_storage_limit_counts_quarantined_bytes_and_stops_new_writes() {
    let mut u = usage(Limits {
        storage_bytes: Some(1000),
        ..Limits::default()
    });
    assert!(u.add_storage(600));
    assert!(!u.add_storage(0));
    assert!(u.check_write().is_ok());
    assert!(u.set_quarantined(400));
    assert_eq!(u.counted_storage(), 1000);
    assert_eq!(u.check_write(), Err(Limit::Storage));
    // 上限を上げれば書ける。
    assert!(u.set_limits(Limits {
        storage_bytes: Some(2000),
        ..Limits::default()
    }));
    assert!(u.check_write().is_ok());
}

#[test]
fn a_suspended_warehouse_closes_only_the_reporting_gates_runs() {
    let mut u = Usage::default();
    u.start("W@XSMALL@OLD", "XSMALL", at(0)).unwrap();
    u.start("W@XSMALL@NEW", "XSMALL", at(0)).unwrap();
    u.start("W@SMALL@A@B", "SMALL", at(0)).unwrap();
    u.start("WX@XSMALL@OLD", "XSMALL", at(0)).unwrap();
    // 改名の直後: 前の名前の門が止まったと知らせても、新しい名前の門の稼働は閉じない。
    assert!(u.stop_warehouse("W", Some("OLD"), at(10)));
    assert!(!u.is_running("W@XSMALL@OLD"));
    assert!(u.is_running("W@XSMALL@NEW"));
    assert!(u.is_running("WX@XSMALL@OLD"));
    // 門の名前に `@` が入っていても取り違えない。
    assert!(!u.stop_warehouse("W", Some("B"), at(10)));
    assert!(u.stop_warehouse("W", Some("A@B"), at(10)));
    // 門が分からなければ、そのウェアハウスのすべて。
    assert!(u.stop_warehouse("W", None, at(10)));
    assert!(!u.is_running("W@XSMALL@NEW"));
    assert!(u.is_running("WX@XSMALL@OLD"));
}

#[test]
fn a_transfer_keeps_the_slot_and_stop_gate_closes_any_object_id() {
    let mut u = usage(Limits {
        max_instances: Some(1),
        ..Limits::default()
    });
    u.start("OLD@XSMALL@WH", "XSMALL", at(0)).unwrap();
    // 枠を空けずに移す（ほかのウェアハウスはその間も起動できない）。
    let (_, changed) = u
        .transfer("OLD@XSMALL@WH", "NEW@XSMALL@WH", at(10))
        .unwrap();
    assert!(changed);
    assert!(u.is_running("NEW@XSMALL@WH"));
    assert!(!u.is_running("OLD@XSMALL@WH"));
    assert_eq!(u.run_micros_today(at(20)), 20 * S);
    assert_eq!(
        u.start("B@XSMALL@B", "XSMALL", at(20)),
        Err(Limit::Instances)
    );
    // 移すものがなければ None（呼び出し側が許可を求める）。
    assert_eq!(u.transfer("OLD@XSMALL@WH", "X@XSMALL@WH", at(20)), None);
    // 門とサイズで閉じる（オブジェクトIDが分からなくても）。
    assert!(!u.stop_gate("WH", "SMALL", at(30)));
    assert!(!u.stop_gate("W", "XSMALL", at(30)));
    assert!(u.stop_gate("WH", "XSMALL", at(30)));
    assert!(u.start("B@XSMALL@B", "XSMALL", at(30)).is_ok());
}

#[test]
fn warm_pool_instances_count_toward_the_limit_and_move_to_a_warehouse() {
    let mut u = usage(Limits {
        max_instances: Some(2),
        warm_pool: 1,
        ..Limits::default()
    });
    // 待機プールの実体は、門の名前を空にして数える。同時に動く数の上限に含める。
    u.start("pool-1@XSMALL@", "XSMALL", at(0)).unwrap();
    u.start("W@SMALL@W", "SMALL", at(0)).unwrap();
    assert_eq!(u.pool_instances(), 1);
    assert_eq!(
        u.start("V@XSMALL@V", "XSMALL", at(1)),
        Err(Limit::Instances)
    );
    // ウェアハウスが引き取ると、枠を空けずにそのウェアハウスの稼働になる。
    assert!(u.transfer("pool-1@XSMALL@", "V@XSMALL@V", at(2)).is_some());
    assert_eq!(u.pool_instances(), 0);
    assert!(u.is_running("V@XSMALL@V"));
    // プールの実体をまとめて閉じる（ネイティブ版の再起動の後。門の名前が空）。
    u.start("pool-2@XSMALL@", "XSMALL", at(3)).unwrap_err();
    u.stop("W@SMALL@W", at(3));
    u.start("pool-2@XSMALL@", "XSMALL", at(3)).unwrap();
    assert!(u.stop_gate("", "XSMALL", at(4)));
    assert_eq!(u.pool_instances(), 0);
    assert!(u.is_running("V@XSMALL@V"));
}
