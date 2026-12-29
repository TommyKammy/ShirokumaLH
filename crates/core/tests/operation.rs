//! 操作の台帳（仕様書 §3.6、§7.4）。段階0の計画05aのうち、カタログに依らない部分。
//!
//! 時刻はすべて固定の値を渡す（固定の時計）。

mod common;

use common::*;
use shirokuma_core::catalog::{CreateMode, Detail, NewObject};
use shirokuma_core::error::ErrorCode;
use shirokuma_core::id::{OperationId, Timestamp};
use shirokuma_core::kind::ObjectKind;
use shirokuma_core::operation::{
    Begun, CatalogRecovery, ChildSpec, ChildState, ChildTarget, CommittedVersion,
    CreatePublication, Endpoint, Ledger, LedgerConfig, OperationKind, OperationRequest,
    OperationState, ProvenFailure, PublishedColumn, PublishedVersion, ReclaimItem, ResendVerdict,
    classify_resend, encode_terminal_record, operation_id_millis, request_hash,
};
use shirokuma_core::privilege::Privilege;

const DAY_MS: i64 = 86_400_000;
/// 基準の時刻（2026-11-29T00:00:00Z のミリ秒）。
const T0_MS: i64 = 1_795_996_800_000;

fn at_ms(ms: i64) -> Timestamp {
    Timestamp(ms * 1000)
}

/// 時刻 `ms` のUUIDv7（下位はカウンタ）。
fn v7(ms: i64, counter: u64) -> OperationId {
    let ms = (ms as u128) & ((1u128 << 48) - 1);
    let rand_a = 0x123u128;
    let rand_b = u128::from(counter) & ((1u128 << 62) - 1);
    OperationId((ms << 80) | (0x7u128 << 76) | (rand_a << 64) | (0b10u128 << 62) | rand_b)
}

fn req(id: OperationId, kind: OperationKind, table: Option<&str>) -> OperationRequest {
    OperationRequest {
        statement: None,
        id,
        principal: "ANALYST_U".into(),
        request_hash: request_hash(b"DELETE FROM t WHERE a = 1"),
        kind,
        target_table: table.map(String::from),
        expected_version: 0,
    }
}

fn spec(table: &str) -> ChildSpec {
    ChildSpec {
        target: ChildTarget::Table {
            table_uuid: table.into(),
        },
        catalog: "lakekeeper".into(),
        body: "{\"requirements\":[],\"updates\":[]}".into(),
        idempotency_key: Some("k".into()),
    }
}

fn version(table: &str, snapshot: i64) -> CommittedVersion {
    CommittedVersion {
        table_uuid: table.into(),
        snapshot_id: Some(snapshot),
        schema_id: 0,
    }
}

/// 1件の書き込みを確定まで進める。
fn commit_one(l: &mut Ledger, id: OperationId, table: &str, now: Timestamp) {
    let Begun::New { epoch } = l
        .begin(req(id, OperationKind::Data, Some(table)), now)
        .unwrap()
    else {
        panic!("new")
    };
    let c = l
        .add_child(id, epoch, spec(table), Some("1".into()), None, now)
        .unwrap();
    l.claim_send(id, epoch, c, Some(1800), now).unwrap();
    l.record_committed(id, c, version(table, 1), now).unwrap();
    assert_eq!(l.settle(id, now).unwrap(), OperationState::Committed);
}

#[test]
fn operation_id_is_a_uuid_v7_with_its_millisecond_time() {
    let id = v7(T0_MS, 1);
    assert_eq!(operation_id_millis(id), Some(T0_MS));
    // UUIDv4（版が違う）は受け付けない。
    let v4 = OperationId(0x1234_5678_9abc_4def_8123_4567_89ab_cdef);
    assert_eq!(operation_id_millis(v4), None);
    let mut l = Ledger::new(LedgerConfig::default());
    let err = l
        .begin(req(v4, OperationKind::Data, None), at_ms(T0_MS))
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidParameterValue);
}

#[test]
fn clock_skew_boundary_is_exactly_five_minutes() {
    let mut l = Ledger::new(LedgerConfig::default());
    let now = at_ms(T0_MS);
    let five_min = 5 * 60 * 1000;
    assert!(matches!(
        l.begin(req(v7(T0_MS + five_min, 1), OperationKind::Data, None), now),
        Ok(Begun::New { .. })
    ));
    let err = l
        .begin(
            req(v7(T0_MS + five_min + 1, 2), OperationKind::Data, None),
            now,
        )
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::OperationIdClockSkew);
}

#[test]
fn the_same_id_is_kept_through_thirty_days_and_never_runs_again() {
    let mut l = Ledger::new(LedgerConfig::default());
    let id = v7(T0_MS, 1);
    commit_one(&mut l, id, "t1", at_ms(T0_MS));

    // IDの時刻＋30日ちょうど: 記録が残り、再送は最初の結果を返す。
    let edge = at_ms(T0_MS + 30 * DAY_MS);
    assert_eq!(l.purge(edge), 0);
    match l
        .begin(req(id, OperationKind::Data, Some("t1")), edge)
        .unwrap()
    {
        Begun::Existing(op) => {
            assert_eq!(op.state, OperationState::Committed);
            assert_eq!(op.result.as_deref(), Some("1"));
        }
        other => panic!("{other:?}"),
    }

    // その1ミリ秒後: 記録を消してよく、同じIDは新しい操作として受け付けない。
    let after = at_ms(T0_MS + 30 * DAY_MS + 1);
    assert_eq!(l.purge(after), 1);
    assert!(l.operation(id).is_none());
    let err = l
        .begin(req(id, OperationKind::Data, Some("t1")), after)
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::OperationIdExpired);
}

