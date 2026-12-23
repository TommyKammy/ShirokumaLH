//! DROP・UNDROP・保持期間・CLONE・依存の保護・公開前の状態（仕様書 §3.3、§7.2、§7.3、§9.10）。
mod common;

use common::*;
use shirokuma_core::catalog::{
    CreateMode, CreateOutcome, Detail, DropOutcome, NewObject, PublishOutcome, ReferenceReason,
};
use shirokuma_core::error::ErrorCode;
use shirokuma_core::id::OperationId;
use shirokuma_core::kind::ObjectKind;
use shirokuma_core::param::{Param, ParamValue};
use shirokuma_core::privilege::Privilege;

fn table() -> Detail {
    Detail::Table {
        keys: Vec::new(),
        columns: cols(&["A"]),
    }
}

#[test]
fn drop_frees_the_name_and_undrop_brings_back_the_latest() {
    let mut g = governed();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    let first = g.fx.table(&owner, "SALES.CORE.T", &["A"]);
    let mut now = g.fx.now;
    assert_eq!(
        g.fx.cat
            .drop(
                &owner,
                ctx(),
                ObjectKind::Table,
                &name("SALES.CORE.T"),
                false,
                now
            )
            .unwrap(),
        DropOutcome::Dropped(first)
    );
    // 名前はすぐに使える（物理名はIDなので衝突しない）。
    let second = g.fx.table(&owner, "SALES.CORE.T", &["B"]);
    assert_ne!(first, second);
    let err =
        g.fx.cat
            .undrop(&owner, ctx(), ObjectKind::Table, &name("SALES.CORE.T"), now)
            .unwrap_err();
    assert_eq!(err.code, ErrorCode::ObjectAlreadyExists);

    now = now.plus_seconds(10);
    g.fx.cat
        .drop(
            &owner,
            ctx(),
            ObjectKind::Table,
            &name("SALES.CORE.T"),
            false,
            now,
        )
        .unwrap();
    // 最後に削除されたもの（second）が戻る。
    assert_eq!(
        g.fx.cat
            .undrop(&owner, ctx(), ObjectKind::Table, &name("SALES.CORE.T"), now)
            .unwrap(),
        second
    );
    g.fx.cat
        .rename(
            &owner,
            ctx(),
            ObjectKind::Table,
            &name("SALES.CORE.T"),
            &name("SALES.CORE.T2"),
            false,
        )
        .unwrap();
    assert_eq!(
        g.fx.cat
            .undrop(&owner, ctx(), ObjectKind::Table, &name("SALES.CORE.T"), now)
            .unwrap(),
        first
    );
    g.fx.invariants();
}

#[test]
fn retention_comes_from_the_object_parameter_hierarchy_and_purge_reports_ids() {
    let mut g = governed();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    g.fx.cat
        .set_object_param(
            &owner,
            ctx(),
            ObjectKind::Schema,
            &name("SALES.CORE"),
            Param::DataRetentionTimeInDays,
            Some(ParamValue::Int(3)),
        )
        .unwrap();
    let t = g.fx.table(&owner, "SALES.CORE.SHORT", &["A"]);
    assert_eq!(
        g.fx.cat.object_param(t, Param::DataRetentionTimeInDays),
        ParamValue::Int(3)
    );
    let now = g.fx.now;
    g.fx.cat
        .drop(
            &owner,
            ctx(),
            ObjectKind::Table,
            &name("SALES.CORE.SHORT"),
            false,
            now,
        )
        .unwrap();
    assert!(g.fx.cat.purge_expired(now.plus_days(2)).unwrap().is_empty());
    let err =
        g.fx.cat
            .undrop(
                &owner,
                ctx(),
                ObjectKind::Table,
                &name("SALES.CORE.SHORT"),
                now.plus_days(3),
            )
            .unwrap_err();
    assert_eq!(
        err.code,
        ErrorCode::ObjectNotFound,
        "保持期間を過ぎたら戻せない"
    );
    assert_eq!(g.fx.cat.purge_expired(now.plus_days(3)).unwrap(), vec![t]);
    assert!(g.fx.cat.object(t).is_none());
    g.fx.invariants();
}

