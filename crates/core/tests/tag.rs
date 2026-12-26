//! タグとタグベースのマスキングのコア回帰試験（仕様書 §9.10.1）。
mod common;

use common::{Fx, ctx, n, name};
use shirokuma_core::catalog::{
    Column, CreateMode, Detail, NewObject, PolicyDetail, ReferenceReason, TagDetail,
};
use shirokuma_core::error::ErrorCode;
use shirokuma_core::kind::ObjectKind;
use shirokuma_core::privilege::Privilege;

fn masking(detail: &mut Fx, policy: &str, return_type: &str) -> shirokuma_core::id::ObjectId {
    let p = detail.admin("ACCOUNTADMIN");
    detail.ok(
        &p,
        ObjectKind::MaskingPolicy,
        policy,
        Detail::MaskingPolicy(PolicyDetail {
            signature: "(VAL VARCHAR)".into(),
            return_type: return_type.into(),
            body: "'***'".into(),
            referenced_tables: Vec::new(),
        }),
    )
}

fn tag(fx: &mut Fx, tag: &str) -> shirokuma_core::id::ObjectId {
    let p = fx.admin("ACCOUNTADMIN");
    fx.ok(&p, ObjectKind::Tag, tag, Detail::Tag(TagDetail::default()))
}

#[test]
fn tags_keep_identity_across_rename_protect_dependencies_and_reject_conflicts() {
    let mut fx = Fx::new();
    let admin = fx.admin("ACCOUNTADMIN");
    fx.database(&admin, "DB");
    fx.schema(&admin, "DB.S", false);
    let table = fx.table(&admin, "DB.S.T", &["EMAIL", "NOTE"]);
    let tag1 = tag(&mut fx, "DB.S.A");
    let _tag2 = tag(&mut fx, "DB.S.B");
    let hide1 = masking(&mut fx, "DB.S.HIDE1", "VARCHAR");
    let _hide2 = masking(&mut fx, "DB.S.HIDE2", "VARCHAR");

    fx.cat
        .set_tags(
            &admin,
            ctx(),
            &name("DB.S.T"),
            None,
            &[(name("DB.S.A"), "internal".into())],
        )
        .unwrap();
    fx.cat
        .set_tags(
            &admin,
            ctx(),
            &name("DB.S.T"),
            Some(&n("EMAIL")),
            &[(name("DB.S.A"), "pii".into())],
        )
        .unwrap();
    let refs = fx.cat.tag_assignments_on(table);
    assert_eq!(refs.len(), 2);
    assert_eq!(
        refs.iter().find(|r| r.column == Some(1)).unwrap().value,
        "pii"
    );

    // 型が一致するポリシーだけを設定でき、同じタグの同じ型にもう1つは設定できない。
    fx.cat
        .set_tag_masking_policy(
            &admin,
            ctx(),
            &name("DB.S.A"),
            &name("DB.S.HIDE1"),
            "TEXT".into(),
        )
        .unwrap();
    let err = fx
        .cat
        .set_tag_masking_policy(
            &admin,
            ctx(),
            &name("DB.S.A"),
            &name("DB.S.HIDE2"),
            "TEXT".into(),
        )
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidState);
    assert_eq!(fx.cat.tag_masking_policy(tag1, "TEXT"), Some(hide1));

    // 別のタグに別のマスクを設定して同じ表に付けると衝突する。
    fx.cat
        .set_tag_masking_policy(
            &admin,
            ctx(),
            &name("DB.S.B"),
            &name("DB.S.HIDE2"),
            "TEXT".into(),
        )
        .unwrap();
    let err = fx
        .cat
        .set_tags(
            &admin,
            ctx(),
            &name("DB.S.T"),
            None,
            &[(name("DB.S.B"), "x".into())],
        )
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidState);

    // 改名してもオブジェクトIDと列フィールドIDで結び付けを保つ。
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
    fx.cat
        .rename(
            &admin,
            ctx(),
            ObjectKind::Tag,
            &name("DB.S.A"),
            &name("DB.S.A2"),
            false,
        )
        .unwrap();
    let table = fx
        .cat
        .lookup(
            ObjectKind::Table,
            Some(fx.cat.object(table).unwrap().parent.unwrap()),
            &n("T2"),
        )
        .unwrap();
    assert_eq!(fx.cat.tag_assignments_on(table).len(), 2);
    // 同名の別テーブルを作っても古い付与は移らない。
    let other = fx.table(&admin, "DB.S.OTHER", &["EMAIL"]);
    assert!(fx.cat.tag_assignments_on(other).is_empty());

    // 使用中のタグ・ポリシーは DROP も CREATE OR REPLACE も拒否する。
    assert_eq!(
        fx.cat
            .drop(
                &admin,
                ctx(),
                ObjectKind::Tag,
                &name("DB.S.A2"),
                false,
                fx.now
            )
            .unwrap_err()
            .code,
        ErrorCode::ObjectHasDependents
    );
    assert_eq!(
        fx.cat
            .drop(
                &admin,
                ctx(),
                ObjectKind::MaskingPolicy,
                &name("DB.S.HIDE1"),
                false,
                fx.now
            )
            .unwrap_err()
            .code,
        ErrorCode::ObjectHasDependents
    );
    let id = fx.id();
    let err = fx
        .cat
        .create(
            &admin,
            ctx(),
            id,
            NewObject::new(
                ObjectKind::Tag,
                name("DB.S.A2"),
                Detail::Tag(TagDetail::default()),
            )
            .mode(CreateMode::OrReplace),
            fx.now,
        )
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::ObjectHasDependents);

    // 参照もタグとポリシーを保つ。
    let refs = fx
        .cat
        .policy_references(
            &admin,
            ctx(),
            ObjectKind::MaskingPolicy,
            &name("DB.S.HIDE1"),
        )
        .unwrap();
    assert!(refs.iter().all(|r| r.reason == ReferenceReason::Assigned));
    // 解除すれば削除できる。
    fx.cat
        .unset_tags(&admin, ctx(), &name("DB.S.T2"), None, &[name("DB.S.A2")])
        .unwrap();
    fx.cat
        .unset_tags(
            &admin,
            ctx(),
            &name("DB.S.T2"),
            Some(&n("EMAIL")),
            &[name("DB.S.A2")],
        )
        .unwrap();
    fx.cat
        .unset_tag_masking_policy(&admin, ctx(), &name("DB.S.A2"), Some(&name("DB.S.HIDE1")))
        .unwrap();
    fx.cat
        .drop(
            &admin,
            ctx(),
            ObjectKind::Tag,
            &name("DB.S.A2"),
            false,
            fx.now,
        )
        .unwrap();
    fx.cat
        .drop(
            &admin,
            ctx(),
            ObjectKind::MaskingPolicy,
            &name("DB.S.HIDE1"),
            false,
            fx.now,
        )
        .unwrap();
    fx.invariants();
}

