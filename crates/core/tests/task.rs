//! Task の定義・依存・予定時刻・実行履歴の可視性（仕様書 §9.13.2）。
mod common;

use common::*;
use shirokuma_core::catalog::{
    CreateOutcome, Detail, FutureScope, StreamDetail, TaskDetail, TaskRunState, TaskState,
};
use shirokuma_core::error::ErrorCode;
use shirokuma_core::id::{ObjectId, OperationId, Timestamp};
use shirokuma_core::kind::ObjectKind;
use shirokuma_core::privilege::Privilege;

fn task_detail(warehouse: ObjectId, schedule: Option<u32>) -> Detail {
    Detail::Task(TaskDetail {
        warehouse,
        schedule_minutes: schedule,
        parent: None,
        when_stream: None,
        body: "INSERT INTO SALES.CORE.DST VALUES (1)".into(),
        state: TaskState::Suspended,
        next_run_at: None,
    })
}

fn child_task_detail(warehouse: ObjectId, parent: ObjectId) -> Detail {
    Detail::Task(TaskDetail {
        warehouse,
        schedule_minutes: None,
        parent: Some(parent),
        when_stream: None,
        body: "INSERT INTO SALES.CORE.DST VALUES (2)".into(),
        state: TaskState::Suspended,
        next_run_at: None,
    })
}

#[test]
fn task_dependencies_validation_and_drop_protection() {
    let mut fx = Fx::new();
    let admin = fx.admin("ACCOUNTADMIN");
    let db = fx.database(&admin, "SALES");
    let schema = fx.schema(&admin, "SALES.CORE", false);
    let _ = db;
    let _ = schema;
    let wh = fx.warehouse(&admin, "WH");
    let root = fx.ok(
        &admin,
        ObjectKind::Task,
        "SALES.CORE.ROOT",
        task_detail(wh, Some(1)),
    );
    // SCHEDULE and AFTER cannot be combined, and zero minutes are rejected.
    let mut both = task_detail(wh, Some(1));
    if let Detail::Task(t) = &mut both {
        t.parent = Some(root);
    }
    assert_eq!(
        fx.create(&admin, ObjectKind::Task, "SALES.CORE.BOTH", both)
            .unwrap_err()
            .code,
        ErrorCode::InvalidParameterValue
    );
    assert_eq!(
        fx.create(
            &admin,
            ObjectKind::Task,
            "SALES.CORE.ZERO",
            task_detail(wh, Some(0))
        )
        .unwrap_err()
        .code,
        ErrorCode::InvalidParameterValue
    );
    // A child must be in the same schema and have the same owner role as its parent.
    let child = fx.ok(
        &admin,
        ObjectKind::Task,
        "SALES.CORE.CHILD",
        Detail::Task(TaskDetail {
            warehouse: wh,
            schedule_minutes: None,
            parent: Some(root),
            when_stream: None,
            body: "INSERT INTO SALES.CORE.DST VALUES (1)".into(),
            state: TaskState::Suspended,
            next_run_at: None,
        }),
    );
    // Dropping the parent is rejected while a child exists.
    assert_eq!(
        fx.cat
            .drop(
                &admin,
                ctx(),
                ObjectKind::Task,
                &name("SALES.CORE.ROOT"),
                false,
                fx.now
            )
            .unwrap_err()
            .code,
        ErrorCode::ObjectHasDependents
    );
    fx.cat
        .drop(
            &admin,
            ctx(),
            ObjectKind::Task,
            &name("SALES.CORE.CHILD"),
            false,
            fx.now,
        )
        .unwrap();
    fx.cat
        .drop(
            &admin,
            ctx(),
            ObjectKind::Task,
            &name("SALES.CORE.ROOT"),
            false,
            fx.now,
        )
        .unwrap();
    assert!(fx.cat.object(child).is_none());
    let _ = admin;
}