#[test]
fn dropping_a_database_hides_children_and_undrop_restores_them() {
    let mut g = governed();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    let fresh = g.fx.database(&owner, "SCRATCH");
    g.fx.schema(&owner, "SCRATCH.S", false);
    let t = g.fx.table(&owner, "SCRATCH.S.T", &["A"]);
    let now = g.fx.now;
    g.fx.cat
        .drop(
            &owner,
            ctx(),
            ObjectKind::Database,
            &name("SCRATCH"),
            false,
            now,
        )
        .unwrap();
    assert_eq!(
        code(g.fx.can(&owner, t, Privilege::Select)),
        ErrorCode::ObjectNotFound
    );
    let err =
        g.fx.create(&owner, ObjectKind::Table, "SCRATCH.S.T2", table())
            .unwrap_err();
    assert_eq!(err.code, ErrorCode::ObjectNotFound);
    assert_eq!(
        g.fx.cat
            .undrop(&owner, ctx(), ObjectKind::Database, &name("SCRATCH"), now)
            .unwrap(),
        fresh
    );
    g.fx.can(&owner, t, Privilege::Select).unwrap();
    // 保持期間を過ぎたら、子孫ごと消す。
    g.fx.cat
        .drop(
            &owner,
            ctx(),
            ObjectKind::Database,
            &name("SCRATCH"),
            false,
            now,
        )
        .unwrap();
    let purged = g.fx.cat.purge_expired(now.plus_days(1)).unwrap();
    assert!(purged.contains(&fresh) && purged.contains(&t));
    g.fx.invariants();
}

#[test]
fn views_are_removed_immediately_and_cannot_be_undropped() {
    let mut g = governed();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    let now = g.fx.now;
    assert_eq!(
        g.fx.cat
            .drop(
                &owner,
                ctx(),
                ObjectKind::View,
                &name("SALES.CORE.V_ORDERS"),
                false,
                now
            )
            .unwrap(),
        DropOutcome::Removed(g.v_orders)
    );
    assert_eq!(
        code(g.fx.cat.undrop(
            &owner,
            ctx(),
            ObjectKind::View,
            &name("SALES.CORE.V_ORDERS"),
            now
        )),
        ErrorCode::FeatureNotSupported
    );
    g.fx.invariants();
}

#[test]
fn policies_cannot_be_dropped_while_assigned() {
    let mut g = governed();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    let now = g.fx.now;
    let err =
        g.fx.cat
            .drop(
                &owner,
                ctx(),
                ObjectKind::RowAccessPolicy,
                &name("SALES.SEC.REGION_POLICY"),
                false,
                now,
            )
            .unwrap_err();
    assert_eq!(err.code, ErrorCode::ObjectHasDependents);
    // 親のスキーマごと消すのも拒否する（スキーマの外のテーブルに割り当てられているため）。
    let err =
        g.fx.cat
            .drop(
                &owner,
                ctx(),
                ObjectKind::Schema,
                &name("SALES.SEC"),
                false,
                now,
            )
            .unwrap_err();
    assert_eq!(err.code, ErrorCode::ObjectHasDependents);
    let err =
        g.fx.create_mode(
            &owner,
            ObjectKind::RowAccessPolicy,
            "SALES.SEC.REGION_POLICY",
            Detail::RowAccessPolicy(Fx::policy_detail("TRUE", vec![])),
            CreateMode::OrReplace,
        )
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::ObjectHasDependents);
    // 解除すれば消せる。
    g.fx.cat
        .drop_row_access_policy(
            &owner,
            ctx(),
            ObjectKind::Table,
            &name("SALES.CORE.ORDERS"),
            &name("SALES.SEC.REGION_POLICY"),
        )
        .unwrap();
    g.fx.cat
        .drop(
            &owner,
            ctx(),
            ObjectKind::RowAccessPolicy,
            &name("SALES.SEC.REGION_POLICY"),
            false,
            now,
        )
        .unwrap();
}

