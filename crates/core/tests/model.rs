//! 仕様書のオブジェクト・権限・エラー・識別子・ウェアハウスの状態がコアの型に対応すること。
mod common;

use common::*;
use shirokuma_core::catalog::Detail;
use shirokuma_core::error::{Error, ErrorCode};
use shirokuma_core::id::Timestamp;
use shirokuma_core::ident::{Ident, ObjectName};
use shirokuma_core::kind::{ObjectKind, Scope, StageLevel};
use shirokuma_core::param::Param;
use shirokuma_core::privilege::{Privilege as P, account_privileges, object_privileges};
use shirokuma_core::warehouse::{
    Warehouse, WarehouseEvent as E, WarehouseOptions, WarehouseSize, WarehouseState as S,
};
use std::collections::BTreeSet;

// ---- 仕様書 §3.1・§4.2 ----

#[test]
fn every_object_kind_in_the_spec_exists_with_its_scope() {
    let expected = [
        ("USER", Scope::Account),
        ("ROLE", Scope::Account),
        ("WAREHOUSE", Scope::Account),
        ("RESOURCE MONITOR", Scope::Account),
        ("DATABASE", Scope::Account),
        ("SCHEMA", Scope::Database),
        ("TABLE", Scope::Schema),
        ("VIEW", Scope::Schema),
        ("STAGE", Scope::Schema),
        ("FILE FORMAT", Scope::Schema),
        ("SEQUENCE", Scope::Schema),
        ("FUNCTION", Scope::Schema),
        ("MASKING POLICY", Scope::Schema),
        ("ROW ACCESS POLICY", Scope::Schema),
        ("TAG", Scope::Schema),
        ("STREAM", Scope::Schema),
        ("TASK", Scope::Schema),
        ("INTEGRATION", Scope::Account),
        ("PIPE", Scope::Schema),
        ("AI MODEL", Scope::Account),
        ("ML MODEL", Scope::Schema),
    ];
    assert_eq!(ObjectKind::ALL.len(), expected.len());
    for (kind, (keyword, scope)) in ObjectKind::ALL.iter().zip(expected) {
        assert_eq!(kind.keyword(), keyword);
        assert_eq!(kind.scope(), scope, "{keyword}");
    }
    assert_eq!(ObjectKind::Tag.introduced_in(), StageLevel::Stage2);
    assert_eq!(ObjectKind::Table.introduced_in(), StageLevel::Stage0);
}

fn set(list: &[P]) -> BTreeSet<P> {
    list.iter().copied().collect()
}