#[test]
fn task_schedule_resume_tick_coalesces_and_child_runs_once() {
    let mut fx = Fx::new();
    fx.cat.set_task_minute_millis(1000).unwrap();
    let admin = fx.admin("ACCOUNTADMIN");
    fx.database(&admin, "SALES");
    fx.schema(&admin, "SALES.CORE", false);
    let wh = fx.warehouse(&admin, "WH");
    let root = fx.ok(
        &admin,
        ObjectKind::Task,
        "SALES.CORE.ROOT",
        task_detail(wh, Some(2)),
    );
    let child = fx.ok(
        &admin,
        ObjectKind::Task,
        "SALES.CORE.CHILD",
        Detail::Task(TaskDetail {
            warehouse: wh,
            schedule_minutes: None,
            parent: Some(root),
            when_stream: None,
            body: "INSERT INTO SALES.CORE.DST VALUES (2)".into(),
            state: TaskState::Suspended,
            next_run_at: None,
        }),
    );
    let now = fx.now;
    let two_minutes = 2 * Timestamp::MICROS_PER_SECOND;
    // Suspend/Resume: first due time is RESUME + interval (here 2s because a minute is shortened to 1s).
    fx.cat
        .alter_task_state(&admin, ctx(), &name("SALES.CORE.ROOT"), true, false, now)
        .unwrap();
    assert_eq!(
        fx.cat.task_detail(root).unwrap().next_run_at,
        Some(now.saturating_add(two_minutes))
    );
    assert!(
        fx.cat
            .task_tick(now.saturating_add(two_minutes - 1))
            .unwrap()
            .is_empty()
    );
    let first = fx.cat.task_tick(now.saturating_add(two_minutes)).unwrap();
    assert_eq!(first.len(), 1);
    let due = now.saturating_add(two_minutes);
    assert_eq!(
        fx.cat.task_detail(root).unwrap().next_run_at,
        Some(now.saturating_add(4 * Timestamp::MICROS_PER_SECOND))
    );
    // Duplicate notification at the same time launches nothing.
    assert!(
        fx.cat
            .task_tick(now.saturating_add(two_minutes))
            .unwrap()
            .is_empty()
    );
    let run = &fx.cat.task_run(first[0]).unwrap();
    assert_eq!(run.scheduled_at, due);
    assert_eq!(run.state, TaskRunState::Running);
    // A still-running series does not overlap; after it settles, missed intervals coalesce into one run.
    assert!(
        fx.cat
            .task_tick(now.saturating_add(6 * Timestamp::MICROS_PER_SECOND))
            .unwrap()
            .is_empty()
    );
    fx.cat.task_skip(first[0]).unwrap();
    let later = now.saturating_add(10 * Timestamp::MICROS_PER_SECOND);
    let coalesced = fx.cat.task_tick(later).unwrap();
    assert_eq!(coalesced.len(), 1);
    assert!(fx.cat.task_detail(root).unwrap().next_run_at.unwrap() > later);
    assert_eq!(fx.cat.task_runs().filter(|r| r.task == root).count(), 2);

    // Successful parent launch creates exactly one resumed child run, with a stable ID.
    fx.cat
        .alter_task_state(&admin, ctx(), &name("SALES.CORE.CHILD"), true, false, now)
        .unwrap();
    let children = fx.cat.task_succeed(coalesced[0], later).unwrap();
    assert_eq!(children.len(), 1);
    assert_eq!(
        fx.cat.task_run(coalesced[0]).unwrap().state,
        TaskRunState::Succeeded
    );
    assert_eq!(fx.cat.task_run(children[0]).unwrap().task, child);
    assert_eq!(
        fx.cat.task_run(children[0]).unwrap().parent_run,
        Some(coalesced[0])
    );
    // Re-settling cannot launch a second child for the same parent run.
    assert!(fx.cat.task_succeed(coalesced[0], later).unwrap().is_empty());
    assert_eq!(fx.cat.task_runs().filter(|r| r.task == child).count(), 1);

    // Suspended parent is not scheduled automatically; SUSPEND clears the next due time.
    fx.cat
        .alter_task_state(&admin, ctx(), &name("SALES.CORE.ROOT"), false, false, later)
        .unwrap();
    assert_eq!(
        fx.cat.task_detail(root).unwrap().state,
        TaskState::Suspended
    );
    assert_eq!(fx.cat.task_detail(root).unwrap().next_run_at, None);
    assert!(
        fx.cat
            .task_tick(later.saturating_add(two_minutes))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn task_run_audit_metadata_profile_and_pending_audit_state() {
    let mut fx = Fx::new();
    let admin = fx.admin("ACCOUNTADMIN");
    fx.database(&admin, "SALES");
    fx.schema(&admin, "SALES.CORE", false);
    let wh = fx.warehouse(&admin, "WH");
    let task = fx.ok(
        &admin,
        ObjectKind::Task,
        "SALES.CORE.T",
        task_detail(wh, None),
    );
    let run_id = OperationId(12345);
    fx.cat
        .start_manual_task(&admin, ctx(), &name("SALES.CORE.T"), run_id, fx.now)
        .unwrap();
    let run = fx.cat.task_run(run_id).unwrap();
    assert_eq!(run.task, task);
    assert_ne!(
        run.query_id, run.run_id,
        "audit query ID is distinct from the run ID"
    );
    assert_eq!(run.owner_name, "ACCOUNTADMIN");
    assert_eq!(run.warehouse_name, "WH");
    assert_eq!(run.started_at, fx.now);
    assert_eq!(run.profile, None);
    assert!(!run.audit_emitted);
    assert!(fx.cat.pending_task_audits().is_empty());

    // A profile is persisted once before send and cannot change under the same run.
    assert!(
        fx.cat
            .task_set_profile(run_id, r#"{"route":"warehouse"}"#)
            .unwrap()
    );
    assert!(
        !fx.cat
            .task_set_profile(run_id, r#"{"route":"warehouse"}"#)
            .unwrap()
    );
    assert_eq!(
        fx.cat
            .task_set_profile(run_id, r#"{"route":"warehouse","changed":true}"#)
            .unwrap_err()
            .code,
        ErrorCode::CatalogVersionChanged
    );
    // Running runs are not audited; a terminal failure becomes pending until acknowledged.
    assert!(fx.cat.pending_task_audits().is_empty());
    assert!(fx.cat.task_fail(run_id, "INSUFFICIENT_PRIVILEGES").unwrap());
    assert_eq!(fx.cat.pending_task_audits(), vec![run_id]);
    assert!(fx.cat.task_audit_emitted(run_id).unwrap());
    assert!(!fx.cat.task_audit_emitted(run_id).unwrap());
    assert!(fx.cat.pending_task_audits().is_empty());

    // A successful run is pending too, while a skip is never audited.
    let success_id = OperationId(12346);
    fx.cat
        .start_manual_task(&admin, ctx(), &name("SALES.CORE.T"), success_id, fx.now)
        .unwrap();
    assert!(
        fx.cat
            .task_set_profile(success_id, r#"{"route":"warehouse"}"#)
            .unwrap()
    );
    assert!(fx.cat.task_succeed(success_id, fx.now).unwrap().is_empty());
    assert_eq!(fx.cat.pending_task_audits(), vec![success_id]);
    let skip_id = OperationId(12347);
    fx.cat
        .start_manual_task(&admin, ctx(), &name("SALES.CORE.T"), skip_id, fx.now)
        .unwrap();
    assert!(fx.cat.task_skip(skip_id).unwrap());
    assert!(!fx.cat.task_run(skip_id).unwrap().profile.is_some());
    assert_eq!(fx.cat.pending_task_audits(), vec![success_id]);
    // A legacy terminal run without a persisted profile is not replayed as a new audit.
    let legacy_id = OperationId(12348);
    fx.cat
        .start_manual_task(&admin, ctx(), &name("SALES.CORE.T"), legacy_id, fx.now)
        .unwrap();
    fx.cat.task_fail(legacy_id, "COMMIT_CONFLICT").unwrap();
    assert_eq!(fx.cat.pending_task_audits(), vec![success_id]);
}

#[test]
fn task_history_visibility_requires_owner_or_monitor() {
    let mut fx = Fx::new();
    let admin = fx.admin("ACCOUNTADMIN");
    fx.database(&admin, "SALES");
    fx.schema(&admin, "SALES.CORE", false);
    let wh = fx.warehouse(&admin, "WH");
    fx.ok(
        &admin,
        ObjectKind::Task,
        "SALES.CORE.T",
        task_detail(wh, None),
    );
    let run_id = OperationId(12345);
    fx.cat
        .start_manual_task(&admin, ctx(), &name("SALES.CORE.T"), run_id, fx.now)
        .unwrap();
    let run = fx.cat.task_run(run_id).unwrap().clone();
    let admin_roles = fx.cat.role_set(&admin).unwrap();
    assert!(fx.cat.task_run_visible(&run, &admin_roles));
    fx.role_new("NOBODY");
    fx.user_new("NOBODY_U", &["NOBODY"]);
    let nobody = fx.p("NOBODY_U", "NOBODY");
    assert!(
        !fx.cat
            .task_run_visible(&run, &fx.cat.role_set(&nobody).unwrap())
    );
    fx.role_new("OBSERVER");
    fx.grant(
        &admin,
        &[Privilege::Usage],
        ObjectKind::Database,
        "SALES",
        "OBSERVER",
    )
    .unwrap();
    fx.grant(
        &admin,
        &[Privilege::Usage],
        ObjectKind::Schema,
        "SALES.CORE",
        "OBSERVER",
    )
    .unwrap();
    fx.grant(
        &admin,
        &[Privilege::Monitor],
        ObjectKind::Task,
        "SALES.CORE.T",
        "OBSERVER",
    )
    .unwrap();
    fx.user_new("OBS_U", &["OBSERVER"]);
    let obs = fx.p("OBS_U", "OBSERVER");
    assert!(
        fx.cat
            .task_run_visible(&run, &fx.cat.role_set(&obs).unwrap())
    );
}

#[test]
fn task_source_snapshots_keep_order_empty_state_and_no_rewind() {
    let mut fx = Fx::new();
    let uuid = "00000000-0000-0000-0000-000000000777";
    assert_eq!(fx.cat.source_snapshot(uuid), None);
    assert!(
        fx.cat
            .observe_source_snapshot(uuid, None, None, None)
            .unwrap()
    );
    assert_eq!(fx.cat.source_snapshot(uuid), Some(None));
    assert!(
        !fx.cat
            .observe_source_snapshot(uuid, None, None, None)
            .unwrap()
    );

    assert!(
        fx.cat
            .observe_source_snapshot(uuid, Some(10), Some(9), Some(100))
            .unwrap()
    );
    assert_eq!(fx.cat.source_snapshot(uuid), Some(Some(10)));
    // Delayed older commits and their parent links must not rewind the latest snapshot.
    fx.cat
        .observe_source_snapshot(uuid, Some(9), Some(8), Some(90))
        .unwrap();
    assert_eq!(fx.cat.source_snapshot(uuid), Some(Some(10)));
    fx.cat
        .observe_source_snapshot(uuid, Some(8), Some(7), Some(80))
        .unwrap();
    assert_eq!(fx.cat.source_snapshot(uuid), Some(Some(10)));
    // An observed empty table must not erase a known snapshot.
    assert!(
        !fx.cat
            .observe_source_snapshot(uuid, None, None, None)
            .unwrap()
    );
    assert_eq!(fx.cat.source_snapshot(uuid), Some(Some(10)));
    // A descendant advances through the parent chain; an older sibling does not.
    assert!(
        fx.cat
            .observe_source_snapshot(uuid, Some(12), Some(10), Some(120))
            .unwrap()
    );
    assert_eq!(fx.cat.source_snapshot(uuid), Some(Some(12)));
    fx.cat
        .observe_source_snapshot(uuid, Some(11), Some(10), Some(110))
        .unwrap();
    assert_eq!(fx.cat.source_snapshot(uuid), Some(Some(12)));
    // A second physical table (another Stream source) has its own ordered state.
    let other = "00000000-0000-0000-0000-000000000778";
    fx.cat
        .observe_source_snapshot(other, Some(5), None, None)
        .unwrap();
    assert_eq!(fx.cat.source_snapshot(other), Some(Some(5)));
    assert_eq!(fx.cat.source_snapshot(uuid), Some(Some(12)));
}

#[test]
fn task_series_blocks_parent_overlap_and_noop_tick_does_not_change_version() {
    let mut fx = Fx::new();
    fx.cat.set_task_minute_millis(1000).unwrap();
    let admin = fx.admin("ACCOUNTADMIN");
    fx.database(&admin, "SALES");
    fx.schema(&admin, "SALES.CORE", false);
    let wh = fx.warehouse(&admin, "WH");
    let root = fx.ok(
        &admin,
        ObjectKind::Task,
        "SALES.CORE.ROOT",
        task_detail(wh, Some(1)),
    );
    let child = fx.ok(
        &admin,
        ObjectKind::Task,
        "SALES.CORE.CHILD",
        Detail::Task(TaskDetail {
            warehouse: wh,
            schedule_minutes: None,
            parent: Some(root),
            when_stream: None,
            body: "INSERT INTO SALES.CORE.DST VALUES (2)".into(),
            state: TaskState::Suspended,
            next_run_at: None,
        }),
    );
    let grand = fx.ok(
        &admin,
        ObjectKind::Task,
        "SALES.CORE.GRAND",
        Detail::Task(TaskDetail {
            warehouse: wh,
            schedule_minutes: None,
            parent: Some(child),
            when_stream: None,
            body: "INSERT INTO SALES.CORE.DST VALUES (3)".into(),
            state: TaskState::Suspended,
            next_run_at: None,
        }),
    );
    let now = fx.now;
    fx.cat
        .alter_task_state(&admin, ctx(), &name("SALES.CORE.ROOT"), true, false, now)
        .unwrap();
    let version = fx.cat.version();
    assert!(fx.cat.task_tick(now).unwrap().is_empty());
    assert_eq!(
        fx.cat.version(),
        version,
        "no-op tick must not bump catalog version"
    );
    let due = now.saturating_add(Timestamp::MICROS_PER_SECOND);
    let launched = fx.cat.task_tick(due).unwrap();
    assert_eq!(launched.len(), 1);
    let root_run = launched[0];
    assert_eq!(
        fx.cat
            .start_manual_task(&admin, ctx(), &name("SALES.CORE.ROOT"), OperationId(1), now)
            .unwrap_err()
            .code,
        ErrorCode::CommitConflict
    );
    for (n, task) in [("SALES.CORE.CHILD", child), ("SALES.CORE.GRAND", grand)] {
        fx.cat
            .alter_task_state(&admin, ctx(), &name(n), true, false, now)
            .unwrap();
        let _ = task;
    }
    let children = fx.cat.task_succeed(root_run, now).unwrap();
    assert_eq!(children.len(), 1);
    let child_run = children[0];
    // Child is running: parent manual run and periodic tick are blocked, and the due time is kept.
    let next_before = fx.cat.task_detail(root).unwrap().next_run_at;
    assert_eq!(
        fx.cat
            .start_manual_task(&admin, ctx(), &name("SALES.CORE.ROOT"), OperationId(2), now)
            .unwrap_err()
            .code,
        ErrorCode::CommitConflict
    );
    let tick_time = now.saturating_add(2 * Timestamp::MICROS_PER_SECOND);
    let before_tick_version = fx.cat.version();
    assert!(fx.cat.task_tick(tick_time).unwrap().is_empty());
    assert_eq!(fx.cat.version(), before_tick_version);
    assert_eq!(fx.cat.task_detail(root).unwrap().next_run_at, next_before);
    let grandchildren = fx.cat.task_succeed(child_run, now).unwrap();
    assert_eq!(grandchildren.len(), 1);
    // Grandchild running also blocks the root.
    assert_eq!(
        fx.cat
            .start_manual_task(&admin, ctx(), &name("SALES.CORE.ROOT"), OperationId(3), now)
            .unwrap_err()
            .code,
        ErrorCode::CommitConflict
    );
    assert!(
        fx.cat
            .task_tick(now.saturating_add(4 * Timestamp::MICROS_PER_SECOND))
            .unwrap()
            .is_empty()
    );
    fx.cat.task_skip(grandchildren[0]).unwrap();
    assert!(
        fx.cat
            .start_manual_task(&admin, ctx(), &name("SALES.CORE.ROOT"), OperationId(4), now)
            .is_ok()
    );
}

#[test]
fn task_tick_ignores_tasks_under_dropped_schema_and_database() {
    for (container_kind, container_name, dropped_task_name) in [
        (ObjectKind::Schema, "GONE_DB.GONE", "GONE_DB.GONE.T"),
        (ObjectKind::Database, "GONE_DB", "GONE_DB.GONE.T"),
    ] {
        let mut fx = Fx::new();
        fx.cat.set_task_minute_millis(1000).unwrap();
        let admin = fx.admin("ACCOUNTADMIN");
        let wh = fx.warehouse(&admin, "WH");
        let now = fx.now;
        fx.database(&admin, "GONE_DB");
        fx.database(&admin, "KEEP_DB");
        fx.schema(&admin, "GONE_DB.GONE", false);
        fx.schema(&admin, "KEEP_DB.CORE", false);
        let dropped_task = fx.ok(
            &admin,
            ObjectKind::Task,
            dropped_task_name,
            task_detail(wh, Some(1)),
        );
        let valid_task = fx.ok(
            &admin,
            ObjectKind::Task,
            "KEEP_DB.CORE.T",
            task_detail(wh, Some(1)),
        );
        for task in [dropped_task_name, "KEEP_DB.CORE.T"] {
            fx.cat
                .alter_task_state(&admin, ctx(), &name(task), true, false, now)
                .unwrap();
        }
        fx.cat
            .drop(
                &admin,
                ctx(),
                container_kind,
                &name(container_name),
                false,
                now,
            )
            .unwrap();
        assert!(fx.cat.object(dropped_task).unwrap().is_active());
        assert!(!fx.cat.is_live(dropped_task));
        let launched = fx
            .cat
            .task_tick(now.saturating_add(Timestamp::MICROS_PER_SECOND))
            .unwrap();
        assert_eq!(launched.len(), 1);
        assert_eq!(fx.cat.task_run(launched[0]).unwrap().task, valid_task);
        assert_eq!(
            fx.cat
                .task_runs()
                .filter(|r| r.task == dropped_task)
                .count(),
            0
        );
    }
}

#[test]
fn task_succeed_ignores_child_under_dropped_container() {
    let mut fx = Fx::new();
    let admin = fx.admin("ACCOUNTADMIN");
    fx.database(&admin, "SALES");
    fx.schema(&admin, "SALES.CORE", false);
    let wh = fx.warehouse(&admin, "WH");
    let root = fx.ok(
        &admin,
        ObjectKind::Task,
        "SALES.CORE.ROOT",
        task_detail(wh, None),
    );
    let child = fx.ok(
        &admin,
        ObjectKind::Task,
        "SALES.CORE.CHILD",
        child_task_detail(wh, root),
    );
    let now = fx.now;
    fx.cat
        .alter_task_state(&admin, ctx(), &name("SALES.CORE.CHILD"), true, false, now)
        .unwrap();
    let run_id = OperationId(12_345);
    fx.cat
        .start_manual_task(&admin, ctx(), &name("SALES.CORE.ROOT"), run_id, now)
        .unwrap();
    fx.cat
        .drop(
            &admin,
            ctx(),
            ObjectKind::Schema,
            &name("SALES.CORE"),
            false,
            now,
        )
        .unwrap();
    assert!(fx.cat.object(child).unwrap().is_active());
    assert!(!fx.cat.is_live(child));
    assert!(fx.cat.task_succeed(run_id, now).unwrap().is_empty());
    assert_eq!(
        fx.cat.task_run(run_id).unwrap().state,
        TaskRunState::Succeeded
    );
    assert_eq!(fx.cat.task_runs().filter(|r| r.task == child).count(), 0);
}

#[test]
fn schema_clone_remaps_task_parent_and_isolates_child_runs() {
    let mut fx = Fx::new();
    let admin = fx.admin("ACCOUNTADMIN");
    fx.database(&admin, "SALES");
    fx.schema(&admin, "SALES.CORE", false);
    let wh = fx.warehouse(&admin, "WH");
    let source_table = fx.table(&admin, "SALES.CORE.SRC", &["ID"]);
    let stream = fx.ok(
        &admin,
        ObjectKind::Stream,
        "SALES.CORE.S",
        Detail::Stream(StreamDetail {
            source: source_table,
            source_table_uuid: "00000000-0000-0000-0000-000000000001".into(),
            append_only: false,
            consumed: None,
        }),
    );
    let mut root_detail = task_detail(wh, Some(1));
    if let Detail::Task(task) = &mut root_detail {
        task.when_stream = Some(stream);
    }
    let root = fx.ok(&admin, ObjectKind::Task, "SALES.CORE.ROOT", root_detail);
    let child = fx.ok(
        &admin,
        ObjectKind::Task,
        "SALES.CORE.CHILD",
        child_task_detail(wh, root),
    );
    let now = fx.now;
    for task in ["SALES.CORE.ROOT", "SALES.CORE.CHILD"] {
        fx.cat
            .alter_task_state(&admin, ctx(), &name(task), true, false, now)
            .unwrap();
    }
    let mut ids = Ids(90_000);
    let CreateOutcome::Created(cloned_schema) = fx
        .cat
        .clone_object(
            &admin,
            ctx(),
            None,
            &Fx::clone_spec(ObjectKind::Schema, "SALES.CORE", "SALES.CLONE"),
            &mut ids,
            now,
        )
        .unwrap()
    else {
        panic!()
    };
    let cloned_root = fx
        .cat
        .lookup(ObjectKind::Task, Some(cloned_schema), &n("ROOT"))
        .unwrap();
    let cloned_child = fx
        .cat
        .lookup(ObjectKind::Task, Some(cloned_schema), &n("CHILD"))
        .unwrap();
    let cloned_stream = fx
        .cat
        .lookup(ObjectKind::Stream, Some(cloned_schema), &n("S"))
        .unwrap();
    assert_ne!(cloned_root, root);
    assert_ne!(cloned_child, child);
    assert_ne!(cloned_stream, stream);
    let cloned_root_detail = fx.cat.task_detail(cloned_root).unwrap();
    let cloned_child_detail = fx.cat.task_detail(cloned_child).unwrap();
    assert_eq!(cloned_root_detail.parent, None);
    assert_eq!(cloned_child_detail.parent, Some(cloned_root));
    assert_eq!(cloned_root_detail.when_stream, Some(cloned_stream));
    assert_eq!(cloned_root_detail.warehouse, wh);
    assert_eq!(cloned_child_detail.warehouse, wh);
    // 複製先の Task は停止し、明示再開まで定期実行を予約しない。元の状態は保つ。
    assert_eq!(cloned_root_detail.state, TaskState::Suspended);
    assert_eq!(cloned_child_detail.state, TaskState::Suspended);
    assert_eq!(cloned_root_detail.next_run_at, None);
    assert_eq!(cloned_child_detail.next_run_at, None);
    let source_root = fx.cat.task_detail(root).unwrap().clone();
    let source_child = fx.cat.task_detail(child).unwrap().clone();
    assert_eq!(source_root.state, TaskState::Resumed);
    assert_eq!(source_child.state, TaskState::Resumed);
    assert_eq!(
        source_root.next_run_at,
        Some(now.saturating_add(fx.cat.task_minute_micros()))
    );
    assert_eq!(source_child.next_run_at, None);

    // 明示再開前は元の Task だけが定期予約を作る。
    let due = now.saturating_add(fx.cat.task_minute_micros());
    let periodic = fx.cat.task_tick(due).unwrap();
    assert_eq!(periodic.len(), 1);
    assert_eq!(fx.cat.task_run(periodic[0]).unwrap().task, root);
    assert!(fx.cat.task_skip(periodic[0]).unwrap());
    // 複製先を明示再開すると、その Task の予約ができる。
    fx.cat
        .alter_task_state(&admin, ctx(), &name("SALES.CLONE.ROOT"), true, false, now)
        .unwrap();
    assert_eq!(
        fx.cat.task_detail(cloned_root).unwrap().state,
        TaskState::Resumed
    );
    assert_eq!(
        fx.cat.task_detail(cloned_root).unwrap().next_run_at,
        Some(due)
    );
    let cloned_periodic = fx.cat.task_tick(due).unwrap();
    assert_eq!(cloned_periodic.len(), 1);
    assert_eq!(
        fx.cat.task_run(cloned_periodic[0]).unwrap().task,
        cloned_root
    );
    assert!(fx.cat.task_skip(cloned_periodic[0]).unwrap());

    let source_run = OperationId(20_001);
    fx.cat
        .start_manual_task(&admin, ctx(), &name("SALES.CORE.ROOT"), source_run, now)
        .unwrap();
    let launched = fx.cat.task_succeed(source_run, now).unwrap();
    assert_eq!(launched.len(), 1);
    assert_eq!(fx.cat.task_run(launched[0]).unwrap().task, child);

    let clone_run = OperationId(20_002);
    fx.cat
        .start_manual_task(&admin, ctx(), &name("SALES.CLONE.ROOT"), clone_run, now)
        .unwrap();
    // 複製先の子 Task も停止しているため、明示再開してから親の成功で起動する。
    assert!(fx.cat.task_succeed(clone_run, now).unwrap().is_empty());
    fx.cat
        .alter_task_state(&admin, ctx(), &name("SALES.CLONE.CHILD"), true, false, now)
        .unwrap();
    fx.cat
        .start_manual_task(
            &admin,
            ctx(),
            &name("SALES.CLONE.ROOT"),
            OperationId(20_003),
            now,
        )
        .unwrap();
    let cloned_launched = fx.cat.task_succeed(OperationId(20_003), now).unwrap();
    assert_eq!(cloned_launched.len(), 1);
    assert_eq!(
        fx.cat.task_run(cloned_launched[0]).unwrap().task,
        cloned_child
    );
}

#[test]
fn database_clone_suspends_cloned_tasks_and_preserves_source_schedule() {
    let mut fx = Fx::new();
    let admin = fx.admin("ACCOUNTADMIN");
    fx.database(&admin, "SALES");
    fx.schema(&admin, "SALES.CORE", false);
    let wh = fx.warehouse(&admin, "WH");
    let task = fx.ok(
        &admin,
        ObjectKind::Task,
        "SALES.CORE.T",
        task_detail(wh, Some(1)),
    );
    let now = fx.now;
    fx.cat
        .alter_task_state(&admin, ctx(), &name("SALES.CORE.T"), true, false, now)
        .unwrap();
    let due = now.saturating_add(fx.cat.task_minute_micros());
    let mut ids = Ids(91_000);
    fx.cat
        .clone_object(
            &admin,
            ctx(),
            None,
            &Fx::clone_spec(ObjectKind::Database, "SALES", "SALES2"),
            &mut ids,
            now,
        )
        .unwrap();
    let db2 = fx
        .cat
        .lookup(ObjectKind::Database, None, &n("SALES2"))
        .unwrap();
    let schema2 = fx
        .cat
        .lookup(ObjectKind::Schema, Some(db2), &n("CORE"))
        .unwrap();
    let cloned = fx
        .cat
        .lookup(ObjectKind::Task, Some(schema2), &n("T"))
        .unwrap();
    let cloned_detail = fx.cat.task_detail(cloned).unwrap();
    assert_eq!(cloned_detail.state, TaskState::Suspended);
    assert_eq!(cloned_detail.next_run_at, None);
    let source_detail = fx.cat.task_detail(task).unwrap();
    assert_eq!(source_detail.state, TaskState::Resumed);
    assert_eq!(source_detail.next_run_at, Some(due));
    let launched = fx.cat.task_tick(due).unwrap();
    assert_eq!(launched.len(), 1);
    assert_eq!(fx.cat.task_run(launched[0]).unwrap().task, task);
    assert!(fx.cat.task_skip(launched[0]).unwrap());
    fx.cat
        .alter_task_state(&admin, ctx(), &name("SALES2.CORE.T"), true, false, now)
        .unwrap();
    let resumed_due = fx.cat.task_detail(cloned).unwrap().next_run_at.unwrap();
    let after_resume = fx.cat.task_tick(resumed_due).unwrap();
    assert_eq!(after_resume.len(), 1);
    assert_eq!(fx.cat.task_run(after_resume[0]).unwrap().task, cloned);
    fx.invariants();
}

#[test]
fn task_ownership_change_and_role_drop_suspend_until_explicit_resume() {
    let mut fx = Fx::new();
    let admin = fx.admin("ACCOUNTADMIN");
    fx.database(&admin, "SALES");
    fx.schema(&admin, "SALES.CORE", false);
    let wh = fx.warehouse(&admin, "WH");
    fx.role_new("NEW_OWNER");
    fx.user_new("NEW_U", &["NEW_OWNER"]);
    let new_owner = fx.p("NEW_U", "NEW_OWNER");
    for (kind, object) in [
        (ObjectKind::Database, "SALES"),
        (ObjectKind::Schema, "SALES.CORE"),
        (ObjectKind::Warehouse, "WH"),
    ] {
        fx.grant(&admin, &[Privilege::Usage], kind, object, "NEW_OWNER")
            .unwrap();
    }
    let task = fx.ok(
        &admin,
        ObjectKind::Task,
        "SALES.CORE.T",
        task_detail(wh, Some(1)),
    );
    let now = fx.now;
    fx.cat
        .alter_task_state(&admin, ctx(), &name("SALES.CORE.T"), true, false, now)
        .unwrap();
    let version = fx.cat.object(task).unwrap().version;
    let role = fx.role("NEW_OWNER");
    fx.cat
        .grant_ownership(
            &admin,
            ctx(),
            ObjectKind::Task,
            &name("SALES.CORE.T"),
            &n("NEW_OWNER"),
            None,
        )
        .unwrap();
    assert_eq!(fx.cat.object(task).unwrap().owner, role);
    assert!(fx.cat.object(task).unwrap().version > version);
    let detail = fx.cat.task_detail(task).unwrap();
    assert_eq!(detail.state, TaskState::Suspended);
    assert_eq!(detail.next_run_at, None);
    assert!(
        fx.cat
            .task_tick(now.saturating_add(fx.cat.task_minute_micros()))
            .unwrap()
            .is_empty()
    );
    assert!(
        fx.cat
            .alter_task_state(&admin, ctx(), &name("SALES.CORE.T"), true, false, now)
            .is_err()
    );
    // 新しい所有ロールが明示再開して初めて予約と実行が再開する。
    fx.cat
        .alter_task_state(&new_owner, ctx(), &name("SALES.CORE.T"), true, false, now)
        .unwrap();
    let next = fx.cat.task_detail(task).unwrap().next_run_at.unwrap();
    let launched = fx.cat.task_tick(next).unwrap();
    assert_eq!(launched.len(), 1);
    assert_eq!(fx.cat.task_run(launched[0]).unwrap().owner, role);
    assert!(fx.cat.task_skip(launched[0]).unwrap());

    // ロール削除でも所有ロールが変わるので停止し、再承認を要する。
    fx.cat.drop_role(&admin, &n("NEW_OWNER"), false).unwrap();
    assert_eq!(fx.cat.object(task).unwrap().owner, fx.role("ACCOUNTADMIN"));
    let detail = fx.cat.task_detail(task).unwrap();
    assert_eq!(detail.state, TaskState::Suspended);
    assert_eq!(detail.next_run_at, None);
    assert!(
        fx.cat
            .task_tick(Timestamp(next.0.saturating_add(10_000_000)))
            .unwrap()
            .is_empty()
    );
    fx.cat
        .alter_task_state(&admin, ctx(), &name("SALES.CORE.T"), true, false, now)
        .unwrap();
    assert_eq!(fx.cat.task_detail(task).unwrap().state, TaskState::Resumed);
    assert!(fx.cat.task_detail(task).unwrap().next_run_at.is_some());

    // ON ALL TASKS IN SCHEMA の一括移転でも停止する。
    fx.role_new("ALL_OWNER");
    fx.cat
        .grant_ownership_on_all(
            &admin,
            ctx(),
            ObjectKind::Task,
            &FutureScope::Schema(name("SALES.CORE")),
            &n("ALL_OWNER"),
            None,
        )
        .unwrap();
    assert_eq!(fx.cat.object(task).unwrap().owner, fx.role("ALL_OWNER"));
    let detail = fx.cat.task_detail(task).unwrap();
    assert_eq!(detail.state, TaskState::Suspended);
    assert_eq!(detail.next_run_at, None);
    fx.invariants();
}

#[test]
fn task_schedule_arithmetic_saturates_without_overflow() {
    let mut fx = Fx::new();
    fx.cat.set_task_minute_millis(86_400_000).unwrap();
    let admin = fx.admin("ACCOUNTADMIN");
    fx.database(&admin, "SALES");
    fx.schema(&admin, "SALES.CORE", false);
    let wh = fx.warehouse(&admin, "WH");
    let root = fx.ok(
        &admin,
        ObjectKind::Task,
        "SALES.CORE.HUGE",
        task_detail(wh, Some(u32::MAX)),
    );
    let now = fx.now;
    fx.cat
        .alter_task_state(&admin, ctx(), &name("SALES.CORE.HUGE"), true, false, now)
        .unwrap();
    assert!(fx.cat.task_detail(root).unwrap().next_run_at.is_some());
    assert!(fx.cat.task_tick(Timestamp(i64::MAX)).unwrap().len() <= 1);
    assert!(fx.cat.task_detail(root).unwrap().next_run_at.is_some());
}
