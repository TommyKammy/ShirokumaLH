//! Stream のオブジェクト・権限・区間の予約（仕様書 §9.13.1）。
mod common;

use common::*;
use shirokuma_core::catalog::{
    CreateOutcome, Detail, NewObject, ObjectState, PublishOutcome, StreamDetail,
};
use shirokuma_core::error::ErrorCode;
use shirokuma_core::id::{ObjectId, OperationId};
use shirokuma_core::kind::ObjectKind;
use shirokuma_core::privilege::Privilege;

fn stream_detail(source: shirokuma_core::id::ObjectId, append_only: bool) -> Detail {
    Detail::Stream(StreamDetail {
        source,
        source_table_uuid: String::new(),
        append_only,
        consumed: None,
    })
}

fn publish_stream_with(
    fx: &mut Fx,
    name_text: &str,
    source: ObjectId,
    uuid: &str,
    consumed: Option<i64>,
    op: u128,
) -> ObjectId {
    let admin = fx.admin("ACCOUNTADMIN");
    let id = fx.id();
    let op = OperationId(op);
    assert_eq!(
        fx.cat
            .prepare_create(
                &admin,
                ctx(),
                op,
                id,
                NewObject::new(
                    ObjectKind::Stream,
                    name(name_text),
                    Detail::Stream(StreamDetail {
                        source,
                        source_table_uuid: String::new(),
                        append_only: false,
                        consumed: None,
                    }),
                ),
                fx.now,
            )
            .unwrap(),
        CreateOutcome::Pending(id)
    );
    fx.cat.publish_stream(op, uuid, consumed, fx.now).unwrap();
    id
}

#[test]
fn clone_publication_binds_internal_streams_and_preserves_external_ones() {
    let mut fx = Fx::new();
    let admin = fx.admin("ACCOUNTADMIN");
    fx.database(&admin, "DB");
    fx.schema(&admin, "DB.S", false);
    fx.schema(&admin, "DB.EXT", false);
    let table = fx.table(&admin, "DB.S.T", &["ID"]);
    let empty = fx.table(&admin, "DB.S.E", &["ID"]);
    let ext_table = fx.table(&admin, "DB.EXT.X", &["ID"]);
    let stream = publish_stream_with(&mut fx, "DB.S.S", table, "source-uuid", Some(5), 701);
    let empty_stream =
        publish_stream_with(&mut fx, "DB.S.SE", empty, "empty-source-uuid", Some(3), 702);
    let ext_stream =
        publish_stream_with(&mut fx, "DB.S.SX", ext_table, "external-uuid", Some(8), 703);

    let clone_op = OperationId(710);
    let mut ids = Ids(50_000);
    let outcome = fx
        .cat
        .clone_object(
            &admin,
            ctx(),
            Some(clone_op),
            &Fx::clone_spec(ObjectKind::Schema, "DB.S", "DB.C"),
            &mut ids,
            fx.now,
        )
        .unwrap();
    let CreateOutcome::Pending(root) = outcome else {
        panic!("unexpected {outcome:?}");
    };
    let pending: Vec<(ObjectId, ObjectId)> = fx
        .cat
        .objects()
        .filter(|o| o.state == ObjectState::Pending(clone_op))
        .map(|o| (o.id, o.cloned_from.unwrap()))
        .collect();
    let cloned = |source: ObjectId| pending.iter().find(|(_, src)| *src == source).unwrap().0;
    let cloned_table = cloned(table);
    let cloned_empty = cloned(empty);
    let cloned_stream = cloned(stream);
    let cloned_empty_stream = cloned(empty_stream);
    let cloned_ext_stream = cloned(ext_stream);

    let published = fx
        .cat
        .publish_clone(
            clone_op,
            &[
                (cloned_table, "clone-uuid", Some(7)),
                (cloned_empty, "clone-empty-uuid", None),
            ],
            fx.now,
        )
        .unwrap();
    assert_eq!(
        published,
        PublishOutcome::Published {
            root,
            replaced: None
        }
    );
    let internal = fx.cat.stream_detail(cloned_stream).unwrap();
    assert_eq!(internal.source, cloned_table);
    assert_eq!(internal.source_table_uuid, "clone-uuid");
    assert_eq!(internal.consumed, Some(7));
    let empty_internal = fx.cat.stream_detail(cloned_empty_stream).unwrap();
    assert_eq!(empty_internal.source, cloned_empty);
    assert_eq!(empty_internal.source_table_uuid, "clone-empty-uuid");
    assert_eq!(empty_internal.consumed, None);
    let external = fx.cat.stream_detail(cloned_ext_stream).unwrap();
    assert_eq!(external.source, ext_table);
    assert_eq!(external.source_table_uuid, "external-uuid");
    assert_eq!(external.consumed, Some(8));
    // Originals remain untouched.
    let original = fx.cat.stream_detail(stream).unwrap();
    assert_eq!(original.source, table);
    assert_eq!(original.source_table_uuid, "source-uuid");
    assert_eq!(original.consumed, Some(5));
    let original_empty = fx.cat.stream_detail(empty_stream).unwrap();
    assert_eq!(original_empty.source_table_uuid, "empty-source-uuid");
    assert_eq!(original_empty.consumed, Some(3));
    fx.invariants();
}