#[test]
fn tag_assignment_requires_table_ownership_and_tag_apply() {
    let mut fx = Fx::new();
    let admin = fx.admin("ACCOUNTADMIN");
    fx.database(&admin, "DB");
    fx.schema(&admin, "DB.S", false);
    fx.table(&admin, "DB.S.T", &["EMAIL"]);
    tag(&mut fx, "DB.S.TAG");
    for r in ["OWNER", "APPLIER", "NEITHER"] {
        fx.role_new(r);
        fx.user_new(r, &[r]);
    }
    fx.grant_account(&[Privilege::CreateDatabase], "OWNER");
    let owner = fx.p("OWNER", "OWNER");
    fx.database(&owner, "OWNER_DB");
    fx.schema(&owner, "OWNER_DB.S", false);
    fx.table(&owner, "OWNER_DB.S.T", &["EMAIL"]);
    // APPLIER はタグの APPLY を持つが、表の OWNERSHIP を持たない。
    fx.grant(
        &admin,
        &[Privilege::Usage],
        ObjectKind::Database,
        "DB",
        "APPLIER",
    )
    .unwrap();
    fx.grant(
        &admin,
        &[Privilege::Usage],
        ObjectKind::Schema,
        "DB.S",
        "APPLIER",
    )
    .unwrap();
    fx.grant(
        &admin,
        &[Privilege::Apply],
        ObjectKind::Tag,
        "DB.S.TAG",
        "APPLIER",
    )
    .unwrap();
    fx.grant(
        &admin,
        &[Privilege::Select],
        ObjectKind::Table,
        "DB.S.T",
        "APPLIER",
    )
    .unwrap();
    let applier = fx.p("APPLIER", "APPLIER");
    assert_eq!(
        fx.cat
            .set_tags(
                &applier,
                ctx(),
                &name("DB.S.T"),
                None,
                &[(name("DB.S.TAG"), "x".into())],
            )
            .unwrap_err()
            .code,
        ErrorCode::InsufficientPrivileges
    );
    // OWNER は表の OWNERSHIP を持つが、親の USAGE はあってもタグの権限がない。
    fx.grant(
        &admin,
        &[Privilege::Usage],
        ObjectKind::Database,
        "DB",
        "OWNER",
    )
    .unwrap();
    fx.grant(
        &admin,
        &[Privilege::Usage],
        ObjectKind::Schema,
        "DB.S",
        "OWNER",
    )
    .unwrap();
    assert_eq!(
        fx.cat
            .set_tags(
                &owner,
                ctx(),
                &name("OWNER_DB.S.T"),
                None,
                &[(name("DB.S.TAG"), "x".into())],
            )
            .unwrap_err()
            .code,
        ErrorCode::ObjectNotFound
    );
    // 管理者は APPLY TAG をアカウントに持つので設定できる。
    fx.cat
        .set_tags(
            &admin,
            ctx(),
            &name("DB.S.T"),
            None,
            &[(name("DB.S.TAG"), "x".into())],
        )
        .unwrap();
    fx.invariants();
}