#[test]
fn extending_the_period_after_purge_does_not_accept_the_old_id_again() {
    let mut l = Ledger::new(LedgerConfig::default());
    let id = v7(T0_MS, 1);
    commit_one(&mut l, id, "t1", at_ms(T0_MS));
    let after = at_ms(T0_MS + 31 * DAY_MS);
    assert_eq!(l.purge(after), 1);
    let oldest = l.oldest_accepted_millis();

    // 30日 → 60日に延ばす。受け付ける最古の時刻は戻らない。
    l.set_config(LedgerConfig {
        dedup_days: 60,
        ..LedgerConfig::default()
    })
    .unwrap();
    l.advance(after);
    assert_eq!(l.oldest_accepted_millis(), oldest);
    let err = l
        .begin(req(id, OperationKind::Data, Some("t1")), after)
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::OperationIdExpired);
    assert_eq!(l.operations().count(), 0, "書き込みが増えない");

    // 延ばした分は、その後の時間とともに効く（最古の時刻は、追いつくまで止まる）。
    l.advance(at_ms(T0_MS + 60 * DAY_MS));
    assert_eq!(l.oldest_accepted_millis(), oldest);
    l.advance(at_ms(T0_MS + 92 * DAY_MS));
    assert!(l.oldest_accepted_millis() > oldest);
}

#[test]
fn an_operation_unsettled_on_day_31_and_settled_on_day_40_stays_queryable() {
    let mut l = Ledger::new(LedgerConfig::default());
    let id = v7(T0_MS, 1);
    let start = at_ms(T0_MS);
    let Begun::New { epoch } = l
        .begin(req(id, OperationKind::Data, Some("t1")), start)
        .unwrap()
    else {
        panic!()
    };
    let c = l
        .add_child(id, epoch, spec("t1"), None, None, start)
        .unwrap();
    l.claim_send(id, epoch, c, None, start).unwrap();
    // 応答を失った（担当が止まった）。
    assert_eq!(l.settle(id, start).unwrap(), OperationState::Unknown);

    for day in [31, 35, 39] {
        let now = at_ms(T0_MS + day * DAY_MS);
        assert_eq!(l.purge(now), 0);
        assert!(l.operation(id).is_some(), "day {day}: 照会できる");
        assert_eq!(l.list("ANALYST_U", now).len(), 1, "day {day}: 一覧に出る");
        assert!(matches!(
            l.begin(req(id, OperationKind::Data, Some("t1")), now),
            Ok(Begun::Existing(_))
        ));
    }

    // 40日目に、証跡が見えて決着した。
    let day40 = at_ms(T0_MS + 40 * DAY_MS);
    assert_eq!(
        l.resolve_with_evidence(id, c, version("t1", 9), day40)
            .unwrap(),
        OperationState::Committed
    );
    // 決着から7日間は一覧に出て、記録も残る。
    let day46 = at_ms(T0_MS + 46 * DAY_MS + DAY_MS - 1);
    assert_eq!(l.purge(day46), 0);
    assert_eq!(l.list("ANALYST_U", day46).len(), 1);
    let day47 = at_ms(T0_MS + 47 * DAY_MS);
    assert!(l.list("ANALYST_U", day47).is_empty());
    assert_eq!(l.purge(day47), 1);
}

#[test]
fn a_different_request_with_the_same_id_is_rejected() {
    let mut l = Ledger::new(LedgerConfig::default());
    let id = v7(T0_MS, 1);
    commit_one(&mut l, id, "t1", at_ms(T0_MS));
    let mut other = req(id, OperationKind::Data, Some("t1"));
    other.request_hash = request_hash(b"DELETE FROM t");
    assert_eq!(
        l.begin(other, at_ms(T0_MS)).unwrap_err().code,
        ErrorCode::OperationIdConflict
    );
    let mut other = req(id, OperationKind::Data, Some("t1"));
    other.principal = "SOMEONE_ELSE".into();
    assert_eq!(
        l.begin(other, at_ms(T0_MS)).unwrap_err().code,
        ErrorCode::OperationIdConflict
    );
}

#[test]
fn a_claimed_child_is_never_treated_as_unsent() {
    // 「送信した可能性あり」に移した直後・送る前に止まった場合も、送った直後に止まった場合も、
    // 台帳から見えるのは同じ状態（どちらも未送信と断定しない）。
    let mut l = Ledger::new(LedgerConfig::default());
    let now = at_ms(T0_MS);
    let id = v7(T0_MS, 1);
    let Begun::New { epoch } = l
        .begin(req(id, OperationKind::Data, Some("t1")), now)
        .unwrap()
    else {
        panic!()
    };
    l.register_lease(
        id,
        epoch,
        vec!["s3://w/t1/data/op1-".into()],
        now.plus_seconds(600),
        now,
    )
    .unwrap();
    let c = l.add_child(id, epoch, spec("t1"), None, None, now).unwrap();
    l.claim_send(id, epoch, c, Some(1800), now).unwrap();
    // 取り消しは未送信の子要求だけ。
    assert_eq!(
        l.cancel_child(id, epoch, c, now).unwrap_err().code,
        ErrorCode::InvalidState
    );
    // 再送の担当が引き継ぐことはできない（送信した可能性のある子要求がある）が、世代を進めて
    // 古い担当を止めることはできる。引き継いだ後に古い担当は何も送れない。
    let new_epoch = l.take_over(id, now).unwrap();
    assert_eq!(
        l.claim_send(id, epoch, c, None, now).unwrap_err().code,
        ErrorCode::InvalidState
    );
    assert_eq!(
        l.add_child(id, epoch, spec("t1"), None, None, now)
            .unwrap_err()
            .code,
        ErrorCode::InvalidState
    );
    assert_eq!(l.settle(id, now).unwrap(), OperationState::Unknown);
    let op = l.operation(id).unwrap();
    assert_eq!(op.children[0].state, ChildState::Unknown);
    assert!(op.children[0].body.is_some(), "再送できる本文を残す");
    assert_ne!(new_epoch, epoch);

    // 結果不明の間: 再実行しない、借用を解かない、期限を過ぎても回収しない。
    assert!(!l.may_rerun(id));
    assert_eq!(
        l.release_lease(id, now).unwrap_err().code,
        ErrorCode::OperationOutcomeUnknown
    );
    let much_later = now.plus_days(90);
    assert!(!l.may_reclaim(Some("t1"), "s3://w/t1/data/op1-0001.parquet", much_later));
    assert!(!l.may_reclaim(Some("t1"), "s3://w/t1/data/other.parquet", much_later));
    // 対象のテーブルへの競合する変更は止まる。無関係なテーブルは続けられる。
    assert_eq!(
        l.begin(req(v7(T0_MS, 2), OperationKind::Data, Some("t1")), now)
            .unwrap_err()
            .code,
        ErrorCode::OperationOutcomeUnknown
    );
    assert!(matches!(
        l.begin(req(v7(T0_MS, 3), OperationKind::Data, Some("t2")), now),
        Ok(Begun::New { .. })
    ));
    assert!(l.may_reclaim(Some("t3"), "s3://w/t3/data/x.parquet", now));
}

