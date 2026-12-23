//! Resource Monitor（仕様書 §9.13.3）: 定義・検証・割り当て・使用量の集計・日次リセット・発火。
mod common;

use common::*;
use shirokuma_core::catalog::{CreateMode, Detail};
use shirokuma_core::error::ErrorCode;
use shirokuma_core::id::{ObjectId, Timestamp};
use shirokuma_core::ident::{Ident, ObjectName};
use shirokuma_core::kind::ObjectKind;
use shirokuma_core::privilege::Privilege;
use shirokuma_core::resource::{
    ResourceMonitorAction, ResourceMonitorBlock, ResourceMonitorDetail, ResourceMonitorTrigger,
};
use shirokuma_core::usage::Usage;
use shirokuma_core::warehouse::WarehouseEvent;
use std::collections::BTreeMap;

const S: i64 = 1_000_000;
const DAY: i64 = 86_400 * S;

fn detail(quota: u64, triggers: &[(u32, ResourceMonitorAction)]) -> ResourceMonitorDetail {
    ResourceMonitorDetail {
        credit_quota: quota,
        triggers: triggers
            .iter()
            .map(|&(percent, action)| ResourceMonitorTrigger { percent, action })
            .collect(),
    }
}

fn name(s: &str) -> Ident {
    Ident::parse(s, false).unwrap()
}

fn obj_name(s: &str) -> ObjectName {
    ObjectName::parse(s, false).unwrap()
}

fn key(id: ObjectId, size: &str) -> String {
    format!("{:032x}@{}@G", id.0, size)
}

fn at(seconds: i64) -> Timestamp {
    Timestamp(20 * DAY + seconds * S)
}

#[test]
fn resource_monitor_definition_validation() {
    let ok = detail(
        10,
        &[
            (50, ResourceMonitorAction::Notify),
            (75, ResourceMonitorAction::Notify),
            (100, ResourceMonitorAction::Suspend),
            (150, ResourceMonitorAction::SuspendImmediate),
        ],
    );
    assert!(ok.validate().is_ok());
    assert_eq!(
        detail(0, &[(100, ResourceMonitorAction::Suspend)])
            .validate()
            .unwrap_err()
            .code,
        ErrorCode::InvalidParameterValue
    );
    assert_eq!(
        detail(1, &[]).validate().unwrap_err().code,
        ErrorCode::InvalidParameterValue
    );
    assert_eq!(
        detail(1, &[(0, ResourceMonitorAction::Notify)])
            .validate()
            .unwrap_err()
            .code,
        ErrorCode::InvalidParameterValue
    );
    // Duplicate thresholds are rejected.
    assert_eq!(
        detail(
            1,
            &[
                (50, ResourceMonitorAction::Notify),
                (50, ResourceMonitorAction::Suspend)
            ]
        )
        .validate()
        .unwrap_err()
        .code,
        ErrorCode::InvalidParameterValue
    );
    // At most five NOTIFY triggers.
    assert!(
        detail(
            1,
            &[
                (10, ResourceMonitorAction::Notify),
                (20, ResourceMonitorAction::Notify),
                (30, ResourceMonitorAction::Notify),
                (40, ResourceMonitorAction::Notify),
                (50, ResourceMonitorAction::Notify),
            ]
        )
        .validate()
        .is_ok()
    );
    assert_eq!(
        detail(
            1,
            &[
                (10, ResourceMonitorAction::Notify),
                (20, ResourceMonitorAction::Notify),
                (30, ResourceMonitorAction::Notify),
                (40, ResourceMonitorAction::Notify),
                (50, ResourceMonitorAction::Notify),
                (60, ResourceMonitorAction::Notify),
            ]
        )
        .validate()
        .unwrap_err()
        .code,
        ErrorCode::InvalidParameterValue
    );
    // At most one of each stop action, even at different thresholds.
    assert_eq!(
        detail(
            1,
            &[
                (100, ResourceMonitorAction::Suspend),
                (110, ResourceMonitorAction::Suspend)
            ]
        )
        .validate()
        .unwrap_err()
        .code,
        ErrorCode::InvalidParameterValue
    );
    assert_eq!(
        detail(
            1,
            &[
                (100, ResourceMonitorAction::SuspendImmediate),
                (110, ResourceMonitorAction::SuspendImmediate)
            ]
        )
        .validate()
        .unwrap_err()
        .code,
        ErrorCode::InvalidParameterValue
    );
    // Percentages above 100 are allowed, and fractional unit thresholds are exact.
    let over = detail(1, &[(250, ResourceMonitorAction::SuspendImmediate)]);
    assert!(over.validate().is_ok());
    assert_eq!(over.threshold_micros(250), 250 * 10_000);
}