#[test]
fn privileges_match_spec_section_4_2() {
    assert_eq!(
        set(account_privileges()),
        set(&[
            P::CreateUser,
            P::CreateRole,
            P::CreateWarehouse,
            P::CreateDatabase,
            P::ManageGrants,
            P::ApplyMaskingPolicy,
            P::ApplyRowAccessPolicy,
            P::ApplyTag,
            P::ExecuteTask,
            P::MonitorExecution,
            P::MonitorUsage,
            P::CreateAiModel
        ])
    );
    let table: &[(ObjectKind, bool, &[P])] = &[
        (ObjectKind::User, false, &[P::Ownership, P::Monitor]),
        (ObjectKind::Role, false, &[P::Ownership, P::Usage]),
        (
            ObjectKind::Warehouse,
            false,
            &[P::Ownership, P::Usage, P::Operate, P::Modify, P::Monitor],
        ),
        (
            ObjectKind::Database,
            false,
            &[
                P::Ownership,
                P::Usage,
                P::CreateSchema,
                P::Modify,
                P::Monitor,
            ],
        ),
        (
            ObjectKind::Schema,
            false,
            &[
                P::Ownership,
                P::Usage,
                P::Modify,
                P::Monitor,
                P::CreateTable,
                P::CreateView,
                P::CreateStage,
                P::CreateFileFormat,
                P::CreateSequence,
                P::CreateFunction,
                P::CreateMaskingPolicy,
                P::CreateRowAccessPolicy,
                P::CreateTag,
                P::CreateStream,
                P::CreateTask,
                P::CreatePipe,
                P::CreateMlModel,
            ],
        ),
        (
            ObjectKind::Table,
            false,
            &[
                P::Ownership,
                P::Select,
                P::Insert,
                P::Update,
                P::Delete,
                P::Truncate,
                P::References,
            ],
        ),
        (
            ObjectKind::View,
            false,
            &[P::Ownership, P::Select, P::References],
        ),
        (ObjectKind::Stage, false, &[P::Ownership, P::Read, P::Write]),
        (ObjectKind::Stage, true, &[P::Ownership, P::Usage]),
        (ObjectKind::FileFormat, false, &[P::Ownership, P::Usage]),
        (ObjectKind::Sequence, false, &[P::Ownership, P::Usage]),
        (ObjectKind::Function, false, &[P::Ownership, P::Usage]),
        (ObjectKind::MaskingPolicy, false, &[P::Ownership, P::Apply]),
        (
            ObjectKind::RowAccessPolicy,
            false,
            &[P::Ownership, P::Apply],
        ),
        (ObjectKind::Tag, false, &[P::Ownership, P::Apply]),
        (ObjectKind::Stream, false, &[P::Ownership, P::Select]),
        (
            ObjectKind::Task,
            false,
            &[P::Ownership, P::Operate, P::Monitor],
        ),
        (
            ObjectKind::Pipe,
            false,
            &[P::Ownership, P::Operate, P::Monitor],
        ),
        (
            ObjectKind::StorageIntegration,
            false,
            &[P::Ownership, P::Usage],
        ),
        (
            ObjectKind::ResourceMonitor,
            false,
            &[P::Ownership, P::Monitor, P::Modify],
        ),
        (ObjectKind::AiModel, false, &[P::Ownership, P::Usage]),
        (ObjectKind::MlModel, false, &[P::Ownership, P::Usage]),
    ];
    for (kind, external, expected) in table {
        assert_eq!(
            set(object_privileges(*kind, *external)),
            set(expected),
            "{kind:?}"
        );
    }
    // すべての権限が、どこかの対象で使われている。
    let used: BTreeSet<P> = ObjectKind::ALL
        .iter()
        .flat_map(|k| {
            object_privileges(*k, false)
                .iter()
                .chain(object_privileges(*k, true))
        })
        .chain(account_privileges())
        .copied()
        .collect();
    assert_eq!(used, set(P::ALL));
    // 作成の権限は種類と対応する。
    for kind in ObjectKind::ALL {
        if let Some(p) = kind.create_privilege() {
            assert_eq!(p.name(), format!("CREATE {}", kind.keyword()));
        }
    }
}

#[test]
fn privilege_names_round_trip() {
    for p in P::ALL {
        assert_eq!(P::from_name(p.name()), Some(*p));
        assert_eq!(
            P::from_name(&p.name().to_lowercase().replace(' ', "   ")),
            Some(*p)
        );
    }
    assert_eq!(P::from_name("CREATE"), None);
    assert_eq!(P::from_name("SELECT EXTRA"), None);
}

#[test]
fn parameters_match_spec_section_5_3() {
    let names: Vec<&str> = Param::ALL.iter().map(|p| p.name()).collect();
    assert_eq!(
        names,
        [
            "TIMEZONE",
            "WEEK_START",
            "WEEK_OF_YEAR_POLICY",
            "STATEMENT_TIMEOUT_IN_SECONDS",
            "STATEMENT_QUEUED_TIMEOUT_IN_SECONDS",
            "QUERY_TAG",
            "QUOTED_IDENTIFIERS_IGNORE_CASE",
            "DATE_INPUT_FORMAT",
            "DATE_OUTPUT_FORMAT",
            "TIMESTAMP_INPUT_FORMAT",
            "TIMESTAMP_OUTPUT_FORMAT",
            "BINARY_INPUT_FORMAT",
            "BINARY_OUTPUT_FORMAT",
            "ROWS_PER_RESULTSET",
            "AI_ENABLED",
            "AI_DATA_SCOPE",
            "AI_ROW_ERROR_MODE",
            "USE_CACHED_RESULT",
            "DATA_RETENTION_TIME_IN_DAYS",
            "MAX_DATA_EXTENSION_TIME_IN_DAYS",
        ]
    );
    for p in Param::ALL {
        assert_eq!(Param::from_name(&p.name().to_lowercase()), Some(*p));
    }
}

