//! Copy-on-WriteのDMLと書き込み後の検査（段階0の計画05aの受け入れ条件）。Lakekeeper＋SeaweedFSに対して実行する。
//!
//! `SHIROKUMA_CATALOG_URI` が設定されていなければ、何もせずに終わる。

use std::sync::Arc;

use datafusion::arrow::array::{Array, AsArray, Int64Array, RecordBatch};
use datafusion::arrow::datatypes::Int64Type;
use shirokuma_core::id::{ObjectId, OperationId};
use shirokuma_engine::error::ErrorCode;
use shirokuma_engine::physical::{namespace_name, table_name};
use shirokuma_engine::{
    Binding, BindingPolicies, ColumnSpec, Engine, EngineConfig, Evidence, MaskSpec, PolicyArg,
    Prepared, RowAccessSpec, SecurityContext, StatementResult, StatementScope,
};

fn config() -> Option<EngineConfig> {
    if std::env::var("SHIROKUMA_CATALOG_URI").is_err() {
        eprintln!("SHIROKUMA_CATALOG_URI is not set; skipping DML tests");
        return None;
    }
    Some(EngineConfig::from_env().unwrap())
}

fn fresh_id() -> u128 {
    uuid::Uuid::now_v7().as_u128()
}

fn evidence() -> Evidence {
    Evidence {
        operation: OperationId(fresh_id()),
        child: 0,
    }
}

struct Fixture {
    engine: Engine,
    ns: String,
    table: String,
}

async fn fixture(columns: &[(&str, &str)]) -> Option<Fixture> {
    fixture_with_identity(columns, false).await
}

async fn fixture_with_identity(columns: &[(&str, &str)], row_identity: bool) -> Option<Fixture> {
    let cfg = config()?;
    let engine = Engine::connect(&cfg).await.unwrap();
    let ns = namespace_name(ObjectId(fresh_id()));
    let table = table_name(ObjectId(fresh_id()));
    let cols: Vec<ColumnSpec> = columns
        .iter()
        .map(|(n, t)| ColumnSpec {
            name: n.to_string(),
            logical_type: t.to_string(),
            nullable: true,
        })
        .collect();
    engine
        .create_table_with_row_identity(&ns, &table, &cols, evidence(), row_identity)
        .await
        .unwrap();
    Some(Fixture { engine, ns, table })
}

impl Fixture {
    fn binding(&self) -> Binding {
        Binding::table("DB.S.T", &self.ns, &self.table)
    }

    /// 所有者（ポリシーなし）として実行する。
    async fn owner(&self, sql: &str) -> StatementResult {
        self.engine
            .execute(sql, &[self.binding()], Some(evidence()))
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"))
    }

    async fn snapshot(&self) -> Option<i64> {
        self.engine
            .current_version(&self.ns, &self.table)
            .await
            .unwrap()
            .snapshot_id
    }

    /// 制限付きのロール（JAPANの行だけ見え、EMAILはマスクされる）の文脈。
    fn restricted(&self) -> StatementScope {
        let mut b = self.binding();
        b.policies = Some(BindingPolicies {
            row_access: Some(RowAccessSpec {
                policy: "REGION_POLICY".into(),
                body: "row_region = 'JAPAN'".into(),
                args: vec![PolicyArg {
                    name: "row_region".into(),
                    column: "REGION".into(),
                }],
                visible: false,
            }),
            masks: vec![MaskSpec {
                policy: "EMAIL_MASK".into(),
                column: "EMAIL".into(),
                body: "CASE WHEN IS_ROLE_IN_SESSION('PII_READER') THEN val ELSE '***' END".into(),
                args: vec![PolicyArg {
                    name: "val".into(),
                    column: "EMAIL".into(),
                }],
                visible: false,
            }],
            mapping: vec![],
        });
        StatementScope {
            bindings: vec![b],
            streams: vec![],
            stages: vec![],
            views: vec![],
            security: SecurityContext {
                ranges: Default::default(),
                sequences: Default::default(),
                functions: Default::default(),
                protected_function: false,
                formats: Default::default(),
                user: "RESTRICTED_U".into(),
                role: "RESTRICTED".into(),
                roles: vec!["RESTRICTED".into()],
            },
        }
    }

    async fn restricted_run(&self, sql: &str) -> shirokuma_engine::Result<StatementResult> {
        self.engine
            .execute_scoped(sql, &self.restricted(), Some(evidence()))
            .await
    }
}

fn ints(batches: &[RecordBatch], col: usize) -> Vec<i64> {
    let mut out: Vec<i64> = batches
        .iter()
        .flat_map(|b| {
            let a = b.column(col).as_primitive::<Int64Type>();
            (0..a.len()).map(|i| a.value(i)).collect::<Vec<_>>()
        })
        .collect();
    out.sort();
    out
}

fn count(r: &StatementResult) -> i64 {
    r.batches[0]
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .unwrap()
        .value(0)
}