#[test]
fn the_key_expiry_is_fixed_at_the_first_send() {
    let mut l = Ledger::new(LedgerConfig::default());
    let now = at_ms(T0_MS);
    let id = v7(T0_MS, 1);
    let Begun::New { epoch } = l
        .begin(req(id, OperationKind::Data, Some("t1")), now)
        .unwrap()
    else {
        panic!()
    };
    let c = l.add_child(id, epoch, spec("t1"), None, None, now).unwrap();
    l.claim_send(id, epoch, c, Some(1800), now).unwrap();
    let child = l.operation(id).unwrap().child(c).unwrap().clone();
    assert_eq!(child.first_sent_at, Some(now));
    assert_eq!(child.key_expires_at, Some(now.plus_seconds(1800)));
}

/// 送信した可能性ありの子要求を1つ持つ操作（冪等キーの有効期間 1800秒）。
fn in_flight(l: &mut Ledger, id: OperationId, now: Timestamp) -> u32 {
    let Begun::New { epoch } = l
        .begin(req(id, OperationKind::Data, Some("t1")), now)
        .unwrap()
    else {
        panic!()
    };
    let c = l.add_child(id, epoch, spec("t1"), None, None, now).unwrap();
    l.claim_send(id, epoch, c, Some(1800), now).unwrap();
    c
}

#[test]
fn a_child_is_resent_with_its_key_only_inside_the_lifetime_and_only_when_the_catalog_allows_it() {
    let mut l = Ledger::new(LedgerConfig::default());
    let now = at_ms(T0_MS);
    let id = v7(T0_MS, 1);
    let c = in_flight(&mut l, id, now);
    // 設定を書いていないカタログは送り直さない（既定）。
    assert_eq!(l.resend_key(id, c, now), None);
    l.set_catalog_recovery("lakekeeper", CatalogRecovery::lakekeeper_v0_15());
    assert_eq!(l.resend_key(id, c, now).as_deref(), Some("k"));
    // 結果不明になった後も、期限内なら送り直せる。
    assert_eq!(l.settle(id, now).unwrap(), OperationState::Unknown);
    assert_eq!(l.resend_key(id, c, now).as_deref(), Some("k"));
    // 期限（1800秒）の120秒手前で、送り直しをやめる。期限を過ぎても、新しいキーでは送らない。
    let edge = now.plus_seconds(1800 - 120);
    assert_eq!(
        l.resend_key(id, c, Timestamp(edge.0 - 1000)).as_deref(),
        Some("k")
    );
    assert_eq!(l.resend_key(id, c, edge), None);
    assert_eq!(l.resend_key(id, c, now.plus_seconds(1801)), None);
    // Basin Catalog は送り直さない。
    l.set_catalog_recovery("lakekeeper", CatalogRecovery::basin_catalog());
    assert_eq!(l.resend_key(id, c, now), None);
}

#[test]
fn a_child_without_a_key_or_already_settled_is_not_resent() {
    let mut l = Ledger::new(LedgerConfig::default());
    l.set_catalog_recovery("lakekeeper", CatalogRecovery::lakekeeper_v0_15());
    let now = at_ms(T0_MS);
    // キーのない子要求（カタログが有効期間を広告していない）。
    let id = v7(T0_MS, 1);
    let Begun::New { epoch } = l
        .begin(req(id, OperationKind::Data, Some("t1")), now)
        .unwrap()
    else {
        panic!()
    };
    let mut s = spec("t1");
    s.idempotency_key = None;
    let c = l.add_child(id, epoch, s, None, None, now).unwrap();
    l.claim_send(id, epoch, c, Some(1800), now).unwrap();
    assert_eq!(l.resend_key(id, c, now), None);
    // 確定した子要求は送り直さない。
    let id2 = v7(T0_MS, 2);
    let c2 = in_flight(&mut l, id2, now);
    l.record_committed(id2, c2, version("t1", 7), now).unwrap();
    assert_eq!(l.resend_key(id2, c2, now), None);
}