// ---- 仕様書 §10.3 ----

#[test]
fn error_codes_are_unique_and_have_sqlstates() {
    let names: BTreeSet<&str> = ErrorCode::ALL.iter().map(|c| c.as_str()).collect();
    assert_eq!(names.len(), ErrorCode::ALL.len());
    for c in ErrorCode::ALL {
        assert_eq!(c.sqlstate().len(), 5, "{c}");
        assert!(
            c.as_str()
                .chars()
                .all(|ch| ch.is_ascii_uppercase() || ch == '_')
        );
    }
    for listed in [
        "SYNTAX_ERROR",
        "OBJECT_NOT_FOUND",
        "OBJECT_ALREADY_EXISTS",
        "INSUFFICIENT_PRIVILEGES",
        "NO_CURRENT_DATABASE",
        "NO_CURRENT_SCHEMA",
        "NO_CURRENT_WAREHOUSE",
        "WAREHOUSE_SUSPENDED",
        "WAREHOUSE_SIZE_NOT_AVAILABLE",
        "STATEMENT_TIMEOUT",
        "QUEUE_TIMEOUT",
        "QUERY_CANCELLED",
        "TIME_TRAVEL_DATA_NOT_AVAILABLE",
        "NUMERIC_VALUE_OUT_OF_RANGE",
        "POLICY_VIOLATION",
        "COMMIT_CONFLICT",
        "OPERATION_ID_CONFLICT",
        "OPERATION_OUTCOME_UNKNOWN",
        "OPERATION_ID_EXPIRED",
        "OPERATION_ID_CLOCK_SKEW",
        "FEATURE_NOT_SUPPORTED",
        "CATALOG_VERSION_CHANGED",
        "AI_UNAVAILABLE",
        "AI_DATA_SCOPE_VIOLATION",
        "AI_RESPONSE_INVALID",
        "VECTOR_DIMENSION_MISMATCH",
    ] {
        assert!(names.contains(listed), "{listed}");
    }
    assert!(ErrorCode::CatalogVersionChanged.retryable());
    assert!(!ErrorCode::ObjectNotFound.retryable());
    assert_eq!(ErrorCode::ObjectNotFound.sqlstate(), "42S02");
    assert_eq!(
        Error::not_found("DB.SCHEMA.T").message,
        "Object 'DB.SCHEMA.T' does not exist or not authorized."
    );
    assert_eq!(ErrorCode::AiUnavailable.sqlstate(), "08006");
    assert_eq!(ErrorCode::AiDataScopeViolation.sqlstate(), "42501");
    assert_eq!(ErrorCode::AiResponseInvalid.sqlstate(), "22000");
    assert_eq!(ErrorCode::VectorDimensionMismatch.sqlstate(), "22023");
}

// ---- 仕様書 §3.4 ----

#[test]
fn identifiers_normalize_like_snowflake() {
    assert_eq!(Ident::parse("orders", false).unwrap().as_str(), "ORDERS");
    assert_eq!(
        Ident::parse("\"orders\"", false).unwrap().as_str(),
        "orders"
    );
    assert_eq!(Ident::parse("\"orders\"", true).unwrap().as_str(), "ORDERS");
    assert_eq!(Ident::parse("\"a\"\"b\"", false).unwrap().as_str(), "a\"b");
    assert_eq!(Ident::parse("_x$1", false).unwrap().as_str(), "_X$1");
    for bad in ["", "1abc", "a-b", "\"\"", "\"open", "\"a\"b\""] {
        assert_eq!(
            Ident::parse(bad, false).unwrap_err().code,
            ErrorCode::SyntaxError,
            "{bad:?}"
        );
    }
    for raw in ["ORDERS", "\"orders\"", "\"a b\"", "\"a\"\"b\"", "\"1X\""] {
        let i = Ident::parse(raw, false).unwrap();
        assert_eq!(i.to_sql(), raw);
        assert_eq!(Ident::parse(&i.to_sql(), false).unwrap(), i);
    }
    let n = ObjectName::parse("db.\"My.Schema\".t", false).unwrap();
    assert_eq!(n.parts().len(), 3);
    assert_eq!(n.parts()[1].as_str(), "My.Schema");
    assert_eq!(n.to_sql(), "DB.\"My.Schema\".T");
    assert_eq!(
        ObjectName::parse("a.b.c.d", false).unwrap_err().code,
        ErrorCode::SyntaxError
    );
}