#[test]
fn resource_monitor_assignment_permissions_drop_rename_and_replacement() {
    let mut fx = Fx::new();
    let admin = fx.admin("ACCOUNTADMIN");
    let wh = fx.warehouse(&admin, "WH");
    let detail_a = Detail::ResourceMonitor(detail(10, &[(100, ResourceMonitorAction::Suspend)]));
    let monitor = fx.ok(&admin, ObjectKind::ResourceMonitor, "DAILY", detail_a);

    // Creation is limited to ACCOUNTADMIN, and so is assignment/unassignment.
    fx.role_new("OTHER");
    fx.user_new("U", &["OTHER"]);
    let other = fx.p("U", "OTHER");
    fx.grant(
        &admin,
        &[Privilege::Usage],
        ObjectKind::Warehouse,
        "WH",
        "OTHER",
    )
    .unwrap();
    assert_eq!(
        fx.create(
            &other,
            ObjectKind::ResourceMonitor,
            "NOPE",
            Detail::ResourceMonitor(detail(1, &[(100, ResourceMonitorAction::Notify)])),
        )
        .unwrap_err()
        .code,
        ErrorCode::InsufficientPrivileges
    );
    assert_eq!(
        fx.cat
            .assign_resource_monitor(&other, &name("WH"), Some(&name("DAILY")))
            .unwrap_err()
            .code,
        ErrorCode::InsufficientPrivileges
    );
    // Admin can assign and unassign.
    assert!(
        fx.cat
            .assign_resource_monitor(&admin, &name("WH"), Some(&name("DAILY")))
            .unwrap()
    );
    assert_eq!(fx.cat.warehouse_resource_monitor(wh), Some(monitor));
    // Rename of warehouse and monitor keeps the assignment by object ID.
    fx.cat
        .rename(
            &admin,
            ctx(),
            ObjectKind::Warehouse,
            &obj_name("WH"),
            &obj_name("WH2"),
            false,
        )
        .unwrap();
    fx.cat
        .rename(
            &admin,
            ctx(),
            ObjectKind::ResourceMonitor,
            &obj_name("DAILY"),
            &obj_name("DAILY2"),
            false,
        )
        .unwrap();
    assert_eq!(fx.cat.warehouse_resource_monitor(wh), Some(monitor));
    assert_eq!(
        fx.cat
            .resource_monitor_detail(monitor)
            .unwrap()
            .credit_quota,
        10
    );
    // DROP of an assigned monitor is rejected; replacing it is also rejected.
    assert_eq!(
        fx.cat
            .drop(
                &admin,
                ctx(),
                ObjectKind::ResourceMonitor,
                &obj_name("DAILY2"),
                false,
                fx.now,
            )
            .unwrap_err()
            .code,
        ErrorCode::ObjectHasDependents
    );
    assert_eq!(
        fx.create_mode(
            &admin,
            ObjectKind::ResourceMonitor,
            "DAILY2",
            Detail::ResourceMonitor(detail(2, &[(100, ResourceMonitorAction::Notify)])),
            CreateMode::OrReplace,
        )
        .unwrap_err()
        .code,
        ErrorCode::ObjectHasDependents
    );
    // Reassign to another monitor, then unassign, then DROP both.
    let monitor2 = fx.ok(
        &admin,
        ObjectKind::ResourceMonitor,
        "SECOND",
        Detail::ResourceMonitor(detail(20, &[(100, ResourceMonitorAction::Notify)])),
    );
    assert!(
        fx.cat
            .assign_resource_monitor(&admin, &name("WH2"), Some(&name("SECOND")))
            .unwrap()
    );
    assert_eq!(fx.cat.warehouse_resource_monitor(wh), Some(monitor2));
    assert!(
        fx.cat
            .assign_resource_monitor(&admin, &name("WH2"), None)
            .unwrap()
    );
    assert_eq!(fx.cat.warehouse_resource_monitor(wh), None);
    fx.cat
        .drop(
            &admin,
            ctx(),
            ObjectKind::ResourceMonitor,
            &obj_name("DAILY2"),
            false,
            fx.now,
        )
        .unwrap();
    fx.cat
        .drop(
            &admin,
            ctx(),
            ObjectKind::ResourceMonitor,
            &obj_name("SECOND"),
            false,
            fx.now,
        )
        .unwrap();
    fx.invariants();
}