#[test]
fn resend_responses_are_failures_only_when_listed_as_proven() {
    let lk = CatalogRecovery::lakekeeper_v0_15();
    let commit = Endpoint::CommitTable;
    assert_eq!(
        classify_resend(&lk, commit, Some(200), None),
        ResendVerdict::Succeeded
    );
    assert_eq!(
        classify_resend(&lk, commit, Some(204), None),
        ResendVerdict::Succeeded
    );
    // 一覧が空なので、どの失敗も立証できない（処理中、要件の不一致、認可、過負荷、5xx、応答なし）。
    for (status, ty) in [
        (409, Some("RequestInProgress")),
        (409, Some("CatalogCommitConflicts")),
        (409, Some("CommitFailedException")),
        (403, Some("ForbiddenException")),
        (401, None),
        (404, Some("NoSuchTableException")),
        (429, None),
        (500, None),
        (503, None),
    ] {
        assert_eq!(
            classify_resend(&lk, commit, Some(status), ty),
            ResendVerdict::Unknown,
            "{status}"
        );
    }
    assert_eq!(
        classify_resend(&lk, commit, None, None),
        ResendVerdict::Unknown
    );
    // 一覧に書いた応答だけが、状態コードと種類の両方で一致したときに不成立になる。
    let mut proven = CatalogRecovery::lakekeeper_v0_15();
    proven.proven_failures.push(ProvenFailure {
        endpoint: Endpoint::CommitTable,
        status: 422,
        error_type: "IdempotencyKeyFailed".into(),
    });
    assert_eq!(
        classify_resend(&proven, commit, Some(422), Some("IdempotencyKeyFailed")),
        ResendVerdict::Failed
    );
    assert_eq!(
        classify_resend(&proven, commit, Some(422), Some("Other")),
        ResendVerdict::Unknown
    );
    assert_eq!(
        classify_resend(&proven, commit, Some(409), Some("IdempotencyKeyFailed")),
        ResendVerdict::Unknown
    );
}

#[test]
fn a_direct_rejection_after_a_resend_began_is_not_a_failure() {
    let mut l = Ledger::new(LedgerConfig::default());
    let now = at_ms(T0_MS);
    let id = v7(T0_MS, 1);
    let c = in_flight(&mut l, id, now);
    let epoch = l.operation(id).unwrap().epoch;
    l.begin_resend(id, c, now).unwrap();
    // 元の要求が再送との競合で拒まれても、結果不明のまま（回収に渡さない）。
    assert!(!l.record_rejected(id, epoch, c, now).unwrap());
    assert_eq!(l.settle(id, now).unwrap(), OperationState::Unknown);
    assert!(l.reclaim_items().is_empty());
    // 証跡で確定できる。
    assert_eq!(
        l.resolve_with_evidence(id, c, version("t1", 7), now)
            .unwrap(),
        OperationState::Committed
    );
    // 送り直していない子要求への直接の拒否は、これまでどおり不成立。
    let id2 = v7(T0_MS, 2);
    let c2 = in_flight(&mut l, id2, now);
    let epoch2 = l.operation(id2).unwrap().epoch;
    assert!(l.record_rejected(id2, epoch2, c2, now).unwrap());
    assert_eq!(l.settle(id2, now).unwrap(), OperationState::Failed);
    // 決着した操作では、送り直しを始められない。
    assert_eq!(
        l.begin_resend(id2, c2, now).unwrap_err().code,
        ErrorCode::InvalidState
    );
}

#[test]
fn a_proven_resend_failure_fails_the_operation_and_hands_files_to_reclamation() {
    let mut l = Ledger::new(LedgerConfig::default());
    let now = at_ms(T0_MS);
    let id = v7(T0_MS, 1);
    let c = in_flight(&mut l, id, now);
    assert_eq!(l.settle(id, now).unwrap(), OperationState::Unknown);
    assert_eq!(
        l.record_proven_failure(id, c, now).unwrap(),
        OperationState::Failed
    );
    assert_eq!(
        l.operation(id).unwrap().children[0].state,
        ChildState::Failed
    );
    // 決着した後は使えない。
    assert_eq!(
        l.record_proven_failure(id, c, now).unwrap_err().code,
        ErrorCode::InvalidState
    );
}

#[test]
fn a_rejected_request_fails_the_operation_and_hands_files_to_reclamation() {
    let mut l = Ledger::new(LedgerConfig::default());
    let now = at_ms(T0_MS);
    let id = v7(T0_MS, 1);
    let Begun::New { epoch } = l
        .begin(req(id, OperationKind::Data, Some("t1")), now)
        .unwrap()
    else {
        panic!()
    };
    l.register_lease(id, epoch, vec!["s3://w/t1/data/op1-".into()], now, now)
        .unwrap();
    let c = l.add_child(id, epoch, spec("t1"), None, None, now).unwrap();
    l.claim_send(id, epoch, c, None, now).unwrap();
    l.record_rejected(id, epoch, c, now).unwrap();
    assert_eq!(l.settle(id, now).unwrap(), OperationState::Failed);
    let op = l.operation(id).unwrap();
    assert!(op.children[0].body.is_none(), "決着したら本文を消す");
    assert!(l.reclaim_items().iter().any(|r| matches!(
        r,
        ReclaimItem::Prefixes { operation, .. } if *operation == id
    )));
    l.release_lease(id, now).unwrap();
    assert!(l.may_reclaim(Some("t1"), "s3://w/t1/data/op1-0001.parquet", now));
}

fn published(schema_id: i32, cols: &[(i32, &str)]) -> PublishedVersion {
    PublishedVersion {
        schema_id,
        columns: cols
            .iter()
            .map(|(id, n)| PublishedColumn {
                field_id: *id,
                name: (*n).into(),
                logical_type: "NUMBER(38,0)".into(),
            })
            .collect(),
    }
}