#[test]
fn clones_protect_original_policies_and_mapping_tables_while_they_exist() {
    let mut g = governed();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    let mut ids = Ids(90_000);
    let now = g.fx.now;
    let CreateOutcome::Created(copy) =
        g.fx.cat
            .clone_object(
                &owner,
                ctx(),
                None,
                &Fx::clone_spec(ObjectKind::Table, "SALES.CORE.ORDERS", "SALES.CORE.COPY"),
                &mut ids,
                now,
            )
            .unwrap()
    else {
        panic!()
    };
    // 元のテーブルから割り当てを外しても、複製先が参照しているのでポリシーもマッピングテーブルも消せない。
    g.fx.cat
        .drop_row_access_policy(
            &owner,
            ctx(),
            ObjectKind::Table,
            &name("SALES.CORE.ORDERS"),
            &name("SALES.SEC.REGION_POLICY"),
        )
        .unwrap();
    for (kind, s) in [
        (ObjectKind::RowAccessPolicy, "SALES.SEC.REGION_POLICY"),
        (ObjectKind::Table, "SALES.SEC.REGION_MAP"),
        (ObjectKind::Schema, "SALES.SEC"),
    ] {
        let err =
            g.fx.cat
                .drop(&owner, ctx(), kind, &name(s), false, now)
                .unwrap_err();
        assert_eq!(err.code, ErrorCode::ObjectHasDependents, "{s}");
    }
    let err =
        g.fx.create_mode(
            &owner,
            ObjectKind::Table,
            "SALES.SEC.REGION_MAP",
            table(),
            CreateMode::OrReplace,
        )
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::ObjectHasDependents);

    // 削除済みの複製先も、保持期間のあいだは依存を残す。
    g.fx.cat
        .drop(
            &owner,
            ctx(),
            ObjectKind::Table,
            &name("SALES.CORE.COPY"),
            false,
            now,
        )
        .unwrap();
    let refs =
        g.fx.cat
            .policy_references(
                &owner,
                ctx(),
                ObjectKind::RowAccessPolicy,
                &name("SALES.SEC.REGION_POLICY"),
            )
            .unwrap();
    assert_eq!(refs.len(), 1);
    assert_eq!(refs[0].target, copy);
    assert_eq!(refs[0].reason, ReferenceReason::InheritedByClone);
    assert_eq!(refs[0].releasable_after, Some(now.plus_days(1)));
    let err =
        g.fx.cat
            .drop(
                &owner,
                ctx(),
                ObjectKind::RowAccessPolicy,
                &name("SALES.SEC.REGION_POLICY"),
                false,
                now,
            )
            .unwrap_err();
    assert_eq!(err.code, ErrorCode::ObjectHasDependents);

    // 保持期間を過ぎて回収されれば、依存は外れる。
    g.fx.cat.purge_expired(now.plus_days(1)).unwrap();
    g.fx.cat
        .drop(
            &owner,
            ctx(),
            ObjectKind::RowAccessPolicy,
            &name("SALES.SEC.REGION_POLICY"),
            false,
            now,
        )
        .unwrap();
    g.fx.cat
        .drop(
            &owner,
            ctx(),
            ObjectKind::Table,
            &name("SALES.SEC.REGION_MAP"),
            false,
            now,
        )
        .unwrap();
    g.fx.invariants();
}

#[test]
fn policy_references_hide_targets_the_owner_cannot_see() {
    let mut g = governed();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    g.fx.grant(
        &owner,
        &[Privilege::CreateTable],
        ObjectKind::Schema,
        "SALES.CORE",
        "ANALYST",
    )
    .unwrap();
    let analyst = g.fx.p("ANALYST_U", "ANALYST");
    let mut ids = Ids(91_000);
    let now = g.fx.now;
    g.fx.cat
        .clone_object(
            &analyst,
            ctx(),
            None,
            &Fx::clone_spec(
                ObjectKind::Table,
                "SALES.CORE.ORDERS",
                "SALES.CORE.ANALYST_COPY",
            ),
            &mut ids,
            now,
        )
        .unwrap();
    // ANALYSTのロールはSYSADMINの下だが、OWNER_ROLEからは見えない。
    let refs =
        g.fx.cat
            .policy_references(
                &owner,
                ctx(),
                ObjectKind::MaskingPolicy,
                &name("SALES.SEC.EMAIL_MASK"),
            )
            .unwrap();
    assert_eq!(refs.len(), 2);
    let hidden: Vec<_> = refs.iter().filter(|r| r.target_name.is_none()).collect();
    assert_eq!(hidden.len(), 1);
    assert_eq!(hidden[0].reason, ReferenceReason::InheritedByClone);
    // 所有者でなければ逆引きできない。
    assert_eq!(
        code(g.fx.cat.policy_references(
            &analyst,
            ctx(),
            ObjectKind::MaskingPolicy,
            &name("SALES.SEC.EMAIL_MASK")
        )),
        ErrorCode::ObjectNotFound
    );
}