/// `ID, 列` の組を、IDの順に。
fn pairs(batches: &[RecordBatch]) -> Vec<(i64, String)> {
    let mut out = Vec::new();
    for b in batches {
        let ids = b.column(0).as_primitive::<Int64Type>();
        let col = datafusion::arrow::compute::cast(
            b.column(1),
            &datafusion::arrow::datatypes::DataType::Utf8,
        )
        .unwrap();
        let vals = col.as_string::<i32>();
        for i in 0..b.num_rows() {
            let v = if vals.is_null(i) {
                "NULL".to_string()
            } else {
                vals.value(i).to_string()
            };
            out.push((ids.value(i), v));
        }
    }
    out.sort();
    out
}

async fn governed() -> Option<Fixture> {
    let f = fixture(&[
        ("ID", "BIGINT"),
        ("REGION", "VARCHAR"),
        ("EMAIL", "VARCHAR"),
        ("SALARY", "BIGINT"),
    ])
    .await?;
    f.owner(
        "INSERT INTO DB.S.T VALUES (1, 'JAPAN', 'a@x', 100), (2, 'APAC', 'b@x', 200), \
         (3, 'JAPAN', 'c@x', 300), (4, 'APAC', 'd@x', 400)",
    )
    .await;
    Some(f)
}

#[tokio::test]
async fn restricted_delete_and_update_keep_invisible_rows() {
    let Some(f) = governed().await else {
        return;
    };
    // 見える行（JAPAN）だけが該当する。APACのID=4は残る。
    let r = f
        .restricted_run("DELETE FROM DB.S.T WHERE ID >= 3")
        .await
        .unwrap();
    assert_eq!(count(&r), 1);
    let r = f
        .restricted_run("UPDATE DB.S.T SET SALARY = SALARY + 1")
        .await
        .unwrap();
    assert_eq!(count(&r), 1);

    // 所有者からは、見えない行が全件読める。変更しない列は元の値のまま（EMAILはマスクされていない）。
    let all = f.owner("SELECT ID, SALARY FROM DB.S.T").await;
    assert_eq!(
        pairs(&all.batches),
        vec![
            (1, "101".to_string()),
            (2, "200".to_string()),
            (4, "400".to_string())
        ]
    );
    let emails = f.owner("SELECT ID, EMAIL FROM DB.S.T").await;
    assert_eq!(
        pairs(&emails.batches),
        vec![
            (1, "a@x".to_string()),
            (2, "b@x".to_string()),
            (4, "d@x".to_string())
        ]
    );
}

#[tokio::test]
async fn user_expressions_see_masked_values() {
    let Some(f) = governed().await else {
        return;
    };
    // マスク列への WHERE はマスク後の値で評価する: 元の値では一致しない。
    let r = f
        .restricted_run("DELETE FROM DB.S.T WHERE EMAIL = 'a@x'")
        .await
        .unwrap();
    assert_eq!(count(&r), 0);
    let before = f.snapshot().await;
    assert_eq!(f.snapshot().await, before, "0行ならコミットしない");
    // `SET email = email` は、マスク後の値を書き込む（利用者が読める値しか使えない）。
    let r = f
        .restricted_run("UPDATE DB.S.T SET EMAIL = EMAIL WHERE ID = 1")
        .await
        .unwrap();
    assert_eq!(count(&r), 1);
    let emails = f.owner("SELECT ID, EMAIL FROM DB.S.T").await;
    assert_eq!(
        pairs(&emails.batches),
        vec![
            (1, "***".to_string()),
            (2, "b@x".to_string()),
            (3, "c@x".to_string()),
            (4, "d@x".to_string())
        ]
    );
}

#[tokio::test]
async fn merge_on_read_deletes_are_not_resurrected() {
    let Some(f) = fixture(&[("ID", "BIGINT"), ("V", "BIGINT")]).await else {
        return;
    };
    f.owner("INSERT INTO DB.S.T VALUES (1, 10), (2, 20), (3, 30), (4, 40), (5, 50)")
        .await;
    f.owner("INSERT INTO DB.S.T VALUES (6, 60), (7, 70)").await;
    // 他のエンジンが書いた等値削除（Merge-on-Read）。
    f.engine
        .commit_equality_deletes(
            &f.ns,
            &f.table,
            "ID",
            Arc::new(Int64Array::from(vec![2, 7])),
            evidence(),
        )
        .await
        .unwrap();
    let r = f.owner("SELECT ID FROM DB.S.T").await;
    assert_eq!(ints(&r.batches, 0), vec![1, 3, 4, 5, 6]);

    f.owner("MERGE INTO DB.S.T T USING (SELECT 1 AS ID) S ON T.ID=S.ID WHEN MATCHED THEN UPDATE SET V=T.V").await;
    assert_eq!(
        ints(&f.owner("SELECT ID FROM DB.S.T").await.batches, 0),
        [1, 3, 4, 5, 6]
    );
    // 1つ目のファイルを書き換える。削除済みのID=2は書き戻さない。2つ目のファイルとその削除はそのまま。
    let r = f.owner("DELETE FROM DB.S.T WHERE ID = 5").await;
    assert_eq!(count(&r), 1);
    let r = f.owner("SELECT ID FROM DB.S.T").await;
    assert_eq!(ints(&r.batches, 0), vec![1, 3, 4, 6]);
    let r = f
        .owner("UPDATE DB.S.T SET V = V * 10 WHERE ID = 1 OR ID = 6")
        .await;
    assert_eq!(count(&r), 2);
    let r = f.owner("SELECT ID, V FROM DB.S.T").await;
    assert_eq!(
        pairs(&r.batches),
        vec![
            (1, "100".to_string()),
            (3, "30".to_string()),
            (4, "40".to_string()),
            (6, "600".to_string())
        ]
    );
}