#[test]
fn a_physical_schema_change_is_quarantined_until_published() {
    let mut l = Ledger::new(LedgerConfig::default());
    let now = at_ms(T0_MS);
    l.register_published("t1", published(0, &[(1, "A")]));
    let id = v7(T0_MS, 1);
    let mut r = req(id, OperationKind::SchemaChange, Some("t1"));
    r.expected_version = 0;
    let Begun::New { epoch } = l.begin(r, now).unwrap() else {
        panic!()
    };
    let c = l
        .add_child(
            id,
            epoch,
            spec("t1"),
            None,
            Some(published(1, &[(1, "A"), (2, "B")])),
            now,
        )
        .unwrap();
    l.claim_send(id, epoch, c, None, now).unwrap();
    // 送信した可能性のある時点から、そのテーブルへの書き込みを止める。
    assert_eq!(
        l.check_writable("t1").unwrap_err().code,
        ErrorCode::OperationOutcomeUnknown
    );
    l.record_committed(
        id,
        c,
        CommittedVersion {
            table_uuid: "t1".into(),
            snapshot_id: None,
            schema_id: 1,
        },
        now,
    )
    .unwrap();
    assert_eq!(l.settle(id, now).unwrap(), OperationState::PublishPending);
    // 再認可に失敗した: 物理変更済み・未公開。読み手は公開済みの組を使い続ける。
    assert_eq!(
        l.abandon_publish(id, now).unwrap(),
        OperationState::PhysicallyChangedUnpublished
    );
    assert_eq!(l.published("t1").unwrap().schema_id, 0);
    assert_eq!(
        l.check_writable("t1").unwrap_err().code,
        ErrorCode::OperationOutcomeUnknown
    );
    // 決着は公開。公開済みの組が新しい版に進み、隔離が解ける。
    l.publish(id, now).unwrap();
    assert_eq!(l.published("t1").unwrap().schema_id, 1);
    assert_eq!(l.published("t1").unwrap().columns.len(), 2);
    assert_eq!(l.operation(id).unwrap().state, OperationState::Committed);
    l.check_writable("t1").unwrap();
}

#[test]
fn publication_checks_the_expected_version() {
    let mut l = Ledger::new(LedgerConfig::default());
    let now = at_ms(T0_MS);
    l.register_published("t1", published(0, &[(1, "A")]));
    let id = v7(T0_MS, 1);
    let Begun::New { epoch } = l
        .begin(req(id, OperationKind::SchemaChange, Some("t1")), now)
        .unwrap()
    else {
        panic!()
    };
    let c = l
        .add_child(id, epoch, spec("t1"), None, Some(published(1, &[])), now)
        .unwrap();
    l.claim_send(id, epoch, c, None, now).unwrap();
    l.record_committed(id, c, version("t1", 1), now).unwrap();
    l.settle(id, now).unwrap();
    // 間に別の操作が公開済みの版を進めた。
    l.register_published("t1", published(5, &[(1, "A")]));
    assert_eq!(
        l.publish(id, now).unwrap_err().code,
        ErrorCode::CatalogVersionChanged
    );
}

#[test]
fn a_partial_clone_ends_unpublished_and_reclaims_what_was_created() {
    // データベースのCLONE: A は作成に成功、B は終端の失敗、C は未送信（取り消し）。
    let mut l = Ledger::new(LedgerConfig::default());
    let now = at_ms(T0_MS);
    let id = v7(T0_MS, 1);
    let Begun::New { epoch } = l
        .begin(req(id, OperationKind::CreateTable, None), now)
        .unwrap()
    else {
        panic!()
    };
    let mut children = Vec::new();
    for name in ["t_a", "t_b", "t_c"] {
        let s = ChildSpec {
            target: ChildTarget::NewTable {
                object: shirokuma_core::id::ObjectId(1),
                namespace: "d_1".into(),
                physical_name: name.into(),
            },
            catalog: "lakekeeper".into(),
            body: "{}".into(),
            idempotency_key: None,
        };
        children.push(l.add_child(id, epoch, s, None, None, now).unwrap());
    }
    l.claim_send(id, epoch, children[0], None, now).unwrap();
    l.record_committed(id, children[0], version("uuid-a", 1), now)
        .unwrap();
    l.claim_send(id, epoch, children[1], None, now).unwrap();
    l.record_rejected(id, epoch, children[1], now).unwrap();
    l.cancel_child(id, epoch, children[2], now).unwrap();
    assert_eq!(l.settle(id, now).unwrap(), OperationState::EndedUnpublished);
    assert!(l.reclaim_items().iter().any(|r| matches!(
        r,
        ReclaimItem::Table { physical_name, table_uuid, .. }
            if physical_name == "t_a" && table_uuid.as_deref() == Some("uuid-a")
    )));
    assert!(!l.reclaim_items().iter().any(|r| matches!(
        r,
        ReclaimItem::Table { physical_name, .. } if physical_name != "t_a"
    )));
}

fn analyst_can_create_tables(g: &mut Governed) {
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    g.fx.grant(
        &owner,
        &[Privilege::Usage],
        ObjectKind::Database,
        "SALES",
        "ANALYST",
    )
    .unwrap();
    g.fx.grant(
        &owner,
        &[Privilege::Usage, Privilege::CreateTable],
        ObjectKind::Schema,
        "SALES.CORE",
        "ANALYST",
    )
    .unwrap();
}

fn prepare_table(g: &mut Governed, l: &mut Ledger, op: OperationId, now: Timestamp) -> u32 {
    prepare_table_mode(g, l, op, now, CreateMode::Create)
}

fn prepare_table_mode(
    g: &mut Governed,
    l: &mut Ledger,
    op: OperationId,
    now: Timestamp,
    mode: CreateMode,
) -> u32 {
    let analyst = g.fx.p("ANALYST_U", "ANALYST");
    let id = g.fx.id();
    g.fx.cat
        .prepare_create(
            &analyst,
            ctx(),
            op,
            id,
            NewObject::new(
                ObjectKind::Table,
                name("SALES.CORE.NEW_T"),
                Detail::Table {
                    keys: Vec::new(),
                    columns: cols(&["A"]),
                },
            )
            .mode(mode),
            now,
        )
        .unwrap();
    let Begun::New { epoch } = l
        .begin(req(op, OperationKind::CreateTable, None), now)
        .unwrap()
    else {
        panic!()
    };
    let c = l
        .add_child(
            op,
            epoch,
            ChildSpec {
                target: ChildTarget::NewTable {
                    object: id,
                    namespace: "d_1".into(),
                    physical_name: "t_new".into(),
                },
                catalog: "lakekeeper".into(),
                body: "{}".into(),
                idempotency_key: None,
            },
            None,
            Some(published(0, &[(1, "A")])),
            now,
        )
        .unwrap();
    l.claim_send(op, epoch, c, None, now).unwrap();
    l.record_committed(op, c, version("uuid-new", 0), now)
        .unwrap();
    assert_eq!(l.settle(op, now).unwrap(), OperationState::PublishPending);
    c
}