#[test]
fn schema_clone_excludes_policies_and_mapping_tables_and_keeps_child_owners() {
    let mut g = governed();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    g.fx.grant(
        &owner,
        &[Privilege::CreateTable],
        ObjectKind::Schema,
        "SALES.SEC",
        "ANALYST",
    )
    .unwrap();
    g.fx.grant(
        &owner,
        &[Privilege::Usage],
        ObjectKind::Schema,
        "SALES.SEC",
        "ANALYST",
    )
    .unwrap();
    let analyst = g.fx.p("ANALYST_U", "ANALYST");
    let note = g.fx.table(&analyst, "SALES.SEC.NOTES", &["A"]);
    g.fx.grant(
        &analyst,
        &[Privilege::Select],
        ObjectKind::Table,
        "SALES.SEC.NOTES",
        "OWNER_ROLE",
    )
    .unwrap();
    let mut ids = Ids(92_000);
    let now = g.fx.now;
    let CreateOutcome::Created(sec2) =
        g.fx.cat
            .clone_object(
                &owner,
                ctx(),
                None,
                &Fx::clone_spec(ObjectKind::Schema, "SALES.SEC", "SALES.SEC2"),
                &mut ids,
                now,
            )
            .unwrap()
    else {
        panic!()
    };
    let children: Vec<_> =
        g.fx.cat
            .objects()
            .filter(|o| o.parent == Some(sec2))
            .collect();
    assert_eq!(
        children.len(),
        1,
        "ポリシーとマッピングテーブルは複製しない"
    );
    assert_eq!(children[0].name, n("NOTES"));
    assert_eq!(children[0].cloned_from, Some(note));
    assert_eq!(
        children[0].owner,
        g.fx.role("ANALYST"),
        "子は元の子の所有ロールを引き継ぐ"
    );
    assert_eq!(
        g.fx.cat.object(sec2).unwrap().owner,
        g.fx.role("OWNER_ROLE")
    );
    g.fx.invariants();
}

#[test]
fn pending_clone_can_be_published_or_abandoned() {
    let mut g = governed();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    let mut ids = Ids(93_000);
    let now = g.fx.now;
    let op = OperationId(0x0190_0000_0000_7000_8000_0000_0000_0010);
    let out =
        g.fx.cat
            .clone_object(
                &owner,
                ctx(),
                Some(op),
                &Fx::clone_spec(ObjectKind::Schema, "SALES.CORE", "SALES.CORE_P"),
                &mut ids,
                now,
            )
            .unwrap();
    let CreateOutcome::Pending(root) = out else {
        panic!("{out:?}")
    };
    assert!(
        g.fx.cat
            .lookup(ObjectKind::Schema, Some(g.db), &n("CORE_P"))
            .is_none()
    );
    let abandoned = g.fx.cat.abandon(op).unwrap();
    assert_eq!(abandoned.len(), 3, "スキーマとORDERSとV_ORDERS");
    assert!(abandoned.contains(&root));
    g.fx.invariants();

    let op2 = OperationId(0x0190_0000_0000_7000_8000_0000_0000_0011);
    g.fx.cat
        .clone_object(
            &owner,
            ctx(),
            Some(op2),
            &Fx::clone_spec(ObjectKind::Schema, "SALES.CORE", "SALES.CORE_P"),
            &mut ids,
            now,
        )
        .unwrap();
    assert!(matches!(
        g.fx.cat.publish(op2, now).unwrap(),
        PublishOutcome::Published { .. }
    ));
    assert!(
        g.fx.cat
            .lookup(ObjectKind::Schema, Some(g.db), &n("CORE_P"))
            .is_some()
    );
    g.fx.invariants();
}

