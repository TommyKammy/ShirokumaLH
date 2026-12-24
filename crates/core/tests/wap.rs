//! WAP のコア状態遷移とカタログ保護（仕様書 §9.13.4）。
mod common;

use common::*;
use shirokuma_core::catalog::{Detail, DropOutcome};
use shirokuma_core::error::ErrorCode;
use shirokuma_core::id::{ObjectId, OperationId};
use shirokuma_core::kind::ObjectKind;
use shirokuma_core::wap::{WapCandidate, WapState, branch_name};

fn candidate(operation: OperationId) -> WapCandidate {
    WapCandidate::written(
        ObjectId(1),
        "uuid-1".into(),
        3,
        Some(10),
        "BATCH1".into(),
        operation,
        branch_name(operation),
        100,
        vec!["ID".into()],
    )
    .unwrap()
}

#[test]
fn wap_candidate_transitions_and_audit_invalidation() {
    let op = OperationId(7);
    let mut c = candidate(op);
    assert_eq!(c.state, WapState::Written);
    assert_eq!(c.branch, format!("wap_{:032x}", op.0));
    assert!(c.blocks_drop());

    // Audit mismatch keeps it unpublished and discards an earlier pass.
    assert!(c.audit(2, 2).unwrap());
    assert_eq!(c.state, WapState::Audited);
    assert_eq!(c.audited_rows, Some(2));
    assert!(!c.audit(3, 2).unwrap());
    assert_eq!(c.state, WapState::Written);
    assert_eq!(c.audited_rows, None);
    assert_eq!(
        c.check_publish("uuid-1", 3, Some(10), &branch_name(op), 100)
            .unwrap_err()
            .code,
        ErrorCode::InvalidState
    );
    assert_eq!(
        c.check_publish("other", 3, Some(10), &branch_name(op), 100)
            .unwrap_err()
            .code,
        ErrorCode::InvalidState
    );
    // Only AUDITED can be published, and only once.
    assert!(c.audit(2, 2).unwrap());
    c.check_publish("uuid-1", 3, Some(10), &branch_name(op), 100)
        .unwrap();
    assert_eq!(
        c.check_publish("other", 3, Some(10), &branch_name(op), 100)
            .unwrap_err()
            .code,
        ErrorCode::CommitConflict
    );
    assert_eq!(
        c.check_publish("uuid-1", 4, Some(10), &branch_name(op), 100)
            .unwrap_err()
            .code,
        ErrorCode::CommitConflict
    );
    assert_eq!(
        c.check_publish("uuid-1", 3, None, &branch_name(op), 100)
            .unwrap_err()
            .code,
        ErrorCode::CommitConflict
    );
    assert_eq!(
        c.check_publish("uuid-1", 3, Some(10), "other", 100)
            .unwrap_err()
            .code,
        ErrorCode::CommitConflict
    );
    assert_eq!(
        c.check_publish("uuid-1", 3, Some(10), &branch_name(op), 101)
            .unwrap_err()
            .code,
        ErrorCode::CommitConflict
    );
    c.publish().unwrap();
    assert_eq!(c.state, WapState::Published);
    assert!(!c.blocks_drop());
    assert_eq!(c.publish().unwrap_err().code, ErrorCode::InvalidState);
    assert_eq!(c.audit(2, 2).unwrap_err().code, ErrorCode::InvalidState);
    assert_eq!(c.discard().unwrap_err().code, ErrorCode::InvalidState);

    // Unpublished candidates can be discarded regardless of audit state.
    let op2 = OperationId(8);
    let mut d = candidate(op2);
    d.discard().unwrap();
    assert_eq!(d.state, WapState::Discarded);
    assert_eq!(d.discard().unwrap_err().code, ErrorCode::InvalidState);
    let op3 = OperationId(9);
    let mut d2 = candidate(op3);
    assert!(d2.audit(2, 2).unwrap());
    d2.discard().unwrap();
    assert_eq!(d2.state, WapState::Discarded);
    assert_eq!(d2.audited_rows, None);

    // Invalid construction is rejected.
    assert!(
        WapCandidate::written(
            ObjectId(1),
            String::new(),
            0,
            None,
            "X".into(),
            op,
            "b".into(),
            1,
            vec![],
        )
        .is_err()
    );
    assert!(
        WapCandidate::written(
            ObjectId(1),
            "uuid".into(),
            0,
            None,
            String::new(),
            op,
            "b".into(),
            1,
            vec![],
        )
        .is_err()
    );
    assert!(
        WapCandidate::written(
            ObjectId(1),
            "uuid".into(),
            0,
            None,
            "X".into(),
            op,
            String::new(),
            1,
            vec![],
        )
        .is_err()
    );
    assert!(
        WapCandidate::written(
            ObjectId(1),
            "uuid".into(),
            0,
            None,
            "X".into(),
            op,
            "b".into(),
            0,
            vec![],
        )
        .is_err()
    );
}