#[tokio::test]
async fn a_subquery_on_the_target_sees_the_whole_table() {
    let Some(f) = fixture(&[("ID", "BIGINT"), ("V", "BIGINT")]).await else {
        return;
    };
    // 2つのファイルに分ける。条件の副問い合わせは、ファイルごとではなく表全体に対して評価する。
    f.owner("INSERT INTO DB.S.T VALUES (1, 10), (2, 20)").await;
    f.owner("INSERT INTO DB.S.T VALUES (3, 30), (4, 40)").await;
    let r = f
        .owner("DELETE FROM DB.S.T WHERE V > (SELECT AVG(V) FROM DB.S.T)")
        .await;
    assert_eq!(count(&r), 2);
    let r = f.owner("SELECT ID FROM DB.S.T").await;
    assert_eq!(ints(&r.batches, 0), vec![1, 2]);
}

#[tokio::test]
async fn writes_that_violate_the_row_access_policy_commit_nothing() {
    let Some(f) = governed().await else {
        return;
    };
    let before = f.snapshot().await;
    // 見えない範囲の行の INSERT。
    let err = f
        .restricted_run("INSERT INTO DB.S.T VALUES (9, 'APAC', 'z@x', 1)")
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::PolicyViolation, "{err}");
    // 見えない範囲へ移す UPDATE（1行でも違反すれば文全体のエラー）。
    let err = f
        .restricted_run("UPDATE DB.S.T SET REGION = CASE WHEN ID = 3 THEN 'APAC' ELSE REGION END")
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::PolicyViolation, "{err}");
    assert_eq!(f.snapshot().await, before, "何もコミットしない");
    let r = f.owner("SELECT ID, REGION FROM DB.S.T").await;
    assert_eq!(
        pairs(&r.batches),
        vec![
            (1, "JAPAN".to_string()),
            (2, "APAC".to_string()),
            (3, "JAPAN".to_string()),
            (4, "APAC".to_string())
        ]
    );
    // 見える範囲に留まる INSERT と UPDATE は通る。
    f.restricted_run("INSERT INTO DB.S.T VALUES (5, 'JAPAN', 'e@x', 500)")
        .await
        .unwrap();
    f.restricted_run("UPDATE DB.S.T SET SALARY = 0 WHERE ID = 5")
        .await
        .unwrap();
}

#[tokio::test]
async fn concurrent_commits_do_not_corrupt_the_table() {
    let Some(f) = fixture(&[("ID", "BIGINT")]).await else {
        return;
    };
    f.owner("INSERT INTO DB.S.T VALUES (1), (2), (3)").await;
    let scope = StatementScope {
        bindings: vec![f.binding()],
        ..Default::default()
    };
    // 同じ版から2つの書き込みを準備して競わせる。
    let a = match f
        .engine
        .prepare_scoped("DELETE FROM DB.S.T WHERE ID = 1", &scope, Some(evidence()))
        .await
        .unwrap()
    {
        Prepared::Write(w) => w,
        Prepared::Done(_) => panic!(),
    };
    let b = match f
        .engine
        .prepare_scoped("UPDATE DB.S.T SET ID = ID + 10", &scope, Some(evidence()))
        .await
        .unwrap()
    {
        Prepared::Write(w) => w,
        Prepared::Done(_) => panic!(),
    };
    let (ra, rb) = tokio::join!(
        f.engine.commit_prepared(&a, None),
        f.engine.commit_prepared(&b, None)
    );
    let oks = [ra.is_ok(), rb.is_ok()];
    assert_eq!(oks.iter().filter(|o| **o).count(), 1, "{ra:?} {rb:?}");
    let err = ra.err().or(rb.err()).unwrap();
    assert_eq!(err.code, ErrorCode::CommitConflict, "{err}");
    let r = f.owner("SELECT ID FROM DB.S.T").await;
    let ids = ints(&r.batches, 0);
    assert!(
        ids == vec![2, 3] || ids == vec![11, 12, 13],
        "どちらか一方だけが反映される: {ids:?}"
    );
}

#[tokio::test]
async fn truncate_and_overwrite_are_rejected_on_row_access_tables() {
    let Some(f) = governed().await else {
        return;
    };
    for sql in [
        "TRUNCATE TABLE DB.S.T",
        "INSERT OVERWRITE INTO DB.S.T VALUES (1, 'JAPAN', 'a@x', 1)",
    ] {
        let err = f.restricted_run(sql).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::FeatureNotSupported, "{sql}: {err}");
    }
    // 行アクセスポリシーのない表では、どちらも使える。
    let r = f
        .owner("INSERT OVERWRITE INTO DB.S.T VALUES (7, 'JAPAN', 'g@x', 7)")
        .await;
    assert_eq!(count(&r), 1);
    let r = f.owner("SELECT ID FROM DB.S.T").await;
    assert_eq!(ints(&r.batches, 0), vec![7]);
    f.owner("TRUNCATE TABLE DB.S.T").await;
    let r = f.owner("SELECT ID FROM DB.S.T").await;
    assert!(ints(&r.batches, 0).is_empty());
}