#[test]
fn create_table_revoked_before_publication_ends_unpublished() {
    let mut g = governed();
    analyst_can_create_tables(&mut g);
    let mut l = Ledger::new(LedgerConfig::default());
    let now = at_ms(T0_MS);
    let op = v7(T0_MS, 1);
    prepare_table(&mut g, &mut l, op, now);

    // 子要求が成功した直後に、作成先の権限を取り消す。
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    g.fx.cat
        .revoke(
            &owner,
            ctx(),
            &privs(&[Privilege::CreateTable]),
            &on(ObjectKind::Schema, "SALES.CORE"),
            &n("ANALYST"),
            false,
            false,
        )
        .unwrap();
    let out = shirokuma_core::operation::publish_create(&mut g.fx.cat, &mut l, op, now).unwrap();
    assert!(matches!(out, CreatePublication::Abandoned(_)));
    assert_eq!(
        l.operation(op).unwrap().state,
        OperationState::EndedUnpublished
    );
    assert!(
        g.fx.cat
            .lookup(ObjectKind::Table, Some(g.core), &n("NEW_T"))
            .is_none(),
        "公開しない"
    );
    assert!(l.reclaim_items().iter().any(|r| matches!(
        r,
        ReclaimItem::Table { table_uuid, .. } if table_uuid.as_deref() == Some("uuid-new")
    )));
    assert!(l.published("uuid-new").is_none());
}

#[test]
fn create_table_whose_publication_response_was_lost_is_committed_by_the_record() {
    let mut g = governed();
    analyst_can_create_tables(&mut g);
    let mut l = Ledger::new(LedgerConfig::default());
    let now = at_ms(T0_MS);
    let op = v7(T0_MS, 1);
    prepare_table(&mut g, &mut l, op, now);
    // 公開のトランザクションは成功したが、応答が担当に届かなかった。
    let _lost = shirokuma_core::operation::publish_create(&mut g.fx.cat, &mut l, op, now).unwrap();
    // 再起動した担当は、公開の記録（台帳の操作の状態）と照合して確定と判定する。
    let op_record = l.operation(op).unwrap();
    assert_eq!(op_record.state, OperationState::Committed);
    assert!(
        g.fx.cat
            .lookup(ObjectKind::Table, Some(g.core), &n("NEW_T"))
            .is_some()
    );
    assert!(
        l.reclaim_items().is_empty(),
        "公開済みのテーブルを回収しない"
    );
    assert_eq!(l.published("uuid-new").unwrap().columns.len(), 1);
    // 同じ公開をもう一度試みても、二重には公開しない。
    assert!(shirokuma_core::operation::publish_create(&mut g.fx.cat, &mut l, op, now).is_err());
}

#[test]
fn terminal_record_is_small() {
    let mut l = Ledger::new(LedgerConfig::default());
    let id = v7(T0_MS, 1);
    commit_one(
        &mut l,
        id,
        "0193a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b",
        at_ms(T0_MS),
    );
    let op = l.operation(id).unwrap();
    let bytes = encode_terminal_record(op);
    // 1子要求のDMLの終端の記録の大きさ（docs/measurements/05a-cow-dml.md の見積もりに使う）。
    println!("terminal record bytes (1 child): {}", bytes.len());
    assert!(bytes.len() <= 128, "{}", bytes.len());
}

#[test]
fn create_if_not_exists_that_finds_an_existing_name_reclaims_its_table() {
    let mut g = governed();
    analyst_can_create_tables(&mut g);
    let mut l = Ledger::new(LedgerConfig::default());
    let now = at_ms(T0_MS);
    let op = v7(T0_MS, 1);
    prepare_table_mode(&mut g, &mut l, op, now, CreateMode::IfNotExists);
    // 準備の後に、別の文が同じ名前を作った。
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    let winner = g.fx.table(&owner, "SALES.CORE.NEW_T", &["A"]);
    // 見える同名のもの（見えなければ名前の衝突のエラーになる。仕様書 §4.3の15）。
    g.fx.grant(
        &owner,
        &[Privilege::Select],
        ObjectKind::Table,
        "SALES.CORE.NEW_T",
        "ANALYST",
    )
    .unwrap();
    let out = shirokuma_core::operation::publish_create(&mut g.fx.cat, &mut l, op, now).unwrap();
    assert_eq!(out, CreatePublication::Existing(winner));
    assert_eq!(
        l.operation(op).unwrap().state,
        OperationState::EndedUnpublished
    );
    assert!(
        l.published("uuid-new").is_none(),
        "使わない物理的なテーブルを公開済みにしない"
    );
    assert!(l.reclaim_items().iter().any(|r| matches!(
        r,
        ReclaimItem::Table { table_uuid, .. } if table_uuid.as_deref() == Some("uuid-new")
    )));
}

#[test]
fn the_same_id_for_another_table_is_a_conflict() {
    let mut l = Ledger::new(LedgerConfig::default());
    let id = v7(T0_MS, 1);
    commit_one(&mut l, id, "t1", at_ms(T0_MS));
    assert_eq!(
        l.begin(req(id, OperationKind::Data, Some("t2")), at_ms(T0_MS))
            .unwrap_err()
            .code,
        ErrorCode::OperationIdConflict
    );
}