#[test]
fn clone_keeps_tag_masks_and_requires_policy_ownership_to_release() {
    let mut fx = Fx::new();
    let admin = fx.admin("ACCOUNTADMIN");
    let db = fx.database(&admin, "DB");
    let schema = fx.schema(&admin, "DB.S", false);
    let _table = fx.table(&admin, "DB.S.T", &["ID", "EMAIL"]);
    let tag = tag(&mut fx, "DB.S.TAG");
    let mask = masking(&mut fx, "DB.S.MASK", "VARCHAR");
    fx.cat
        .set_tags(
            &admin,
            ctx(),
            &name("DB.S.T"),
            Some(&n("EMAIL")),
            &[(name("DB.S.TAG"), "pii".into())],
        )
        .unwrap();
    fx.cat
        .set_tag_masking_policy(
            &admin,
            ctx(),
            &name("DB.S.TAG"),
            &name("DB.S.MASK"),
            "TEXT".into(),
        )
        .unwrap();

    // 制限付きの複製者: 複製先では所有者になるが、元のタグ・ポリシーは持たない。
    fx.role_new("CLONER");
    fx.grant_role("CLONER", "SYSADMIN");
    for (kind, name) in [(ObjectKind::Database, "DB"), (ObjectKind::Schema, "DB.S")] {
        fx.grant(&admin, &[Privilege::Usage], kind, name, "CLONER")
            .unwrap();
    }
    fx.grant(
        &admin,
        &[Privilege::CreateTable],
        ObjectKind::Schema,
        "DB.S",
        "CLONER",
    )
    .unwrap();
    fx.grant(
        &admin,
        &[Privilege::Select],
        ObjectKind::Table,
        "DB.S.T",
        "CLONER",
    )
    .unwrap();
    fx.grant(
        &admin,
        &[Privilege::Apply],
        ObjectKind::Tag,
        "DB.S.TAG",
        "CLONER",
    )
    .unwrap();
    // ポリシーの APPLY だけでは、複製で引き継いだ保護を外せない。
    fx.grant(
        &admin,
        &[Privilege::Apply],
        ObjectKind::MaskingPolicy,
        "DB.S.MASK",
        "CLONER",
    )
    .unwrap();
    let cloner = fx.admin("CLONER");
    let spec = Fx::clone_spec(ObjectKind::Table, "DB.S.T", "DB.S.C");
    fx.cat
        .clone_object(&cloner, ctx(), None, &spec, &mut fx.ids, fx.now)
        .unwrap();
    let cloned = fx
        .cat
        .lookup(ObjectKind::Table, Some(schema), &n("C"))
        .unwrap();
    let assignments = fx.cat.tag_assignments_on(cloned);
    assert_eq!(assignments.len(), 1);
    assert_eq!(assignments[0].value, "pii");
    assert_eq!(assignments[0].column, Some(2));
    assert_eq!(
        fx.cat.tag_masking_policy(assignments[0].tag, "TEXT"),
        Some(mask)
    );

    // 値の差し替えも、UNSET も、APPLY だけでは通らない。
    for _ in 0..2 {
        assert_eq!(
            fx.cat
                .set_tags(
                    &cloner,
                    ctx(),
                    &name("DB.S.C"),
                    Some(&n("EMAIL")),
                    &[(name("DB.S.TAG"), "changed".into())],
                )
                .unwrap_err()
                .code,
            ErrorCode::InsufficientPrivileges
        );
        assert_eq!(
            fx.cat
                .unset_tags(
                    &cloner,
                    ctx(),
                    &name("DB.S.C"),
                    Some(&n("EMAIL")),
                    &[name("DB.S.TAG")],
                )
                .unwrap_err()
                .code,
            ErrorCode::InsufficientPrivileges
        );
    }
    assert_eq!(fx.cat.tag_assignments_on(cloned).len(), 1);
    // 元のポリシーの OWNERSHIP を得れば、値の変更と解除ができる。
    fx.cat
        .grant_ownership(
            &admin,
            ctx(),
            ObjectKind::MaskingPolicy,
            &name("DB.S.MASK"),
            &n("CLONER"),
            Some(shirokuma_core::catalog::CurrentGrants::Copy),
        )
        .unwrap();
    fx.cat
        .set_tags(
            &cloner,
            ctx(),
            &name("DB.S.C"),
            Some(&n("EMAIL")),
            &[(name("DB.S.TAG"), "changed".into())],
        )
        .unwrap();
    assert_eq!(fx.cat.tag_assignments_on(cloned)[0].value, "changed");
    fx.cat
        .unset_tags(
            &cloner,
            ctx(),
            &name("DB.S.C"),
            Some(&n("EMAIL")),
            &[name("DB.S.TAG")],
        )
        .unwrap();
    assert!(fx.cat.tag_assignments_on(cloned).is_empty());

    // スキーマ・データベースの CLONE も列タグを元のタグへの参照のまま引き継ぐ。
    let schema_clone = Fx::clone_spec(ObjectKind::Schema, "DB.S", "DB.S2");
    fx.cat
        .clone_object(&admin, ctx(), None, &schema_clone, &mut fx.ids, fx.now)
        .unwrap();
    let s2 = fx
        .cat
        .lookup(ObjectKind::Schema, Some(db), &n("S2"))
        .unwrap();
    let cloned_schema_table = fx.cat.lookup(ObjectKind::Table, Some(s2), &n("T")).unwrap();
    let schema_assignments = fx.cat.tag_assignments_on(cloned_schema_table);
    assert_eq!(schema_assignments.len(), 1);
    assert_eq!(schema_assignments[0].tag, tag);
    assert_eq!(schema_assignments[0].value, "pii");
    assert!(
        fx.cat
            .lookup(ObjectKind::Tag, Some(s2), &n("TAG"))
            .is_none(),
        "CLONE references the original tag instead of duplicating it"
    );
    let db_clone = Fx::clone_spec(ObjectKind::Database, "DB", "DB2");
    fx.cat
        .clone_object(&admin, ctx(), None, &db_clone, &mut fx.ids, fx.now)
        .unwrap();
    let db2 = fx
        .cat
        .lookup(ObjectKind::Database, None, &n("DB2"))
        .unwrap();
    let s2_db = fx
        .cat
        .lookup(ObjectKind::Schema, Some(db2), &n("S"))
        .unwrap();
    let cloned_db_table = fx
        .cat
        .lookup(ObjectKind::Table, Some(s2_db), &n("T"))
        .unwrap();
    let db_assignments = fx.cat.tag_assignments_on(cloned_db_table);
    assert_eq!(db_assignments.len(), 1);
    assert_eq!(db_assignments[0].tag, tag);
    fx.invariants();
}

