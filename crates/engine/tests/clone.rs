//! CLONEの3つの方式（段階0の計画06a、仕様書 §7.2）。Lakekeeper＋SeaweedFS に対する結合テスト。
//!
//! 複製元は、削除ファイル（等値削除）・スキーマ進化（列の削除と追加）・パーティション仕様の変更を含む。
//! 各方式で、元と複製先の結果が一致し、それぞれを独立に更新でき、元を回収した後も複製先を読めることを確かめる。
//!
//! `SHIROKUMA_CATALOG_URI` が設定されていなければ、何もせずに終わる。
//!
//! ```bash
//! deploy/native/up.sh
//! source deploy/native/env.sh
//! cargo test -p shirokuma-engine --test clone -- --nocapture
//! ```

use std::sync::Arc;

use datafusion::arrow::array::{Array, ArrayRef, Int64Array, RecordBatch, StringArray};
use datafusion::arrow::util::display::array_value_to_string;
use iceberg::arrow::schema_to_arrow_schema;
use iceberg::spec::{DataFileFormat, Literal, PartitionKey, Struct};
use iceberg::writer::base_writer::data_file_writer::DataFileWriterBuilder;
use iceberg::writer::file_writer::ParquetWriterBuilder;
use iceberg::writer::file_writer::location_generator::{
    DefaultFileNameGenerator, DefaultLocationGenerator,
};
use iceberg::writer::file_writer::rolling_writer::RollingFileWriterBuilder;
use iceberg::writer::{IcebergWriter, IcebergWriterBuilder};
use serde_json::json;
use shirokuma_core::id::{ObjectId, OperationId};
use shirokuma_engine::clone::{CloneMethod, CloneRequest};
use shirokuma_engine::physical::{namespace_name, table_name};
use shirokuma_engine::{Binding, ColumnSpec, Engine, EngineConfig, Evidence};