#[test]
fn the_original_sender_can_reject_a_child_marked_unknown_by_a_concurrent_retry() {
    let mut l = Ledger::new(LedgerConfig::default());
    let now = at_ms(T0_MS);
    let id = v7(T0_MS, 1);
    let Begun::New { epoch } = l
        .begin(req(id, OperationKind::Data, Some("t1")), now)
        .unwrap()
    else {
        panic!()
    };
    let c = l.add_child(id, epoch, spec("t1"), None, None, now).unwrap();
    l.claim_send(id, epoch, c, None, now).unwrap();
    // 同じIDの再送が、証跡を見つけられずに結果不明にした。
    l.mark_unknown(id, c, now).unwrap();
    assert_eq!(l.settle(id, now).unwrap(), OperationState::Unknown);
    // その後に、元の担当が拒否の応答を受けた。
    l.record_rejected(id, epoch, c, now).unwrap();
    assert_eq!(l.settle(id, now).unwrap(), OperationState::Failed);
    l.check_writable("t1").unwrap();
}

#[test]
fn a_record_whose_evidence_is_not_cleaned_is_kept_until_cleanup() {
    let mut l = Ledger::new(LedgerConfig::default());
    let now = at_ms(T0_MS);
    l.register_published("t1", published(0, &[(1, "A")]));
    let id = v7(T0_MS, 1);
    let Begun::New { epoch } = l
        .begin(req(id, OperationKind::SchemaChange, Some("t1")), now)
        .unwrap()
    else {
        panic!()
    };
    let c = l
        .add_child(id, epoch, spec("t1"), None, Some(published(1, &[])), now)
        .unwrap();
    l.claim_send(id, epoch, c, None, now).unwrap();
    l.record_committed(id, c, version("t1", 1), now).unwrap();
    l.settle(id, now).unwrap();
    l.publish(id, now).unwrap();
    // 掃除がずっと失敗している間は、保持の期間を過ぎても記録を消さない。
    let later = at_ms(T0_MS + 60 * DAY_MS);
    assert_eq!(l.purge(later), 0);
    assert!(l.evidence_removable(id));
    // 掃除を終えたら、消してよい。
    l.mark_evidence_cleaned(&[id]);
    assert_eq!(l.purge(later), 1);
}

#[test]
fn a_late_success_after_reconciliation_is_idempotent() {
    let mut l = Ledger::new(LedgerConfig::default());
    let now = at_ms(T0_MS);
    let id = v7(T0_MS, 1);
    let Begun::New { epoch } = l
        .begin(req(id, OperationKind::Data, Some("t1")), now)
        .unwrap()
    else {
        panic!()
    };
    let c = l.add_child(id, epoch, spec("t1"), None, None, now).unwrap();
    l.claim_send(id, epoch, c, None, now).unwrap();
    // 同じIDの再送が証跡を見つけて確定にした。
    l.record_committed(id, c, version("t1", 5), now).unwrap();
    assert_eq!(l.settle(id, now).unwrap(), OperationState::Committed);
    // その後に、元の担当の成功の応答が届いた（同じ版）。
    l.record_committed(id, c, version("t1", 5), now).unwrap();
    assert_eq!(l.settle(id, now).unwrap(), OperationState::Committed);
    // 違う版は受け付けない。
    assert_eq!(
        l.record_committed(id, c, version("t1", 6), now)
            .unwrap_err()
            .code,
        ErrorCode::InvalidState
    );
}

/// 2つのテーブルを作る操作（CLONE）を、両方確定させて公開待ちにする。
fn two_table_create(l: &mut Ledger, id: OperationId, now: Timestamp) -> u32 {
    let Begun::New { epoch } = l
        .begin(req(id, OperationKind::CreateTable, None), now)
        .unwrap()
    else {
        panic!("new")
    };
    for (i, t) in ["a", "b"].iter().enumerate() {
        let spec = ChildSpec {
            target: ChildTarget::NewTable {
                object: shirokuma_core::id::ObjectId(i as u128 + 1),
                namespace: "ns".into(),
                physical_name: (*t).into(),
            },
            catalog: "lakekeeper".into(),
            body: "{}".into(),
            idempotency_key: None,
        };
        l.add_child(id, epoch, spec, None, None, now).unwrap();
    }
    epoch
}

#[test]
fn every_committed_table_of_an_unsettled_operation_is_protected_from_reclaim() {
    let mut l = Ledger::new(LedgerConfig::default());
    let now = at_ms(T0_MS);
    let id = v7(T0_MS, 1);
    let epoch = two_table_create(&mut l, id, now);
    for (c, uuid) in [(0, "uuid-a"), (1, "uuid-b")] {
        l.claim_send(id, epoch, c, None, now).unwrap();
        l.record_committed(id, c, version(uuid, 1), now).unwrap();
    }
    // まだ決着していない（公開の前）間は、2つ目のテーブルも回収しない。
    assert!(!l.may_reclaim(Some("uuid-a"), "s3://w/a/data/f", now));
    assert!(!l.may_reclaim(Some("uuid-b"), "s3://w/b/data/f", now));
    assert!(l.may_reclaim(Some("uuid-other"), "s3://w/x/data/f", now));
}

#[test]
fn evidence_cleanup_finishes_only_after_every_created_table_is_cleaned() {
    let mut l = Ledger::new(LedgerConfig::default());
    let now = at_ms(T0_MS);
    let id = v7(T0_MS, 1);
    let epoch = two_table_create(&mut l, id, now);
    for (c, uuid) in [(0, "uuid-a"), (1, "uuid-b")] {
        l.claim_send(id, epoch, c, None, now).unwrap();
        l.record_committed(id, c, version(uuid, 1), now).unwrap();
    }
    assert_eq!(l.settle(id, now).unwrap(), OperationState::PublishPending);
    l.publish(id, now).unwrap();
    assert!(l.operation(id).unwrap().needs_evidence_cleanup());
    l.mark_table_evidence_cleaned(id, "uuid-a");
    assert!(
        l.operation(id).unwrap().needs_evidence_cleanup(),
        "the second table still carries the evidence"
    );
    l.mark_table_evidence_cleaned(id, "uuid-b");
    assert!(!l.operation(id).unwrap().needs_evidence_cleanup());
}