#[test]
fn clone_publication_binding_rolls_back_with_publication() {
    let mut fx = Fx::new();
    let admin = fx.admin("ACCOUNTADMIN");
    fx.database(&admin, "DB");
    fx.schema(&admin, "DB.S", false);
    let table = fx.table(&admin, "DB.S.T", &["ID"]);
    let stream = publish_stream_with(&mut fx, "DB.S.S", table, "source-uuid", Some(5), 801);
    let clone_op = OperationId(810);
    let mut ids = Ids(60_000);
    fx.cat
        .clone_object(
            &admin,
            ctx(),
            Some(clone_op),
            &Fx::clone_spec(ObjectKind::Schema, "DB.S", "DB.C"),
            &mut ids,
            fx.now,
        )
        .unwrap();
    let pending: Vec<(ObjectId, ObjectId)> = fx
        .cat
        .objects()
        .filter(|o| o.state == ObjectState::Pending(clone_op))
        .map(|o| (o.id, o.cloned_from.unwrap()))
        .collect();
    let find = |source: ObjectId| pending.iter().find(|(_, src)| *src == source).unwrap().0;
    let cloned_table = find(table);
    let cloned_stream = find(stream);
    // Publishing must reject the changed source and must not leave the binding behind.
    fx.cat
        .rename(
            &admin,
            ctx(),
            ObjectKind::Table,
            &name("DB.S.T"),
            &name("DB.S.T2"),
            false,
        )
        .unwrap();
    let err = fx
        .cat
        .publish_clone(clone_op, &[(cloned_table, "clone-uuid", Some(7))], fx.now)
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::CatalogVersionChanged);
    let detail = fx.cat.stream_detail(cloned_stream).unwrap();
    assert_eq!(detail.source_table_uuid, "source-uuid");
    assert_eq!(detail.consumed, Some(5));
    assert_eq!(
        fx.cat.object(cloned_stream).unwrap().state,
        ObjectState::Pending(clone_op)
    );
    fx.invariants();
}