#[test]
fn wap_catalog_reservations_open_candidate_and_drop_protection() {
    let mut g = governed();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    let t = g.fx.table(&owner, "SALES.CORE.WAP_T1", &["ID"]);
    let op1 = OperationId(101);
    let op2 = OperationId(102);
    let op3 = OperationId(103);

    // One open candidate per table; duplicate names are kept across history.
    g.fx.cat.reserve_wap(t, "BATCH1", op1).unwrap();
    assert_eq!(g.fx.cat.wap_reservation(t).unwrap().operation, op1);
    assert_eq!(
        g.fx.cat.reserve_wap(t, "BATCH2", op2).unwrap_err().code,
        ErrorCode::InvalidState
    );
    // Releasing an unsent reservation allows a new write with another ID.
    g.fx.cat.release_wap_reservation(t, op2).unwrap();
    assert!(g.fx.cat.wap_reservation(t).is_some());
    g.fx.cat.release_wap_reservation(t, op1).unwrap();
    g.fx.cat.reserve_wap(t, "BATCH1", op1).unwrap();
    assert_eq!(
        g.fx.cat
            .commit_wap_write(
                t,
                "BATCH1",
                op2,
                "uuid-1",
                0,
                None,
                &branch_name(op2),
                10,
                &[]
            )
            .unwrap_err()
            .code,
        ErrorCode::InvalidState
    );
    g.fx.cat
        .commit_wap_write(
            t,
            "BATCH1",
            op1,
            "uuid-1",
            0,
            Some(5),
            &branch_name(op1),
            100,
            &["ID".into()],
        )
        .unwrap();
    assert!(g.fx.cat.wap_reservation(t).is_none());
    let c = g.fx.cat.wap_candidate(t, "BATCH1").unwrap();
    assert_eq!(c.state, WapState::Written);
    assert_eq!(c.snapshot_id, 100);
    assert_eq!(c.base_snapshot, Some(5));
    assert_eq!(c.columns, ["ID"]);
    assert_eq!(g.fx.cat.wap_open_candidate(t).unwrap().name, "BATCH1");
    assert!(g.fx.cat.has_open_wap(t));

    // Another candidate cannot open while this one is unpublished.
    assert_eq!(
        g.fx.cat.reserve_wap(t, "BATCH2", op2).unwrap_err().code,
        ErrorCode::InvalidState
    );
    assert_eq!(
        g.fx.cat.wap_audit(t, "MISSING", 1, 1).unwrap_err().code,
        ErrorCode::ObjectNotFound
    );
    assert!(!g.fx.cat.wap_audit(t, "BATCH1", 2, 1).unwrap());
    assert_eq!(
        g.fx.cat.wap_candidate(t, "BATCH1").unwrap().state,
        WapState::Written
    );
    assert_eq!(
        g.fx.cat.wap_candidate(t, "BATCH1").unwrap().audited_rows,
        None
    );
    assert!(g.fx.cat.wap_audit(t, "BATCH1", 1, 1).unwrap());
    assert_eq!(
        g.fx.cat.wap_candidate(t, "BATCH1").unwrap().state,
        WapState::Audited
    );
    assert_eq!(
        g.fx.cat.wap_candidate(t, "BATCH1").unwrap().audited_rows,
        Some(1)
    );

    // Unpublished candidates block DROP TABLE and DROP SCHEMA.
    let now = g.fx.now;
    let err =
        g.fx.cat
            .drop(
                &owner,
                ctx(),
                ObjectKind::Table,
                &name("SALES.CORE.WAP_T1"),
                false,
                now,
            )
            .unwrap_err();
    assert_eq!(err.code, ErrorCode::ObjectHasDependents);
    let err =
        g.fx.cat
            .drop(
                &owner,
                ctx(),
                ObjectKind::Schema,
                &name("SALES.CORE"),
                false,
                now,
            )
            .unwrap_err();
    assert_eq!(err.code, ErrorCode::ObjectHasDependents);

    // Publishing requires the previous audit and blocks another publish/discard.
    g.fx.cat.wap_published(t, "BATCH1").unwrap();
    assert_eq!(
        g.fx.cat.wap_candidate(t, "BATCH1").unwrap().state,
        WapState::Published
    );
    assert_eq!(
        g.fx.cat.wap_published(t, "BATCH1").unwrap_err().code,
        ErrorCode::InvalidState
    );
    assert_eq!(
        g.fx.cat.wap_discarded(t, "BATCH1").unwrap_err().code,
        ErrorCode::InvalidState
    );
    assert!(!g.fx.cat.has_open_wap(t));

    // A new name can open after publication, but existing names cannot be reused.
    assert!(g.fx.cat.reserve_wap(t, "BATCH1", op2).is_err());
    g.fx.cat.reserve_wap(t, "BATCH2", op2).unwrap();
    // Past PUBLISHED candidates are not open and do not conflict with a reservation.
    g.fx.invariants();
    g.fx.cat
        .commit_wap_write(
            t,
            "BATCH2",
            op2,
            "uuid-1",
            0,
            Some(5),
            &branch_name(op2),
            200,
            &["ID".into()],
        )
        .unwrap();
    g.fx.cat.wap_discarded(t, "BATCH2").unwrap();
    // Past DISCARDED candidates also do not conflict with the next reservation.
    g.fx.cat.reserve_wap(t, "BATCH3", op3).unwrap();
    g.fx.invariants();
}

