//! Lakekeeper＋SeaweedFS（deploy/native/compose.yaml）に対する結合テスト（段階0の計画03の受け入れ条件）。
//!
//! `SHIROKUMA_CATALOG_URI` が設定されていなければ、何もせずに終わる。
//!
//! ```bash
//! deploy/native/up.sh
//! source deploy/native/env.sh
//! cargo test -p shirokuma-engine --test catalog -- --nocapture
//! ```

use datafusion::arrow::array::{Array, AsArray, Int64Array, RecordBatch};
use datafusion::arrow::datatypes::Int64Type;
use serde_json::json;
use shirokuma_core::id::{ObjectId, OperationId};
use shirokuma_engine::error::ErrorCode;
use shirokuma_engine::physical::{namespace_name, table_name};
use shirokuma_engine::{Binding, ColumnSpec, Engine, EngineConfig, Evidence, StatementResult};

fn config() -> Option<EngineConfig> {
    if std::env::var("SHIROKUMA_CATALOG_URI").is_err() {
        eprintln!("SHIROKUMA_CATALOG_URI is not set; skipping catalog tests");
        return None;
    }
    Some(EngineConfig::from_env().unwrap())
}

fn fresh_id() -> u128 {
    uuid::Uuid::now_v7().as_u128()
}

fn evidence(child: u32) -> Evidence {
    Evidence {
        operation: OperationId(fresh_id()),
        child,
    }
}

struct Fixture {
    engine: Engine,
    ns: String,
    table: String,
}

async fn fixture(columns: &[(&str, &str)]) -> Option<Fixture> {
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
        .create_table(&ns, &table, &cols, evidence(0))
        .await
        .unwrap();
    Some(Fixture { engine, ns, table })
}

impl Fixture {
    fn binding(&self, name: &str) -> Binding {
        Binding {
            history: None,
            frozen: None,
            string_limits: vec![],
            timestamp_zones: vec![],
            variant_columns: vec![],
            column_types: vec![],
            name: name.to_string(),
            namespace: self.ns.clone(),
            table: self.table.clone(),
            snapshot_id: None,
            schema_id: None,
            policies: None,
        }
    }