#[test]
fn stream_start_owner_permissions_and_name_collisions() {
    let mut g = governed();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    let analyst = g.fx.p("ANALYST_U", "ANALYST");
    let source = g.orders;
    let op = OperationId(700);
    let id = g.fx.id();
    let new = NewObject::new(
        ObjectKind::Stream,
        name("SALES.CORE.S_ORDERS"),
        stream_detail(source, true),
    );
    // ANALYST has no CREATE STREAM or SELECT on the source.
    let err =
        g.fx.cat
            .prepare_create(&analyst, ctx(), op, id, new.clone(), g.fx.now)
            .unwrap_err();
    assert_eq!(err.code, ErrorCode::InsufficientPrivileges);
    for (priv_list, kind, target) in [
        (vec![Privilege::Usage], ObjectKind::Database, "SALES"),
        (vec![Privilege::Usage], ObjectKind::Schema, "SALES.CORE"),
        (
            vec![Privilege::CreateStream],
            ObjectKind::Schema,
            "SALES.CORE",
        ),
        (
            vec![Privilege::Select],
            ObjectKind::Table,
            "SALES.CORE.ORDERS",
        ),
    ] {
        g.fx.grant(&owner, &priv_list, kind, target, "ANALYST")
            .unwrap();
    }
    let outcome =
        g.fx.cat
            .prepare_create(&analyst, ctx(), op, id, new, g.fx.now)
            .unwrap();
    assert_eq!(outcome, CreateOutcome::Pending(id));
    let stream = match g
        .fx
        .cat
        .publish_stream(
            op,
            "00000000-0000-0000-0000-000000000001",
            Some(11),
            g.fx.now,
        )
        .unwrap()
    {
        PublishOutcome::Published { root, .. } => root,
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(stream, id);
    let detail = g.fx.cat.stream_detail(stream).unwrap();
    assert_eq!(detail.source, source);
    assert!(detail.append_only);
    assert_eq!(detail.consumed, Some(11));
    assert_eq!(g.fx.cat.object(stream).unwrap().owner, g.fx.role("ANALYST"));

    // The stream name and relation names cannot collide.
    assert_eq!(
        g.fx.create(
            &owner,
            ObjectKind::Table,
            "SALES.CORE.S_ORDERS",
            Detail::Table {
                keys: vec![],
                columns: cols(&["ID"]),
            }
        )
        .unwrap_err()
        .code,
        ErrorCode::ObjectAlreadyExists
    );
    assert_eq!(
        g.fx.create(
            &owner,
            ObjectKind::Stream,
            "SALES.CORE.ORDERS",
            stream_detail(source, false)
        )
        .unwrap_err()
        .code,
        ErrorCode::ObjectAlreadyExists
    );
    assert_eq!(
        g.fx.create(
            &owner,
            ObjectKind::View,
            "SALES.CORE.S_ORDERS",
            Detail::View {
                secure: false,
                definition: "SELECT 1".into(),
                columns: cols(&["ID"]),
                referenced: vec![],
            }
        )
        .unwrap_err()
        .code,
        ErrorCode::ObjectAlreadyExists
    );

    // SELECT on the stream is not ownership: DROP requires ownership.
    g.fx.cat
        .grant(
            &analyst,
            ctx(),
            &privs(&[Privilege::Select]),
            &on(ObjectKind::Stream, "SALES.CORE.S_ORDERS"),
            &n("OWNER_ROLE"),
            false,
        )
        .unwrap();
    assert_eq!(
        g.fx.cat
            .check_privilege(&owner, stream, Privilege::Select)
            .unwrap(),
        ()
    );
    assert_eq!(
        g.fx.cat
            .check_privilege(&owner, stream, Privilege::Ownership)
            .unwrap_err()
            .code,
        ErrorCode::InsufficientPrivileges
    );
}

#[test]
fn stream_reservation_is_exclusive_and_survives_drop_until_settled() {
    let mut g = governed();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    let source = g.orders;
    let stream_id = g.fx.id();
    let create_op = OperationId(800);
    let new = NewObject::new(
        ObjectKind::Stream,
        name("SALES.CORE.S_RES"),
        stream_detail(source, false),
    );
    assert_eq!(
        g.fx.cat
            .prepare_create(&owner, ctx(), create_op, stream_id, new, g.fx.now)
            .unwrap(),
        CreateOutcome::Pending(stream_id)
    );
    g.fx.cat
        .publish_stream(
            create_op,
            "00000000-0000-0000-0000-000000000002",
            Some(5),
            g.fx.now,
        )
        .unwrap();
    let first = OperationId(1);
    let second = OperationId(2);
    // A stale expected start cannot reserve or overwrite the consumed interval.
    assert_eq!(
        g.fx.cat
            .reserve_stream(stream_id, second, Some(4), Some(9))
            .unwrap_err()
            .code,
        ErrorCode::CatalogVersionChanged
    );
    assert!(g.fx.cat.stream_reservation(stream_id).is_none());
    g.fx.cat
        .reserve_stream(stream_id, first, Some(5), Some(9))
        .unwrap();
    // Same operation is idempotent, another one is rejected (compare-and-swap).
    g.fx.cat
        .reserve_stream(stream_id, first, Some(5), Some(9))
        .unwrap();
    assert_eq!(
        g.fx.cat
            .reserve_stream(stream_id, second, Some(5), Some(9))
            .unwrap_err()
            .code,
        ErrorCode::CommitConflict
    );
    assert_eq!(
        g.fx.cat
            .advance_stream(stream_id, second, Some(9))
            .unwrap_err()
            .code,
        ErrorCode::CommitConflict
    );
    assert_eq!(g.fx.cat.stream_detail(stream_id).unwrap().consumed, Some(5));
    g.fx.cat.advance_stream(stream_id, first, Some(9)).unwrap();
    assert_eq!(g.fx.cat.stream_detail(stream_id).unwrap().consumed, Some(9));
    assert!(g.fx.cat.stream_reservation(stream_id).is_none());
    // Replaying an old start after consumption is refused.
    assert_eq!(
        g.fx.cat
            .reserve_stream(stream_id, OperationId(30), Some(5), Some(12))
            .unwrap_err()
            .code,
        ErrorCode::CatalogVersionChanged
    );

    // A failed operation releases the interval without moving the offset.
    g.fx.cat
        .reserve_stream(stream_id, second, Some(9), Some(12))
        .unwrap();
    g.fx.cat
        .release_stream_reservation(stream_id, second)
        .unwrap();
    assert_eq!(g.fx.cat.stream_detail(stream_id).unwrap().consumed, Some(9));
    assert!(g.fx.cat.stream_reservation(stream_id).is_none());

    // Dropping the stream while an interval is reserved keeps the reservation
    // protected until the operation settles.
    let third = OperationId(3);
    g.fx.cat
        .reserve_stream(stream_id, third, Some(9), Some(15))
        .unwrap();
    g.fx.cat
        .drop(
            &owner,
            ctx(),
            ObjectKind::Stream,
            &name("SALES.CORE.S_RES"),
            false,
            g.fx.now,
        )
        .unwrap();
    assert!(g.fx.cat.object(stream_id).is_none());
    assert!(g.fx.cat.stream_reservation(stream_id).is_some());
    g.fx.cat.advance_stream(stream_id, third, Some(15)).unwrap();
    assert!(g.fx.cat.stream_reservation(stream_id).is_none());
    g.fx.invariants();
}

#[test]
fn stream_reservation_requires_a_live_source() {
    let mut g = governed();
    let owner = g.fx.p("OWNER", "OWNER_ROLE");
    let source = g.orders;
    let stream_id = g.fx.id();
    let create_op = OperationId(900);
    g.fx.cat
        .prepare_create(
            &owner,
            ctx(),
            create_op,
            stream_id,
            NewObject::new(
                ObjectKind::Stream,
                name("SALES.CORE.S_SOURCE"),
                stream_detail(source, false),
            ),
            g.fx.now,
        )
        .unwrap();
    g.fx.cat
        .publish_stream(
            create_op,
            "00000000-0000-0000-0000-000000000003",
            None,
            g.fx.now,
        )
        .unwrap();
    g.fx.cat
        .drop(
            &owner,
            ctx(),
            ObjectKind::Table,
            &name("SALES.CORE.ORDERS"),
            false,
            g.fx.now,
        )
        .unwrap();
    assert_eq!(
        g.fx.cat
            .reserve_stream(stream_id, OperationId(4), None, Some(1))
            .unwrap_err()
            .code,
        ErrorCode::ObjectNotFound
    );
    g.fx.invariants();
}