#[test]
fn publish_detects_a_name_taken_in_the_meantime() {
    let mut g = governed();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    let now = g.fx.now;
    let op = OperationId(0x0190_0000_0000_7000_8000_0000_0000_0020);
    let id = g.fx.id();
    g.fx.cat
        .prepare_create(
            &owner,
            ctx(),
            op,
            id,
            NewObject::new(ObjectKind::Table, name("SALES.CORE.RACE"), table()),
            now,
        )
        .unwrap();
    g.fx.table(&owner, "SALES.CORE.RACE", &["A"]);
    assert_eq!(
        code(g.fx.cat.publish(op, now)),
        ErrorCode::ObjectAlreadyExists
    );

    let op2 = OperationId(0x0190_0000_0000_7000_8000_0000_0000_0021);
    let id2 = g.fx.id();
    g.fx.cat
        .prepare_create(
            &owner,
            ctx(),
            op2,
            id2,
            NewObject::new(ObjectKind::Table, name("SALES.CORE.RACE2"), table())
                .mode(CreateMode::IfNotExists),
            now,
        )
        .unwrap();
    let winner = g.fx.table(&owner, "SALES.CORE.RACE2", &["A"]);
    assert_eq!(
        g.fx.cat.publish(op2, now).unwrap(),
        PublishOutcome::Existing(winner)
    );
    assert!(g.fx.cat.object(id2).is_none());
    // 公開できなかった操作は残っている（呼び出し側が捨てる）。同じ操作IDは二重に使えない。
    let id3 = g.fx.id();
    let err =
        g.fx.cat
            .prepare_create(
                &owner,
                ctx(),
                op,
                id3,
                NewObject::new(ObjectKind::Table, name("SALES.CORE.X"), table()),
                now,
            )
            .unwrap_err();
    assert_eq!(err.code, ErrorCode::OperationIdConflict);
    assert_eq!(g.fx.cat.abandon(op).unwrap(), vec![id]);
    g.fx.invariants();
}

#[test]
fn rename_and_swap_keep_ids() {
    let mut g = governed();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    let a = g.fx.table(&owner, "SALES.CORE.A", &["X"]);
    let b = g.fx.table(&owner, "SALES.CORE.B", &["Y"]);
    g.fx.cat
        .swap(
            &owner,
            ctx(),
            ObjectKind::Table,
            &name("SALES.CORE.A"),
            &name("SALES.CORE.B"),
        )
        .unwrap();
    assert_eq!(
        g.fx.cat.lookup(ObjectKind::Table, Some(g.core), &n("A")),
        Some(b)
    );
    assert_eq!(
        g.fx.cat.lookup(ObjectKind::Table, Some(g.core), &n("B")),
        Some(a)
    );
    // 別のスキーマへの移動。
    g.fx.cat
        .rename(
            &owner,
            ctx(),
            ObjectKind::Table,
            &name("SALES.CORE.A"),
            &name("SALES.SEC.MOVED"),
            false,
        )
        .unwrap();
    assert_eq!(
        g.fx.cat.lookup(ObjectKind::Table, Some(g.sec), &n("MOVED")),
        Some(b)
    );
    let err =
        g.fx.cat
            .rename(
                &owner,
                ctx(),
                ObjectKind::Table,
                &name("SALES.CORE.B"),
                &name("SALES.CORE.ORDERS"),
                false,
            )
            .unwrap_err();
    assert_eq!(err.code, ErrorCode::ObjectAlreadyExists);
    let aa = g.fx.admin("ACCOUNTADMIN");
    let err =
        g.fx.cat
            .rename(
                &aa,
                ctx(),
                ObjectKind::Role,
                &name("SYSADMIN"),
                &name("X"),
                false,
            )
            .unwrap_err();
    assert_eq!(err.code, ErrorCode::SystemObjectProtected);
    g.fx.invariants();
}

#[test]
fn list_visible_and_history() {
    let mut g = governed();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    let restricted = g.fx.p("RESTRICTED_U", "RESTRICTED");
    let tables =
        g.fx.cat
            .list_visible(&restricted, ObjectKind::Table, Some(g.core), false)
            .unwrap();
    assert!(tables.is_empty(), "RESTRICTEDはORDERSを読めない");
    let views =
        g.fx.cat
            .list_visible(&restricted, ObjectKind::View, Some(g.core), false)
            .unwrap();
    assert_eq!(views.len(), 1);
    let now = g.fx.now;
    g.fx.table(&owner, "SALES.CORE.GONE", &["A"]);
    g.fx.cat
        .drop(
            &owner,
            ctx(),
            ObjectKind::Table,
            &name("SALES.CORE.GONE"),
            false,
            now,
        )
        .unwrap();
    let history =
        g.fx.cat
            .list_visible(&owner, ObjectKind::Table, Some(g.core), true)
            .unwrap();
    assert!(
        history
            .iter()
            .any(|o| o.name == n("GONE") && o.is_dropped())
    );
}