// ---- 仕様書 §6 ----

#[test]
fn warehouse_options_are_validated() {
    let w = Warehouse::new(&WarehouseOptions::default()).unwrap();
    assert_eq!(
        (
            w.size,
            w.state,
            w.auto_suspend,
            w.auto_resume,
            w.max_concurrency_level
        ),
        (WarehouseSize::XSmall, S::Resuming, Some(60), true, 8)
    );
    let large = WarehouseOptions {
        size: Some(WarehouseSize::Large),
        ..Default::default()
    };
    assert_eq!(
        Warehouse::new(&large).unwrap_err().code,
        ErrorCode::WarehouseSizeNotAvailable
    );
    let short = WarehouseOptions {
        auto_suspend: Some(Some(30)),
        ..Default::default()
    };
    assert_eq!(
        Warehouse::new(&short).unwrap_err().code,
        ErrorCode::InvalidParameterValue
    );
    let never = WarehouseOptions {
        auto_suspend: Some(Some(0)),
        initially_suspended: Some(true),
        ..Default::default()
    };
    let w = Warehouse::new(&never).unwrap();
    assert_eq!((w.auto_suspend, w.state), (None, S::Suspended));
    assert_eq!(
        WarehouseSize::from_name("x-small"),
        Some(WarehouseSize::XSmall)
    );
    assert_eq!(
        WarehouseSize::from_name("2X-LARGE"),
        Some(WarehouseSize::X2Large)
    );
    assert_eq!(WarehouseSize::from_name("HUGE"), None);
}

#[test]
fn warehouse_state_machine_follows_spec_section_6_3() {
    let mut w = Warehouse::new(&WarehouseOptions {
        initially_suspended: Some(true),
        ..Default::default()
    })
    .unwrap();
    assert!(w.apply(E::QueryArrived).unwrap());
    assert_eq!(w.state, S::Resuming);
    assert!(w.apply(E::Ready).unwrap());
    assert_eq!(w.state, S::Started);
    assert_eq!(
        w.apply(E::Resume).unwrap_err().code,
        ErrorCode::InvalidState
    );
    // サイズ変更: 実行中のクエリは元のサイズ、準備ができたら新しいサイズ。
    w.apply(E::Resize(WarehouseSize::Small)).unwrap();
    assert_eq!(
        (w.state, w.size, w.target_size),
        (
            S::Resizing,
            WarehouseSize::XSmall,
            Some(WarehouseSize::Small)
        )
    );
    w.apply(E::ResizeReady(None)).unwrap();
    assert_eq!(
        (w.state, w.size, w.target_size),
        (S::Started, WarehouseSize::Small, None)
    );
    assert_eq!(
        w.apply(E::Resize(WarehouseSize::XLarge)).unwrap_err().code,
        ErrorCode::WarehouseSizeNotAvailable
    );
    // 停止: 実行中のクエリの終了を待つ。
    w.apply(E::AutoSuspend).unwrap();
    assert_eq!(w.state, S::Suspending);
    w.apply(E::Drained).unwrap();
    assert_eq!(w.state, S::Suspended);
    assert_eq!(
        w.apply(E::Suspend).unwrap_err().code,
        ErrorCode::InvalidState
    );
    // AUTO_RESUME = FALSE なら、停止中のクエリはエラー。
    w.auto_resume = false;
    assert_eq!(
        w.apply(E::QueryArrived).unwrap_err().code,
        ErrorCode::WarehouseSuspended
    );
    w.apply(E::Resume).unwrap();
    assert_eq!(w.state, S::Resuming);
    // 起動に失敗したら停止に戻る。
    assert!(w.apply(E::StartFailed).unwrap());
    assert_eq!(w.state, S::Suspended);
    // 実体が知らせる事実は遅れて届くことがある。当てはまらない状態では何もしない。
    for event in [
        E::Ready,
        E::ResizeReady(None),
        E::ResizeSwitched(None),
        E::PreviousStopped,
        E::ResizeFailed(None),
        E::Drained,
        E::StartFailed,
    ] {
        assert!(!w.apply(event).unwrap(), "{event:?}");
        assert_eq!(w.state, S::Suspended);
    }
    assert_eq!(E::from_report("query_arrived"), Some(E::QueryArrived));
    assert_eq!(E::from_report("resume"), None);
    // 止める途中も、AUTO_RESUME = FALSE なら到着したクエリで止めるのを取り消さない。
    w.apply(E::Resume).unwrap();
    w.apply(E::Ready).unwrap();
    w.apply(E::Suspend).unwrap();
    assert_eq!(
        w.apply(E::QueryArrived).unwrap_err().code,
        ErrorCode::WarehouseSuspended
    );
    assert_eq!(w.state, S::Suspending);
    w.auto_resume = true;
    w.apply(E::QueryArrived).unwrap();
    assert_eq!(w.state, S::Resuming);
}