#[test]
fn wap_policy_detection_and_discard_after_policy_addition() {
    let mut g = governed();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    // ORDERS already has a row access and masking policies in the shared fixture.
    assert!(g.fx.cat.table_has_access_policies(g.orders));
    let clean = g.fx.table(&owner, "SALES.CORE.WAP_CLEAN", &["ID"]);
    assert!(!g.fx.cat.table_has_access_policies(clean));

    let op = OperationId(201);
    g.fx.cat.reserve_wap(clean, "BATCH", op).unwrap();
    g.fx.cat
        .commit_wap_write(
            clean,
            "BATCH",
            op,
            "uuid-clean",
            0,
            None,
            &branch_name(op),
            100,
            &["ID".into()],
        )
        .unwrap();
    // A policy added after WRITE does not prevent DISCARD.
    g.fx.ok(
        &owner,
        ObjectKind::RowAccessPolicy,
        "SALES.CORE.WAP_RAP",
        Detail::RowAccessPolicy(Fx::policy_detail("TRUE", vec![])),
    );
    g.fx.cat
        .add_row_access_policy(
            &owner,
            ctx(),
            ObjectKind::Table,
            &name("SALES.CORE.WAP_CLEAN"),
            &name("SALES.CORE.WAP_RAP"),
            &[n("ID")],
        )
        .unwrap();
    assert!(g.fx.cat.table_has_access_policies(clean));
    g.fx.cat.wap_discarded(clean, "BATCH").unwrap();
    assert_eq!(
        g.fx.cat.wap_candidate(clean, "BATCH").unwrap().state,
        WapState::Discarded
    );
    // Once no unpublished candidate remains, the table can be dropped.
    assert_eq!(
        g.fx.cat
            .drop(
                &owner,
                ctx(),
                ObjectKind::Table,
                &name("SALES.CORE.WAP_CLEAN"),
                false,
                g.fx.now,
            )
            .unwrap(),
        DropOutcome::Dropped(clean)
    );
    g.fx.invariants();
}