    async fn run(&self, sql: &str) -> StatementResult {
        self.engine
            .execute(sql, &[self.binding("DB.S.T")], Some(evidence(1)))
            .await
            .unwrap()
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

#[tokio::test]
async fn create_insert_select_and_read_again_after_restart() {
    let Some(f) = fixture(&[("ID", "BIGINT"), ("NAME", "VARCHAR")]).await else {
        return;
    };
    let ins = f
        .run("INSERT INTO DB.S.T VALUES (1, 'a'), (2, 'b'), (3, 'c')")
        .await;
    assert_eq!(
        ins.batches[0]
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .unwrap()
            .value(0),
        3
    );
    let snapshot = ins.committed_snapshot.unwrap();

    let sel = f.run("SELECT ID, NAME FROM DB.S.T").await;
    assert_eq!(ints(&sel.batches, 0), vec![1, 2, 3]);
    assert_eq!(sel.pinned[0].1.snapshot_id, Some(snapshot));

    // コミットのsummaryに証跡が残る（仕様書 §3.6.3）。
    let table = f.engine.load(&f.ns, &f.table).await.unwrap();
    let summary = &table
        .metadata()
        .current_snapshot()
        .unwrap()
        .summary()
        .additional_properties;
    assert!(
        summary.keys().any(|k| k.starts_with("shirokuma.op.")),
        "{summary:?}"
    );

    // 再起動: 新しいエンジン（状態を持たない）から、Iceberg経由で同じ結果を読める。
    drop(f.engine);
    let engine = Engine::connect(&config().unwrap()).await.unwrap();
    let b = Binding {
        history: None,
        frozen: None,
        string_limits: vec![],
        timestamp_zones: vec![],
        variant_columns: vec![],
        column_types: vec![],
        name: "DB.S.T".into(),
        namespace: f.ns.clone(),
        table: f.table.clone(),
        snapshot_id: None,
        schema_id: None,
        policies: None,
    };
    let again = engine
        .execute("SELECT ID FROM DB.S.T", &[b], None)
        .await
        .unwrap();
    assert_eq!(ints(&again.batches, 0), vec![1, 2, 3]);
}

#[tokio::test]
async fn a_statement_reads_the_snapshot_pinned_at_its_start() {
    let Some(f) = fixture(&[("ID", "BIGINT")]).await else {
        return;
    };
    f.run("INSERT INTO DB.S.T VALUES (1), (2)").await;
    // 文の開始時に固定する。
    let pinned = f.engine.pin(&f.binding("DB.S.T")).await.unwrap();
    // 実行の前に、別のコミットが入る。
    f.run("INSERT INTO DB.S.T VALUES (3)").await;
    let r = f
        .engine
        .execute_with("SELECT ID FROM DB.S.T", &[("DB.S.T".into(), pinned)], None)
        .await
        .unwrap();
    assert_eq!(
        ints(&r.batches, 0),
        vec![1, 2],
        "開始時のスナップショットの結果"
    );
    // 次の文は新しいスナップショットを読む。
    assert_eq!(
        ints(&f.run("SELECT ID FROM DB.S.T").await.batches, 0),
        vec![1, 2, 3]
    );
}

#[tokio::test]
async fn renaming_a_column_affects_only_statements_started_after_it() {
    let Some(f) = fixture(&[("ID", "BIGINT"), ("AMOUNT", "BIGINT")]).await else {
        return;
    };
    f.run("INSERT INTO DB.S.T VALUES (1, 10), (2, 20)").await;
    let before = f.engine.pin(&f.binding("DB.S.T")).await.unwrap();
    let old_schema = before.version().schema_id;
    let snapshot = before.version().snapshot_id;

    // データを書かずに列だけを改名する（スナップショットは変わらない）。
    let (_, after) = f
        .engine
        .rename_column(&f.ns, &f.table, "AMOUNT", "TOTAL", old_schema, evidence(2))
        .await
        .unwrap();
    assert_eq!(after.snapshot_id, snapshot, "メタデータだけの変更");
    assert_ne!(after.schema_id, old_schema);

    // 開始済みの文は古い定義で完了する。
    let r = f
        .engine
        .execute_with(
            "SELECT AMOUNT FROM DB.S.T",
            &[("DB.S.T".into(), before)],
            None,
        )
        .await
        .unwrap();
    assert_eq!(ints(&r.batches, 0), vec![10, 20]);
    // 次の文は新しい定義で完了する（古い名前は見つからない）。
    assert_eq!(
        ints(&f.run("SELECT TOTAL FROM DB.S.T").await.batches, 0),
        vec![10, 20]
    );
    let err = f
        .engine
        .execute("SELECT AMOUNT FROM DB.S.T", &[f.binding("DB.S.T")], None)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::SyntaxError, "{err}");

    // メタデータだけの変更の証跡は、テーブルのプロパティに残る。
    let table = f.engine.load(&f.ns, &f.table).await.unwrap();
    assert!(
        table
            .metadata()
            .properties()
            .values()
            .any(|v| v.starts_with("rename-column"))
    );

    // 期待するschema IDが古ければ、改名しない。
    let err = f
        .engine
        .rename_column(&f.ns, &f.table, "TOTAL", "X", old_schema, evidence(3))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::CatalogVersionChanged);
}