#[test]
fn clone_tag_protection_blocks_tag_drop_and_survives_source_undrop() {
    let mut fx = Fx::new();
    let admin = fx.admin("ACCOUNTADMIN");
    let db = fx.database(&admin, "DB");
    let schema = fx.schema(&admin, "DB.S", false);
    fx.schema(&admin, "DB.OTHER", false);
    let table = fx.table(&admin, "DB.S.T", &["ID", "EMAIL"]);
    let _tag = tag(&mut fx, "DB.S.TAG");
    let _mask = masking(&mut fx, "DB.S.MASK", "VARCHAR");
    fx.cat
        .set_tags(
            &admin,
            ctx(),
            &name("DB.S.T"),
            Some(&n("EMAIL")),
            &[(name("DB.S.TAG"), "pii".into())],
        )
        .unwrap();
    fx.cat
        .set_tag_masking_policy(
            &admin,
            ctx(),
            &name("DB.S.TAG"),
            &name("DB.S.MASK"),
            "TEXT".into(),
        )
        .unwrap();
    let spec = Fx::clone_spec(ObjectKind::Table, "DB.S.T", "DB.OTHER.C");
    fx.cat
        .clone_object(&admin, ctx(), None, &spec, &mut fx.ids, fx.now)
        .unwrap();
    let cloned = fx
        .cat
        .lookup(
            ObjectKind::Table,
            Some(
                fx.cat
                    .lookup(ObjectKind::Schema, Some(db), &n("OTHER"))
                    .unwrap(),
            ),
            &n("C"),
        )
        .unwrap();
    assert_eq!(fx.cat.tag_assignments_on(cloned).len(), 1);
    assert_eq!(
        fx.cat
            .drop(
                &admin,
                ctx(),
                ObjectKind::Tag,
                &name("DB.S.TAG"),
                false,
                fx.now
            )
            .unwrap_err()
            .code,
        ErrorCode::ObjectHasDependents
    );
    // 元スキーマをまとめて消すことも、複製先が参照中のタグがあるので拒否する。
    assert_eq!(
        fx.cat
            .drop(
                &admin,
                ctx(),
                ObjectKind::Schema,
                &name("DB.S"),
                false,
                fx.now
            )
            .unwrap_err()
            .code,
        ErrorCode::ObjectHasDependents
    );
    // 元表の DROP/UNDROP で付与は失われない。
    fx.cat
        .drop(
            &admin,
            ctx(),
            ObjectKind::Table,
            &name("DB.S.T"),
            false,
            fx.now,
        )
        .unwrap();
    fx.cat
        .undrop(&admin, ctx(), ObjectKind::Table, &name("DB.S.T"), fx.now)
        .unwrap();
    let restored = fx
        .cat
        .lookup(ObjectKind::Table, Some(schema), &n("T"))
        .unwrap();
    assert_eq!(restored, table);
    assert_eq!(fx.cat.tag_assignments_on(restored).len(), 1);
    fx.invariants();
}