#[test]
fn resource_monitor_usage_counts_running_sizes_shared_monitors_and_reassignment() {
    let mut u = Usage::default();
    let a = ObjectId(0x100);
    let b = ObjectId(0x200);
    let wh1 = ObjectId(0x1);
    let wh2 = ObjectId(0x2);
    let wh3 = ObjectId(0x3);
    let wh4 = ObjectId(0x4);
    let mut assignments = BTreeMap::new();
    assignments.insert(wh1, Some(a));
    assignments.insert(wh2, Some(a));
    assignments.insert(wh3, Some(b));
    assignments.insert(wh4, Some(a));
    u.sync_resource_monitors(&assignments, at(0));
    u.start(&key(wh1, "XSMALL"), "XSMALL", at(0)).unwrap();
    u.start(&key(wh2, "SMALL"), "SMALL", at(0)).unwrap();
    // XSMALL 1 unit/s and SMALL 2 units/s share monitor A.
    let t10 = at(10);
    assert_eq!(u.monitor_usage_micros(a, t10), 30 * S as i128);
    assert_eq!(u.monitor_usage_micros(b, t10), 0);
    assert_eq!(u.monitor_rate(a), 3);

    // Reassignment keeps the accumulated time on A and starts B from zero at the change.
    assignments.insert(wh1, Some(b));
    assert!(u.sync_resource_monitors(&assignments, t10));
    assert_eq!(u.monitor_usage_micros(b, t10), 0);
    assert_eq!(u.monitor_usage_micros(a, t10), 30 * S as i128);
    let t15 = at(15);
    assert_eq!(u.monitor_usage_micros(b, t15), 5 * S as i128);
    // Monitor A keeps counting the still-assigned wh2 (SMALL) while wh1 is gone.
    assert_eq!(u.monitor_usage_micros(a, t15), 40 * S as i128);

    // Unassignment freezes the old monitor's usage.
    assignments.insert(wh2, None);
    assert!(u.sync_resource_monitors(&assignments, t15));
    let t20 = at(20);
    assert_eq!(u.monitor_usage_micros(a, t20), 40 * S as i128);
    assert_eq!(u.monitor_usage_micros(b, t20), 10 * S as i128);

    // Re-starting the same running instance does not double count.
    assert!(!u.start(&key(wh1, "XSMALL"), "XSMALL", t20).unwrap().1);
    // Size-change overlap counts both instances of the same warehouse separately.
    u.start(&key(wh4, "XSMALL"), "XSMALL", t20).unwrap();
    u.start(&key(wh4, "MEDIUM"), "MEDIUM", t20).unwrap();
    // Pool-like keys are ignored.
    u.start("slot-1@XSMALL@", "XSMALL", t20).unwrap();
    let t21 = at(21);
    // A now sees wh4 XSMALL (1) + MEDIUM (4) for one second, plus its frozen 40 units.
    assert_eq!(u.monitor_usage_micros(a, t21), (40 + 5) * S as i128);
    // B continues to add XSMALL 1 unit/s from wh1.
    assert_eq!(u.monitor_usage_micros(b, t21), 11 * S as i128);

    // Stopping closes the segment and the total does not keep growing.
    u.stop(&key(wh4, "XSMALL"), at(22));
    let t25 = at(25);
    // wh4 XSMALL ran 2s (20..22), MEDIUM ran 5s (20..25 at 4 units/s): 40 + 2 + 20 = 62.
    assert_eq!(u.monitor_usage_micros(a, t25), 62 * S as i128);
    // wh1 stopped too.
    u.stop(&key(wh1, "XSMALL"), at(23));
    assert_eq!(u.monitor_usage_micros(b, at(30)), 13 * S as i128);
}