#[tokio::test]
async fn a_lost_create_response_is_recovered_by_name_and_evidence() {
    let Some(cfg) = config() else {
        return;
    };
    let engine = Engine::connect(&cfg).await.unwrap();
    let ns = namespace_name(ObjectId(fresh_id()));
    let table = table_name(ObjectId(fresh_id()));
    let ev = evidence(0);
    let cols = [ColumnSpec {
        name: "ID".into(),
        logical_type: "BIGINT".into(),
        nullable: true,
    }];
    // 最初の応答を落とした（受け取らなかった）とみなす。
    let _ = engine.create_table(&ns, &table, &cols, ev).await;
    let found = engine.find_created(&ns, &table, ev).await.unwrap();
    assert!(
        found.is_some(),
        "作成の要求に含めた印でテーブルを見つけられる"
    );
    // 別の操作の印では見つからない（取り違えない）。
    assert!(
        engine
            .find_created(&ns, &table, evidence(0))
            .await
            .unwrap()
            .is_none()
    );
    // 作っていない物理名では見つからない。
    let missing = table_name(ObjectId(fresh_id()));
    assert!(
        engine
            .find_created(&ns, &missing, ev)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn the_catalog_advertises_idempotency_and_replays_a_commit() {
    let Some(f) = fixture(&[("ID", "BIGINT")]).await else {
        return;
    };
    let lifetime = f.engine.idempotency_key_lifetime().map(String::from);
    eprintln!("idempotency-key-lifetime: {lifetime:?}");
    assert!(
        lifetime.is_some(),
        "Lakekeeperは /v1/config で冪等キーを広告する"
    );

    // 同じ冪等キーでプロパティの更新を2回送り、再送で返る応答の種類を採る（計画05bで使う）。
    let table = f.engine.load(&f.ns, &f.table).await.unwrap();
    let uuid = table.metadata().uuid().to_string();
    let ev = evidence(5);
    let requirements = json!([{ "type": "assert-table-uuid", "uuid": uuid }]);
    let updates = json!([{ "action": "set-properties", "updates": { ev.key(): "probe" } }]);
    let key = ev.idempotency_key();
    let first = f
        .engine
        .resend_commit(&f.ns, &f.table, requirements.clone(), updates.clone(), &key)
        .await
        .unwrap();
    let second = f
        .engine
        .resend_commit(&f.ns, &f.table, requirements.clone(), updates.clone(), &key)
        .await
        .unwrap();
    eprintln!(
        "idempotent replay: first={} second={}",
        first.status, second.status
    );
    assert!((200..300).contains(&first.status), "{}", first.body);
    assert!(
        (200..300).contains(&second.status),
        "再送は成功として返る: {}",
        second.body
    );
    // 同じキーで違う本文を送ると、拒否されるか、元の結果が返る（どちらかを記録する）。
    let other = json!([{ "action": "set-properties", "updates": { ev.key(): "different" } }]);
    let third = f
        .engine
        .resend_commit(&f.ns, &f.table, requirements, other, &key)
        .await
        .unwrap();
    eprintln!(
        "same key, different body: status={} body={}",
        third.status, third.body
    );
    let after = f.engine.load(&f.ns, &f.table).await.unwrap();
    eprintln!(
        "property after replay: {:?}",
        after.metadata().properties().get(&ev.key())
    );
}

#[tokio::test]
async fn result_schema_reflects_the_numeric_rules() {
    let Some(f) = fixture(&[("ID", "BIGINT")]).await else {
        return;
    };
    f.run("INSERT INTO DB.S.T VALUES (1), (2)").await;
    let r = f
        .run("SELECT ID, SUM(ID) AS S FROM DB.S.T GROUP BY ID ORDER BY ID")
        .await;
    let expected = datafusion::arrow::datatypes::DataType::Decimal128(38, 0);
    assert_eq!(r.schema.field(1).data_type(), &expected, "返すスキーマ");
    assert_eq!(
        r.batches[0].schema().field(1).data_type(),
        &expected,
        "データ"
    );
}

#[tokio::test]
async fn insert_rejects_unknown_or_duplicate_target_columns() {
    let Some(f) = fixture(&[("ID", "BIGINT"), ("NAME", "VARCHAR")]).await else {
        return;
    };
    for sql in [
        "INSERT INTO DB.S.T (TYPO) VALUES (42)",
        "INSERT INTO DB.S.T (ID, ID) VALUES (1, 2)",
    ] {
        let err = f
            .engine
            .execute(sql, &[f.binding("DB.S.T")], Some(evidence(1)))
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::SyntaxError, "{sql}: {err}");
    }
    // 何もコミットされていない。
    let v = f.engine.current_version(&f.ns, &f.table).await.unwrap();
    assert_eq!(v.snapshot_id, None);
    // 一部の列だけを指定すれば、残りはNULL。
    f.run("INSERT INTO DB.S.T (NAME) VALUES ('x')").await;
    let r = f
        .run("SELECT COUNT(*) AS C FROM DB.S.T WHERE ID IS NULL")
        .await;
    assert_eq!(ints(&r.batches, 0), vec![1]);
}

#[tokio::test]
async fn retrying_a_rename_whose_response_was_lost_succeeds() {
    let Some(f) = fixture(&[("ID", "BIGINT"), ("AMOUNT", "BIGINT")]).await else {
        return;
    };
    let schema_id = f
        .engine
        .current_version(&f.ns, &f.table)
        .await
        .unwrap()
        .schema_id;
    let ev = evidence(7);
    let (_, first) = f
        .engine
        .rename_column(&f.ns, &f.table, "AMOUNT", "TOTAL", schema_id, ev)
        .await
        .unwrap();
    // 応答を受け取れなかったとみなし、同じ操作ID・子要求IDで再試行する。
    let (replay, again) = f
        .engine
        .rename_column(&f.ns, &f.table, "AMOUNT", "TOTAL", schema_id, ev)
        .await
        .unwrap();
    assert_eq!(again, first, "同じ版に決着する");
    assert!(replay.body.get("completed-by-evidence").is_some());
    // 別の操作なら、元の列名がないのでエラー。
    let err = f
        .engine
        .rename_column(&f.ns, &f.table, "AMOUNT", "TOTAL", schema_id, evidence(8))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::ObjectNotFound);
}

