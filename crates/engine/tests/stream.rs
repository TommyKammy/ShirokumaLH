//! Stream の差分・APPEND_ONLY・ポリシー・出力コミットの証跡（仕様書 §9.13.1）。
//! `SHIROKUMA_CATALOG_URI` が設定されていなければ何もしない。
use datafusion::arrow::util::display::array_value_to_string;
use shirokuma_core::id::{ObjectId, OperationId};
use shirokuma_engine::error::ErrorCode;
use shirokuma_engine::physical::{namespace_name, table_name};
use shirokuma_engine::{
    Binding, BindingPolicies, ColumnSpec, Engine, EngineConfig, Evidence, MaskSpec, PolicyArg,
    Prepared, RowAccessSpec, SecurityContext, StatementResult, StatementScope, StreamBinding,
};

fn config() -> Option<EngineConfig> {
    if std::env::var("SHIROKUMA_CATALOG_URI").is_err() {
        eprintln!("SHIROKUMA_CATALOG_URI is not set; skipping stream tests");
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
    source: String,
}

impl Fixture {
    async fn new(columns: &[(&str, &str)]) -> Option<Fixture> {
        let cfg = config()?;
        let engine = Engine::connect(&cfg).await.unwrap();
        let ns = namespace_name(ObjectId(fresh_id()));
        let source = table_name(ObjectId(fresh_id()));
        let cols: Vec<ColumnSpec> = columns
            .iter()
            .map(|(n, t)| ColumnSpec {
                name: n.to_string(),
                logical_type: t.to_string(),
                nullable: true,
            })
            .collect();
        engine
            .create_table_with_row_identity(&ns, &source, &cols, evidence(), true)
            .await
            .unwrap();
        Some(Fixture { engine, ns, source })
    }

    async fn new_table(&self, name: &str, columns: &[(&str, &str)]) -> String {
        let table = table_name(ObjectId(fresh_id()));
        let cols: Vec<ColumnSpec> = columns
            .iter()
            .map(|(n, t)| ColumnSpec {
                name: n.to_string(),
                logical_type: t.to_string(),
                nullable: true,
            })
            .collect();
        self.engine
            .create_table_with_row_identity(&self.ns, &table, &cols, evidence(), true)
            .await
            .unwrap();
        let _ = name;
        table
    }

    fn raw_binding(&self, name: &str) -> Binding {
        Binding::table(name, &self.ns, &self.source)
    }

    async fn run_raw(&self, sql: &str) -> StatementResult {
        self.engine
            .execute(sql, &[self.raw_binding("DB.S.SRC")], Some(evidence()))
            .await
            .unwrap()
    }

    async fn snapshot(&self) -> Option<i64> {
        self.engine
            .current_version(&self.ns, &self.source)
            .await
            .unwrap()
            .snapshot_id
    }

    async fn uuid(&self) -> String {
        self.engine
            .load(&self.ns, &self.source)
            .await
            .unwrap()
            .metadata()
            .uuid()
            .to_string()
    }

    async fn stream_binding(
        &self,
        name: &str,
        source: Binding,
        start: Option<i64>,
        end_fixed: bool,
        end: Option<i64>,
        append_only: bool,
    ) -> StreamBinding {
        StreamBinding {
            name: name.to_string(),
            stream_id: format!("{:032x}", fresh_id()),
            source: Box::new(source),
            source_table_uuid: self.uuid().await,
            start_snapshot: start,
            end_fixed,
            end_snapshot: end,
            append_only,
            from: true,
        }
    }
}

fn rows(result: &StatementResult) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    for batch in &result.batches {
        for i in 0..batch.num_rows() {
            let mut row = Vec::with_capacity(batch.num_columns());
            for c in 0..batch.num_columns() {
                row.push(array_value_to_string(batch.column(c), i).unwrap());
            }
            out.push(row);
        }
    }
    out
}

fn sorted(mut rows: Vec<Vec<String>>) -> Vec<Vec<String>> {
    rows.sort();
    rows
}