#[test]
fn resource_monitor_evaluation_fires_once_per_day_notifies_and_rolls_over_utc_midnight() {
    let mut u = Usage::default();
    let monitor = ObjectId(0x300);
    let wh = ObjectId(0x5);
    let mut assignments = BTreeMap::new();
    assignments.insert(wh, Some(monitor));
    u.sync_resource_monitors(&assignments, at(0));
    u.start(&key(wh, "XSMALL"), "XSMALL", at(0)).unwrap();
    let d = detail(
        10,
        &[
            (50, ResourceMonitorAction::Notify),
            (100, ResourceMonitorAction::Suspend),
            (150, ResourceMonitorAction::SuspendImmediate),
        ],
    );
    // 5 units: NOTIFY fires once and leaves the warehouse running.
    let first = u.evaluate_resource_monitor(monitor, &d, at(5));
    assert_eq!(first.usage_micros, 5 * S as i128);
    assert_eq!(first.newly_fired.len(), 1);
    assert_eq!(first.control, None);
    assert!(first.changed);
    let again = u.evaluate_resource_monitor(monitor, &d, at(5));
    assert!(!again.changed);
    assert!(again.newly_fired.is_empty());
    assert_eq!(u.monitor_notifications(monitor).len(), 1);
    assert_eq!(u.monitor_notifications(monitor)[0].percent, 50);
    // 10 units: SUSPEND also fires.
    let suspend = u.evaluate_resource_monitor(monitor, &d, at(10));
    assert_eq!(suspend.control, Some(ResourceMonitorBlock::Suspend));
    assert_eq!(suspend.newly_fired.len(), 1);
    // 15 units: immediate upgrades the block and records no duplicate notify.
    let immediate = u.evaluate_resource_monitor(monitor, &d, at(15));
    assert_eq!(
        immediate.control,
        Some(ResourceMonitorBlock::SuspendImmediate)
    );
    assert_eq!(u.monitor_notifications(monitor).len(), 1);

    // UTC midnight resets usage and fired state for a still-running instance.
    let next_day = Timestamp(21 * DAY);
    let after_midnight = u.evaluate_resource_monitor(monitor, &d, Timestamp(next_day.0 + S));
    assert_eq!(after_midnight.usage_micros, S as i128);
    assert_eq!(after_midnight.fired.len(), 0);
    assert_eq!(after_midnight.control, None);
    assert!(after_midnight.changed);
    // It can fire again on the new day.
    let next_day_10 = u.evaluate_resource_monitor(monitor, &d, Timestamp(next_day.0 + 10 * S));
    assert_eq!(next_day_10.control, Some(ResourceMonitorBlock::Suspend));
    assert_eq!(u.monitor_notifications(monitor).len(), 2);
}

#[test]
fn resource_monitor_fractional_thresholds_and_notify_only_never_stop() {
    let mut u = Usage::default();
    let monitor = ObjectId(0x301);
    let wh = ObjectId(0x6);
    let mut assignments = BTreeMap::new();
    assignments.insert(wh, Some(monitor));
    u.sync_resource_monitors(&assignments, at(0));
    u.start(&key(wh, "XSMALL"), "XSMALL", at(0)).unwrap();
    let d = detail(1, &[(1, ResourceMonitorAction::Notify)]);
    assert_eq!(u.monitor_usage_micros(monitor, at(0)), 0);
    // 1% of 1 unit is 10ms; 9ms is below, 10ms reaches it.
    let before = u.evaluate_resource_monitor(monitor, &d, Timestamp(at(0).0 + 9_000));
    assert!(before.newly_fired.is_empty());
    let reached = u.evaluate_resource_monitor(monitor, &d, Timestamp(at(0).0 + 10_000));
    assert_eq!(reached.newly_fired.len(), 1);
    assert_eq!(reached.control, None);

    // A notify-only monitor leaves the warehouse running even at 100%.
    let mut u = Usage::default();
    let m = ObjectId(0x302);
    let wh = ObjectId(0x7);
    assignments.insert(wh, Some(m));
    u.sync_resource_monitors(&assignments, at(0));
    u.start(&key(wh, "XSMALL"), "XSMALL", at(0)).unwrap();
    let d = detail(1, &[(100, ResourceMonitorAction::Notify)]);
    let hit = u.evaluate_resource_monitor(m, &d, at(1));
    assert_eq!(hit.control, None);
    assert_eq!(hit.fired.len(), 1);
}