#[test]
fn an_operation_without_children_can_wait_for_publication() {
    let mut l = Ledger::new(LedgerConfig::default());
    let now = at_ms(T0_MS);
    let id = v7(T0_MS, 1);
    let Begun::New { epoch } = l
        .begin(req(id, OperationKind::CreateTable, None), now)
        .unwrap()
    else {
        panic!("new")
    };
    assert_eq!(
        l.ready_without_children(id, epoch, now).unwrap(),
        OperationState::PublishPending
    );
    l.publish(id, now).unwrap();
    assert_eq!(l.operation(id).unwrap().state, OperationState::Committed);
    // テーブルを作らないので、証跡の掃除を待たない。
    assert!(!l.operation(id).unwrap().needs_evidence_cleanup());
    // 子要求を持つ操作には使えない。
    let id2 = v7(T0_MS, 2);
    let epoch2 = two_table_create(&mut l, id2, now);
    assert!(l.ready_without_children(id2, epoch2, now).is_err());
}

#[test]
fn same_key_replay_requires_a_measured_product_and_version() {
    for (kind, version, expected) in [
        (Some("lakekeeper"), Some("0.15.1"), true),
        (Some("lakekeeper"), Some("v0.15.1"), true),
        (Some("lakekeeper"), Some("0.15.2"), false),
        (Some("lakekeeper"), None, false),
        (Some("basin"), Some("0.15.1"), false),
        (None, Some("0.15.1"), false),
    ] {
        assert_eq!(
            CatalogRecovery::for_catalog(kind, version).resend_with_key,
            expected
        );
    }
}

#[test]
fn staged_control_matches_full_ledger_and_preserves_duplicate_window() {
    let mut staged = Ledger::default();
    let mut full = Ledger::default();
    for i in [1, 2, 3, 2, 4, 1] {
        let now = at_ms(T0_MS);
        let id = v7(T0_MS, i);
        let mut scratch = staged.control_stage(id);
        let mut copy = full.clone();
        let begin = |l: &mut Ledger| l.begin(req(id, OperationKind::Control, None), now).unwrap();
        match (begin(&mut scratch), begin(&mut copy)) {
            (Begun::New { epoch }, Begun::New { epoch: other }) => {
                assert_eq!(epoch, other);
                for l in [&mut scratch, &mut copy] {
                    l.finish_without_changes(id, epoch, Some("ok".into()), now)
                        .unwrap();
                }
                staged.publish_control(scratch).unwrap();
                staged.purge(now);
                copy.purge(now);
                full = copy;
            }
            (Begun::Existing(a), Begun::Existing(b)) => assert_eq!(a, b),
            _ => panic!("different admission"),
        }
        assert_eq!(staged, full);
    }
    assert_eq!(staged.purge(at_ms(T0_MS + 40 * DAY_MS)), 4);
}

/// Synthetic catalog outcomes, not a benchmark of the Node SQLite log.
#[test]
#[ignore = "long local DML replay matrix"]
fn dml_history_preserves_every_retry_decision() {
    use std::time::Instant;
    fn apply(ledger: &mut Ledger, seq: u64, outcome: u8) {
        let now = at_ms(T0_MS + seq as i64);
        let id = v7(T0_MS, seq);
        let table = format!("t{seq}");
        let Begun::New { epoch } = ledger
            .begin(req(id, OperationKind::Data, Some(&table)), now)
            .unwrap()
        else {
            panic!("duplicate")
        };
        let c = ledger
            .add_child(id, epoch, spec(&table), None, None, now)
            .unwrap();
        ledger.claim_send(id, epoch, c, Some(1800), now).unwrap();
        match outcome {
            0 => {
                ledger
                    .record_committed(id, c, version(&table, seq as i64), now)
                    .unwrap();
            }
            1 => assert!(ledger.record_rejected(id, epoch, c, now).unwrap()),
            2 => ledger.mark_unknown(id, c, now).unwrap(),
            _ => panic!("bad outcome"),
        }
        ledger.settle(id, now).unwrap();
    }
    for n in [1000_u64, 5000, 20000] {
        let mut live = Ledger::default();
        let mut log = Vec::new();
        for seq in 1..=n {
            let outcome = (seq % 3) as u8;
            apply(&mut live, seq, outcome);
            log.extend(seq.to_le_bytes());
            log.push(outcome);
        }
        let mut restored = Ledger::default();
        let start = Instant::now();
        let (records, remainder) = log.as_chunks::<9>();
        assert!(remainder.is_empty());
        for record in records {
            apply(
                &mut restored,
                u64::from_le_bytes(record[..8].try_into().unwrap()),
                record[8],
            );
        }
        let elapsed = start.elapsed();
        assert_eq!(restored.operations().count(), n as usize);
        assert!(live == restored);
        let now = at_ms(T0_MS + n as i64);
        for seq in 1..=n {
            let id = v7(T0_MS, seq);
            let table = format!("t{seq}");
            let request = req(id, OperationKind::Data, Some(&table));
            let expected = [
                OperationState::Committed,
                OperationState::Failed,
                OperationState::Unknown,
            ][(seq % 3) as usize];
            for ledger in [&mut live, &mut restored] {
                let Begun::Existing(op) = ledger.begin(request.clone(), now).unwrap() else {
                    panic!("re-admitted {seq}")
                };
                assert_eq!(op.state, expected);
                assert!(!ledger.may_rerun(id));
                let mut changed = request.clone();
                changed.request_hash ^= 1;
                assert_eq!(
                    ledger.begin(changed, now).unwrap_err().code,
                    ErrorCode::OperationIdConflict
                );
            }
        }
        assert!(live == restored);
        eprintln!("DML records={n} replay={elapsed:?} retries={n} conflicts={n}");
    }
}