#[test]
fn resize_counts_the_time_two_instances_run() {
    let mut w = Warehouse::new(&WarehouseOptions::default()).unwrap();
    w.apply(E::Ready).unwrap();
    w.apply(E::Resize(WarehouseSize::Small)).unwrap();
    // 新しいサイズに切り替え、前のサイズのインスタンスは実行中のクエリのために動き続ける。
    assert!(
        w.apply_at(
            E::ResizeSwitched(Some(WarehouseSize::Small)),
            Timestamp(1_000_000)
        )
        .unwrap()
    );
    assert_eq!(
        (w.state, w.size, w.overlap_since),
        (S::Started, WarehouseSize::Small, Some(Timestamp(1_000_000)))
    );
    // 続けてサイズを変えても、最初に重なり始めた時刻から数える。
    w.apply(E::Resize(WarehouseSize::Medium)).unwrap();
    w.apply_at(
        E::ResizeSwitched(Some(WarehouseSize::Medium)),
        Timestamp(2_000_000),
    )
    .unwrap();
    assert_eq!(w.overlap_since, Some(Timestamp(1_000_000)));
    assert!(
        w.apply_at(E::PreviousStopped, Timestamp(3_500_000))
            .unwrap()
    );
    assert_eq!(
        (w.overlap_since, w.last_overlap_micros),
        (None, Some(2_500_000))
    );
    // 遅れて届いた停止の知らせは何もしない。
    assert!(
        !w.apply_at(E::PreviousStopped, Timestamp(9_000_000))
            .unwrap()
    );
    // 止めてから起動した変更（重ならない）は、前の時間を残す。
    w.apply(E::Resize(WarehouseSize::XSmall)).unwrap();
    assert!(
        w.apply_at(
            E::ResizeReady(Some(WarehouseSize::XSmall)),
            Timestamp(4_000_000)
        )
        .unwrap()
    );
    assert_eq!((w.size, w.overlap_since), (WarehouseSize::XSmall, None));
    // 新しいサイズを起動できなければ、元のサイズのまま動く。
    w.apply(E::Resize(WarehouseSize::Medium)).unwrap();
    assert!(
        w.apply_at(
            E::ResizeFailed(Some(WarehouseSize::Medium)),
            Timestamp(5_000_000)
        )
        .unwrap()
    );
    assert_eq!(
        (w.state, w.size, w.target_size),
        (S::Started, WarehouseSize::XSmall, None)
    );
    // 重なっている間に止めたら、止まった時刻で数え終える。
    w.apply(E::Resize(WarehouseSize::Small)).unwrap();
    w.apply_at(
        E::ResizeSwitched(Some(WarehouseSize::Small)),
        Timestamp(6_000_000),
    )
    .unwrap();
    w.apply(E::Suspend).unwrap();
    w.apply_at(E::Drained, Timestamp(6_250_000)).unwrap();
    assert_eq!(
        (w.state, w.last_overlap_micros),
        (S::Suspended, Some(250_000))
    );
    assert_eq!(
        E::from_report("resize_switched"),
        Some(E::ResizeSwitched(None))
    );
    assert_eq!(E::from_report("previous_stopped"), Some(E::PreviousStopped));
    assert_eq!(E::from_report("resize_failed"), Some(E::ResizeFailed(None)));
    assert_eq!(
        E::from_report("resize_ready:SMALL"),
        Some(E::ResizeReady(Some(WarehouseSize::Small)))
    );
    assert_eq!(E::from_report("resize_ready:HUGE"), None);
    assert_eq!(E::from_report("drained:SMALL"), None);
}