#[test]
fn resource_monitor_deadline_checks_every_shared_warehouse_for_pending_delivery() {
    let mut fx = Fx::new();
    let admin = fx.admin("ACCOUNTADMIN");
    let first = fx.warehouse(&admin, "FIRST");
    let second = fx.warehouse(&admin, "SECOND");
    let d = detail(1, &[(100, ResourceMonitorAction::Suspend)]);
    let monitor = fx.ok(
        &admin,
        ObjectKind::ResourceMonitor,
        "SHARED",
        Detail::ResourceMonitor(d.clone()),
    );
    fx.cat
        .assign_resource_monitor(&admin, &name("FIRST"), Some(&name("SHARED")))
        .unwrap();
    fx.cat
        .assign_resource_monitor(&admin, &name("SECOND"), Some(&name("SHARED")))
        .unwrap();
    let mut usage = Usage::default();
    let assignments = fx.cat.warehouse_monitor_assignments();
    usage.sync_resource_monitors(&assignments, at(0));
    usage
        .start(&key(second, "XSMALL"), "XSMALL", at(0))
        .unwrap();
    let fired = usage.evaluate_resource_monitor(monitor, &d, at(1));
    assert_eq!(fired.control, Some(ResourceMonitorBlock::Suspend));
    let mut desired = BTreeMap::new();
    desired.insert(first, Some(ResourceMonitorBlock::Suspend));
    desired.insert(second, Some(ResourceMonitorBlock::Suspend));
    assert!(fx.cat.apply_resource_monitor_blocks(&desired).unwrap());
    // 列挙順の先頭（FIRST）だけが停止済みで、SECOND は稼働実体を持ったまま未配送。
    assert!(first.0 < second.0);
    fx.cat
        .warehouse_event(first, WarehouseEvent::Drained, at(2))
        .unwrap();
    assert!(!usage.has_running_warehouse(first));
    assert!(usage.has_running_warehouse(second));
    assert_eq!(usage.resource_deadline(&fx.cat, at(2)), Some(at(3)));
}

#[test]
fn resource_monitor_deadline_clears_previous_day_block_after_utc_midnight() {
    let mut fx = Fx::new();
    let admin = fx.admin("ACCOUNTADMIN");
    let wh = fx.warehouse(&admin, "WH");
    let d = detail(1, &[(100, ResourceMonitorAction::Suspend)]);
    let monitor = fx.ok(
        &admin,
        ObjectKind::ResourceMonitor,
        "DAILY",
        Detail::ResourceMonitor(d.clone()),
    );
    fx.cat
        .assign_resource_monitor(&admin, &name("WH"), Some(&name("DAILY")))
        .unwrap();
    let mut usage = Usage::default();
    let assignments = fx.cat.warehouse_monitor_assignments();
    usage.sync_resource_monitors(&assignments, at(0));
    usage.start(&key(wh, "XSMALL"), "XSMALL", at(0)).unwrap();
    let fired = usage.evaluate_resource_monitor(monitor, &d, at(1));
    assert_eq!(fired.control, Some(ResourceMonitorBlock::Suspend));
    let mut desired = BTreeMap::new();
    desired.insert(wh, Some(ResourceMonitorBlock::Suspend));
    assert!(fx.cat.apply_resource_monitor_blocks(&desired).unwrap());
    usage.stop(&key(wh, "XSMALL"), at(2));
    fx.cat
        .warehouse_event(wh, WarehouseEvent::Drained, at(2))
        .unwrap();
    assert_eq!(
        fx.cat.warehouse_monitor_block(wh),
        Some(ResourceMonitorBlock::Suspend)
    );

    // 日付境界を越えて再生しただけの状態: 当日の発火・使用量・稼働はなく、前日の block だけが残る。
    let after = Timestamp(21 * DAY + S);
    assert!(usage.monitor_fired(monitor, after).is_empty());
    assert_eq!(usage.monitor_usage_micros(monitor, after), 0);
    assert!(!usage.has_running_warehouse(wh));
    assert_eq!(usage.resource_deadline(&fx.cat, after), Some(after));

    // 即時期限の観測で古い block を外すと、再帰的に即時期限を返さず、明示再開できる。
    let rolled = usage.evaluate_resource_monitor(monitor, &d, after);
    assert_eq!(rolled.control, None);
    desired.insert(wh, None);
    assert!(fx.cat.apply_resource_monitor_blocks(&desired).unwrap());
    assert_eq!(fx.cat.warehouse_monitor_block(wh), None);
    assert_eq!(usage.resource_deadline(&fx.cat, after), None);
    assert!(
        fx.cat
            .alter_warehouse_state(&admin, &name("WH"), WarehouseEvent::Resume, false)
            .unwrap()
    );
}