#[tokio::test]
async fn update_converts_values_strictly() {
    let Some(f) = fixture(&[("ID", "BIGINT"), ("NAME", "VARCHAR")]).await else {
        return;
    };
    f.owner("INSERT INTO DB.S.T VALUES (1, 'a')").await;
    let before = f.snapshot().await;
    let err = f
        .engine
        .execute(
            "UPDATE DB.S.T SET ID = 'abc'",
            &[f.binding()],
            Some(evidence()),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidValueForType, "{err}");
    let err = f
        .engine
        .execute(
            "UPDATE DB.S.T SET NOPE = 1",
            &[f.binding()],
            Some(evidence()),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::SyntaxError, "{err}");
    assert_eq!(f.snapshot().await, before);
}

#[tokio::test]
async fn wildcard_subqueries_on_the_target_see_only_its_columns() {
    let Some(f) = fixture(&[("ID", "BIGINT")]).await else {
        return;
    };
    f.owner("INSERT INTO DB.S.T VALUES (1), (2), (3), (4)")
        .await;
    let r = f
        .owner("DELETE FROM DB.S.T WHERE ID IN (SELECT * FROM DB.S.T WHERE ID > 2)")
        .await;
    assert_eq!(count(&r), 2);
    let r = f
        .owner("UPDATE DB.S.T AS x SET ID = (SELECT MAX(t.ID) FROM (SELECT * FROM DB.S.T) t) + x.ID WHERE x.ID = 1")
        .await;
    assert_eq!(count(&r), 1);
    let r = f.owner("SELECT ID FROM DB.S.T").await;
    assert_eq!(ints(&r.batches, 0), vec![2, 3]);
}

#[tokio::test]
async fn a_column_change_after_preparation_rejects_the_dml_commit() {
    let Some(f) = fixture(&[("ID", "BIGINT")]).await else {
        return;
    };
    f.owner("INSERT INTO DB.S.T VALUES (1), (2)").await;
    let scope = StatementScope {
        bindings: vec![f.binding()],
        ..Default::default()
    };
    let w = match f
        .engine
        .prepare_scoped("DELETE FROM DB.S.T WHERE ID = 1", &scope, Some(evidence()))
        .await
        .unwrap()
    {
        Prepared::Write(w) => w,
        Prepared::Done(_) => panic!(),
    };
    // 準備の後に列の変更が確定する（スナップショットは変わらない）。
    let schema_id = f
        .engine
        .current_version(&f.ns, &f.table)
        .await
        .unwrap()
        .schema_id;
    let change = f
        .engine
        .prepare_add_column(
            &f.ns,
            &f.table,
            &ColumnSpec {
                name: "B".into(),
                logical_type: "BIGINT".into(),
                nullable: true,
            },
            schema_id,
            evidence(),
        )
        .await
        .unwrap();
    let resp = f
        .engine
        .send_body(&f.ns, &f.table, &change.body, None)
        .await
        .unwrap();
    assert!((200..300).contains(&resp.status), "{}", resp.body);
    let err = f.engine.commit_prepared(&w, None).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::CommitConflict, "{err}");
    let r = f.owner("SELECT ID FROM DB.S.T").await;
    assert_eq!(ints(&r.batches, 0), vec![1, 2]);
}

#[tokio::test]
async fn target_qualified_columns_resolve_in_the_rewrite() {
    let Some(f) = fixture(&[("ID", "BIGINT"), ("V", "BIGINT")]).await else {
        return;
    };
    f.owner("INSERT INTO DB.S.T VALUES (1, 10), (2, 20), (3, 30)")
        .await;
    let r = f.owner("DELETE FROM DB.S.T WHERE DB.S.T.ID = 1").await;
    assert_eq!(count(&r), 1);
    let r = f
        .owner("UPDATE DB.S.T SET V = S.T.V + DB.S.T.ID WHERE T.ID = 2")
        .await;
    assert_eq!(count(&r), 1);
    let r = f.owner("SELECT ID, V FROM DB.S.T").await;
    assert_eq!(
        pairs(&r.batches),
        vec![(2, "22".to_string()), (3, "30".to_string())]
    );
}

