//! Stage integrations and pipes in the catalog (spec §9.8.1).
mod common;

use common::*;
use shirokuma_core::catalog::{
    CreateMode, CreateOutcome, Detail, PipeDetail, PipeRunState, StorageIntegrationDetail,
};
use shirokuma_core::error::ErrorCode;
use shirokuma_core::id::Timestamp;
use shirokuma_core::kind::ObjectKind;

fn integration(locations: &[&str]) -> Detail {
    Detail::StorageIntegration(StorageIntegrationDetail {
        provider: "S3".into(),
        enabled: true,
        allowed_locations: locations.iter().map(|s| s.to_string()).collect(),
    })
}

fn byte_style_format() -> Detail {
    Detail::FileFormat {
        options: [("TYPE".to_string(), "CSV".to_string())]
            .into_iter()
            .collect(),
    }
}

#[test]
fn ingest_pipe_tick_pause_and_integration_dependents() {
    let mut fx = Fx::new();
    let admin = fx.admin("ACCOUNTADMIN");
    fx.database(&admin, "INGEST");
    fx.schema(&admin, "INGEST.S", false);
    let wh = fx.warehouse(&admin, "WH");
    let table = fx.table(&admin, "INGEST.S.T", &["ID"]);
    let stage = fx.ok(
        &admin,
        ObjectKind::Stage,
        "INGEST.S.ST",
        Detail::Stage {
            external: false,
            url: None,
            sealed: None,
            format: None,
            options: Default::default(),
            integration: None,
        },
    );
    let format = fx.ok(
        &admin,
        ObjectKind::FileFormat,
        "INGEST.S.FF",
        byte_style_format(),
    );
    let int_id = fx.ok(
        &admin,
        ObjectKind::StorageIntegration,
        "INGEST_INT",
        integration(&["s3://bucket/allowed/"]),
    );
    fx.ok(
        &admin,
        ObjectKind::Stage,
        "INGEST.S.EXT",
        Detail::Stage {
            external: true,
            url: Some("s3://bucket/allowed/in".into()),
            sealed: None,
            format: None,
            options: Default::default(),
            integration: Some(int_id),
        },
    );
    assert_eq!(
        fx.cat
            .drop(
                &admin,
                ctx(),
                ObjectKind::StorageIntegration,
                &name("INGEST_INT"),
                false,
                fx.now
            )
            .unwrap_err()
            .code,
        ErrorCode::ObjectHasDependents
    );
    assert_eq!(
        fx.create_mode(
            &admin,
            ObjectKind::StorageIntegration,
            "INGEST_INT",
            integration(&["s3://bucket/other/"]),
            CreateMode::OrReplace,
        )
        .unwrap_err()
        .code,
        ErrorCode::ObjectHasDependents
    );

    fx.cat.set_task_minute_millis(1000).unwrap();
    let detail = PipeDetail {
        warehouse: wh,
        table,
        stage,
        format: Some(format),
        body: "COPY INTO INGEST.S.T FROM @INGEST.S.ST/in".into(),
        paused: false,
        next_check_at: Some(fx.now),
    };
    let pipe = fx.ok(&admin, ObjectKind::Pipe, "INGEST.S.P", Detail::Pipe(detail));
    let now = fx.now;
    let runs = fx.cat.pipe_tick(now).unwrap();
    assert_eq!(runs.len(), 1);
    let first = runs[0];
    assert_eq!(fx.cat.pipe_run(first).unwrap().state, PipeRunState::Running);
    assert_eq!(
        fx.cat.pipe_run(first).unwrap().owner,
        fx.role("ACCOUNTADMIN")
    );
    // A running pipe is not launched again even before the next check time.
    assert!(fx.cat.pipe_tick(now).unwrap().is_empty());
    assert!(fx.cat.pipe_succeed(first, now).unwrap());
    assert!(
        fx.cat
            .pipe_tick(Timestamp(now.0 + 500_000))
            .unwrap()
            .is_empty()
    );
    let second = fx.cat.pipe_tick(Timestamp(now.0 + 1_000_000)).unwrap();
    assert_eq!(second.len(), 1);
    assert!(fx.cat.pipe_succeed(second[0], now).unwrap());

    // Pausing removes the schedule; resuming makes it due immediately.
    assert!(
        fx.cat
            .alter_pipe_paused(&admin, ctx(), &name("INGEST.S.P"), true, false, now)
            .unwrap()
    );
    assert!(
        fx.cat
            .pipe_tick(Timestamp(now.0 + 9_000_000))
            .unwrap()
            .is_empty()
    );
    let later = Timestamp(now.0 + 9_000_000);
    assert!(
        fx.cat
            .alter_pipe_paused(&admin, ctx(), &name("INGEST.S.P"), false, false, later)
            .unwrap()
    );
    let resumed = fx.cat.pipe_tick(later).unwrap();
    assert_eq!(resumed.len(), 1);
    assert_eq!(fx.cat.pipe_run(resumed[0]).unwrap().scheduled_at, later);

    // Dropping the pipe keeps its run history; the integration stays pinned
    // until the dependent stage is removed.
    fx.cat
        .drop(
            &admin,
            ctx(),
            ObjectKind::Pipe,
            &name("INGEST.S.P"),
            false,
            now,
        )
        .unwrap();
    assert!(fx.cat.object(pipe).is_none());
    assert_eq!(fx.cat.pipe_runs().count(), 3);
    for run in fx.cat.pipe_runs() {
        assert_ne!(run.run_id, run.query_id);
    }
    assert_eq!(
        fx.cat
            .drop(
                &admin,
                ctx(),
                ObjectKind::StorageIntegration,
                &name("INGEST_INT"),
                false,
                now
            )
            .unwrap_err()
            .code,
        ErrorCode::ObjectHasDependents
    );
    fx.cat
        .drop(
            &admin,
            ctx(),
            ObjectKind::Stage,
            &name("INGEST.S.EXT"),
            false,
            now,
        )
        .unwrap();
    fx.cat
        .drop(
            &admin,
            ctx(),
            ObjectKind::StorageIntegration,
            &name("INGEST_INT"),
            false,
            now,
        )
        .unwrap();
    fx.invariants();
}