#[test]
fn resource_monitor_deadline_and_blocks_reject_start_resume_and_queries() {
    let mut fx = Fx::new();
    let admin = fx.admin("ACCOUNTADMIN");
    let wh = fx.warehouse(&admin, "WH");
    fx.cat
        .warehouse_event(wh, WarehouseEvent::Ready, fx.now)
        .unwrap();
    let monitor = fx.ok(
        &admin,
        ObjectKind::ResourceMonitor,
        "DAILY",
        Detail::ResourceMonitor(detail(
            10,
            &[
                (50, ResourceMonitorAction::Notify),
                (100, ResourceMonitorAction::Suspend),
                (150, ResourceMonitorAction::SuspendImmediate),
            ],
        )),
    );
    fx.cat
        .assign_resource_monitor(&admin, &name("WH"), Some(&name("DAILY")))
        .unwrap();
    let mut usage = Usage::default();
    let assignments = fx.cat.warehouse_monitor_assignments();
    usage.sync_resource_monitors(&assignments, at(0));
    // Stopped/unassigned: no deadline.
    assert_eq!(usage.resource_deadline(&fx.cat, at(0)), None);
    usage.start(&key(wh, "XSMALL"), "XSMALL", at(0)).unwrap();
    // 50% of 10 units = 5 seconds.
    assert_eq!(usage.resource_deadline(&fx.cat, at(0)), Some(at(5)));
    usage.start("pool@XSMALL@", "XSMALL", at(0)).unwrap();
    assert_eq!(usage.monitor_usage_micros(monitor, at(0)), 0);
    assert_eq!(usage.resource_deadline(&fx.cat, at(0)), Some(at(5)));
    let d = fx.cat.resource_monitor_detail(monitor).unwrap().clone();
    let fired = usage.evaluate_resource_monitor(monitor, &d, at(10));
    assert_eq!(fired.control, Some(ResourceMonitorBlock::Suspend));
    let mut desired = BTreeMap::new();
    desired.insert(wh, Some(ResourceMonitorBlock::Suspend));
    assert!(fx.cat.apply_resource_monitor_blocks(&desired).unwrap());
    assert!(!fx.cat.apply_resource_monitor_blocks(&desired).unwrap());
    assert_eq!(
        fx.cat.warehouse_monitor_block(wh),
        Some(ResourceMonitorBlock::Suspend)
    );
    // 配送が終わるまで、停止・中断を短い間隔で確かめ直す期限を返す。
    assert_eq!(usage.resource_deadline(&fx.cat, at(10)), Some(at(11)));
    // Suspended by monitor: new queries and RESUME are rejected.
    assert_eq!(
        fx.cat
            .warehouse_event(wh, WarehouseEvent::QueryArrived, at(11))
            .unwrap_err()
            .code,
        ErrorCode::ResourceLimitExceeded
    );
    assert_eq!(
        fx.cat
            .alter_warehouse_state(&admin, &name("WH"), WarehouseEvent::Resume, false)
            .unwrap_err()
            .code,
        ErrorCode::ResourceLimitExceeded
    );
    // Drained moves to SUSPENDED; the block remains until cleared.
    fx.cat
        .warehouse_event(wh, WarehouseEvent::Drained, at(12))
        .unwrap();
    assert_eq!(
        fx.cat
            .alter_warehouse_state(&admin, &name("WH"), WarehouseEvent::Resume, false)
            .unwrap_err()
            .code,
        ErrorCode::ResourceLimitExceeded
    );
    // Upgrading to immediate keeps the block until cleared by unassignment/day rollover.
    desired.insert(wh, Some(ResourceMonitorBlock::SuspendImmediate));
    assert!(fx.cat.apply_resource_monitor_blocks(&desired).unwrap());
    assert_eq!(
        fx.cat.warehouse_monitor_block(wh),
        Some(ResourceMonitorBlock::SuspendImmediate)
    );
    // Unassignment clears the block; a new query can then auto-resume normally.
    fx.cat
        .assign_resource_monitor(&admin, &name("WH"), None)
        .unwrap();
    assert_eq!(fx.cat.warehouse_monitor_block(wh), None);
    assert!(
        fx.cat
            .warehouse_event(wh, WarehouseEvent::QueryArrived, at(13))
            .unwrap()
    );
}