#[tokio::test]
async fn insert_converts_values_strictly_and_applies_numeric_rules() {
    let Some(f) = fixture(&[("ID", "BIGINT"), ("RATIO", "NUMBER(38,6)")]).await else {
        return;
    };
    let err = f
        .engine
        .execute(
            "INSERT INTO DB.S.T VALUES ('not-a-number', 1)",
            &[f.binding("DB.S.T")],
            Some(evidence(1)),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidValueForType, "{err}");
    assert_eq!(
        f.engine
            .current_version(&f.ns, &f.table)
            .await
            .unwrap()
            .snapshot_id,
        None,
        "何もコミットしない"
    );
    // 引用符付きの列名は、引用符を外した値で比べる。整数の除算は NUMBER(38,6)。
    f.run("INSERT INTO DB.S.T (\"ID\", RATIO) VALUES (1, 1 / 2)")
        .await;
    let r = f
        .run("SELECT CAST(RATIO * 1000000 AS BIGINT) AS M FROM DB.S.T")
        .await;
    assert_eq!(ints(&r.batches, 0), vec![500_000]);
}

#[tokio::test]
async fn a_rename_retry_returns_its_own_version_even_after_later_renames() {
    let Some(f) = fixture(&[("ID", "BIGINT"), ("AMOUNT", "BIGINT")]).await else {
        return;
    };
    let s0 = f
        .engine
        .current_version(&f.ns, &f.table)
        .await
        .unwrap()
        .schema_id;
    let a = evidence(9);
    let (_, va) = f
        .engine
        .rename_column(&f.ns, &f.table, "AMOUNT", "TOTAL", s0, a)
        .await
        .unwrap();
    let (_, vb) = f
        .engine
        .rename_column(&f.ns, &f.table, "TOTAL", "X", va.schema_id, evidence(10))
        .await
        .unwrap();
    assert_ne!(va.schema_id, vb.schema_id);
    // A の応答を失って再試行しても、A のコミットの版が返る（B の版ではない）。
    let (_, again) = f
        .engine
        .rename_column(&f.ns, &f.table, "AMOUNT", "TOTAL", s0, a)
        .await
        .unwrap();
    assert_eq!(again, va);
}

#[tokio::test]
async fn insert_target_may_be_written_with_quoted_identifiers() {
    let Some(f) = fixture(&[("ID", "BIGINT")]).await else {
        return;
    };
    f.run("INSERT INTO \"DB\".\"S\".\"T\" VALUES (42)").await;
    let r = f.run("SELECT ID FROM DB.S.T").await;
    assert_eq!(ints(&r.batches, 0), vec![42]);
}

#[tokio::test]
async fn insert_checks_column_count_even_when_the_source_is_empty() {
    let Some(f) = fixture(&[("ID", "BIGINT")]).await else {
        return;
    };
    let err = f
        .engine
        .execute(
            "INSERT INTO DB.S.T SELECT 1, 2 WHERE FALSE",
            &[f.binding("DB.S.T")],
            Some(evidence(1)),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::SyntaxError, "{err}");
    // 列の数が合っていて0行なら、成功して何もコミットしない。
    let ok = f.run("INSERT INTO DB.S.T SELECT 1 WHERE FALSE").await;
    assert_eq!(ok.committed_snapshot, None);
    assert_eq!(
        f.engine
            .current_version(&f.ns, &f.table)
            .await
            .unwrap()
            .snapshot_id,
        None
    );
}