#[test]
fn clone_inherited_tag_mask_blocks_direct_policy_override() {
    let mut fx = Fx::new();
    let admin = fx.admin("ACCOUNTADMIN");
    fx.database(&admin, "DB");
    fx.schema(&admin, "DB.S", false);
    let column = |field_id: u32, name: &str, logical_type: &str| Column {
        field_id,
        name: n(name),
        logical_type: logical_type.into(),
        nullable: true,
        comment: None,
    };
    fx.ok(
        &admin,
        ObjectKind::Table,
        "DB.S.T",
        Detail::Table {
            keys: Vec::new(),
            columns: vec![
                column(1, "ID", "BIGINT"),
                column(2, "EMAIL", "VARCHAR"),
                column(3, "NOTE", "VARCHAR"),
                column(4, "AMOUNT", "NUMBER"),
            ],
        },
    );
    let tag = tag(&mut fx, "DB.S.TAG");
    let inherited_mask = masking(&mut fx, "DB.S.INHERITED_MASK", "VARCHAR");
    let _direct_mask = masking(&mut fx, "DB.S.DIRECT_MASK", "VARCHAR");
    let _direct_num = masking(&mut fx, "DB.S.DIRECT_NUM", "NUMBER");
    fx.cat
        .set_tags(
            &admin,
            ctx(),
            &name("DB.S.T"),
            None,
            &[(name("DB.S.TAG"), "internal".into())],
        )
        .unwrap();
    fx.cat
        .set_tag_masking_policy(
            &admin,
            ctx(),
            &name("DB.S.TAG"),
            &name("DB.S.INHERITED_MASK"),
            "TEXT".into(),
        )
        .unwrap();
    assert_eq!(fx.cat.tag_masking_policy(tag, "TEXT"), Some(inherited_mask));

    fx.role_new("CLONER");
    fx.grant_role("CLONER", "SYSADMIN");
    for (kind, name) in [(ObjectKind::Database, "DB"), (ObjectKind::Schema, "DB.S")] {
        fx.grant(&admin, &[Privilege::Usage], kind, name, "CLONER")
            .unwrap();
    }
    fx.grant(
        &admin,
        &[Privilege::CreateTable],
        ObjectKind::Schema,
        "DB.S",
        "CLONER",
    )
    .unwrap();
    fx.grant(
        &admin,
        &[Privilege::Select],
        ObjectKind::Table,
        "DB.S.T",
        "CLONER",
    )
    .unwrap();
    for (kind, name) in [
        (ObjectKind::MaskingPolicy, "DB.S.DIRECT_MASK"),
        (ObjectKind::MaskingPolicy, "DB.S.DIRECT_NUM"),
    ] {
        fx.grant(&admin, &[Privilege::Apply], kind, name, "CLONER")
            .unwrap();
    }
    let cloner = fx.admin("CLONER");
    let spec = Fx::clone_spec(ObjectKind::Table, "DB.S.T", "DB.S.C");
    fx.cat
        .clone_object(&cloner, ctx(), None, &spec, &mut fx.ids, fx.now)
        .unwrap();

    // 表タグ由来の型一致列（EMAIL）は、直接ポリシーで上書きできない。
    assert_eq!(
        fx.cat
            .set_masking_policy(
                &cloner,
                ctx(),
                &name("DB.S.C"),
                &n("EMAIL"),
                &name("DB.S.DIRECT_MASK"),
                &[],
            )
            .unwrap_err()
            .code,
        ErrorCode::InsufficientPrivileges
    );
    // 型の合わない列（NUMBER の AMOUNT）にはタグマスクが効かないので、直接付与できる。
    fx.cat
        .set_masking_policy(
            &cloner,
            ctx(),
            &name("DB.S.C"),
            &n("AMOUNT"),
            &name("DB.S.DIRECT_NUM"),
            &[],
        )
        .unwrap();
    // MANAGE GRANTS があれば継承マスクを直接付与で上書きできる。
    fx.grant_account(&[Privilege::ManageGrants], "CLONER");
    fx.cat
        .set_masking_policy(
            &cloner,
            ctx(),
            &name("DB.S.C"),
            &n("EMAIL"),
            &name("DB.S.DIRECT_MASK"),
            &[],
        )
        .unwrap();

    // 継承でないタグマスクは、従来どおり直接付与で優先できる（新しいポリシーの APPLY だけでよい）。
    fx.role_new("DIRECT_OWNER");
    fx.grant_role("DIRECT_OWNER", "SYSADMIN");
    fx.grant(
        &admin,
        &[Privilege::Usage],
        ObjectKind::Database,
        "DB",
        "DIRECT_OWNER",
    )
    .unwrap();
    fx.grant(
        &admin,
        &[Privilege::Usage],
        ObjectKind::Schema,
        "DB.S",
        "DIRECT_OWNER",
    )
    .unwrap();
    fx.grant(
        &admin,
        &[Privilege::CreateTable],
        ObjectKind::Schema,
        "DB.S",
        "DIRECT_OWNER",
    )
    .unwrap();
    fx.grant(
        &admin,
        &[Privilege::Apply],
        ObjectKind::Tag,
        "DB.S.TAG",
        "DIRECT_OWNER",
    )
    .unwrap();
    fx.grant(
        &admin,
        &[Privilege::Apply],
        ObjectKind::MaskingPolicy,
        "DB.S.DIRECT_MASK",
        "DIRECT_OWNER",
    )
    .unwrap();
    let direct_owner = fx.admin("DIRECT_OWNER");
    fx.ok(
        &direct_owner,
        ObjectKind::Table,
        "DB.S.DIRECT",
        Detail::Table {
            keys: Vec::new(),
            columns: vec![column(1, "EMAIL", "VARCHAR")],
        },
    );
    fx.cat
        .set_tags(
            &direct_owner,
            ctx(),
            &name("DB.S.DIRECT"),
            None,
            &[(name("DB.S.TAG"), "not-inherited".into())],
        )
        .unwrap();
    fx.cat
        .set_masking_policy(
            &direct_owner,
            ctx(),
            &name("DB.S.DIRECT"),
            &n("EMAIL"),
            &name("DB.S.DIRECT_MASK"),
            &[],
        )
        .unwrap();
    fx.invariants();
}