// Decision probe, run on disposable tables in the local catalog.
#[tokio::test]
#[ignore = "1A-05 row identity measurement"]
async fn row_identity_candidates() {
    use serde_json::json;
    use shirokuma_engine::recovery::Proof;
    let v3 = fixture(&[("VALUE", "BIGINT")])
        .await
        .expect("local catalog");
    let upgrade = v3
        .engine
        .rest()
        .commit(
            &v3.ns,
            &v3.table,
            json!([]),
            json!([{"action":"upgrade-format-version","format-version":3}]),
            None,
        )
        .await
        .unwrap();
    eprintln!(
        "v3 upgrade status {} type {}",
        upgrade.status, upgrade.body["error"]["type"]
    );
    assert_eq!(upgrade.status, 200);
    assert_eq!(upgrade.body["metadata"]["format-version"], 3);
    assert_eq!(upgrade.body["metadata"]["next-row-id"], 0);
    let err = v3
        .engine
        .execute(
            "INSERT INTO DB.S.T VALUES (1)",
            &[v3.binding()],
            Some(evidence()),
        )
        .await
        .expect_err("v3 write support changed: repeat the comparison");
    assert_eq!(err.code, ErrorCode::FeatureNotSupported);
    assert!(err.message.contains("only Iceberg format version 2"));
    eprintln!("v3 insert: {err}");

    let v2 = fixture(&[("RID", "VARCHAR"), ("V", "BIGINT")])
        .await
        .unwrap();
    let ids = [
        uuid::Uuid::now_v7().to_string(),
        uuid::Uuid::now_v7().to_string(),
    ];
    assert_ne!(ids[0], ids[1]);
    v2.owner(&format!(
        "INSERT INTO DB.S.T VALUES ('{}', 1), ('{}', 1)",
        ids[0], ids[1]
    ))
    .await;
    let files = |t: &iceberg::table::Table| {
        let t = t.clone();
        async move {
            shirokuma_engine::snapshot::live_data_files(&t)
                .await
                .unwrap()
                .iter()
                .map(|f| f.file_path().to_string())
                .collect::<Vec<_>>()
        }
    };
    let before = files(&v2.engine.load(&v2.ns, &v2.table).await.unwrap()).await;
    assert_eq!(before.len(), 1);
    v2.owner(&format!("UPDATE DB.S.T SET V = 2 WHERE RID = '{}'", ids[0]))
        .await;
    let after = files(&v2.engine.load(&v2.ns, &v2.table).await.unwrap()).await;
    assert_eq!(after.len(), 1);
    assert_ne!(before, after);

    let ev = evidence();
    let scope = StatementScope {
        bindings: vec![v2.binding()],
        ..Default::default()
    };
    let Prepared::Write(w) = v2
        .engine
        .prepare_scoped("DELETE FROM DB.S.T WHERE V = 2", &scope, Some(ev))
        .await
        .unwrap()
    else {
        panic!("expected prepared delete")
    };
    assert!(matches!(
        v2.engine
            .reconcile_data(
                &v2.ns,
                &v2.table,
                &w.table_uuid,
                w.body.as_ref().unwrap(),
                &ev
            )
            .await
            .unwrap(),
        Proof::Invalidated { .. }
    ));
    assert_eq!(
        files(&v2.engine.load(&v2.ns, &v2.table).await.unwrap()).await,
        after
    );
    for (id, v) in ids.iter().zip([2, 1]) {
        let r = v2
            .owner(&format!("SELECT V FROM DB.S.T WHERE RID = '{id}'"))
            .await;
        let values: Vec<i64> = r
            .batches
            .iter()
            .flat_map(|b| b.column(0).as_primitive::<Int64Type>().values().to_vec())
            .collect();
        assert_eq!(values, [v]);
    }
    eprintln!("v2: 2 distinct ids, 1 rewritten file, both ids preserved after update and fence");
}

#[tokio::test]
#[ignore = "1A-05 row identity measurement"]
async fn row_identity_legacy_schema() {
    let old = fixture(&[("V", "BIGINT")]).await.expect("local catalog");
    old.owner("INSERT INTO DB.S.T VALUES (1), (1)").await;
    let before = old
        .engine
        .current_version(&old.ns, &old.table)
        .await
        .unwrap();
    let change = old
        .engine
        .prepare_add_column(
            &old.ns,
            &old.table,
            &ColumnSpec {
                name: "RID".into(),
                logical_type: "VARCHAR".into(),
                nullable: true,
            },
            before.schema_id,
            evidence(),
        )
        .await
        .unwrap();
    assert_eq!(
        old.engine
            .send_body(&old.ns, &old.table, &change.body, None)
            .await
            .unwrap()
            .status,
        200
    );
    let after = old
        .engine
        .current_version(&old.ns, &old.table)
        .await
        .unwrap();
    assert_eq!(before.snapshot_id, after.snapshot_id);
    let r = old.owner("SELECT V FROM DB.S.T WHERE RID IS NULL").await;
    assert_eq!(
        r.batches.iter().map(RecordBatch::num_rows).sum::<usize>(),
        2
    );
}