fn config() -> Option<EngineConfig> {
    if std::env::var("SHIROKUMA_CATALOG_URI").is_err() {
        eprintln!("SHIROKUMA_CATALOG_URI is not set; skipping clone tests");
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

type Row = Vec<String>;

/// 表の全行（ID・REGION・SCOREを文字列にして並べ替えたもの）。
async fn rows(engine: &Engine, ns: &str, table: &str) -> Vec<Row> {
    let r = engine
        .execute(
            "SELECT ID, REGION, SCORE FROM DB.S.T",
            &[Binding::table("DB.S.T", ns, table)],
            None,
        )
        .await
        .unwrap();
    let mut out = Vec::new();
    for b in &r.batches {
        for i in 0..b.num_rows() {
            out.push(
                (0..b.num_columns())
                    .map(|c| {
                        let col = b.column(c);
                        if col.is_null(i) {
                            "NULL".to_string()
                        } else {
                            array_value_to_string(col, i).unwrap()
                        }
                    })
                    .collect(),
            );
        }
    }
    out.sort();
    out
}

fn row(id: i64, region: &str, score: Option<i64>) -> Row {
    vec![
        id.to_string(),
        region.to_string(),
        score
            .map(|s| s.to_string())
            .unwrap_or_else(|| "NULL".into()),
    ]
}

/// 現在のスキーマ（ID・REGION・SCORE）と既定の仕様で、1つの地域の行をデータファイルに書いて追加する。
/// 既定の仕様が分割していれば、REGIONの値をパーティションの値にする。
async fn append(engine: &Engine, ns: &str, table: &str, region: &str, ids: &[i64]) -> i64 {
    let t = engine.load(ns, table).await.unwrap();
    let tm = t.metadata();
    let schema = tm.current_schema().clone();
    let spec = tm.default_partition_spec().as_ref().clone();
    let key = (!spec.is_unpartitioned()).then(|| {
        PartitionKey::new(
            spec.clone(),
            schema.clone(),
            Struct::from_iter([Some(Literal::string(region))]),
        )
    });
    let ev = evidence();
    let parquet = ParquetWriterBuilder::new(Default::default(), schema.clone());
    let rolling = RollingFileWriterBuilder::new_with_default_file_size(
        parquet,
        t.file_io().clone(),
        DefaultLocationGenerator::new(tm).unwrap(),
        DefaultFileNameGenerator::new(
            format!("{:032x}-data", ev.operation.0),
            None,
            DataFileFormat::Parquet,
        ),
    );
    let mut writer = DataFileWriterBuilder::new(rolling)
        .build(key)
        .await
        .unwrap();
    let arrow = Arc::new(schema_to_arrow_schema(&schema).unwrap());
    let n = ids.len();
    let cols: Vec<ArrayRef> = arrow
        .fields()
        .iter()
        .map(|f| -> ArrayRef {
            match f.name().as_str() {
                "ID" => Arc::new(Int64Array::from(ids.to_vec())),
                "REGION" => Arc::new(StringArray::from(vec![region; n])),
                "SCORE" => Arc::new(Int64Array::from(
                    ids.iter().map(|i| i * 10).collect::<Vec<_>>(),
                )),
                other => panic!("unexpected column {other}"),
            }
        })
        .collect();
    writer
        .write(RecordBatch::try_new(arrow, cols).unwrap())
        .await
        .unwrap();
    let files = writer.close().await.unwrap();
    let spec_id = spec.spec_id();
    engine
        .append_data_files(
            ns,
            table,
            files.into_iter().map(|f| (spec_id, f)).collect(),
            ev,
        )
        .await
        .unwrap()
}

struct Source {
    engine: Engine,
    ns: String,
    table: String,
    /// スキーマ進化とパーティション仕様の変更の前のスナップショット（手順3の後）。
    before_evolution: i64,
}

/// 削除ファイル・スキーマ進化・パーティション仕様の変更を含む複製元を作る。
///
/// 1. (ID, NAME, REGION) で作り、3行を入れる（順序番号1）
/// 2. ID=2 の等値削除（順序番号2）
/// 3. ID=2 をもう一度入れる（順序番号3。2の削除より新しいので見える）
/// 4. NAME を消し、SCORE を足す（列IDに欠番ができる）
/// 5. REGION で分割する仕様に変え、分割した行を足す
async fn source() -> Option<Source> {
    let cfg = config()?;
    let engine = Engine::connect(&cfg).await.unwrap();
    let ns = namespace_name(ObjectId(fresh_id()));
    let table = table_name(ObjectId(fresh_id()));
    let cols: Vec<ColumnSpec> = [("ID", "BIGINT"), ("NAME", "VARCHAR"), ("REGION", "VARCHAR")]
        .iter()
        .map(|(n, t)| ColumnSpec {
            name: n.to_string(),
            logical_type: t.to_string(),
            nullable: true,
        })
        .collect();
    engine
        .create_table(&ns, &table, &cols, evidence())
        .await
        .unwrap();
    let b = [Binding::table("DB.S.T", &ns, &table)];
    engine
        .execute(
            "INSERT INTO DB.S.T VALUES (1, 'a', 'east'), (2, 'b', 'west'), (3, 'c', 'east')",
            &b,
            Some(evidence()),
        )
        .await
        .unwrap();
    engine
        .commit_equality_deletes(
            &ns,
            &table,
            "ID",
            Arc::new(Int64Array::from(vec![2])),
            evidence(),
        )
        .await
        .unwrap();
    engine
        .execute(
            "INSERT INTO DB.S.T VALUES (2, 'b2', 'west')",
            &b,
            Some(evidence()),
        )
        .await
        .unwrap();

    let t = engine.load(&ns, &table).await.unwrap();
    let before_evolution = t.metadata().current_snapshot().unwrap().snapshot_id();
    let resp = engine
        .rest()
        .commit(
            &ns,
            &table,
            json!([
                { "type": "assert-table-uuid", "uuid": t.metadata().uuid() },
                { "type": "assert-current-schema-id", "current-schema-id": 0 },
                { "type": "assert-default-spec-id", "default-spec-id": 0 },
            ]),
            json!([
                { "action": "add-schema", "last-column-id": 4, "schema": {
                    "type": "struct", "schema-id": 1, "fields": [
                        { "id": 1, "name": "ID", "required": false, "type": "long" },
                        { "id": 3, "name": "REGION", "required": false, "type": "string" },
                        { "id": 4, "name": "SCORE", "required": false, "type": "long" },
                    ]}},
                { "action": "set-current-schema", "schema-id": -1 },
                { "action": "add-spec", "spec": { "spec-id": 1, "fields": [
                    { "source-id": 3, "field-id": 1000, "name": "REGION", "transform": "identity" },
                ]}},
                { "action": "set-default-spec", "spec-id": -1 },
            ]),
            None,
        )
        .await
        .unwrap();
    assert_eq!(resp.status, 200, "{}", resp.body);
    append(&engine, &ns, &table, "east", &[4]).await;
    Some(Source {
        engine,
        ns,
        table,
        before_evolution,
    })
}

async fn check_method(method: CloneMethod) {
    let Some(src) = source().await else {
        return;
    };
    let e = &src.engine;
    let expected = vec![
        row(1, "east", None),
        row(2, "west", None),
        row(3, "east", None),
        row(4, "east", Some(40)),
    ];
    assert_eq!(rows(e, &src.ns, &src.table).await, expected, "source");

    let target_ns = namespace_name(ObjectId(fresh_id()));
    let target = table_name(ObjectId(fresh_id()));
    let ev = evidence();
    e.clone_table(&CloneRequest {
        source_namespace: src.ns.clone(),
        source_table: src.table.clone(),
        snapshot_id: None,
        target_namespace: target_ns.clone(),
        target_table: target.clone(),
        method,
        evidence: ev,
    })
    .await
    .unwrap();

    // 元と複製先の結果が一致する（削除済みの行が復活せず、後から入れ直した行は消えない）。
    assert_eq!(
        rows(e, &target_ns, &target).await,
        expected,
        "{method:?} clone"
    );

    // 複製先は新しいテーブルUUIDを持ち、証跡は今回の子要求のものだけ。
    let s = e.load(&src.ns, &src.table).await.unwrap();
    let c = e.load(&target_ns, &target).await.unwrap();
    assert_ne!(s.metadata().uuid(), c.metadata().uuid());
    let marks: Vec<&String> = c
        .metadata()
        .properties()
        .keys()
        .filter(|k| k.starts_with("shirokuma."))
        .collect();
    assert_eq!(marks, vec![&ev.key()], "{method:?} properties");

    // 独立に更新できる。
    append(e, &src.ns, &src.table, "west", &[5]).await;
    append(e, &target_ns, &target, "east", &[6]).await;
    let mut src_expected = expected.clone();
    src_expected.push(row(5, "west", Some(50)));
    src_expected.sort();
    let mut clone_expected = expected.clone();
    clone_expected.push(row(6, "east", Some(60)));
    clone_expected.sort();
    assert_eq!(rows(e, &src.ns, &src.table).await, src_expected);
    assert_eq!(rows(e, &target_ns, &target).await, clone_expected);

    // 元を回収しても、複製先を読める。共有するファイルは残り、元だけのファイルは消える。
    let report = e
        .collect_table(&src.ns, &src.table, &[(target_ns.clone(), target.clone())])
        .await
        .unwrap();
    assert!(report.deleted > 0, "{method:?}: {report:?}");
    if method == CloneMethod::Copy {
        assert_eq!(report.shared, 0, "{method:?}: {report:?}");
    } else {
        assert!(report.shared > 0, "{method:?}: {report:?}");
    }
    assert!(e.load(&src.ns, &src.table).await.is_err());
    let fresh = Engine::connect(&config().unwrap()).await.unwrap();
    assert_eq!(
        rows(&fresh, &target_ns, &target).await,
        clone_expected,
        "{method:?} after collecting the source"
    );
    // 回収の後も、複製先を更新できる。
    append(&fresh, &target_ns, &target, "west", &[7]).await;
    assert_eq!(rows(&fresh, &target_ns, &target).await.len(), 6);
}

#[tokio::test]
async fn clone_by_register_table() {
    check_method(CloneMethod::Register).await;
}

#[tokio::test]
async fn clone_by_adding_files() {
    check_method(CloneMethod::AddFiles).await;
}

#[tokio::test]
async fn clone_by_copying_rows() {
    check_method(CloneMethod::Copy).await;
}

/// ファイルを追加する方式で順序番号を揃えると、削除済みの行が復活するか、入れ直した行が消える。
/// 複製元の順序番号を残していることを、マニフェストで確かめる。
#[tokio::test]
async fn adding_files_keeps_the_source_sequence_numbers() {
    let Some(src) = source().await else {
        return;
    };
    let e = &src.engine;
    let target_ns = namespace_name(ObjectId(fresh_id()));
    let target = table_name(ObjectId(fresh_id()));
    e.clone_table(&CloneRequest {
        source_namespace: src.ns.clone(),
        source_table: src.table.clone(),
        snapshot_id: None,
        target_namespace: target_ns.clone(),
        target_table: target.clone(),
        method: CloneMethod::AddFiles,
        evidence: evidence(),
    })
    .await
    .unwrap();
    async fn seqs(e: &Engine, ns: &str, t: &str) -> Vec<(String, i64)> {
        let t = e.load(ns, t).await.unwrap();
        let snap = t.metadata().current_snapshot().unwrap().clone();
        let mut out = Vec::new();
        for mf in t
            .manifest_list_reader(&snap)
            .load()
            .await
            .unwrap()
            .entries()
        {
            for en in t.manifest_reader().read(mf).await.unwrap().entries() {
                if en.is_alive() {
                    out.push((
                        en.data_file().file_path().to_string(),
                        en.sequence_number().unwrap(),
                    ));
                }
            }
        }
        out.sort();
        out
    }
    assert_eq!(
        seqs(e, &src.ns, &src.table).await,
        seqs(e, &target_ns, &target).await
    );
}

/// 表の全行を、指定した列の文字列にして並べ替えたもの。
async fn select(engine: &Engine, ns: &str, table: &str, columns: &str) -> Vec<Row> {
    let r = engine
        .execute(
            &format!("SELECT {columns} FROM DB.S.T"),
            &[Binding::table("DB.S.T", ns, table)],
            None,
        )
        .await
        .unwrap();
    let mut out: Vec<Row> = r
        .batches
        .iter()
        .flat_map(|b| {
            (0..b.num_rows())
                .map(|i| {
                    (0..b.num_columns())
                        .map(|c| array_value_to_string(b.column(c), i).unwrap())
                        .collect()
                })
                .collect::<Vec<Row>>()
        })
        .collect();
    out.sort();
    out
}

async fn clone_into(
    src: &Source,
    method: CloneMethod,
    snapshot_id: Option<i64>,
) -> (String, String) {
    let ns = namespace_name(ObjectId(fresh_id()));
    let table = table_name(ObjectId(fresh_id()));
    src.engine
        .clone_table(&CloneRequest {
            source_namespace: src.ns.clone(),
            source_table: src.table.clone(),
            snapshot_id,
            target_namespace: ns.clone(),
            target_table: table.clone(),
            method,
            evidence: evidence(),
        })
        .await
        .unwrap();
    (ns, table)
}

/// 過去の時点（スキーマ進化の前）を複製すると、3方式とも、その時点のスキーマ（NAMEがありSCOREがない）と行になる。
#[tokio::test]
async fn cloning_a_past_snapshot_restores_its_schema() {
    let Some(src) = source().await else {
        return;
    };
    let expected = vec![
        vec!["1".to_string(), "a".into(), "east".into()],
        vec!["2".to_string(), "b2".into(), "west".into()],
        vec!["3".to_string(), "c".into(), "east".into()],
    ];
    for method in [
        CloneMethod::Register,
        CloneMethod::AddFiles,
        CloneMethod::Copy,
    ] {
        let (ns, t) = clone_into(&src, method, Some(src.before_evolution)).await;
        assert_eq!(
            select(&src.engine, &ns, &t, "ID, NAME, REGION").await,
            expected,
            "{method:?}"
        );
        let c = src.engine.load(&ns, &t).await.unwrap();
        let names: Vec<String> = c
            .metadata()
            .current_schema()
            .as_struct()
            .fields()
            .iter()
            .map(|f| f.name.clone())
            .collect();
        assert_eq!(names, vec!["ID", "NAME", "REGION"], "{method:?}");
    }
}

/// 古いパーティション仕様の元の列が現在のスキーマから消えていても、ファイルを追加する方式で複製できる
/// （マニフェストは、書いた時のスキーマで書き直す）。
#[tokio::test]
async fn adding_files_handles_a_spec_whose_source_column_was_dropped() {
    let Some(cfg) = config() else {
        return;
    };
    let engine = Engine::connect(&cfg).await.unwrap();
    let ns = namespace_name(ObjectId(fresh_id()));
    let table = table_name(ObjectId(fresh_id()));
    let cols: Vec<ColumnSpec> = [("ID", "BIGINT"), ("REGION", "VARCHAR")]
        .iter()
        .map(|(n, t)| ColumnSpec {
            name: n.to_string(),
            logical_type: t.to_string(),
            nullable: true,
        })
        .collect();
    engine
        .create_table(&ns, &table, &cols, evidence())
        .await
        .unwrap();
    let commit = |requirements: serde_json::Value, updates: serde_json::Value| {
        let engine = &engine;
        let (ns, table) = (ns.clone(), table.clone());
        async move {
            let resp = engine
                .rest()
                .commit(&ns, &table, requirements, updates, None)
                .await
                .unwrap();
            assert_eq!(resp.status, 200, "{}", resp.body);
        }
    };
    // REGIONで分割し、分割した行を入れる。
    commit(
        json!([]),
        json!([
            { "action": "add-spec", "spec": { "spec-id": 1, "fields": [
                { "source-id": 2, "field-id": 1000, "name": "REGION", "transform": "identity" },
            ]}},
            { "action": "set-default-spec", "spec-id": -1 },
        ]),
    )
    .await;
    append(&engine, &ns, &table, "east", &[1]).await;
    // 分割をやめ、REGIONを消す。分割した行は古い仕様のまま残る。
    commit(
        json!([]),
        json!([
            { "action": "add-spec", "spec": { "spec-id": 2, "fields": [] } },
            { "action": "set-default-spec", "spec-id": -1 },
            { "action": "add-schema", "last-column-id": 2, "schema": {
                "type": "struct", "schema-id": 1, "fields": [
                    { "id": 1, "name": "ID", "required": false, "type": "long" },
                ]}},
            { "action": "set-current-schema", "schema-id": -1 },
        ]),
    )
    .await;
    append(&engine, &ns, &table, "west", &[2]).await;
    let src = Source {
        engine,
        ns,
        table,
        before_evolution: 0,
    };
    // iceberg-rust 0.11 のスキャンは、このような表を読めない（古い仕様の元の列を現在のスキーマに探す）。
    // そこで、複製できることと、各ファイルが同じ仕様ID・順序番号で複製先に入ることを確かめる。
    let (cns, ct) = clone_into(&src, CloneMethod::AddFiles, None).await;
    let source_files = live_files(&src.engine, &src.ns, &src.table).await;
    assert_eq!(source_files.len(), 2);
    assert_eq!(source_files, live_files(&src.engine, &cns, &ct).await);
}

/// 現在のスナップショットの生きているファイル（パス・仕様ID・順序番号）。
async fn live_files(e: &Engine, ns: &str, t: &str) -> Vec<(String, i32, i64)> {
    let t = e.load(ns, t).await.unwrap();
    let snap = t.metadata().current_snapshot().unwrap().clone();
    let mut out = Vec::new();
    for mf in t
        .manifest_list_reader(&snap)
        .load()
        .await
        .unwrap()
        .entries()
    {
        for en in t.manifest_reader().read(mf).await.unwrap().entries() {
            if en.is_alive() {
                out.push((
                    en.data_file().file_path().to_string(),
                    mf.partition_spec_id,
                    en.sequence_number().unwrap(),
                ));
            }
        }
    }
    out.sort();
    out
}

// §7.4. Only the local test catalog and newly generated physical names.
#[tokio::test]
async fn gc_pending_clone_reader_and_restart() {
    use shirokuma_engine::error::ErrorCode;
    use shirokuma_engine::gc::{Collector, Inventory, Target};
    let Some(cfg) = config() else { return };
    if cfg.s3_endpoint.as_deref() != Some("http://localhost:8333") {
        return;
    }
    let src = source().await.unwrap();
    let e = &src.engine;
    let gc = Collector::new(e, &cfg, "warehouse").unwrap();
    let old = e.load(&src.ns, &src.table).await.unwrap();
    let mut inventory = Inventory {
        generation: 1,
        roots: Default::default(),
        protected_prefixes: vec![],
        targets: vec![Target {
            namespace: src.ns.clone(),
            table: src.table.clone(),
            identity: old.metadata().uuid().to_string(),
            retired: false,
            retain_zero: true,
            cutoff_ms: Some(0),
            pins: Default::default(),
        }],
    };
    let target = table_name(ObjectId(fresh_id()));
    let original = rows(e, &src.ns, &src.table).await;
    let snapshot = old.metadata().current_snapshot_id().unwrap();
    let req = CloneRequest {
        source_namespace: src.ns.clone(),
        source_table: src.table.clone(),
        snapshot_id: Some(snapshot),
        target_namespace: src.ns.clone(),
        target_table: target.clone(),
        method: CloneMethod::Register,
        evidence: evidence(),
    };
    inventory.targets[0].pins.insert(snapshot.to_string());
    let (location, uuid) = e.write_register_metadata(&req).await.unwrap();
    let stale = gc.plan(inventory.clone()).await.unwrap();
    append(e, &src.ns, &src.table, "west", &[5]).await;
    assert_eq!(
        gc.collect(&stale, inventory.clone())
            .await
            .unwrap_err()
            .code,
        ErrorCode::CatalogVersionChanged
    );
    let plan = gc.plan(inventory.clone()).await.unwrap();
    assert_eq!(
        gc.collect(&plan, inventory.clone()).await.unwrap().expired,
        0
    );
    let r = e
        .rest()
        .register_table(&src.ns, &target, &location)
        .await
        .unwrap();
    assert!((200..300).contains(&r.status));
    inventory.targets[0].pins.clear();
    inventory.targets.push(Target {
        table: target.clone(),
        identity: uuid,
        cutoff_ms: None,
        ..inventory.targets[0].clone()
    });
    inventory.generation += 1;
    assert_eq!(rows(e, &src.ns, &target).await, original);
    // Keep the exact old read pinned while its lifetime crosses the cutoff.
    let mut read = Binding::table("DB.S.T", &src.ns, &src.table);
    read.snapshot_id = Some(snapshot);
    let reader = e.pin(&read).await.unwrap();
    let plan = gc.plan(inventory.clone()).await.unwrap();
    assert_eq!(
        gc.collect(&plan, inventory.clone()).await.unwrap_err().code,
        ErrorCode::CatalogVersionChanged
    );
    assert_eq!(select_pinned(e, read).await, 4);
    drop(reader);
    let report = gc.collect(&plan, inventory.clone()).await.unwrap();
    assert!(report.expired > 0);
    assert_eq!(
        e.load(&src.ns, &src.table)
            .await
            .unwrap()
            .metadata()
            .snapshots()
            .len(),
        1
    );
    assert_eq!(rows(e, &src.ns, &target).await, original);
    // Crash after unregister, before sweep. Persist just the roots, never trust
    // the old marks. Resume on a fresh engine including a newly written snapshot.
    inventory.targets[0].retired = true;
    let plan = gc.plan(inventory.clone()).await.unwrap();
    inventory.roots = serde_json::from_slice(&serde_json::to_vec(&plan.roots).unwrap()).unwrap();
    e.rest()
        .drop_table_keep_files(&src.ns, &src.table)
        .await
        .unwrap();
    let fresh = Engine::connect(&cfg).await.unwrap();
    let gc = Collector::new(&fresh, &cfg, "warehouse").unwrap();
    let new_plan = gc.plan(inventory.clone()).await.unwrap();
    let mut next = inventory.clone();
    next.generation += 1;
    assert_eq!(
        gc.collect(&new_plan, next).await.unwrap_err().code,
        ErrorCode::CatalogVersionChanged
    );
    let r = gc.collect(&new_plan, inventory.clone()).await.unwrap();
    assert!(r.deleted > 0);
    assert_eq!(rows(&fresh, &src.ns, &target).await, original);
    let shared = fresh.referenced_files(&src.ns, &target).await.unwrap();
    inventory.targets[1].retired = true;
    let plan = gc.plan(inventory.clone()).await.unwrap();
    let report = gc.collect(&plan, inventory.clone()).await.unwrap();
    assert_eq!(report.unregistered, 1);
    assert_eq!(report.storage_bytes, "0");
    for f in shared {
        assert!(!old.file_io().exists(&f).await.unwrap(), "{f}");
    }
    let plan = gc.plan(inventory.clone()).await.unwrap();
    assert_eq!(gc.collect(&plan, inventory).await.unwrap().deleted, 0);
}

async fn select_pinned(e: &Engine, read: Binding) -> usize {
    e.execute("SELECT ID FROM DB.S.T", &[read], None)
        .await
        .unwrap()
        .batches
        .iter()
        .map(|b| b.num_rows())
        .sum()
}

#[tokio::test]
async fn gc_keeps_the_retention_boundary_and_defers_uncertain_files() {
    use shirokuma_engine::gc::{Collector, Inventory, Target};
    let Some(cfg) = config() else { return };
    if cfg.s3_endpoint.as_deref() != Some("http://localhost:8333") {
        return;
    }
    let src = source().await.unwrap();
    let engine = &src.engine;
    let gc = Collector::new(engine, &cfg, "warehouse").unwrap();
    let t = engine.load(&src.ns, &src.table).await.unwrap();
    let current = t.metadata().current_snapshot().unwrap();
    let parent = current.parent_snapshot_id().unwrap();
    let root = t.metadata().location();
    let leased = format!("{root}/data/pending.parquet");
    let unknown = format!("{root}/metadata/unknown.tmp");
    for path in [&leased, &unknown] {
        t.file_io()
            .new_output(path)
            .unwrap()
            .write(bytes::Bytes::from_static(b"fixture"))
            .await
            .unwrap();
    }
    let mut inv = Inventory {
        generation: 1,
        roots: Default::default(),
        protected_prefixes: vec![format!("{root}/data/pend")],
        targets: vec![Target {
            namespace: src.ns.clone(),
            table: src.table.clone(),
            identity: "different".into(),
            retired: false,
            cutoff_ms: Some(current.timestamp_ms()),
            retain_zero: false,
            pins: Default::default(),
        }],
    };
    assert!(gc.plan(inv.clone()).await.is_err());
    inv.targets[0].identity = t.metadata().uuid().to_string();
    let plan = gc.plan(inv.clone()).await.unwrap();
    let report = gc.collect(&plan, inv.clone()).await.unwrap();
    assert!(report.expired > 0);
    assert!(report.deferred >= 2);
    let after = engine.load(&src.ns, &src.table).await.unwrap();
    assert!(after.metadata().snapshot_by_id(parent).is_some());
    assert_eq!(
        after.metadata().current_snapshot_id(),
        Some(current.snapshot_id())
    );
    assert!(t.file_io().exists(&leased).await.unwrap());
    inv.protected_prefixes.clear();
    let plan = gc.plan(inv.clone()).await.unwrap();
    let report = gc.collect(&plan, inv).await.unwrap();
    assert_eq!(report.expired, 0);
    assert!(!t.file_io().exists(&leased).await.unwrap());
    assert!(t.file_io().exists(&unknown).await.unwrap());
    t.file_io().delete(&unknown).await.unwrap();
}

#[tokio::test]
async fn managed_registration_shares_files_and_preserves_row_identity_after_lost_reply() {
    use shirokuma_contracts::clone::{ClonePlan, CloneStep, CloneTable};
    use shirokuma_engine::row_identity::FIELD_ID_PROPERTY;
    let Some(cfg) = config() else { return };
    let engine = Engine::connect(&cfg).await.unwrap();
    let namespace = namespace_name(ObjectId(fresh_id()));
    let table = table_name(ObjectId(fresh_id()));
    let target = table_name(ObjectId(fresh_id()));
    let cols = [ColumnSpec {
        name: "ID".into(),
        logical_type: "BIGINT".into(),
        nullable: true,
    }];
    let created = evidence();
    engine
        .create_table_with_row_identity(&namespace, &table, &cols, created, true)
        .await
        .unwrap();
    let binding = [Binding::table("DB.S.T", &namespace, &table)];
    engine
        .execute(
            "INSERT INTO DB.S.T VALUES (1),(2)",
            &binding,
            Some(evidence()),
        )
        .await
        .unwrap();
    let request = CloneTable {
        namespace: namespace.clone(),
        target_namespace: namespace.clone(),
        table: table.clone(),
        target: target.clone(),
        schema_id: Some(0),
        history: None,
        evidence: evidence().key(),
    };
    let plan = || async {
        let reply = engine
            .clone_step(CloneStep::Plan {
                table: request.clone(),
            })
            .await
            .unwrap();
        serde_json::from_value::<ClonePlan>(reply["plan"].clone()).unwrap()
    };
    let old = plan().await;
    engine
        .execute("INSERT INTO DB.S.T VALUES (3)", &binding, Some(evidence()))
        .await
        .unwrap();
    assert_eq!(
        engine
            .clone_step(CloneStep::Register {
                table: request.clone(),
                plan: old
            })
            .await
            .unwrap_err()
            .code,
        shirokuma_core::ErrorCode::CatalogVersionChanged
    );
    let planned = plan().await;
    engine
        .clone_step(CloneStep::Register {
            table: request.clone(),
            plan: planned.clone(),
        })
        .await
        .unwrap();
    // Recover from the catalog without reusing the original engine or its response.
    let reopened = Engine::connect(&cfg).await.unwrap();
    assert_eq!(
        reopened
            .clone_step(CloneStep::Inspect {
                table: request.clone(),
                plan: planned.clone()
            })
            .await
            .unwrap()["confirmed"],
        true
    );
    let mut wrong = planned;
    wrong.uuid = uuid::Uuid::now_v7().to_string();
    assert_eq!(
        reopened
            .clone_step(CloneStep::Inspect {
                table: request,
                plan: wrong
            })
            .await
            .unwrap()["confirmed"],
        false
    );
    let data = live_files(&reopened, &namespace, &table).await;
    assert!(!data.is_empty());
    assert_eq!(data, live_files(&reopened, &namespace, &target).await);
    let dest = reopened.load(&namespace, &target).await.unwrap();
    assert_eq!(dest.metadata().properties()[FIELD_ID_PROPERTY], "2");
    assert!(!dest.metadata().properties().contains_key(&created.key()));
    let result = reopened
        .execute(
            "SELECT * FROM DB.S.T",
            &[Binding::table("DB.S.T", &namespace, &target)],
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        result.batches.iter().map(|b| b.num_rows()).sum::<usize>(),
        3
    );
    assert!(result.batches.iter().all(|b| b.num_columns() == 1));
}