#[test]
fn drop_and_replace_protect_inherited_tag_policy_mapping_tables() {
    let mut fx = Fx::new();
    let admin = fx.admin("ACCOUNTADMIN");
    fx.database(&admin, "DB");
    let schema = fx.schema(&admin, "DB.S", false);
    let map = fx.table(&admin, "DB.S.MAP", &["KEY", "VAL"]);
    fx.table(&admin, "DB.S.T", &["ID", "EMAIL"]);
    let tag = tag(&mut fx, "DB.S.TAG");
    let policy = fx.ok(
        &admin,
        ObjectKind::MaskingPolicy,
        "DB.S.TAG_MASK",
        Detail::MaskingPolicy(PolicyDetail {
            signature: "(VAL VARCHAR)".into(),
            return_type: "VARCHAR".into(),
            body: "VAL".into(),
            referenced_tables: vec![map],
        }),
    );
    fx.cat
        .set_tags(
            &admin,
            ctx(),
            &name("DB.S.T"),
            Some(&n("EMAIL")),
            &[(name("DB.S.TAG"), "pii".into())],
        )
        .unwrap();
    fx.cat
        .set_tag_masking_policy(
            &admin,
            ctx(),
            &name("DB.S.TAG"),
            &name("DB.S.TAG_MASK"),
            "TEXT".into(),
        )
        .unwrap();
    assert_eq!(fx.cat.tag_masking_policy(tag, "TEXT"), Some(policy));
    // 同一スキーマ内に複製し、タグ付与が CLONE で継承される状態にする。
    let spec = Fx::clone_spec(ObjectKind::Table, "DB.S.T", "DB.S.C");
    fx.cat
        .clone_object(&admin, ctx(), None, &spec, &mut fx.ids, fx.now)
        .unwrap();
    let cloned = fx
        .cat
        .lookup(ObjectKind::Table, Some(schema), &n("C"))
        .unwrap();
    assert_eq!(fx.cat.tag_assignments_on(cloned).len(), 1);
    assert_eq!(
        fx.cat
            .drop(
                &admin,
                ctx(),
                ObjectKind::Table,
                &name("DB.S.MAP"),
                false,
                fx.now
            )
            .unwrap_err()
            .code,
        ErrorCode::ObjectHasDependents
    );
    // 複製先も同じ削除範囲（同一 subtree）に入るスキーマの DROP も拒否する。
    assert_eq!(
        fx.cat
            .drop(
                &admin,
                ctx(),
                ObjectKind::Schema,
                &name("DB.S"),
                false,
                fx.now
            )
            .unwrap_err()
            .code,
        ErrorCode::ObjectHasDependents
    );
    // マッピング表の CREATE OR REPLACE も同じ依存保護で拒否する。
    assert_eq!(
        fx.create_mode(
            &admin,
            ObjectKind::Table,
            "DB.S.MAP",
            Detail::Table {
                keys: Vec::new(),
                columns: vec![Column {
                    field_id: 1,
                    name: n("KEY"),
                    logical_type: "VARCHAR".into(),
                    nullable: true,
                    comment: None,
                }],
            },
            CreateMode::OrReplace,
        )
        .unwrap_err()
        .code,
        ErrorCode::ObjectHasDependents
    );
    // 継承したタグのポリシー自身も、複製先が参照中は置換・削除できない。
    assert_eq!(
        fx.create_mode(
            &admin,
            ObjectKind::MaskingPolicy,
            "DB.S.TAG_MASK",
            Detail::MaskingPolicy(PolicyDetail {
                signature: "(VAL VARCHAR)".into(),
                return_type: "VARCHAR".into(),
                body: "'***'".into(),
                referenced_tables: Vec::new(),
            }),
            CreateMode::OrReplace,
        )
        .unwrap_err()
        .code,
        ErrorCode::ObjectHasDependents
    );
    assert_eq!(
        fx.cat
            .drop(
                &admin,
                ctx(),
                ObjectKind::MaskingPolicy,
                &name("DB.S.TAG_MASK"),
                false,
                fx.now,
            )
            .unwrap_err()
            .code,
        ErrorCode::ObjectHasDependents
    );
    fx.invariants();
}