#[tokio::test]
async fn row_identity_field_is_physical_and_user_names_remain_available() {
    let Some(f) =
        fixture_with_identity(&[("SHIROKUMA_ROW_ID", "BIGINT"), ("V", "BIGINT")], true).await
    else {
        return;
    };
    let t = f.engine.load(&f.ns, &f.table).await.unwrap();
    let metadata = t.metadata();
    assert_eq!(metadata.format_version(), iceberg::spec::FormatVersion::V2);
    let id: i32 = metadata.properties()[shirokuma_engine::row_identity::FIELD_ID_PROPERTY]
        .parse()
        .unwrap();
    let schema = metadata.current_schema();
    let hidden = schema
        .as_struct()
        .fields()
        .iter()
        .find(|f| f.id == id)
        .unwrap();
    assert!(hidden.required);
    assert_eq!(hidden.name, "SHIROKUMA_ROW_ID_");
    assert_eq!(
        *hidden.field_type,
        iceberg::spec::Type::Primitive(iceberg::spec::PrimitiveType::String)
    );
    let result = f.owner("SELECT * FROM DB.S.T").await;
    assert_eq!(result.schema.fields().len(), 2);
    f.owner("INSERT INTO DB.S.T VALUES (1, 2) LIMIT 0").await;
    for sql in [
        "SELECT SHIROKUMA_ROW_ID_ FROM DB.S.T",
        "INSERT INTO DB.S.T (SHIROKUMA_ROW_ID_) VALUES ('x')",
    ] {
        assert!(
            f.engine
                .execute(sql, &[f.binding()], Some(evidence()))
                .await
                .is_err(),
            "{sql}"
        );
    }
}

#[tokio::test]
async fn row_identity_insert_checks_logical_rows_before_writing() {
    let Some(f) = fixture_with_identity(
        &[
            ("ID", "BIGINT"),
            ("REGION", "VARCHAR"),
            ("EMAIL", "VARCHAR"),
            ("SALARY", "BIGINT"),
        ],
        true,
    )
    .await
    else {
        return;
    };
    let err = f
        .restricted_run("INSERT INTO DB.S.T VALUES (1,'APAC','a@x',100)")
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::PolicyViolation);
    assert_eq!(f.snapshot().await, None);
    let ok = f
        .restricted_run("INSERT INTO DB.S.T VALUES (1,'JAPAN','a@x',100)")
        .await
        .unwrap();
    assert_eq!(count(&ok), 1);
    // Direct warehouse statements use the same physical assignment and CoW
    // projection as the lease-backed path, even without a client operation ID.
    assert_eq!(count(&f.owner("UPDATE DB.S.T SET SALARY=200").await), 1);
    assert_eq!(
        count(&f.owner("INSERT INTO DB.S.T SELECT * FROM DB.S.T").await),
        1
    );
    assert_eq!(
        count(&f.owner("DELETE FROM DB.S.T WHERE SALARY=200").await),
        2
    );
    assert_eq!(
        count(
            &f.owner("INSERT OVERWRITE INTO DB.S.T VALUES (1,'JAPAN','b@x',50)")
                .await
        ),
        1
    );
}

#[path = "dml/row_ids.rs"]
mod row_id_contract;

#[tokio::test]
async fn string_limits_are_checked_after_conversion_before_any_write() {
    let Some(f) = fixture(&[
        ("ID", "BIGINT"),
        ("LABEL", "VARCHAR(2)"),
        ("TAG", "CHAR(1)"),
    ])
    .await
    else {
        return;
    };
    let mut binding = f.binding();
    binding.string_limits = vec![(3, 1), (2, 2)];
    let bindings = &[binding];
    f.engine.execute(
        "INSERT INTO DB.S.T (TAG, LABEL, ID) VALUES ('鯨', '雪🐻', 1), ('', NULL, 2), (NULL, 'A', 3)",
        bindings, Some(evidence()),
    ).await.unwrap();
    let snapshot = f.snapshot().await;
    for sql in [
        "INSERT INTO DB.S.T VALUES (4, 'ok', 'x'), (5, '雪🐻熊', 'y')",
        "INSERT INTO DB.S.T (LABEL, ID) VALUES (123, 6)",
        "INSERT INTO DB.S.T (TAG) SELECT LABEL FROM DB.S.T",
        "UPDATE DB.S.T SET ID=10, LABEL='abc' WHERE ID=1",
        "UPDATE DB.S.T SET TAG=LABEL",
    ] {
        let error = f
            .engine
            .execute(sql, bindings, Some(evidence()))
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::PolicyViolation, "{sql}: {error}");
        assert_eq!(f.snapshot().await, snapshot, "{sql}");
    }
    assert_eq!(
        pairs(&f.owner("SELECT ID, LABEL FROM DB.S.T").await.batches),
        [(1, "雪🐻".into()), (2, "NULL".into()), (3, "A".into())]
    );
    let mut stale = f.binding();
    stale.string_limits = vec![(99, 1)];
    let error = f
        .engine
        .execute(
            "INSERT INTO DB.S.T VALUES (7, 'z', 'a')",
            &[stale],
            Some(evidence()),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::CatalogVersionChanged);
    assert_eq!(f.snapshot().await, snapshot);
}