#[tokio::test]
async fn policies_apply_to_pinned_iceberg_tables() {
    use shirokuma_engine::{
        BindingPolicies, MaskSpec, PolicyArg, RowAccessSpec, SecurityContext, StatementScope,
    };
    let Some(f) = fixture(&[
        ("ID", "BIGINT"),
        ("REGION", "VARCHAR"),
        ("EMAIL", "VARCHAR"),
    ])
    .await
    else {
        return;
    };
    f.run("INSERT INTO DB.S.T VALUES (1, 'JAPAN', 'a@x'), (2, 'APAC', 'b@x'), (3, 'JAPAN', 'c@x')")
        .await;
    let mut b = f.binding("DB.S.T");
    b.policies = Some(BindingPolicies {
        row_access: Some(RowAccessSpec {
            policy: "P".into(),
            body: "row_region = 'JAPAN'".into(),
            args: vec![PolicyArg {
                name: "row_region".into(),
                column: "REGION".into(),
            }],
            visible: false,
        }),
        masks: vec![MaskSpec {
            policy: "M".into(),
            column: "EMAIL".into(),
            body: "CASE WHEN IS_ROLE_IN_SESSION('PII') THEN val ELSE '***' END".into(),
            args: vec![PolicyArg {
                name: "val".into(),
                column: "EMAIL".into(),
            }],
            visible: false,
        }],
        mapping: vec![],
    });
    let scope = StatementScope {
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
            user: "U".into(),
            role: "ANALYST".into(),
            roles: vec!["ANALYST".into()],
        },
    };
    let r = f
        .engine
        .execute_scoped(
            "SELECT ID, EMAIL FROM DB.S.T WHERE EMAIL = 'a@x' OR ID > 0",
            &scope,
            None,
        )
        .await
        .unwrap();
    assert_eq!(ints(&r.batches, 0), vec![1, 3]);
    // 書き込み後の検査（計画05a）: 見えない範囲の行は入れられない。
    let err = f
        .engine
        .execute_scoped(
            "INSERT INTO DB.S.T VALUES (9, 'APAC', 'z')",
            &scope,
            Some(evidence(1)),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::PolicyViolation);
    // EXPLAIN も同じ経路で、内側を伏せる。
    let r = f
        .engine
        .execute_scoped("EXPLAIN SELECT ID FROM DB.S.T", &scope, None)
        .await
        .unwrap();
    let col = r.batches[0]
        .column(0)
        .as_any()
        .downcast_ref::<datafusion::arrow::array::StringArray>()
        .unwrap();
    let text: Vec<&str> = (0..col.len()).map(|i| col.value(i)).collect();
    assert!(
        text.iter().any(|l| l.contains("policy applied")),
        "{text:?}"
    );
    assert!(!text.iter().any(|l| l.contains("JAPAN")), "{text:?}");
}

#[tokio::test]
async fn protected_insert_targets_are_matched_by_identifier_value() {
    use shirokuma_engine::{BindingPolicies, PolicyArg, RowAccessSpec, StatementScope};
    let Some(f) = fixture(&[("ID", "BIGINT")]).await else {
        return;
    };
    let mut b = f.binding("T\"Q");
    b.policies = Some(BindingPolicies {
        row_access: Some(RowAccessSpec {
            policy: "P".into(),
            body: "i > 0".into(),
            args: vec![PolicyArg {
                name: "i".into(),
                column: "ID".into(),
            }],
            visible: false,
        }),
        masks: vec![],
        mapping: vec![],
    });
    let scope = StatementScope {
        bindings: vec![b],
        ..Default::default()
    };
    // 引用符を含む名前でも、保護の判定（書き込み後の検査）は書き込みと同じ名前で行う。
    let err = f
        .engine
        .execute_scoped(
            "INSERT INTO \"T\"\"Q\" VALUES (0)",
            &scope,
            Some(evidence(1)),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::PolicyViolation, "{err}");
    assert_eq!(
        f.engine
            .current_version(&f.ns, &f.table)
            .await
            .unwrap()
            .snapshot_id,
        None
    );
}

#[tokio::test]
async fn explain_runs_queries_only() {
    use shirokuma_engine::StatementScope;
    let Some(f) = fixture(&[("ID", "BIGINT")]).await else {
        return;
    };
    let scope = StatementScope {
        bindings: vec![f.binding("DB.S.T")],
        ..Default::default()
    };
    for sql in [
        "EXPLAIN ANALYZE COPY (SELECT 1) TO '/tmp/shirokuma-should-not-exist.parquet' STORED AS PARQUET",
        "EXPLAIN ANALYZE INSERT INTO DB.S.T VALUES (1)",
    ] {
        let err = f
            .engine
            .execute_scoped(sql, &scope, Some(evidence(1)))
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::FeatureNotSupported, "{sql}: {err}");
    }
    assert!(!std::path::Path::new("/tmp/shirokuma-should-not-exist.parquet").exists());
    assert_eq!(
        f.engine
            .current_version(&f.ns, &f.table)
            .await
            .unwrap()
            .snapshot_id,
        None
    );
}