#[test]
fn pipe_run_audit_profile_pending_and_ack() {
    let mut fx = Fx::new();
    let admin = fx.admin("ACCOUNTADMIN");
    fx.database(&admin, "INGEST");
    fx.schema(&admin, "INGEST.S", false);
    let wh = fx.warehouse(&admin, "WH");
    let table = fx.table(&admin, "INGEST.S.T", &["ID"]);
    let stage = fx.ok(
        &admin,
        ObjectKind::Stage,
        "INGEST.S.ST",
        Detail::Stage {
            external: false,
            url: None,
            sealed: None,
            format: None,
            options: Default::default(),
            integration: None,
        },
    );
    fx.cat.set_task_minute_millis(1000).unwrap();
    let now = fx.now;
    fx.ok(
        &admin,
        ObjectKind::Pipe,
        "INGEST.S.P",
        Detail::Pipe(PipeDetail {
            warehouse: wh,
            table,
            stage,
            format: None,
            body: "COPY INTO INGEST.S.T FROM @INGEST.S.ST/in".into(),
            paused: false,
            next_check_at: Some(now),
        }),
    );
    let first = fx.cat.pipe_tick(now).unwrap()[0];
    let run = fx.cat.pipe_run(first).unwrap();
    assert_ne!(run.query_id, run.run_id);
    assert_eq!(run.profile, None);
    assert!(!run.audit_emitted);
    assert_eq!(fx.cat.pipe_run(first).unwrap().state, PipeRunState::Running);
    assert!(fx.cat.pending_pipe_audits().is_empty());

    // A profile is persisted once before terminal settlement and cannot change.
    let profile = r#"{"route":"warehouse"}"#;
    assert!(fx.cat.pipe_set_profile(first, profile).unwrap());
    assert!(!fx.cat.pipe_set_profile(first, profile).unwrap());
    assert_eq!(
        fx.cat
            .pipe_set_profile(first, r#"{"route":"warehouse","changed":true}"#)
            .unwrap_err()
            .code,
        ErrorCode::CatalogVersionChanged
    );
    assert!(fx.cat.pending_pipe_audits().is_empty());

    // A terminal success remains pending until acknowledged.
    assert!(fx.cat.pipe_succeed(first, now).unwrap());
    assert_eq!(fx.cat.pending_pipe_audits(), vec![first]);
    assert!(fx.cat.pipe_audit_emitted(first).unwrap());
    assert!(!fx.cat.pipe_audit_emitted(first).unwrap());
    assert!(fx.cat.pending_pipe_audits().is_empty());

    // An empty periodic success without a persisted profile is not audited.
    let empty_at = Timestamp(now.0 + 1_000_000);
    let empty = fx.cat.pipe_tick(empty_at).unwrap()[0];
    assert!(fx.cat.pipe_succeed(empty, empty_at).unwrap());
    assert!(fx.cat.pipe_run(empty).unwrap().profile.is_none());
    assert!(fx.cat.pending_pipe_audits().is_empty());

    // A failed run with a profile is audited once after acknowledgement.
    let failed_at = Timestamp(now.0 + 2_000_000);
    let failed = fx.cat.pipe_tick(failed_at).unwrap()[0];
    assert!(fx.cat.pipe_set_profile(failed, profile).unwrap());
    assert!(
        fx.cat
            .pipe_fail(failed, "INSUFFICIENT_PRIVILEGES", failed_at)
            .unwrap()
    );
    assert_eq!(fx.cat.pending_pipe_audits(), vec![failed]);
    assert!(fx.cat.pipe_audit_emitted(failed).unwrap());
    assert!(fx.cat.pending_pipe_audits().is_empty());

    // A legacy terminal run without a persisted profile is not replayed as an audit.
    let legacy_at = Timestamp(now.0 + 3_000_000);
    let legacy = fx.cat.pipe_tick(legacy_at).unwrap()[0];
    assert!(
        fx.cat
            .pipe_fail(legacy, "COMMIT_CONFLICT", legacy_at)
            .unwrap()
    );
    assert!(fx.cat.pending_pipe_audits().is_empty());
    fx.invariants();
}

#[test]
fn pipe_terminal_time_is_stable_and_not_before_start() {
    let mut fx = Fx::new();
    let admin = fx.admin("ACCOUNTADMIN");
    fx.database(&admin, "INGEST");
    fx.schema(&admin, "INGEST.S", false);
    let wh = fx.warehouse(&admin, "WH");
    let table = fx.table(&admin, "INGEST.S.T", &["ID"]);
    let stage = fx.ok(
        &admin,
        ObjectKind::Stage,
        "INGEST.S.ST",
        Detail::Stage {
            external: false,
            url: None,
            sealed: None,
            format: None,
            options: Default::default(),
            integration: None,
        },
    );
    fx.cat.set_task_minute_millis(1000).unwrap();
    fx.ok(
        &admin,
        ObjectKind::Pipe,
        "INGEST.S.P",
        Detail::Pipe(PipeDetail {
            warehouse: wh,
            table,
            stage,
            format: None,
            body: "COPY INTO INGEST.S.T FROM @INGEST.S.ST/in".into(),
            paused: false,
            next_check_at: Some(fx.now),
        }),
    );

    let start = fx.now;
    let first = fx.cat.pipe_tick(start).unwrap()[0];
    assert_eq!(fx.cat.pipe_run(first).unwrap().ended_at, None);
    let succeeded_at = Timestamp(start.0 + 250_000);
    assert!(fx.cat.pipe_succeed(first, succeeded_at).unwrap());
    assert_eq!(fx.cat.pipe_run(first).unwrap().ended_at, Some(succeeded_at));
    // 同じ終端への再適用は、後の時刻でも終端時刻を上書きしない。
    assert!(
        !fx.cat
            .pipe_succeed(first, Timestamp(succeeded_at.0 + 500_000))
            .unwrap()
    );
    assert!(
        !fx.cat
            .pipe_fail(first, "LATE_FAILURE", Timestamp(succeeded_at.0 + 600_000))
            .unwrap()
    );
    assert_eq!(fx.cat.pipe_run(first).unwrap().ended_at, Some(succeeded_at));
    assert_eq!(
        fx.cat.pipe_run(first).unwrap().state,
        PipeRunState::Succeeded
    );

    let failed_start = Timestamp(succeeded_at.0 + 1_000_000);
    let second = fx.cat.pipe_tick(failed_start).unwrap()[0];
    let failed_at = Timestamp(failed_start.0 + 300_000);
    assert!(
        fx.cat
            .pipe_fail(second, "INSUFFICIENT_PRIVILEGES", failed_at)
            .unwrap()
    );
    assert_eq!(fx.cat.pipe_run(second).unwrap().ended_at, Some(failed_at));
    assert!(
        !fx.cat
            .pipe_fail(second, "LATER_FAILURE", Timestamp(failed_at.0 + 400_000))
            .unwrap()
    );
    assert!(
        !fx.cat
            .pipe_succeed(second, Timestamp(failed_at.0 + 500_000))
            .unwrap()
    );
    assert_eq!(fx.cat.pipe_run(second).unwrap().ended_at, Some(failed_at));
    assert_eq!(fx.cat.pipe_run(second).unwrap().state, PipeRunState::Failed);
    assert_eq!(
        fx.cat.pipe_run(second).unwrap().error_code.as_deref(),
        Some("INSUFFICIENT_PRIVILEGES")
    );

    // 開始時刻より前の終端時刻は開始時刻にそろえる。
    let clamp_start = Timestamp(failed_at.0 + 1_500_000);
    let third = fx.cat.pipe_tick(clamp_start).unwrap()[0];
    assert!(
        fx.cat
            .pipe_fail(third, "EARLY", Timestamp(clamp_start.0 - 100))
            .unwrap()
    );
    assert_eq!(fx.cat.pipe_run(third).unwrap().ended_at, Some(clamp_start));
    let success_start = Timestamp(clamp_start.0 + 1_000_000);
    let fourth = fx.cat.pipe_tick(success_start).unwrap()[0];
    assert!(
        fx.cat
            .pipe_succeed(fourth, Timestamp(success_start.0 - 100))
            .unwrap()
    );
    assert_eq!(
        fx.cat.pipe_run(fourth).unwrap().ended_at,
        Some(success_start)
    );
    fx.invariants();
}

#[test]
fn schema_clone_remaps_pipe_details_and_preserves_external_references() {
    let mut fx = Fx::new();
    let admin = fx.admin("ACCOUNTADMIN");
    fx.database(&admin, "PIPES");
    fx.schema(&admin, "PIPES.S", false);
    fx.schema(&admin, "PIPES.EXT", false);
    let warehouse = fx.warehouse(&admin, "WH");
    let stage_detail = || Detail::Stage {
        external: false,
        url: None,
        sealed: None,
        format: None,
        options: Default::default(),
        integration: None,
    };
    let table = fx.table(&admin, "PIPES.S.T", &["ID"]);
    let stage = fx.ok(&admin, ObjectKind::Stage, "PIPES.S.ST", stage_detail());
    let format = fx.ok(
        &admin,
        ObjectKind::FileFormat,
        "PIPES.S.FF",
        byte_style_format(),
    );
    let pipe = fx.ok(
        &admin,
        ObjectKind::Pipe,
        "PIPES.S.P",
        Detail::Pipe(PipeDetail {
            warehouse,
            table,
            stage,
            format: Some(format),
            body: "COPY INTO T FROM @ST/in FILE_FORMAT=(FORMAT_NAME=FF)".into(),
            paused: false,
            next_check_at: None,
        }),
    );
    let ext_table = fx.table(&admin, "PIPES.EXT.T", &["ID"]);
    let ext_stage = fx.ok(&admin, ObjectKind::Stage, "PIPES.EXT.ST", stage_detail());
    let ext_format = fx.ok(
        &admin,
        ObjectKind::FileFormat,
        "PIPES.EXT.FF",
        byte_style_format(),
    );
    let ext_pipe = fx.ok(
        &admin,
        ObjectKind::Pipe,
        "PIPES.S.PX",
        Detail::Pipe(PipeDetail {
            warehouse,
            table: ext_table,
            stage: ext_stage,
            format: Some(ext_format),
            body:
                "COPY INTO PIPES.EXT.T FROM @PIPES.EXT.ST/in FILE_FORMAT=(FORMAT_NAME=PIPES.EXT.FF)"
                    .into(),
            paused: false,
            next_check_at: None,
        }),
    );
    let mut ids = Ids(70_000);
    let CreateOutcome::Created(cloned_schema) = fx
        .cat
        .clone_object(
            &admin,
            ctx(),
            None,
            &Fx::clone_spec(ObjectKind::Schema, "PIPES.S", "PIPES.C"),
            &mut ids,
            fx.now,
        )
        .unwrap()
    else {
        panic!("expected schema clone");
    };
    let cloned_table = fx
        .cat
        .lookup(ObjectKind::Table, Some(cloned_schema), &n("T"))
        .unwrap();
    let cloned_stage = fx
        .cat
        .lookup(ObjectKind::Stage, Some(cloned_schema), &n("ST"))
        .unwrap();
    let cloned_format = fx
        .cat
        .lookup(ObjectKind::FileFormat, Some(cloned_schema), &n("FF"))
        .unwrap();
    let cloned_pipe = fx
        .cat
        .lookup(ObjectKind::Pipe, Some(cloned_schema), &n("P"))
        .unwrap();
    let cloned_detail = fx.cat.pipe_detail(cloned_pipe).unwrap();
    assert_eq!(cloned_detail.table, cloned_table);
    assert_eq!(cloned_detail.stage, cloned_stage);
    assert_eq!(cloned_detail.format, Some(cloned_format));
    assert_eq!(
        cloned_detail.body,
        "COPY INTO T FROM @ST/in FILE_FORMAT=(FORMAT_NAME=FF)"
    );
    let cloned_ext_pipe = fx
        .cat
        .lookup(ObjectKind::Pipe, Some(cloned_schema), &n("PX"))
        .unwrap();
    let cloned_ext_detail = fx.cat.pipe_detail(cloned_ext_pipe).unwrap();
    assert_eq!(cloned_ext_detail.table, ext_table);
    assert_eq!(cloned_ext_detail.stage, ext_stage);
    assert_eq!(cloned_ext_detail.format, Some(ext_format));
    let original = fx.cat.pipe_detail(pipe).unwrap();
    assert_eq!(original.table, table);
    assert_eq!(original.stage, stage);
    assert_eq!(original.format, Some(format));
    let original_ext = fx.cat.pipe_detail(ext_pipe).unwrap();
    assert_eq!(original_ext.table, ext_table);
    assert_eq!(original_ext.stage, ext_stage);
    assert_eq!(original_ext.format, Some(ext_format));
    fx.invariants();
}

#[test]
fn ingest_stage_integration_detail_round_trip() {
    let detail = integration(&["s3://bucket/allowed/", "s3://other/prefix"]);
    let Detail::StorageIntegration(d) = &detail else {
        panic!("expected integration");
    };
    assert_eq!(d.provider, "S3");
    assert!(d.enabled);
    assert!(
        d.allowed_locations
            .contains(&"s3://other/prefix".to_string())
    );
}