#[tokio::test]
async fn string_limits_follow_fields_added_after_internal_row_id() {
    let Some(f) = fixture_with_identity(&[("ID", "BIGINT")], true).await else {
        return;
    };
    let version = f.engine.current_version(&f.ns, &f.table).await.unwrap();
    let add = f
        .engine
        .prepare_add_column(
            &f.ns,
            &f.table,
            &ColumnSpec {
                name: "LABEL".into(),
                logical_type: "VARCHAR(2)".into(),
                nullable: true,
            },
            version.schema_id,
            evidence(),
        )
        .await
        .unwrap();
    assert_eq!(
        f.engine
            .send_body(&f.ns, &f.table, &add.body, None)
            .await
            .unwrap()
            .status,
        200
    );
    let mut binding = f.binding();
    binding.string_limits = vec![(add.added.unwrap().0 as u32, 2)];
    f.engine
        .execute(
            "INSERT INTO DB.S.T VALUES (1,'雪熊')",
            &[binding.clone()],
            Some(evidence()),
        )
        .await
        .unwrap();
    let snapshot = f.snapshot().await;
    let table = f.engine.load(&f.ns, &f.table).await.unwrap();
    let scope = StatementScope {
        bindings: vec![binding],
        ..Default::default()
    };
    let version = f.engine.current_version(&f.ns, &f.table).await.unwrap();
    for sql in [
        "INSERT INTO DB.S.T (LABEL) SELECT '長すぎ'",
        "UPDATE DB.S.T SET LABEL='長すぎ'",
    ] {
        let ev = evidence();
        let prefixes = shirokuma_engine::snapshot::write_prefixes(&table, &ev);
        let error = f
            .engine
            .prepare_with_lease(sql, &scope, Some(ev), Some((&version, &prefixes)))
            .await
            .err()
            .unwrap();
        assert_eq!(error.code, ErrorCode::PolicyViolation, "{sql}: {error}");
        assert_eq!(f.snapshot().await, snapshot);
    }
}

#[tokio::test]
async fn merge_guarded_join_and_ordered_clauses() {
    let Some(f) = governed().await else {
        return;
    };
    let result = f
        .restricted_run(
            "MERGE INTO DB.S.T AS D USING
        (SELECT 1 AS ID UNION ALL SELECT 3 UNION ALL SELECT 5) AS S
        ON D.ID=S.ID AND D.EMAIL='***'
        WHEN MATCHED AND D.ID=3 THEN DELETE
        WHEN MATCHED THEN UPDATE SET D.SALARY=D.SALARY+S.ID
        WHEN NOT MATCHED THEN INSERT (ID, REGION, EMAIL, SALARY) VALUES(S.ID,'JAPAN','new',500)",
        )
        .await
        .unwrap();
    for i in 0..3 {
        assert_eq!(ints(&result.batches, i), [1]);
    }
    assert_eq!(
        pairs(&f.owner("SELECT ID, EMAIL FROM DB.S.T").await.batches),
        [
            (1, "a@x".into()),
            (2, "b@x".into()),
            (4, "d@x".into()),
            (5, "new".into())
        ]
    );
    assert_eq!(
        ints(
            &f.owner("SELECT SALARY FROM DB.S.T WHERE ID=1")
                .await
                .batches,
            0
        ),
        [101]
    );
    f.restricted_run("MERGE INTO DB.S.T USING (SELECT 1 AS ID) S ON DB.S.T.ID=S.ID WHEN MATCHED THEN UPDATE SET EMAIL=T.EMAIL").await.unwrap();
    assert_eq!(
        pairs(
            &f.owner("SELECT ID, EMAIL FROM DB.S.T WHERE ID=1")
                .await
                .batches
        ),
        [(1, "***".into())]
    );
}

#[tokio::test]
async fn merge_rolls_back_duplicate_targets_and_postcheck_failures() {
    let Some(f) = governed().await else {
        return;
    };
    let snapshot = f.snapshot().await;
    for clause in [
        "WHEN MATCHED THEN DELETE WHEN NOT MATCHED THEN INSERT VALUES(S.ID,'APAC','x',1)",
        "WHEN MATCHED THEN UPDATE SET REGION='APAC' WHEN NOT MATCHED THEN INSERT VALUES(S.ID,'JAPAN','x',1)",
    ] {
        let sql = format!(
            "MERGE INTO DB.S.T T USING (SELECT 1 AS ID UNION ALL SELECT 5) S ON T.ID=S.ID {clause}"
        );
        assert_eq!(
            f.restricted_run(&sql).await.unwrap_err().code,
            ErrorCode::PolicyViolation
        );
        assert_eq!(snapshot, f.snapshot().await);
    }
    let dup = "MERGE INTO DB.S.T T USING (SELECT 1 AS ID UNION ALL SELECT 1) S ON T.ID=S.ID WHEN MATCHED THEN UPDATE SET SALARY=1";
    assert_eq!(
        f.restricted_run(dup).await.unwrap_err().code,
        ErrorCode::InvalidParameterValue
    );
    assert_eq!(snapshot, f.snapshot().await);
}