#[test]
fn column_masked_tracks_direct_tag_policies_and_cloned_field_ids() {
    let mut fx = Fx::new();
    let admin = fx.admin("ACCOUNTADMIN");
    let db = fx.database(&admin, "DB");
    fx.schema(&admin, "DB.S", false);
    let table = fx.ok(
        &admin,
        ObjectKind::Table,
        "DB.S.T",
        Detail::Table {
            keys: Vec::new(),
            columns: vec![
                Column {
                    field_id: 1,
                    name: n("ID"),
                    logical_type: "NUMBER".into(),
                    nullable: true,
                    comment: None,
                },
                Column {
                    field_id: 2,
                    name: n("EMAIL"),
                    logical_type: "VARCHAR".into(),
                    nullable: true,
                    comment: None,
                },
                Column {
                    field_id: 3,
                    name: n("NOTE"),
                    logical_type: "VARCHAR".into(),
                    nullable: true,
                    comment: None,
                },
            ],
        },
    );
    let hide = masking(&mut fx, "DB.S.HIDE", "VARCHAR");
    let tag_id = tag(&mut fx, "DB.S.TAG");
    assert!(!fx.cat.column_masked(table, 2));
    fx.cat
        .set_masking_policy(
            &admin,
            ctx(),
            &name("DB.S.T"),
            &n("EMAIL"),
            &name("DB.S.HIDE"),
            &[],
        )
        .unwrap();
    assert!(fx.cat.column_masked(table, 2));
    assert!(!fx.cat.column_masked(table, 3));
    fx.cat
        .unset_masking_policy(&admin, ctx(), &name("DB.S.T"), &n("EMAIL"))
        .unwrap();
    assert!(!fx.cat.column_masked(table, 2));

    // タグは型の合う VARCHAR 列だけをマスクし、NUMBER 列は対象にしない。
    fx.cat
        .set_tags(
            &admin,
            ctx(),
            &name("DB.S.T"),
            None,
            &[(name("DB.S.TAG"), "internal".into())],
        )
        .unwrap();
    fx.cat
        .set_tag_masking_policy(
            &admin,
            ctx(),
            &name("DB.S.TAG"),
            &name("DB.S.HIDE"),
            "TEXT".into(),
        )
        .unwrap();
    assert_eq!(fx.cat.tag_masking_policy(tag_id, "TEXT"), Some(hide));
    assert!(!fx.cat.column_masked(table, 1));
    assert!(fx.cat.column_masked(table, 2));
    assert!(fx.cat.column_masked(table, 3));

    // スキーマ CLONE は同じ field ID の割り当てを継承し、検出も同じ。
    let spec = Fx::clone_spec(ObjectKind::Schema, "DB.S", "DB.C");
    fx.cat
        .clone_object(&admin, ctx(), None, &spec, &mut fx.ids, fx.now)
        .unwrap();
    let clone_schema = fx
        .cat
        .lookup(ObjectKind::Schema, Some(db), &n("C"))
        .unwrap();
    let cloned = fx
        .cat
        .lookup(ObjectKind::Table, Some(clone_schema), &n("T"))
        .unwrap();
    assert!(!fx.cat.column_masked(cloned, 1));
    assert!(fx.cat.column_masked(cloned, 2));
    assert!(fx.cat.column_masked(cloned, 3));
    // 元表の状態も変わらない。
    assert!(fx.cat.column_masked(table, 2));
    fx.invariants();
}