// ---- PR #3 のレビューで見つかった穴 ----

#[test]
fn pending_policies_do_not_turn_tables_into_mapping_tables() {
    let mut g = governed();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    let now = g.fx.now;
    let op = OperationId(0x0190_0000_0000_7000_8000_0000_0000_0030);
    let id = g.fx.id();
    g.fx.cat
        .prepare_create(
            &owner,
            ctx(),
            op,
            id,
            NewObject::new(
                ObjectKind::RowAccessPolicy,
                name("SALES.SEC.STAGED"),
                Detail::RowAccessPolicy(Fx::policy_detail("TRUE", vec![g.orders])),
            ),
            now,
        )
        .unwrap();
    let mut ids = Ids(94_000);
    let CreateOutcome::Created(copy) =
        g.fx.cat
            .clone_object(
                &owner,
                ctx(),
                None,
                &Fx::clone_spec(ObjectKind::Schema, "SALES.CORE", "SALES.CORE_C"),
                &mut ids,
                now,
            )
            .unwrap()
    else {
        panic!()
    };
    assert!(
        g.fx.cat
            .lookup(ObjectKind::Table, Some(copy), &n("ORDERS"))
            .is_some(),
        "公開前のポリシーは判定に加わらない"
    );
}

#[test]
fn undrop_restores_only_the_latest_drop_even_if_an_older_one_is_visible() {
    let mut g = governed();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    g.fx.grant(
        &owner,
        &[Privilege::CreateTable],
        ObjectKind::Schema,
        "SALES.CORE",
        "ANALYST",
    )
    .unwrap();
    let analyst = g.fx.p("ANALYST_U", "ANALYST");
    let now = g.fx.now;
    let old = g.fx.table(&analyst, "SALES.CORE.T", &["A"]);
    g.fx.cat
        .drop(
            &analyst,
            ctx(),
            ObjectKind::Table,
            &name("SALES.CORE.T"),
            false,
            now,
        )
        .unwrap();
    let later = now.plus_seconds(10);
    g.fx.table(&owner, "SALES.CORE.T", &["B"]);
    g.fx.cat
        .drop(
            &owner,
            ctx(),
            ObjectKind::Table,
            &name("SALES.CORE.T"),
            false,
            later,
        )
        .unwrap();
    let err =
        g.fx.cat
            .undrop(
                &analyst,
                ctx(),
                ObjectKind::Table,
                &name("SALES.CORE.T"),
                later,
            )
            .unwrap_err();
    assert_eq!(err.code, ErrorCode::ObjectNotFound);
    assert!(
        g.fx.cat.object(old).unwrap().is_dropped(),
        "古いものを代わりに戻さない"
    );
}

#[test]
fn publish_rejects_a_replacement_whose_target_changed() {
    let mut g = governed();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    let a = g.fx.table(&owner, "SALES.CORE.R", &["A"]);
    let now = g.fx.now;
    let op = OperationId(0x0190_0000_0000_7000_8000_0000_0000_0040);
    let staged = g.fx.id();
    g.fx.cat
        .prepare_create(
            &owner,
            ctx(),
            op,
            staged,
            NewObject::new(ObjectKind::Table, name("SALES.CORE.R"), table())
                .mode(CreateMode::OrReplace),
            now,
        )
        .unwrap();
    // 準備の後に、別の文が同じ名前を置き換えた。
    let out =
        g.fx.create_mode(
            &owner,
            ObjectKind::Table,
            "SALES.CORE.R",
            table(),
            CreateMode::OrReplace,
        )
        .unwrap();
    let CreateOutcome::Replaced {
        created: b,
        replaced,
    } = out
    else {
        panic!("{out:?}")
    };
    assert_eq!(replaced, a);
    assert_eq!(
        code(g.fx.cat.publish(op, now)),
        ErrorCode::CatalogVersionChanged
    );
    assert_eq!(
        g.fx.cat.lookup(ObjectKind::Table, Some(g.core), &n("R")),
        Some(b),
        "新しい方を消さない"
    );
    g.fx.cat.abandon(op).unwrap();
    g.fx.invariants();
}