#[tokio::test]
async fn merge_single_key_keeps_unmatched_nulls_and_rolls_back_duplicates() {
    let Some(f) = fixture(&[("ID", "BIGINT"), ("V", "BIGINT")]).await else {
        return;
    };
    f.owner("INSERT INTO DB.S.T VALUES (1, 10), (2, 20)").await;
    f.owner("INSERT INTO DB.S.T VALUES (101, 30), (102, 40)")
        .await;
    let before = f.snapshot().await;
    let duplicate = "MERGE INTO DB.S.T T USING (SELECT 101 AS ID UNION ALL SELECT 101) S
        ON T.ID=S.ID WHEN MATCHED THEN DELETE";
    assert_eq!(
        f.engine
            .execute(duplicate, &[f.binding()], Some(evidence()))
            .await
            .unwrap_err()
            .code,
        ErrorCode::InvalidParameterValue
    );
    assert_eq!(before, f.snapshot().await);
    f.owner(
        "MERGE INTO DB.S.T T USING (SELECT 101 AS ID UNION ALL SELECT 103 UNION ALL SELECT NULL) S
        ON T.ID=S.ID WHEN MATCHED THEN UPDATE SET V=COALESCE(T.V,1/0)+1
        WHEN NOT MATCHED THEN INSERT VALUES(COALESCE(S.ID, 104), 50)",
    )
    .await;
    assert_eq!(
        pairs(&f.owner("SELECT ID,V FROM DB.S.T").await.batches),
        [
            (1, "10".into()),
            (2, "20".into()),
            (101, "31".into()),
            (102, "40".into()),
            (103, "50".into()),
            (104, "50".into())
        ]
    );
}

#[tokio::test]
async fn merge_concurrent_commits_require_the_same_parent() {
    let Some(f) = fixture(&[("ID", "BIGINT")]).await else {
        return;
    };
    let scope = StatementScope {
        bindings: vec![f.binding()],
        ..Default::default()
    };
    for competing in [
        "MERGE INTO DB.S.T T USING (SELECT 1 AS ID) S ON T.ID=S.ID WHEN MATCHED THEN UPDATE SET ID=20",
        "INSERT OVERWRITE INTO DB.S.T SELECT 20",
    ] {
        f.owner("INSERT OVERWRITE INTO DB.S.T VALUES (1)").await;
        let sql = "MERGE INTO DB.S.T T USING (SELECT 1 AS ID) S ON T.ID=S.ID WHEN MATCHED THEN UPDATE SET ID=10";
        let Prepared::Write(a) = f
            .engine
            .prepare_scoped(sql, &scope, Some(evidence()))
            .await
            .unwrap()
        else {
            panic!()
        };
        let Prepared::Write(b) = f
            .engine
            .prepare_scoped(competing, &scope, Some(evidence()))
            .await
            .unwrap()
        else {
            panic!()
        };
        let (ra, rb) = tokio::join!(
            f.engine.commit_prepared(&a, None),
            f.engine.commit_prepared(&b, None)
        );
        assert_ne!(ra.is_ok(), rb.is_ok());
        let winner = if ra.is_ok() { 10 } else { 20 };
        assert_eq!(
            ra.err().or(rb.err()).unwrap().code,
            ErrorCode::CommitConflict
        );
        assert_eq!(
            ints(&f.owner("SELECT ID FROM DB.S.T").await.batches, 0),
            [winner]
        );
    }
}

#[tokio::test]
async fn rewrite_spans_disjoint_sequences_and_reuses_untouched_manifest() {
    let Some(f) = fixture_with_identity(&[("ID", "BIGINT"), ("V", "BIGINT")], true).await else {
        return;
    };
    for id in 1..=3 {
        f.owner(&format!("INSERT INTO DB.S.T VALUES ({id}, {id})"))
            .await;
    }
    async fn manifests(f: &Fixture) -> Vec<String> {
        let t = f.engine.load(&f.ns, &f.table).await.unwrap();
        t.manifest_list_reader(t.metadata().current_snapshot().unwrap())
            .load()
            .await
            .unwrap()
            .entries()
            .iter()
            .map(|m| m.manifest_path.clone())
            .collect()
    }
    let before = manifests(&f).await;
    assert_eq!(before.len(), 3);
    let changed = f.owner("UPDATE DB.S.T SET V=V+10 WHERE ID=1 OR ID=3").await;
    assert_eq!(count(&changed), 2);
    let after = manifests(&f).await;
    assert_eq!(before.iter().filter(|m| after.contains(m)).count(), 1);
    let deleted = f.owner("DELETE FROM DB.S.T WHERE ID=3").await;
    assert_eq!(count(&deleted), 1);
    let rows = f.owner("SELECT ID,V FROM DB.S.T").await;
    assert_eq!(
        pairs(&rows.batches),
        vec![(1, "11".into()), (2, "2".into())]
    );
    // The surviving rows now come from a rewrite and an older untouched INSERT.
    f.owner(
        "MERGE INTO DB.S.T T USING (SELECT 1 AS ID UNION ALL SELECT 2) S
        ON T.ID=S.ID WHEN MATCHED THEN UPDATE SET V=T.V+S.ID",
    )
    .await;
    let rows = f.owner("SELECT ID,V FROM DB.S.T").await;
    assert_eq!(
        pairs(&rows.batches),
        vec![(1, "12".into()), (2, "4".into())]
    );
}