#[tokio::test]
async fn pinned_versions_include_view_and_mapping_dependencies() {
    use shirokuma_engine::{
        BindingPolicies, PolicyArg, RowAccessSpec, StatementScope, ViewBinding,
    };
    let Some(f) = fixture(&[("ID", "BIGINT")]).await else {
        return;
    };
    f.run("INSERT INTO DB.S.T VALUES (1), (2)").await;
    let mut inner = f.binding("DB.S.T");
    inner.policies = Some(BindingPolicies {
        row_access: Some(RowAccessSpec {
            policy: "P".into(),
            body: "EXISTS (SELECT 1 FROM DB.S.MAP m WHERE m.ID = i)".into(),
            args: vec![PolicyArg {
                name: "i".into(),
                column: "ID".into(),
            }],
            visible: false,
        }),
        masks: vec![],
        mapping: vec![f.binding("DB.S.MAP")],
    });
    let scope = StatementScope {
        bindings: vec![],
        streams: vec![],
        stages: vec![],
        views: vec![ViewBinding {
            saved: None,
            metadata: None,
            name: "DB.S.V".into(),
            sql: "SELECT ID FROM DB.S.T".into(),
            secure: false,
            visible: false,
            bindings: vec![inner],
            views: vec![],
            column_types: vec![],
            row_access: None,
            row_access_mapping: vec![],
        }],
        security: Default::default(),
    };
    let r = f
        .engine
        .execute_scoped("SELECT ID FROM DB.S.V", &scope, None)
        .await
        .unwrap();
    assert_eq!(ints(&r.batches, 0), vec![1, 2]);
    let names: Vec<&str> = r.pinned.iter().map(|(n, _)| n.as_str()).collect();
    assert!(names.contains(&"DB.S.V > DB.S.T"), "{names:?}");
    assert!(
        names.iter().any(|n| n.contains("policy mapping DB.S.MAP")),
        "{names:?}"
    );
    assert!(r.pinned.iter().all(|(_, v)| v.snapshot_id.is_some()));
}