#[test]
fn tag_masking_policy_argument_cannot_match_a_column() {
    let mut fx = Fx::new();
    let admin = fx.admin("ACCOUNTADMIN");
    fx.database(&admin, "DB");
    fx.schema(&admin, "DB.S", false);
    fx.table(&admin, "DB.S.T", &["EMAIL", "NOTE"]);
    let tag_id = tag(&mut fx, "DB.S.TAG");
    fx.ok(
        &admin,
        ObjectKind::MaskingPolicy,
        "DB.S.HIDE_EMAIL",
        Detail::MaskingPolicy(PolicyDetail {
            signature: "EMAIL VARCHAR".into(),
            return_type: "VARCHAR".into(),
            body: "'***'".into(),
            referenced_tables: Vec::new(),
        }),
    );
    let hide_val = masking(&mut fx, "DB.S.HIDE_VAL", "VARCHAR");
    fx.cat
        .set_tags(
            &admin,
            ctx(),
            &name("DB.S.T"),
            None,
            &[(name("DB.S.TAG"), "internal".into())],
        )
        .unwrap();
    assert_eq!(
        fx.cat
            .set_tag_masking_policy(
                &admin,
                ctx(),
                &name("DB.S.TAG"),
                &name("DB.S.HIDE_EMAIL"),
                "TEXT".into(),
            )
            .unwrap_err()
            .code,
        ErrorCode::InvalidParameterValue
    );
    assert!(fx.cat.tag_masking_policies(tag_id).is_empty());
    // 予約語でない引数名なら設定できる。
    fx.cat
        .set_tag_masking_policy(
            &admin,
            ctx(),
            &name("DB.S.TAG"),
            &name("DB.S.HIDE_VAL"),
            "TEXT".into(),
        )
        .unwrap();
    assert_eq!(fx.cat.tag_masking_policy(tag_id, "TEXT"), Some(hide_val));

    // 列名が引数名と一致する表へタグを付け直すこともできない。
    let other = fx.table(&admin, "DB.S.OTHER", &["ID", "VAL"]);
    assert_eq!(
        fx.cat
            .set_tags(
                &admin,
                ctx(),
                &name("DB.S.OTHER"),
                None,
                &[(name("DB.S.TAG"), "x".into())],
            )
            .unwrap_err()
            .code,
        ErrorCode::InvalidParameterValue
    );
    assert!(fx.cat.tag_assignments_on(other).is_empty());
    fx.invariants();
}
