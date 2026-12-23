//! 結果キャッシュが照合するテーブルの物理UUID・確定済みスナップショット・世代。
mod common;

use common::*;
use shirokuma_core::kind::ObjectKind;

#[test]
fn result_cache_table_pins_start_empty_and_advance_without_rewinding() {
    let mut fx = Fx::new();
    let admin = fx.admin("ACCOUNTADMIN");
    fx.database(&admin, "SALES");
    fx.schema(&admin, "SALES.CORE", false);
    let table = fx.table(&admin, "SALES.CORE.T", &["ID", "V"]);

    // 旧い記録から作ったテーブルは版が不明なので、最後まで未登録のまま。
    assert!(fx.cat.table_data_pin(table).is_none());

    // 空表の初期状態は明示的な空スナップショットとして確定する。
    fx.cat.register_table_data(table, "uuid-1", None).unwrap();
    let pin = fx.cat.table_data_pin(table).unwrap();
    assert_eq!(pin.table_uuid, "uuid-1");
    assert_eq!(pin.snapshot_id, None);
    assert_eq!(pin.generation, 0);
    assert_eq!(fx.cat.source_snapshot("uuid-1"), Some(None));

    // 64ビットのスナップショットIDを失わずに確定し、世代を進める。
    let first = 9_007_199_254_740_993_i64;
    let second = first + 100;
    assert!(
        fx.cat
            .observe_table_commit(Some(table), "uuid-1", Some(first), None, Some(100))
            .unwrap()
    );
    let pin = fx.cat.table_data_pin(table).unwrap();
    assert_eq!(pin.snapshot_id, Some(first));
    assert_eq!(pin.generation, 1);

    // 親子関係のある新しいコミットで進む。
    assert!(
        fx.cat
            .observe_table_commit(Some(table), "uuid-1", Some(second), Some(first), Some(200),)
            .unwrap()
    );
    let pin = fx.cat.table_data_pin(table).unwrap();
    assert_eq!(pin.snapshot_id, Some(second));
    assert_eq!(pin.generation, 2);

    // 遅れて届いた古い確定は最新にも世代にも影響しない。
    fx.cat
        .observe_table_commit(Some(table), "uuid-1", Some(first), None, Some(100))
        .unwrap();
    let pin = fx.cat.table_data_pin(table).unwrap();
    assert_eq!(pin.snapshot_id, Some(second));
    assert_eq!(pin.generation, 2);
    assert_eq!(fx.cat.source_snapshot("uuid-1"), Some(Some(second)));

    // 物理テーブルUUIDが変わったら同じ世代を引き継がず、新しい版として開始する。
    fx.cat
        .register_table_data(table, "uuid-2", Some(7))
        .unwrap();
    let pin = fx.cat.table_data_pin(table).unwrap();
    assert_eq!(pin.table_uuid, "uuid-2");
    assert_eq!(pin.snapshot_id, Some(7));
    assert_eq!(pin.generation, 3);
    assert_eq!(fx.cat.source_snapshot("uuid-2"), Some(Some(7)));
}

#[test]
fn result_cache_table_pin_is_removed_with_the_table() {
    let mut fx = Fx::new();
    let admin = fx.admin("ACCOUNTADMIN");
    fx.database(&admin, "SALES");
    fx.schema(&admin, "SALES.CORE", false);
    let table = fx.table(&admin, "SALES.CORE.T", &["ID"]);
    fx.cat.register_table_data(table, "uuid-1", None).unwrap();
    fx.cat
        .drop(
            &admin,
            ctx(),
            ObjectKind::Table,
            &name("SALES.CORE.T"),
            false,
            fx.now,
        )
        .unwrap();
    // 論理DROPの間も、保持期間内の照合のため版は残る。
    assert_eq!(fx.cat.table_data_pin(table).unwrap().table_uuid, "uuid-1");
    // 完全に消した後は古い版を残さない。
    let expired = fx.now.plus_days(90);
    fx.cat.purge_expired(expired).unwrap();
    assert!(fx.cat.object(table).is_none());
    assert!(fx.cat.table_data_pin(table).is_none());
}