/// 導出表とCTEの列の別名（`AS x (a, b)`）で、大文字の列名を参照できる（DataFusion 54 は列の別名を当てるときに
/// 内側の列名を小文字にしてしまうので、エンジンが選択項目の別名に書き換える。TPC-HのQ13の形）。
#[tokio::test]
async fn column_alias_lists_keep_upper_case_names() {
    let Some(f) = fixture(&[("ID", "BIGINT"), ("NAME", "VARCHAR")]).await else {
        return;
    };
    f.run("INSERT INTO DB.S.T VALUES (1, 'a'), (2, 'b'), (2, 'c')")
        .await;
    let r = f
        .run(
            r#"SELECT "K", "N" FROM (SELECT "ID", count(*) FROM DB.S.T GROUP BY "ID") AS "X" ("K", "N") ORDER BY "K""#,
        )
        .await;
    assert_eq!(ints(&r.batches, 0), vec![1, 2]);
    assert_eq!(ints(&r.batches, 1), vec![1, 2]);
    let r = f
        .run(r#"WITH "C" ("K") AS (SELECT "ID" FROM DB.S.T) SELECT "K" FROM "C" ORDER BY "K""#)
        .await;
    assert_eq!(ints(&r.batches, 0), vec![1, 2, 2]);
    // 集合演算でも、最初の枝の選択項目に別名を付ける。
    let r = f
        .run(
            r#"SELECT "K" FROM (SELECT "ID" FROM DB.S.T UNION ALL SELECT "ID" FROM DB.S.T) AS "X" ("K") ORDER BY "K""#,
        )
        .await;
    assert_eq!(ints(&r.batches, 0), vec![1, 1, 2, 2, 2, 2]);
    // 内側の ORDER BY・GROUP BY・HAVING が参照する別名は、そのまま残る。
    let r = f
        .run(
            r#"SELECT "K" FROM (SELECT "ID" AS "A" FROM DB.S.T GROUP BY "A" HAVING "A" > 1 ORDER BY "A") AS "X" ("K")"#,
        )
        .await;
    assert_eq!(ints(&r.batches, 0), vec![2]);
    let r = f
        .run(r#"SELECT "k" FROM (SELECT 1 AS "a" ORDER BY "a") AS "x" ("k")"#)
        .await;
    assert_eq!(ints(&r.batches, 0), vec![1]);
    // 同じ名前の列を2つ選んでも、別々の名前を付けられる。
    let r = f
        .run(
            r#"SELECT "P", "Q" FROM (SELECT "ID", "ID" + 10 FROM DB.S.T WHERE "ID" = 1) AS "X" ("P", "Q")"#,
        )
        .await;
    assert_eq!(ints(&r.batches, 0), vec![1]);
    assert_eq!(ints(&r.batches, 1), vec![11]);
    // 集合演算の ORDER BY が、別名のない列の暗黙の名前を参照していても、その名前は変わらない。
    let r = f
        .run(
            r#"SELECT "k" FROM (SELECT "a" FROM (SELECT 2 AS "a") AS "t" UNION ALL SELECT 1 AS "a" ORDER BY "a" LIMIT 1) AS "x" ("k")"#,
        )
        .await;
    assert_eq!(ints(&r.batches, 0), vec![1]);
    // 新しく付ける別名は、既存の出力の名前と重ならない。
    let r = f
        .run(r#"SELECT "k", "l" FROM (SELECT 1, 2 AS "__shirokuma_c0") AS "x" ("k", "l")"#)
        .await;
    assert_eq!(ints(&r.batches, 0), vec![1]);
    assert_eq!(ints(&r.batches, 1), vec![2]);
    // 選択していない入力の列で並べ替えても、新しい別名がその列を隠さない。
    let r = f
        .run(
            r#"SELECT "k" FROM (SELECT -"a" FROM (SELECT 1 AS "a", 1 AS "__shirokuma_c0" UNION ALL SELECT 2, 2) AS "t" ORDER BY "__shirokuma_c0" LIMIT 1) AS "x" ("k")"#,
        )
        .await;
    assert_eq!(ints(&r.batches, 0), vec![-1]);
    // 名前で揃える集合演算は書き換えない（最初の枝だけ名前を変えると、揃え方が変わる）。両方の枝の行が
    // 同じ列にそろって返る。
    let r = f
        .run(
            r#"SELECT count("k") FROM (SELECT "ID" AS "a" FROM DB.S.T UNION ALL BY NAME SELECT "ID" AS "a" FROM DB.S.T) AS "x" ("k")"#,
        )
        .await;
    assert_eq!(ints(&r.batches, 0), vec![6]);
}

#[tokio::test]
async fn ctas_reopens_an_empty_input_after_a_later_insert() {
    let Some(f) = fixture(&[("ID", "BIGINT")]).await else {
        return;
    };
    let scope = shirokuma_engine::StatementScope {
        bindings: vec![f.binding("DB.S.T")],
        ..Default::default()
    };
    let plan = f
        .engine
        .plan_ctas("SELECT * FROM DB.S.T".into(), scope)
        .await
        .unwrap();
    assert_eq!(plan.columns[0].logical_type, "BIGINT");
    f.run("INSERT INTO DB.S.T VALUES (9)").await;
    let result = f
        .engine
        .execute_scoped(&plan.sql, &plan.scope, None)
        .await
        .unwrap();
    assert_eq!(
        result.batches.iter().map(|b| b.num_rows()).sum::<usize>(),
        0
    );
}

#[tokio::test]
async fn time_travel_uses_the_snapshot_instant_and_preserves_an_empty_parent() {
    use shirokuma_contracts::scope::{HistoricalRead, HistoryPoint};
    let Some(f) = fixture(&[("ID", "BIGINT")]).await else {
        return;
    };
    let first = f
        .run("INSERT INTO DB.S.T VALUES (1)")
        .await
        .committed_snapshot
        .unwrap();
    let second = f
        .run("INSERT INTO DB.S.T VALUES (2)")
        .await
        .committed_snapshot
        .unwrap();
    let table = f.engine.load(&f.ns, &f.table).await.unwrap();
    let at = table
        .metadata()
        .snapshot_by_id(first)
        .unwrap()
        .timestamp_ms();
    let later = table
        .metadata()
        .snapshot_by_id(second)
        .unwrap()
        .timestamp_ms();
    assert!(later > at);
    let point = |text: String, zone: &str| HistoryPoint::Timestamp {
        text,
        timezone: zone.to_owned(),
        format: "AUTO".into(),
    };
    let request = |point, before| {
        let mut b = f.binding("DB.S.T");
        b.history = Some(HistoricalRead {
            schema_timeline: Vec::new(),
            snapshot_visibility: Vec::new(),
            pending_snapshots: Vec::new(),
            started_ms: later + 1000,
            earliest_ms: at - 1000,
            created_ms: at - 100,
            before,
            point,
        });
        b
    };
    let stamp = chrono::DateTime::from_timestamp_millis(at).unwrap();
    let tokyo = stamp
        .with_timezone(&chrono_tz::Asia::Tokyo)
        .format("%Y-%m-%d %H:%M:%S%.3f")
        .to_string();
    let statement = HistoryPoint::Statement {
        table_uuid: table.metadata().uuid().to_string(),
        snapshot_id: first.to_string(),
        parent_snapshot_id: None,
        timestamp_ms: at,
    };
    for (binding, expected) in [
        (
            request(point(stamp.to_rfc3339(), "UTC"), false),
            Some(first),
        ),
        (request(point(tokyo, "Asia/Tokyo"), false), Some(first)),
        (request(point(stamp.to_rfc3339(), "UTC"), true), None),
        (
            request(HistoryPoint::Offset { seconds: -1 }, false),
            Some(second),
        ),
        (
            request(HistoryPoint::Offset { seconds: -1 }, true),
            Some(first),
        ),
        (request(statement.clone(), true), None),
    ] {
        let result = f
            .engine
            .execute("SELECT ID FROM DB.S.T", &[binding], None)
            .await
            .unwrap();
        assert_eq!(result.pinned[0].1.snapshot_id, expected);
        let rows = match expected {
            None => vec![],
            Some(id) if id == first => vec![1],
            _ => vec![1, 2],
        };
        assert_eq!(ints(&result.batches, 0), rows);
    }
    let mut boundary = request(statement, false);
    boundary.history.as_mut().unwrap().earliest_ms = at;
    assert_eq!(
        f.engine.pin(&boundary).await.unwrap().version().snapshot_id,
        Some(first)
    );
    boundary.history.as_mut().unwrap().earliest_ms += 1;
    assert_eq!(
        f.engine.pin(&boundary).await.unwrap_err().code,
        ErrorCode::TimeTravelDataNotAvailable
    );
    let mut missing = request(
        HistoryPoint::Statement {
            table_uuid: table.metadata().uuid().to_string(),
            snapshot_id: second.to_string(),
            parent_snapshot_id: None,
            timestamp_ms: later,
        },
        true,
    );
    assert_eq!(
        f.engine.pin(&missing).await.unwrap_err().code,
        ErrorCode::TimeTravelDataNotAvailable
    );
    missing.history.as_mut().unwrap().point = HistoryPoint::Offset { seconds: -86400 };
    assert_eq!(
        f.engine.pin(&missing).await.unwrap_err().code,
        ErrorCode::TimeTravelDataNotAvailable
    );
}

#[tokio::test]
async fn explain_rewrites_vector_casts_once_and_rejects_direct_internal_calls() {
    let Some(f) = fixture(&[("ID", "BIGINT"), ("V", "VECTOR(FLOAT,3)")]).await else {
        return;
    };
    for sql in [
        "EXPLAIN SELECT CAST('[1,0,0]' AS VECTOR(FLOAT,3))",
        "EXPLAIN ANALYZE SELECT CAST('[1,0,0]' AS VECTOR(FLOAT,3))",
        "EXPLAIN SELECT 1 + 1",
    ] {
        let result = f
            .engine
            .execute(sql, &[f.binding("DB.S.T")], None)
            .await
            .unwrap();
        let rows: usize = result.batches.iter().map(|batch| batch.num_rows()).sum();
        assert!(rows > 0, "{sql}");
    }
    for sql in [
        "EXPLAIN SELECT __lh_vector_cast('[1,0,0]', 3)",
        "EXPLAIN ANALYZE SELECT __lh_vector_cast('[1,0,0]', 3)",
    ] {
        let err = f
            .engine
            .execute(sql, &[f.binding("DB.S.T")], None)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::SyntaxError, "{sql}: {err}");
    }
}