#[test]
fn future_write_on_stages_needs_future_read() {
    let mut g = governed();
    let sa = g.fx.admin("SECURITYADMIN");
    let scope = shirokuma_core::catalog::FutureScope::Schema(name("SALES.CORE"));
    let err =
        g.fx.cat
            .grant_future(
                &sa,
                ctx(),
                &privs(&[Privilege::Write]),
                ObjectKind::Stage,
                &scope,
                &n("ANALYST"),
                false,
            )
            .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidPrivilege);
    g.fx.cat
        .grant_future(
            &sa,
            ctx(),
            &privs(&[Privilege::Read, Privilege::Write]),
            ObjectKind::Stage,
            &scope,
            &n("ANALYST"),
            false,
        )
        .unwrap();
    let err =
        g.fx.cat
            .revoke_future(
                &sa,
                ctx(),
                &privs(&[Privilege::Read]),
                ObjectKind::Stage,
                &scope,
                &n("ANALYST"),
            )
            .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidPrivilege);
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    let stage = g.fx.ok(
        &owner,
        ObjectKind::Stage,
        "SALES.CORE.ST",
        Detail::Stage {
            external: false,
            url: None,
            sealed: None,
            format: None,
            options: Default::default(),
            integration: None,
        },
    );
    let analyst = g.fx.p("ANALYST_U", "ANALYST");
    g.fx.can(&analyst, stage, Privilege::Read).unwrap();
    g.fx.can(&analyst, stage, Privilege::Write).unwrap();
}

#[test]
fn listings_hide_secure_view_definitions_from_non_owners() {
    let mut g = governed();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    g.fx.ok(
        &owner,
        ObjectKind::View,
        "SALES.CORE.SV",
        Detail::View {
            secure: true,
            definition: "SELECT ID FROM SALES.CORE.ORDERS WHERE REGION = 'JAPAN'".into(),
            columns: cols(&["ID"]),
            referenced: vec![g.orders],
        },
    );
    g.fx.grant(
        &owner,
        &[Privilege::Select],
        ObjectKind::View,
        "SALES.CORE.SV",
        "ANALYST",
    )
    .unwrap();
    let find = |list: Vec<shirokuma_core::catalog::Object>| {
        list.into_iter().find(|o| o.name == n("SV")).unwrap()
    };
    let analyst = g.fx.p("ANALYST_U", "ANALYST");
    let seen = find(
        g.fx.cat
            .list_visible(&analyst, ObjectKind::View, Some(g.core), false)
            .unwrap(),
    );
    let Detail::View {
        definition,
        referenced,
        ..
    } = seen.detail
    else {
        panic!()
    };
    assert!(definition.is_empty() && referenced.is_empty());
    let seen = find(
        g.fx.cat
            .list_visible(&owner, ObjectKind::View, Some(g.core), false)
            .unwrap(),
    );
    let Detail::View { definition, .. } = seen.detail else {
        panic!()
    };
    assert!(definition.contains("JAPAN"));
    // 通常のビューの定義は隠さない（Secure Viewだけ）。
    let v = find_name(
        g.fx.cat
            .list_visible(&analyst, ObjectKind::View, Some(g.core), false)
            .unwrap(),
        "V_ORDERS",
    );
    let Detail::View { definition, .. } = v.detail else {
        panic!()
    };
    assert!(!definition.is_empty());
}

fn find_name(
    list: Vec<shirokuma_core::catalog::Object>,
    s: &str,
) -> shirokuma_core::catalog::Object {
    list.into_iter().find(|o| o.name == n(s)).unwrap()
}