#[tokio::test]
async fn stream_diff_and_append_only() {
    let Some(f) = Fixture::new(&[("ID", "BIGINT"), ("V", "VARCHAR"), ("N", "BIGINT")]).await else {
        return;
    };
    f.run_raw("INSERT INTO DB.S.SRC VALUES (1,'a',10),(2,'b',20),(3,'dup',30),(4,'dup',30)")
        .await;
    let start = f.snapshot().await;
    f.run_raw("INSERT INTO DB.S.SRC VALUES (5,'c',50),(6,'dup',30),(7,'gone',70),(8,'late',80)")
        .await;
    f.run_raw("UPDATE DB.S.SRC SET V='bb',N=21 WHERE ID=2")
        .await;
    f.run_raw("DELETE FROM DB.S.SRC WHERE ID=1").await;
    f.run_raw("UPDATE DB.S.SRC SET N=31 WHERE ID=3").await;
    f.run_raw("DELETE FROM DB.S.SRC WHERE ID=4").await;
    f.run_raw("DELETE FROM DB.S.SRC WHERE ID=7").await;
    f.run_raw("UPDATE DB.S.SRC SET N=81 WHERE ID=8").await;
    // A rewrite commit with unchanged values is a relocation-only commit.
    f.run_raw("UPDATE DB.S.SRC SET N=N").await;
    let source = Binding::table("DB.S.SRC", &f.ns, &f.source);
    let stream = f
        .stream_binding("DB.S.S", source.clone(), start, false, None, false)
        .await;
    let scope = StatementScope {
        streams: vec![stream],
        ..Default::default()
    };
    let result = f
        .engine
        .execute_scoped(
            "SELECT ID, V, N, METADATA$ACTION, METADATA$ISUPDATE, METADATA$ROW_ID FROM DB.S.S",
            &scope,
            None,
        )
        .await
        .unwrap();
    let got = sorted(rows(&result));
    assert_eq!(
        got.iter().map(|r| r[..5].to_vec()).collect::<Vec<_>>(),
        vec![
            vec!["1", "a", "10", "DELETE", "false"],
            vec!["2", "b", "20", "DELETE", "true"],
            vec!["2", "bb", "21", "INSERT", "true"],
            vec!["3", "dup", "30", "DELETE", "true"],
            vec!["3", "dup", "31", "INSERT", "true"],
            vec!["4", "dup", "30", "DELETE", "false"],
            vec!["5", "c", "50", "INSERT", "false"],
            vec!["6", "dup", "30", "INSERT", "false"],
            vec!["8", "late", "81", "INSERT", "false"],
        ]
    );
    // Different equal-valued rows have different stable row IDs.
    assert_ne!(got[4][5], got[7][5]);
    // The update pair shares the same row ID.
    assert_eq!(got[1][5], got[2][5]);
    // The internal row identity is not exposed to the user.
    let err = f
        .engine
        .execute_scoped("SELECT SHIROKUMA_ROW_ID FROM DB.S.S", &scope, None)
        .await
        .unwrap_err();
    assert!(
        matches!(err.code, ErrorCode::SyntaxError | ErrorCode::ObjectNotFound),
        "{err:?}"
    );

    // INSERT followed by DELETE cancels; INSERT followed by UPDATE returns the final value.
    let start2 = f.snapshot().await;
    f.run_raw("INSERT INTO DB.S.SRC VALUES (9,'tmp',90)").await;
    f.run_raw("DELETE FROM DB.S.SRC WHERE ID=9").await;
    f.run_raw("INSERT INTO DB.S.SRC VALUES (10,'before',100)")
        .await;
    f.run_raw("UPDATE DB.S.SRC SET V='after' WHERE ID=10").await;
    let stream = f
        .stream_binding("DB.S.S2", source.clone(), start2, false, None, false)
        .await;
    let scope2 = StatementScope {
        streams: vec![stream],
        ..Default::default()
    };
    let net = sorted(rows(
        &f.engine
            .execute_scoped(
                "SELECT ID, V, N, METADATA$ACTION, METADATA$ISUPDATE FROM DB.S.S2",
                &scope2,
                None,
            )
            .await
            .unwrap(),
    ));
    assert_eq!(net, vec![vec!["10", "after", "100", "INSERT", "false"]]);

    // APPEND_ONLY: insertion-time value once, including rows later updated/deleted.
    let start3 = f.snapshot().await;
    f.run_raw("INSERT INTO DB.S.SRC VALUES (11,'x',1),(12,'keep',2),(13,'z',3)")
        .await;
    f.run_raw("UPDATE DB.S.SRC SET V='y' WHERE ID=11").await;
    f.run_raw("DELETE FROM DB.S.SRC WHERE ID=11").await;
    f.run_raw("UPDATE DB.S.SRC SET V='keep2' WHERE ID=12").await;
    f.run_raw("DELETE FROM DB.S.SRC WHERE ID=13").await;
    let append = f
        .stream_binding("DB.S.SA", source, start3, false, None, true)
        .await;
    let scope3 = StatementScope {
        streams: vec![append],
        ..Default::default()
    };
    let appended = sorted(rows(
        &f.engine
            .execute_scoped(
                "SELECT ID, V, N, METADATA$ACTION, METADATA$ISUPDATE FROM DB.S.SA",
                &scope3,
                None,
            )
            .await
            .unwrap(),
    ));
    assert_eq!(
        appended,
        vec![
            vec!["11", "x", "1", "INSERT", "false"],
            vec!["12", "keep", "2", "INSERT", "false"],
            vec!["13", "z", "3", "INSERT", "false"],
        ]
    );

    // Missing history and replaced source identity are errors, never re-initialized.
    let missing = f
        .stream_binding(
            "DB.S.BAD",
            Binding::table("DB.S.SRC", &f.ns, &f.source),
            Some(i64::MAX - 1),
            false,
            None,
            false,
        )
        .await;
    let err = f
        .engine
        .execute_scoped(
            "SELECT ID FROM DB.S.BAD",
            &StatementScope {
                streams: vec![missing],
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::TimeTravelDataNotAvailable);
    let mut wrong_uuid = f
        .stream_binding(
            "DB.S.WRONG",
            Binding::table("DB.S.SRC", &f.ns, &f.source),
            Some(1),
            false,
            None,
            false,
        )
        .await;
    wrong_uuid.source_table_uuid = "00000000-0000-0000-0000-000000000000".into();
    let err = f
        .engine
        .execute_scoped(
            "SELECT ID FROM DB.S.WRONG",
            &StatementScope {
                streams: vec![wrong_uuid],
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::CatalogVersionChanged);
}

#[tokio::test]
async fn stream_policies_apply_to_both_endpoints() {
    let Some(f) = Fixture::new(&[
        ("ID", "BIGINT"),
        ("REGION", "VARCHAR"),
        ("EMAIL", "VARCHAR"),
    ])
    .await
    else {
        return;
    };
    f.run_raw("INSERT INTO DB.S.SRC VALUES (1,'east','e1'),(2,'west','w2'),(5,'east','e5'),(6,'west','w6')")
        .await;
    let start = f.snapshot().await;
    f.run_raw("INSERT INTO DB.S.SRC VALUES (3,'east','e3'),(4,'west','w4')")
        .await;
    f.run_raw("UPDATE DB.S.SRC SET EMAIL='e1new' WHERE ID=1")
        .await;
    f.run_raw("UPDATE DB.S.SRC SET EMAIL='w2new' WHERE ID=2")
        .await;
    f.run_raw("UPDATE DB.S.SRC SET REGION='west' WHERE ID=5")
        .await;
    f.run_raw("UPDATE DB.S.SRC SET REGION='east' WHERE ID=6")
        .await;
    let mut source = Binding::table("DB.S.SRC", &f.ns, &f.source);
    source.policies = Some(BindingPolicies {
        row_access: Some(RowAccessSpec {
            policy: "RAP".into(),
            body: "REGION = 'east'".into(),
            args: vec![PolicyArg {
                name: "r".into(),
                column: "REGION".into(),
            }],
            visible: false,
        }),
        masks: vec![MaskSpec {
            policy: "MP".into(),
            column: "EMAIL".into(),
            body: "'***'".into(),
            args: vec![PolicyArg {
                name: "val".into(),
                column: "EMAIL".into(),
            }],
            visible: false,
        }],
        mapping: vec![],
    });
    let stream = f
        .stream_binding("DB.S.S", source, start, false, None, false)
        .await;
    let scope = StatementScope {
        streams: vec![stream],
        security: SecurityContext {
            roles: vec!["RESTRICTED".into()],
            role: "RESTRICTED".into(),
            ..Default::default()
        },
        ..Default::default()
    };
    let got = sorted(rows(
        &f.engine
            .execute_scoped(
                "SELECT ID, EMAIL, METADATA$ACTION, METADATA$ISUPDATE, METADATA$ROW_ID FROM DB.S.S",
                &scope,
                None,
            )
            .await
            .unwrap(),
    ));
    assert_eq!(
        got.iter().map(|r| r[..4].to_vec()).collect::<Vec<_>>(),
        vec![
            vec!["1", "***", "DELETE", "true"],
            vec!["1", "***", "INSERT", "true"],
            vec!["3", "***", "INSERT", "false"],
            vec!["5", "***", "DELETE", "false"],
            vec!["6", "***", "INSERT", "false"],
        ]
    );
    assert_eq!(got[0][4], got[1][4]);
    let filtered = f
        .engine
        .execute_scoped("SELECT ID FROM DB.S.S WHERE EMAIL = 'e1'", &scope, None)
        .await
        .unwrap();
    assert!(rows(&filtered).is_empty());
}

#[tokio::test]
async fn stream_consumption_commits_interval_evidence_even_for_zero_rows() {
    let Some(f) = Fixture::new(&[("ID", "BIGINT"), ("V", "VARCHAR")]).await else {
        return;
    };
    f.run_raw("INSERT INTO DB.S.SRC VALUES (1,'a')").await;
    let start = f.snapshot().await;
    f.run_raw("INSERT INTO DB.S.SRC VALUES (2,'b')").await;
    let end = f.snapshot().await;
    let dst = f
        .new_table(
            "DB.S.DST",
            &[
                ("ID", "BIGINT"),
                ("V", "VARCHAR"),
                ("A", "VARCHAR"),
                ("U", "BOOLEAN"),
                ("R", "VARCHAR"),
            ],
        )
        .await;
    let source = Binding::table("DB.S.SRC", &f.ns, &f.source);
    let stream = f
        .stream_binding("DB.S.S", source, start, true, end, false)
        .await;
    let stream_id = stream.stream_id.clone();
    let scope = StatementScope {
        bindings: vec![Binding::table("DB.S.DST", &f.ns, &dst)],
        streams: vec![stream],
        ..Default::default()
    };
    let operation = OperationId(fresh_id());
    let ev = Evidence {
        operation,
        child: 0,
    };
    let Prepared::Write(w) = f
        .engine
        .prepare_scoped(
            "INSERT INTO DB.S.DST SELECT ID, V, METADATA$ACTION, METADATA$ISUPDATE, METADATA$ROW_ID FROM DB.S.S",
            &scope,
            Some(ev),
        )
        .await
        .unwrap()
    else {
        panic!("expected write");
    };
    assert_eq!(w.rows, Some(1));
    let body = w.body.as_ref().unwrap();
    let summary = &body.updates[0]["snapshot"]["summary"];
    assert_eq!(
        summary[format!("shirokuma.stream.{stream_id}.operation")],
        format!("{:032x}", operation.0)
    );
    assert_eq!(
        summary[format!("shirokuma.stream.{stream_id}.start")],
        start.unwrap().to_string()
    );
    assert_eq!(
        summary[format!("shirokuma.stream.{stream_id}.end")],
        end.unwrap().to_string()
    );
    assert_eq!(
        summary[format!("shirokuma.op.{:032x}.0", operation.0)],
        "insert"
    );
    let committed = f.engine.commit_prepared(&w, None).await.unwrap();
    assert!(committed.committed_snapshot.is_some());
    let selected = f
        .engine
        .execute(
            "SELECT ID FROM DB.S.DST",
            &[Binding::table("DB.S.DST", &f.ns, &dst)],
            None,
        )
        .await
        .unwrap();
    assert_eq!(rows(&selected), vec![vec!["2"]]);

    // A zero-row stream consumption still writes an output commit with evidence.
    let empty_src = Binding::table("DB.S.SRC", &f.ns, &f.source);
    let zero_stream = f
        .stream_binding("DB.S.SZ", empty_src, end, true, end, false)
        .await;
    let zero_stream_id = zero_stream.stream_id.clone();
    let zero_scope = StatementScope {
        bindings: vec![Binding::table("DB.S.DST", &f.ns, &dst)],
        streams: vec![zero_stream],
        ..Default::default()
    };
    for sql in [
        "INSERT INTO DB.S.DST SELECT ID, V, METADATA$ACTION, METADATA$ISUPDATE, METADATA$ROW_ID FROM DB.S.SZ",
        "MERGE INTO DB.S.DST t USING (SELECT ID FROM DB.S.SZ) s ON t.ID=s.ID WHEN MATCHED THEN DELETE",
    ] {
        let zero_op = OperationId(fresh_id());
        let Prepared::Write(zero) = f
            .engine
            .prepare_scoped(
                sql,
                &zero_scope,
                Some(Evidence {
                    operation: zero_op,
                    child: 0,
                }),
            )
            .await
            .unwrap()
        else {
            panic!("expected write");
        };
        assert_eq!(zero.rows, Some(0));
        let body = zero.body.as_ref().expect("zero-row stream commit body");
        let summary = &body.updates[0]["snapshot"]["summary"];
        assert_eq!(
            summary[format!("shirokuma.stream.{zero_stream_id}.operation")],
            format!("{:032x}", zero_op.0)
        );
        assert_eq!(summary["added-records"], "0");
        let committed = f.engine.commit_prepared(&zero, None).await.unwrap();
        assert!(committed.committed_snapshot.is_some());
    }
}

#[tokio::test]
async fn stream_has_data_does_not_move_offset() {
    let Some(f) = Fixture::new(&[("ID", "BIGINT")]).await else {
        return;
    };
    let start = f.snapshot().await;
    let source = Binding::table("DB.S.SRC", &f.ns, &f.source);
    let mut stream = f
        .stream_binding("DB.S.S", source, start, false, None, false)
        .await;
    stream.from = false;
    let scope = StatementScope {
        streams: vec![stream],
        ..Default::default()
    };
    let before = f
        .engine
        .execute_scoped("SELECT SYSTEM$STREAM_HAS_DATA('DB.S.S')", &scope, None)
        .await
        .unwrap();
    assert_eq!(rows(&before), vec![vec!["false"]]);
    f.run_raw("INSERT INTO DB.S.SRC VALUES (1)").await;
    let after = f
        .engine
        .execute_scoped("SELECT SYSTEM$STREAM_HAS_DATA('DB.S.S')", &scope, None)
        .await
        .unwrap();
    assert_eq!(rows(&after), vec![vec!["true"]]);
    assert_eq!(rows(&after), vec![vec!["true"]]);
}

async fn collect_stream_pins(
    gc: &shirokuma_engine::gc::Collector<'_>,
    namespace: &str,
    table: &str,
    identity: &str,
    pins: std::collections::BTreeSet<String>,
) -> shirokuma_engine::gc::Report {
    use shirokuma_engine::gc::{Inventory, Target};
    let inventory = Inventory {
        generation: 1,
        roots: Default::default(),
        protected_prefixes: Vec::new(),
        targets: vec![Target {
            namespace: namespace.into(),
            table: table.into(),
            identity: identity.into(),
            retired: false,
            cutoff_ms: Some(0),
            retain_zero: true,
            pins,
        }],
    };
    let plan = gc.plan(inventory.clone()).await.unwrap();
    gc.collect(&plan, inventory).await.unwrap()
}

#[tokio::test]
async fn stream_gc_keeps_contiguous_history_and_reclaims_old_snapshots() {
    use shirokuma_engine::gc::Collector;
    use std::collections::BTreeSet;

    let Some(f) = Fixture::new(&[("ID", "BIGINT")]).await else {
        return;
    };
    let cfg = EngineConfig::from_env().unwrap();
    if cfg.s3_endpoint.as_deref() != Some("http://localhost:8333") {
        return;
    }
    let gc = Collector::new(&f.engine, &cfg, "warehouse").unwrap();

    // Normal (non-APPEND_ONLY) stream with an existing start and intermediate snapshots.
    let table = f.new_table("GC_NORMAL", &[("ID", "BIGINT")]).await;
    let binding = Binding::table("DB.S.GC_NORMAL", &f.ns, &table);
    f.engine
        .execute(
            "INSERT INTO DB.S.GC_NORMAL VALUES (1)",
            std::slice::from_ref(&binding),
            Some(evidence()),
        )
        .await
        .unwrap();
    let s0 = f
        .engine
        .current_version(&f.ns, &table)
        .await
        .unwrap()
        .snapshot_id
        .unwrap();
    f.engine
        .execute(
            "INSERT INTO DB.S.GC_NORMAL VALUES (5)",
            std::slice::from_ref(&binding),
            Some(evidence()),
        )
        .await
        .unwrap();
    let s1 = f
        .engine
        .current_version(&f.ns, &table)
        .await
        .unwrap()
        .snapshot_id
        .unwrap();
    f.engine
        .execute(
            "INSERT INTO DB.S.GC_NORMAL VALUES (6)",
            std::slice::from_ref(&binding),
            Some(evidence()),
        )
        .await
        .unwrap();
    let s2 = f
        .engine
        .current_version(&f.ns, &table)
        .await
        .unwrap()
        .snapshot_id
        .unwrap();
    let uuid = f
        .engine
        .load(&f.ns, &table)
        .await
        .unwrap()
        .metadata()
        .uuid()
        .to_string();
    let pins = BTreeSet::from([format!("stream:{s0}:0:0:latest")]);
    let report = collect_stream_pins(&gc, &f.ns, &table, &uuid, pins.clone()).await;
    assert_eq!(report.expired, 0);
    let report = collect_stream_pins(&gc, &f.ns, &table, &uuid, pins.clone()).await;
    assert_eq!(report.expired, 0);
    let before = f.engine.load(&f.ns, &table).await.unwrap();
    for id in [s0, s1, s2] {
        assert!(before.metadata().snapshot_by_id(id).is_some());
    }
    let stream = StreamBinding {
        name: "DB.S.GC_NORMAL_STREAM".into(),
        stream_id: format!("{:032x}", fresh_id()),
        source: Box::new(binding.clone()),
        source_table_uuid: uuid.clone(),
        start_snapshot: Some(s0),
        end_fixed: false,
        end_snapshot: None,
        append_only: false,
        from: true,
    };
    let result = f
        .engine
        .execute_scoped(
            "SELECT ID, METADATA$ACTION FROM DB.S.GC_NORMAL_STREAM",
            &StatementScope {
                streams: vec![stream],
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        sorted(rows(&result)),
        vec![vec!["5", "INSERT"], vec!["6", "INSERT"]]
    );

    // Consuming advances the start; older snapshots become reclaimable while the chain stays intact.
    let pins = BTreeSet::from([format!("stream:{s2}:0:0:latest")]);
    let report = collect_stream_pins(&gc, &f.ns, &table, &uuid, pins).await;
    assert_eq!(report.expired, 2);
    let after = f.engine.load(&f.ns, &table).await.unwrap();
    assert!(after.metadata().snapshot_by_id(s0).is_none());
    assert!(after.metadata().snapshot_by_id(s1).is_none());
    assert!(after.metadata().snapshot_by_id(s2).is_some());
    let all = f
        .engine
        .execute(
            "SELECT ID FROM DB.S.GC_NORMAL ORDER BY ID",
            std::slice::from_ref(&binding),
            None,
        )
        .await
        .unwrap();
    assert_eq!(rows(&all), vec![vec!["1"], vec!["5"], vec!["6"]]);

    // Empty start: protect the whole chain from the explicit empty set.
    let empty = f.new_table("GC_EMPTY", &[("ID", "BIGINT")]).await;
    let empty_binding = Binding::table("DB.S.GC_EMPTY", &f.ns, &empty);
    f.engine
        .execute(
            "INSERT INTO DB.S.GC_EMPTY VALUES (5)",
            std::slice::from_ref(&empty_binding),
            Some(evidence()),
        )
        .await
        .unwrap();
    let e1 = f
        .engine
        .current_version(&f.ns, &empty)
        .await
        .unwrap()
        .snapshot_id
        .unwrap();
    f.engine
        .execute(
            "INSERT INTO DB.S.GC_EMPTY VALUES (6)",
            std::slice::from_ref(&empty_binding),
            Some(evidence()),
        )
        .await
        .unwrap();
    let e2 = f
        .engine
        .current_version(&f.ns, &empty)
        .await
        .unwrap()
        .snapshot_id
        .unwrap();
    let empty_uuid = f
        .engine
        .load(&f.ns, &empty)
        .await
        .unwrap()
        .metadata()
        .uuid()
        .to_string();
    let pins = BTreeSet::from(["stream:empty:0:0:latest".to_string()]);
    let report = collect_stream_pins(&gc, &f.ns, &empty, &empty_uuid, pins.clone()).await;
    assert_eq!(report.expired, 0);
    let report = collect_stream_pins(&gc, &f.ns, &empty, &empty_uuid, pins).await;
    assert_eq!(report.expired, 0);
    let stream = StreamBinding {
        name: "DB.S.GC_EMPTY_STREAM".into(),
        stream_id: format!("{:032x}", fresh_id()),
        source: Box::new(empty_binding),
        source_table_uuid: empty_uuid.clone(),
        start_snapshot: None,
        end_fixed: false,
        end_snapshot: None,
        append_only: false,
        from: true,
    };
    let result = f
        .engine
        .execute_scoped(
            "SELECT ID, METADATA$ACTION FROM DB.S.GC_EMPTY_STREAM",
            &StatementScope {
                streams: vec![stream],
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        sorted(rows(&result)),
        vec![vec!["5", "INSERT"], vec!["6", "INSERT"]]
    );
    let pins = BTreeSet::from([format!("stream:{e2}:0:0:latest")]);
    let report = collect_stream_pins(&gc, &f.ns, &empty, &empty_uuid, pins).await;
    assert_eq!(report.expired, 1);
    let after = f.engine.load(&f.ns, &empty).await.unwrap();
    assert!(after.metadata().snapshot_by_id(e1).is_none());
    assert!(after.metadata().snapshot_by_id(e2).is_some());

    // Dropping a stream removes its pins, so all old snapshots become reclaimable.
    let drop_table = f.new_table("GC_DROP", &[("ID", "BIGINT")]).await;
    let drop_binding = Binding::table("DB.S.GC_DROP", &f.ns, &drop_table);
    f.engine
        .execute(
            "INSERT INTO DB.S.GC_DROP VALUES (1)",
            std::slice::from_ref(&drop_binding),
            Some(evidence()),
        )
        .await
        .unwrap();
    let first = f
        .engine
        .current_version(&f.ns, &drop_table)
        .await
        .unwrap()
        .snapshot_id
        .unwrap();
    for value in [5, 6] {
        f.engine
            .execute(
                &format!("INSERT INTO DB.S.GC_DROP VALUES ({value})"),
                std::slice::from_ref(&drop_binding),
                Some(evidence()),
            )
            .await
            .unwrap();
    }
    let current = f
        .engine
        .current_version(&f.ns, &drop_table)
        .await
        .unwrap()
        .snapshot_id
        .unwrap();
    let drop_uuid = f
        .engine
        .load(&f.ns, &drop_table)
        .await
        .unwrap()
        .metadata()
        .uuid()
        .to_string();
    let pins = BTreeSet::from([format!("stream:{first}:0:0:latest")]);
    let report = collect_stream_pins(&gc, &f.ns, &drop_table, &drop_uuid, pins).await;
    assert_eq!(report.expired, 0);
    let report = collect_stream_pins(&gc, &f.ns, &drop_table, &drop_uuid, BTreeSet::new()).await;
    assert_eq!(report.expired, 2);
    let after = f.engine.load(&f.ns, &drop_table).await.unwrap();
    assert!(after.metadata().snapshot_by_id(first).is_none());
    assert!(after.metadata().snapshot_by_id(current).is_some());
}

#[tokio::test]
async fn atomic_pair_rejects_stale_second_write() {
    let Some(f) = Fixture::new(&[("ID", "BIGINT")]).await else {
        return;
    };
    let other = f.new_table("DST", &[("ID", "BIGINT")]).await;
    let observer = Engine::connect(&config().unwrap()).await.unwrap();
    let tables = [&f.source, &other];
    let mut writes = vec![];
    for t in tables {
        let scope = StatementScope {
            bindings: vec![Binding::table("DB.S.T", &f.ns, t)],
            ..Default::default()
        };
        let Prepared::Write(w) = f
            .engine
            .prepare_scoped("INSERT INTO DB.S.T VALUES (1)", &scope, Some(evidence()))
            .await
            .unwrap()
        else {
            panic!()
        };
        writes.push(w);
        assert_eq!(
            observer
                .current_version(&f.ns, t)
                .await
                .unwrap()
                .snapshot_id,
            None
        );
    }
    for invalid in [
        &writes[..1],
        &[writes[0].clone(), writes[0].clone()][..],
        &vec![writes[0].clone(); 17][..],
    ] {
        assert_eq!(
            f.engine.commit_atomic(invalid).await.unwrap_err().code,
            ErrorCode::FeatureNotSupported
        );
    }
    f.engine.commit_atomic(&writes).await.unwrap();
    for (t, w) in tables.into_iter().zip(&writes) {
        assert_eq!(
            observer
                .current_version(&f.ns, t)
                .await
                .unwrap()
                .snapshot_id,
            w.snapshot_id
        );
    }
    let mut stale = vec![];
    for t in tables {
        let scope = StatementScope {
            bindings: vec![Binding::table("DB.S.T", &f.ns, t)],
            ..Default::default()
        };
        let Prepared::Write(w) = f
            .engine
            .prepare_scoped(
                "UPDATE DB.S.T SET ID=2 WHERE ID=1",
                &scope,
                Some(evidence()),
            )
            .await
            .unwrap()
        else {
            panic!()
        };
        stale.push(w);
    }
    f.engine.commit_prepared(&stale[1], None).await.unwrap();
    let err = f.engine.commit_atomic(&stale).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::CommitConflict, "{err:?}");
    assert_eq!(
        observer
            .current_version(&f.ns, &f.source)
            .await
            .unwrap()
            .snapshot_id,
        writes[0].snapshot_id
    );
    assert_eq!(
        observer
            .current_version(&f.ns, &other)
            .await
            .unwrap()
            .snapshot_id,
        stale[1].snapshot_id
    );
}

#[tokio::test]
async fn sql_pair_replays_after_catalog_loss() {
    #[cfg(unix)]
    if let Some(path) = std::env::var_os("LH_ATOMIC_CHILD") {
        let dir = std::path::PathBuf::from(path);
        let scope: StatementScope =
            serde_json::from_slice(&std::fs::read(dir.join("scope")).unwrap()).unwrap();
        let op = OperationId(std::env::var("LH_ATOMIC_OP").unwrap().parse().unwrap());
        let child = Engine::connect(&config().unwrap()).await.unwrap();
        child.resume_atomic_sql(&scope, op, &dir).await.unwrap();
        panic!("expected process death before catalog reply");
    }
    let Some(f) = Fixture::new(&[("ID", "BIGINT"), ("V", "BIGINT")]).await else {
        return;
    };
    let other = f
        .new_table("DST", &[("ID", "BIGINT"), ("V", "BIGINT")])
        .await;
    let scope = StatementScope {
        bindings: vec![f.raw_binding("SRC"), Binding::table("DST", &f.ns, &other)],
        ..Default::default()
    };
    let dir = tempfile::tempdir().unwrap();
    let insert = [
        "BEGIN",
        "INSERT INTO src (id,v) VALUES (1,10)",
        "INSERT INTO dst (id,v) VALUES (1,20)",
        "COMMIT",
    ]
    .map(String::from);
    let op = evidence().operation;
    let arm = std::env::var_os("LH_ATOMIC_ARM").map(std::path::PathBuf::from);
    if let Some(path) = &arm {
        std::fs::write(path, "before").unwrap();
        let err = f
            .engine
            .execute_atomic_sql(&insert, &scope, op, dir.path())
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::OperationOutcomeUnknown, "{err:?}");
        assert!(path.with_extension("lost").exists());
        assert_eq!(f.snapshot().await, None);
        assert_eq!(
            f.engine
                .current_version(&f.ns, &other)
                .await
                .unwrap()
                .snapshot_id,
            None
        );
        std::fs::remove_file(path.with_extension("lost")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            let release = path.with_extension("release");
            if release.exists() {
                std::fs::remove_file(&release).unwrap();
            }
            std::fs::write(path, "after").unwrap();
            std::fs::write(
                dir.path().join("scope"),
                serde_json::to_vec(&scope).unwrap(),
            )
            .unwrap();
            let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "sql_pair_replays_after_catalog_loss",
                    "--nocapture",
                ])
                .env("LH_ATOMIC_CHILD", dir.path())
                .env("LH_ATOMIC_OP", op.0.to_string())
                .spawn()
                .unwrap();
            let lost = path.with_extension("lost");
            for _ in 0..400 {
                if lost.exists() || child.try_wait().unwrap().is_some() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            let held = lost.exists();
            let killed = child.kill();
            let status = child.wait().unwrap();
            std::fs::write(path.with_extension("release"), "").unwrap();
            assert!(held, "catalog did not accept child request");
            killed.unwrap();
            assert_eq!(status.signal(), Some(9));
        }
    }
    let fresh = Engine::connect(&config().unwrap()).await.unwrap();
    let ids = if arm.is_some() {
        let wrong = StatementScope::default();
        assert_eq!(
            fresh
                .resume_atomic_sql(&wrong, op, dir.path())
                .await
                .unwrap_err()
                .code,
            ErrorCode::CommitConflict
        );
        fresh
            .resume_atomic_sql(&scope, op, dir.path())
            .await
            .unwrap()
    } else {
        fresh
            .execute_atomic_sql(&insert, &scope, op, dir.path())
            .await
            .unwrap()
    };
    assert_eq!(
        fresh
            .resume_atomic_sql(&scope, evidence().operation, dir.path())
            .await
            .unwrap_err()
            .code,
        ErrorCode::OperationOutcomeUnknown
    );
    #[cfg(unix)]
    if let Some(path) = &arm {
        assert!(path.with_extension("lost").exists())
    }
    let mut update = [
        "BEGIN",
        "UPDATE src SET v=v+1 WHERE id=1",
        "DELETE FROM dst WHERE id=1",
        "ROLLBACK",
    ]
    .map(String::from);
    assert!(
        fresh
            .execute_atomic_sql(&update, &scope, evidence().operation, dir.path())
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(f.snapshot().await, Some(ids[1]));
    update[3] = "COMMIT".into();
    assert_eq!(
        fresh
            .execute_atomic_sql(&update, &scope, op, dir.path())
            .await
            .unwrap_err()
            .code,
        ErrorCode::CommitConflict
    );
    let next = evidence().operation;
    fresh
        .execute_atomic_sql(&update, &scope, next, dir.path())
        .await
        .unwrap();
    assert_eq!(
        f.engine
            .execute_atomic_sql(&insert, &scope, op, dir.path())
            .await
            .unwrap(),
        ids
    );
    f.engine
        .execute_atomic_sql(&update, &scope, next, dir.path())
        .await
        .unwrap();
    assert_eq!(
        rows(&f.run_raw("SELECT V FROM DB.S.SRC").await),
        vec![vec!["11".to_string()]]
    );
    assert!(
        rows(
            &fresh
                .execute("SELECT * FROM DST", &[scope.bindings[1].clone()], None)
                .await
                .unwrap()
        )
        .is_empty()
    );
}

#[tokio::test]
async fn interactive_atomic_overlay_and_rollback() {
    use shirokuma_engine::engine::{AtomicReply, AtomicSession};
    let Some(f) = Fixture::new(&[("ID", "BIGINT"), ("V", "BIGINT")]).await else {
        return;
    };
    let other = f.new_table("B", &[("ID", "BIGINT"), ("V", "BIGINT")]).await;
    let scope = StatementScope {
        bindings: vec![f.raw_binding("A"), Binding::table("B", &f.ns, &other)],
        ..Default::default()
    };
    let dir = tempfile::tempdir().unwrap();
    for end in ["ROLLBACK", "COMMIT"] {
        let mut tx = AtomicSession::new(&f.engine, &scope, dir.path(), evidence().operation);
        for sql in [
            "BEGIN;",
            "INSERT INTO a (id,v) VALUES (1,10)",
            "INSERT INTO b (id,v) VALUES (1,20)",
        ] {
            tx.execute(sql).await.unwrap();
        }
        for (sql, n) in [
            ("SELECT v FROM a", "10"),
            ("SELECT SUM(v) FROM b", "20"),
            ("SELECT SUM(b.v) FROM a JOIN b ON a.id=b.id", "20"),
        ] {
            let AtomicReply::Rows(r) = tx.execute(sql).await.unwrap() else {
                panic!()
            };
            assert_eq!(rows(&r), vec![vec![n.to_string()]]);
        }
        assert_eq!(f.snapshot().await, None);
        tx.execute(end).await.unwrap();
        assert!(tx.execute("ROLLBACK").await.is_err());
        assert_eq!(f.snapshot().await.is_some(), end == "COMMIT");
    }
}