#[test]
fn stale_resize_reports_do_not_cancel_a_newer_resize() {
    let mut w = Warehouse::new(&WarehouseOptions::default()).unwrap();
    w.apply(E::Ready).unwrap();
    w.apply(E::Resize(WarehouseSize::Small)).unwrap();
    // SMALL の起動を待つ間に MEDIUM への変更が来た。SMALL の失敗・完了の知らせは MEDIUM の変更を消さない。
    w.apply(E::Resize(WarehouseSize::Medium)).unwrap();
    let t = Timestamp(0);
    assert!(
        !w.apply_at(E::ResizeFailed(Some(WarehouseSize::Small)), t)
            .unwrap()
    );
    assert!(
        !w.apply_at(E::ResizeReady(Some(WarehouseSize::Small)), t)
            .unwrap()
    );
    assert!(
        !w.apply_at(E::ResizeSwitched(Some(WarehouseSize::Small)), t)
            .unwrap()
    );
    assert_eq!(
        (w.state, w.size, w.target_size),
        (
            S::Resizing,
            WarehouseSize::XSmall,
            Some(WarehouseSize::Medium)
        )
    );
    assert!(
        w.apply_at(E::ResizeReady(Some(WarehouseSize::Medium)), t)
            .unwrap()
    );
    assert_eq!((w.state, w.size), (S::Started, WarehouseSize::Medium));
}

#[test]
fn alter_warehouse_needs_operate_or_modify() {
    let mut fx = Fx::new();
    let sysadmin = fx.admin("SYSADMIN");
    let wh = fx.warehouse(&sysadmin, "WH");
    fx.role_new("USER_ROLE");
    fx.user_new("U", &["USER_ROLE"]);
    fx.grant(
        &sysadmin,
        &[P::Usage],
        ObjectKind::Warehouse,
        "WH",
        "USER_ROLE",
    )
    .unwrap();
    let u = fx.p("U", "USER_ROLE");
    assert_eq!(
        fx.cat
            .alter_warehouse_state(&u, &n("WH"), E::Suspend, false)
            .unwrap_err()
            .code,
        ErrorCode::InsufficientPrivileges
    );
    fx.cat.warehouse_event(wh, E::Ready, Timestamp(0)).unwrap();
    fx.cat
        .alter_warehouse_state(&sysadmin, &n("WH"), E::Suspend, false)
        .unwrap();
    fx.cat
        .warehouse_event(wh, E::Drained, Timestamp(0))
        .unwrap();
    assert!(
        fx.cat
            .alter_warehouse_state(&sysadmin, &n("WH"), E::Resume, true)
            .unwrap()
    );
    // RESUME IF SUSPENDED は、起動中なら何もしない。
    assert!(
        !fx.cat
            .alter_warehouse_state(&sysadmin, &n("WH"), E::Resume, true)
            .unwrap()
    );
    fx.cat
        .alter_warehouse_state(&sysadmin, &n("WH"), E::Resize(WarehouseSize::Medium), false)
        .unwrap();
    let Detail::Warehouse(w) = &fx.cat.object(wh).unwrap().detail else {
        panic!()
    };
    assert_eq!(w.size, WarehouseSize::Medium);
}