#[test]
fn revoking_read_cannot_leave_write_on_a_stage() {
    let mut g = governed();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    g.fx.ok(
        &owner,
        ObjectKind::Stage,
        "SALES.CORE.ST",
        Detail::Stage {
            external: false,
            url: None,
            sealed: None,
            format: None,
            options: Default::default(),
            integration: None,
        },
    );
    g.fx.grant(
        &owner,
        &[Privilege::Read, Privilege::Write],
        ObjectKind::Stage,
        "SALES.CORE.ST",
        "ANALYST",
    )
    .unwrap();
    let revoke = |fx: &mut Fx, list: &[Privilege]| {
        let owner = fx.p("OWNER", "OWNER_ROLE");
        fx.cat.revoke(
            &owner,
            ctx(),
            &privs(list),
            &on(ObjectKind::Stage, "SALES.CORE.ST"),
            &n("ANALYST"),
            false,
            false,
        )
    };
    assert_eq!(
        code(revoke(&mut g.fx, &[Privilege::Read])),
        ErrorCode::InvalidPrivilege
    );
    // READ を別の経路（継承するロール）で持っていれば取り消せる。
    g.fx.role_new("READERS");
    g.fx.grant(
        &owner,
        &[Privilege::Read],
        ObjectKind::Stage,
        "SALES.CORE.ST",
        "READERS",
    )
    .unwrap();
    g.fx.grant_role("READERS", "ANALYST");
    revoke(&mut g.fx, &[Privilege::Read]).unwrap();
    // その継承を外すと READ がなくなるので拒否する。
    let sa = g.fx.admin("SECURITYADMIN");
    let err =
        g.fx.cat
            .revoke_role(
                &sa,
                &n("READERS"),
                &shirokuma_core::catalog::GranteeName::Role(n("ANALYST")),
            )
            .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidPrivilege);
    // WRITE と一緒なら取り消せる。
    revoke(&mut g.fx, &[Privilege::Write]).unwrap();
    g.fx.cat
        .revoke_role(
            &sa,
            &n("READERS"),
            &shirokuma_core::catalog::GranteeName::Role(n("ANALYST")),
        )
        .unwrap();
}

#[test]
fn ownership_transfer_cannot_leave_write_without_read_on_a_stage() {
    let mut g = governed();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    g.fx.ok(
        &owner,
        ObjectKind::Stage,
        "SALES.CORE.ST",
        Detail::Stage {
            external: false,
            url: None,
            sealed: None,
            format: None,
            options: Default::default(),
            integration: None,
        },
    );
    // SYSADMIN は所有ロールを継承するので READ を持つ。そこへ WRITE を直接付与する。
    g.fx.grant(
        &owner,
        &[Privilege::Write],
        ObjectKind::Stage,
        "SALES.CORE.ST",
        "SYSADMIN",
    )
    .unwrap();
    g.fx.role_new("ISLAND");
    let err =
        g.fx.cat
            .grant_ownership(
                &owner,
                ctx(),
                ObjectKind::Stage,
                &name("SALES.CORE.ST"),
                &n("ISLAND"),
                Some(shirokuma_core::catalog::CurrentGrants::Copy),
            )
            .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidPrivilege);
    // 既存の付与を取り消す移転なら通る。
    g.fx.cat
        .grant_ownership(
            &owner,
            ctx(),
            ObjectKind::Stage,
            &name("SALES.CORE.ST"),
            &n("ISLAND"),
            Some(shirokuma_core::catalog::CurrentGrants::Revoke),
        )
        .unwrap();
}

#[test]
fn load_history_expires_at_64_days_and_is_scoped_to_object_id() {
    use shirokuma_core::catalog::LoadRecord;
    let mut g = governed();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    let a = g.fx.table(&owner, "SALES.CORE.A", &["ID"]);
    let b = g.fx.table(&owner, "SALES.CORE.B", &["ID"]);
    let record = LoadRecord {
        name: "a.csv".into(),
        location: "st/a.csv".into(),
        etag: "etag".into(),
        size: 10,
        at_ms: 1000,
        parsed: 1,
        loaded: 1,
        errors: 0,
        status: "LOADED".into(),
        query_id: "query".into(),
    };
    let expires = record.at_ms + 64 * 86_400_000;
    assert!(record.retained(expires - 1));
    assert!(!record.retained(expires));
    g.fx.cat.record_loads(a, vec![record], 1000);
    assert!(g.fx.cat.loads(b).is_empty());
    assert_eq!(g.fx.cat.loads(a).len(), 1);
    g.fx.cat.record_loads(a, vec![], expires);
    assert!(g.fx.cat.loads(a).is_empty());
}
