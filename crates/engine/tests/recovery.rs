//! 結果が分からなくなったときの復旧（仕様書 §3.6.8 のうち、カタログに固有の自動復旧に依らないもの。計画05a）。
//! Lakekeeper＋SeaweedFSに対して、各永続化の直後と送信の前後で処理を止め、同じ操作IDで再送する。
//!
//! 冪等キーの再送による自動の決着は使わない（計画05b）。証跡が見えない子要求は、結果不明のまま止まる。
//! 時刻の境界（5分・30日・期間の延長）は、固定の時計で crates/core/tests/operation.rs が確かめる。
//!
//! `SHIROKUMA_CATALOG_URI` が設定されていなければ、何もせずに終わる。

use std::sync::Arc;

use datafusion::arrow::array::{AsArray, RecordBatch};
use datafusion::arrow::datatypes::Int64Type;
use shirokuma_core::id::{ObjectId, OperationId};
use shirokuma_core::operation::{LedgerConfig, OperationState, ReclaimItem};
use shirokuma_engine::error::ErrorCode;
use shirokuma_engine::operations::{
    Coordinator, CreateTableRequest, FaultPoint, Faults, FlagGate, LedgerStore, SchemaChange,
    SchemaChangeRequest, SystemClock, WriteRequest, is_injected_stop,
};
use shirokuma_engine::physical::{namespace_name, table_name};
use shirokuma_engine::{Binding, ColumnSpec, Engine, EngineConfig, Evidence, StatementScope};

fn config() -> Option<EngineConfig> {
    if std::env::var("SHIROKUMA_CATALOG_URI").is_err() {
        eprintln!("SHIROKUMA_CATALOG_URI is not set; skipping recovery tests");
        return None;
    }
    Some(EngineConfig::from_env().unwrap())
}

fn fresh_id() -> u128 {
    uuid::Uuid::now_v7().as_u128()
}

fn col(name: &str, ty: &str) -> ColumnSpec {
    ColumnSpec {
        name: name.into(),
        logical_type: ty.into(),
        nullable: true,
    }
}

/// 台帳（Account DOの代わり）とエンジンを共有し、担当だけを作り直せる環境。
struct Env {
    engine: Arc<Engine>,
    store: Arc<LedgerStore>,
    gate: Arc<FlagGate>,
    ns: String,
    table: String,
}

impl Env {
    async fn new(columns: &[(&str, &str)], rows: Option<&str>) -> Option<Env> {
        let cfg = config()?;
        let engine = Arc::new(Engine::connect(&cfg).await.unwrap());
        let ns = namespace_name(ObjectId(fresh_id()));
        let table = table_name(ObjectId(fresh_id()));
        let cols: Vec<ColumnSpec> = columns.iter().map(|(n, t)| col(n, t)).collect();
        engine
            .create_table(
                &ns,
                &table,
                &cols,
                Evidence {
                    operation: OperationId(fresh_id()),
                    child: 0,
                },
            )
            .await
            .unwrap();
        let env = Env {
            engine,
            store: Arc::new(LedgerStore::new(LedgerConfig::default())),
            gate: Arc::new(FlagGate::new(true)),
            ns,
            table,
        };
        if let Some(rows) = rows {
            env.engine
                .execute(
                    &format!("INSERT INTO DB.S.T VALUES {rows}"),
                    &[env.raw_binding()],
                    Some(Evidence {
                        operation: OperationId(fresh_id()),
                        child: 0,
                    }),
                )
                .await
                .unwrap();
        }
        let types: Vec<(&str, &str)> = columns.to_vec();
        env.worker(Faults::default())
            .adopt_table(&env.ns, &env.table, &types)
            .await
            .unwrap();
        Some(env)
    }

    /// 担当を作る（再起動は、担当を作り直すこと。台帳とカタログは残る）。
    fn worker(&self, faults: Faults) -> Coordinator {
        Coordinator::new(
            Arc::clone(&self.engine),
            Arc::clone(&self.store),
            Arc::new(SystemClock),
            Arc::new(faults),
            self.gate.clone(),
        )
    }

    fn faulty(&self, point: FaultPoint) -> Coordinator {
        let f = Faults::default();
        f.arm(point);
        self.worker(f)
    }

    fn raw_binding(&self) -> Binding {
        Binding::table("DB.S.T", &self.ns, &self.table)
    }

    fn write(&self, id: OperationId, sql: &str) -> WriteRequest {
        WriteRequest {
            id,
            principal: "ANALYST_U".into(),
            sql: sql.into(),
            scope: StatementScope {
                bindings: vec![self.raw_binding()],
                ..Default::default()
            },
            namespace: self.ns.clone(),
            table: self.table.clone(),
        }
    }

    /// 公開済みの版の組で読む。
    async fn read(&self, sql: &str) -> Vec<RecordBatch> {
        let b = self
            .worker(Faults::default())
            .binding("DB.S.T", &self.ns, &self.table)
            .await
            .unwrap();
        self.engine.execute(sql, &[b], None).await.unwrap().batches
    }

    async fn ids(&self) -> Vec<i64> {
        ints(&self.read("SELECT ID FROM DB.S.T").await, 0)
    }

    async fn snapshot(&self) -> Option<i64> {
        self.engine
            .current_version(&self.ns, &self.table)
            .await
            .unwrap()
            .snapshot_id
    }

    async fn table_uuid(&self) -> String {
        self.engine
            .current_version(&self.ns, &self.table)
            .await
            .unwrap()
            .table_uuid
    }

    /// 操作IDの証跡を持つスナップショットの数（Icebergの履歴に何回反映されたか）。
    async fn evidence_snapshots(&self, id: OperationId) -> usize {
        let t = self.engine.load(&self.ns, &self.table).await.unwrap();
        let prefix = format!("{}{:032x}.", Evidence::PREFIX, id.0);
        t.metadata()
            .snapshots()
            .filter(|s| {
                s.summary()
                    .additional_properties
                    .keys()
                    .any(|k| k.starts_with(&prefix))
            })
            .count()
    }

    fn state(&self, id: OperationId) -> Option<OperationState> {
        self.store.read(|l| l.operation(id).map(|o| o.state))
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

fn op() -> OperationId {
    OperationId(fresh_id())
}

#[tokio::test]
async fn stopping_after_each_persistence_converges_to_one_execution() {
    for point in [
        FaultPoint::AfterBegin,
        FaultPoint::AfterLease,
        FaultPoint::AfterChild,
        FaultPoint::AfterSend,
        FaultPoint::AfterRecord,
    ] {
        let Some(env) = Env::new(&[("ID", "BIGINT")], Some("(1), (2)")).await else {
            return;
        };
        let id = op();
        let req = env.write(id, "INSERT INTO DB.S.T VALUES (100)");
        let err = env.faulty(point).execute(&req).await.unwrap_err();
        assert!(is_injected_stop(&err), "{point:?}: {err}");

        // 再起動して、同じ操作IDで再送する（2回）。
        for attempt in 0..2 {
            let r = env.worker(Faults::default()).execute(&req).await;
            let r = r.unwrap_or_else(|e| panic!("{point:?} attempt {attempt}: {e}"));
            assert_eq!(r.state, OperationState::Committed, "{point:?}");
            assert_eq!(r.result.as_deref(), Some("1"), "{point:?}");
        }
        assert_eq!(env.ids().await, vec![1, 2, 100], "{point:?}: 一度分だけ");
        assert_eq!(env.evidence_snapshots(id).await, 1, "{point:?}");
        // 決着したので、借用は解かれ、対象のテーブルへの次の書き込みも通る。
        assert!(env.store.read(|l| l.operation(id).unwrap().lease.is_none()));
        env.worker(Faults::default())
            .execute(&env.write(op(), "DELETE FROM DB.S.T WHERE ID = 100"))
            .await
            .unwrap();
        assert_eq!(env.ids().await, vec![1, 2]);
    }
}

#[tokio::test]
async fn a_claimed_but_unsent_request_stays_unknown_and_quarantined() {
    let Some(env) = Env::new(&[("ID", "BIGINT")], Some("(1), (2)")).await else {
        return;
    };
    let id = op();
    let req = env.write(id, "DELETE FROM DB.S.T WHERE ID = 1");
    // 「送信した可能性あり」に移した直後・送る前に止まる。
    let err = env
        .faulty(FaultPoint::AfterClaim)
        .execute(&req)
        .await
        .unwrap_err();
    assert!(is_injected_stop(&err));
    let before = env.snapshot().await;

    // 再送しても、未送信と断定しない（証跡がないので結果不明のまま）。再実行もしない。
    for _ in 0..2 {
        let err = env
            .worker(Faults::default())
            .execute(&req)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::OperationOutcomeUnknown, "{err}");
    }
    assert_eq!(env.state(id), Some(OperationState::Unknown));
    assert_eq!(env.snapshot().await, before);
    assert_eq!(env.ids().await, vec![1, 2]);
    // 管理者の再照合でも、証跡がなければ決着しない（「不成立」の宣言はない）。
    let r = env
        .worker(Faults::default())
        .reconcile(id, &env.ns, &env.table)
        .await
        .unwrap();
    assert_eq!(r.state, OperationState::Unknown);

    // 結果不明の間: 借用を解かず、期限を過ぎても回収せず、対象のテーブルへの書き込みを止める。
    let (lease, prefixes) = env.store.read(|l| {
        let o = l.operation(id).unwrap();
        (
            o.lease.clone(),
            o.lease.as_ref().map(|x| x.prefixes.clone()),
        )
    });
    assert!(lease.is_some());
    let file = format!("{}-00000.parquet", prefixes.unwrap()[0]);
    let uuid = env.table_uuid().await;
    let far = shirokuma_core::id::Timestamp(i64::MAX / 2);
    assert!(!env.store.read(|l| l.may_reclaim(Some(&uuid), &file, far)));
    assert!(!env.store.read(|l| l.may_rerun(id)));
    let err = env
        .worker(Faults::default())
        .execute(&env.write(op(), "DELETE FROM DB.S.T WHERE ID = 2"))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::OperationOutcomeUnknown);
    // 読み取りは続けられる。
    assert_eq!(env.ids().await, vec![1, 2]);
}

#[tokio::test]
async fn a_lost_response_is_settled_by_evidence_at_the_original_version() {
    let Some(env) = Env::new(&[("ID", "BIGINT")], Some("(1)")).await else {
        return;
    };
    // A: 送った直後・応答の前に止まる（応答の喪失）。
    let a = op();
    let req_a = env.write(a, "INSERT INTO DB.S.T VALUES (2)");
    let err = env
        .faulty(FaultPoint::AfterSend)
        .execute(&req_a)
        .await
        .unwrap_err();
    assert!(is_injected_stop(&err));
    let a_snapshot = env.snapshot().await;
    // A の決着の前に、別の書き込みBが進む（Aは送信した可能性ありのまま。DMLは隔離しない）。
    env.worker(Faults::default())
        .execute(&env.write(op(), "INSERT INTO DB.S.T VALUES (3)"))
        .await
        .unwrap();
    assert_ne!(env.snapshot().await, a_snapshot);

    // Aを再送で決着させる。確定した版は証跡から決め、Bを含まない。
    let r = env.worker(Faults::default()).execute(&req_a).await.unwrap();
    assert_eq!(r.state, OperationState::Committed);
    assert_eq!(r.committed[0].snapshot_id, a_snapshot);
    assert_eq!(env.ids().await, vec![1, 2, 3]);
}

#[tokio::test]
async fn adding_a_column_and_stopping_leaves_one_column() {
    let Some(env) = Env::new(&[("A", "BIGINT")], None).await else {
        return;
    };
    let id = op();
    let req = SchemaChangeRequest {
        id,
        principal: "OWNER".into(),
        namespace: env.ns.clone(),
        table: env.table.clone(),
        change: SchemaChange::AddColumn(col("B", "VARCHAR")),
    };
    let err = env
        .faulty(FaultPoint::AfterSend)
        .change_schema(&req)
        .await
        .unwrap_err();
    assert!(is_injected_stop(&err));
    for _ in 0..2 {
        let r = env
            .worker(Faults::default())
            .change_schema(&req)
            .await
            .unwrap();
        assert_eq!(r.state, OperationState::Committed);
    }
    let uuid = env.table_uuid().await;
    let published = env.store.read(|l| l.published(&uuid).cloned()).unwrap();
    let names: Vec<(&str, &str)> = published
        .columns
        .iter()
        .map(|c| (c.name.as_str(), c.logical_type.as_str()))
        .collect();
    assert_eq!(
        names,
        vec![("A", "BIGINT"), ("B", "VARCHAR")],
        "列と論理型が一組だけ"
    );
    let t = env.engine.load(&env.ns, &env.table).await.unwrap();
    let fields: Vec<String> = t
        .metadata()
        .current_schema()
        .as_struct()
        .fields()
        .iter()
        .map(|f| f.name.clone())
        .collect();
    assert_eq!(fields, vec!["A", "B"]);
    assert_eq!(
        published.schema_id,
        t.metadata().current_schema().schema_id()
    );
}

#[tokio::test]
async fn dropping_a_column_and_stopping_keeps_its_values() {
    let Some(env) = Env::new(
        &[("ID", "BIGINT"), ("B", "BIGINT")],
        Some("(1, 10), (2, 20)"),
    )
    .await
    else {
        return;
    };
    let id = op();
    let req = SchemaChangeRequest {
        id,
        principal: "OWNER".into(),
        namespace: env.ns.clone(),
        table: env.table.clone(),
        change: SchemaChange::DropColumn("B".into()),
    };
    // 物理的な削除のコミットの直後（公開の前）に止まる。
    let err = env
        .faulty(FaultPoint::BeforePublish)
        .change_schema(&req)
        .await
        .unwrap_err();
    assert!(is_injected_stop(&err));
    assert_eq!(env.state(id), Some(OperationState::PublishPending));

    // 削除した列の値を、公開済みの（古い）版で読める。
    let batches = env.read("SELECT ID, B FROM DB.S.T").await;
    assert_eq!(ints(&batches, 1), vec![10, 20]);
    // Copy-on-Writeを試すと拒否される（新しい物理スキーマで書き直すと、削除した列の値を落とすため）。
    let err = env
        .worker(Faults::default())
        .execute(&env.write(op(), "UPDATE DB.S.T SET ID = ID + 1"))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::OperationOutcomeUnknown, "{err}");
    // 再起動しても、削除した列の値は失われていない。
    let batches = env.read("SELECT ID, B FROM DB.S.T").await;
    assert_eq!(ints(&batches, 1), vec![10, 20]);

    // 再送で公開し、隔離が解ける。
    let r = env
        .worker(Faults::default())
        .change_schema(&req)
        .await
        .unwrap();
    assert_eq!(r.state, OperationState::Committed);
    // 列の変更は既存のスナップショットを保つ。記録する版にもそのスナップショットを残す。
    assert_eq!(r.committed[0].snapshot_id, env.snapshot().await);
    let uuid = env.table_uuid().await;
    let published = env.store.read(|l| l.published(&uuid).cloned()).unwrap();
    assert!(published.columns.iter().all(|c| c.name != "B"));
    env.worker(Faults::default())
        .execute(&env.write(op(), "UPDATE DB.S.T SET ID = ID + 1"))
        .await
        .unwrap();
    assert_eq!(env.ids().await, vec![2, 3]);
}

#[tokio::test]
async fn a_physical_change_revoked_before_publication_keeps_the_published_columns() {
    let Some(env) = Env::new(&[("ID", "BIGINT")], Some("(1)")).await else {
        return;
    };
    let id = op();
    let req = SchemaChangeRequest {
        id,
        principal: "OWNER".into(),
        namespace: env.ns.clone(),
        table: env.table.clone(),
        change: SchemaChange::AddColumn(col("C", "VARCHAR")),
    };
    // 物理的なコミットの直後に REVOKE（公開の時点の再認可に失敗する）。
    env.gate.set(false);
    let err = env
        .worker(Faults::default())
        .change_schema(&req)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::OperationOutcomeUnknown, "{err}");
    assert_eq!(
        env.state(id),
        Some(OperationState::PhysicallyChangedUnpublished)
    );

    // 別のセッションから: DESCRIBE（公開済みの組）と SELECT は、一貫した古い列定義だけを見る。
    let uuid = env.table_uuid().await;
    let check = |env: &Env| {
        let published = env.store.read(|l| l.published(&uuid).cloned()).unwrap();
        assert_eq!(published.columns.len(), 1);
        assert_eq!(published.columns[0].name, "ID");
    };
    check(&env);
    let batches = env.read("SELECT * FROM DB.S.T").await;
    assert_eq!(batches[0].num_columns(), 1);
    // 同じテーブルの変更は止まる。
    let err = env
        .worker(Faults::default())
        .execute(&env.write(op(), "INSERT INTO DB.S.T VALUES (2)"))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::OperationOutcomeUnknown);
    // 再起動しても同じ。再送しても公開しない。
    let err = env
        .worker(Faults::default())
        .change_schema(&req)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::OperationOutcomeUnknown);
    check(&env);

    // 権限を確かめ直して公開するのが決着。
    assert_eq!(
        env.worker(Faults::default())
            .publish_unpublished(id)
            .unwrap_err()
            .code,
        ErrorCode::InsufficientPrivileges
    );
    env.gate.set(true);
    let r = env
        .worker(Faults::default())
        .publish_unpublished(id)
        .unwrap();
    assert_eq!(r.state, OperationState::Committed);
    let batches = env.read("SELECT * FROM DB.S.T").await;
    assert_eq!(batches[0].num_columns(), 2);
}

#[tokio::test]
async fn create_table_recovers_by_physical_name_and_evidence() {
    let Some(env) = Env::new(&[("X", "BIGINT")], None).await else {
        return;
    };
    let physical = table_name(ObjectId(fresh_id()));
    let req = CreateTableRequest {
        id: op(),
        principal: "OWNER".into(),
        object: ObjectId(7),
        namespace: env.ns.clone(),
        physical_name: physical.clone(),
        columns: vec![col("A", "BIGINT")],
    };
    // 最初の応答を落とす。
    let err = env
        .faulty(FaultPoint::AfterSend)
        .create_table(&req)
        .await
        .unwrap_err();
    assert!(is_injected_stop(&err));
    // 再送: 物理名と印でテーブルを見つけ、テーブルUUIDを結び付けて公開する。
    let r = env
        .worker(Faults::default())
        .create_table(&req)
        .await
        .unwrap();
    assert_eq!(r.state, OperationState::Committed);
    let uuid = env
        .engine
        .current_version(&env.ns, &physical)
        .await
        .unwrap()
        .table_uuid;
    assert_eq!(r.committed[0].table_uuid, uuid);
    assert!(env.store.read(|l| l.published(&uuid).is_some()));
}

#[tokio::test]
async fn create_table_revoked_before_publication_is_handed_to_reclamation() {
    let Some(env) = Env::new(&[("X", "BIGINT")], None).await else {
        return;
    };
    let physical = table_name(ObjectId(fresh_id()));
    let req = CreateTableRequest {
        id: op(),
        principal: "OWNER".into(),
        object: ObjectId(8),
        namespace: env.ns.clone(),
        physical_name: physical.clone(),
        columns: vec![col("A", "BIGINT")],
    };
    env.gate.set(false);
    let err = env
        .worker(Faults::default())
        .create_table(&req)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::CommitConflict, "{err}");
    assert_eq!(env.state(req.id), Some(OperationState::EndedUnpublished));
    let uuid = env
        .engine
        .current_version(&env.ns, &physical)
        .await
        .unwrap()
        .table_uuid;
    assert!(
        env.store.read(|l| l.published(&uuid).is_none()),
        "公開しない"
    );
    assert!(env.store.read(|l| {
        l.reclaim_items().iter().any(|r| matches!(
        r,
        ReclaimItem::Table { table_uuid, .. } if table_uuid.as_deref() == Some(uuid.as_str())
    ))
    }));
}

#[tokio::test]
async fn create_table_whose_publication_response_was_lost_is_committed() {
    let Some(env) = Env::new(&[("X", "BIGINT")], None).await else {
        return;
    };
    let req = CreateTableRequest {
        id: op(),
        principal: "OWNER".into(),
        object: ObjectId(9),
        namespace: env.ns.clone(),
        physical_name: table_name(ObjectId(fresh_id())),
        columns: vec![col("A", "BIGINT")],
    };
    let err = env
        .faulty(FaultPoint::AfterPublish)
        .create_table(&req)
        .await
        .unwrap_err();
    assert!(is_injected_stop(&err));
    // 公開の記録と照合して確定と判定する。二重に公開しない。
    let r = env
        .worker(Faults::default())
        .create_table(&req)
        .await
        .unwrap();
    assert_eq!(r.state, OperationState::Committed);
    assert!(env.store.read(|l| l.reclaim_items().is_empty()));
}

#[tokio::test]
async fn evidence_cleanup_resumes_after_repeated_failures() {
    let Some(env) = Env::new(&[("A", "BIGINT")], None).await else {
        return;
    };
    let baseline = env
        .engine
        .evidence_footprint(&env.ns, &env.table)
        .await
        .unwrap();
    let ddl = |name: &str| SchemaChangeRequest {
        id: op(),
        principal: "OWNER".into(),
        namespace: env.ns.clone(),
        table: env.table.clone(),
        change: SchemaChange::AddColumn(col(name, "BIGINT")),
    };
    env.worker(Faults::default())
        .change_schema(&ddl("B"))
        .await
        .unwrap();
    env.worker(Faults::default())
        .change_schema(&ddl("C"))
        .await
        .unwrap();
    let (count, _) = env
        .engine
        .evidence_footprint(&env.ns, &env.table)
        .await
        .unwrap();
    assert_eq!(count, baseline.0 + 2);

    // 掃除だけを連続して失敗させる。
    let faults = Faults::default();
    faults.fail_cleanup(3);
    let w = env.worker(faults);
    for _ in 0..3 {
        assert!(w.cleanup_evidence(&env.ns, &env.table).await.is_err());
    }
    // 後続のDDL。
    w.change_schema(&ddl("D")).await.unwrap();
    // 掃除を再開する。証跡が残らず、証跡の大きさが元に戻る。
    assert_eq!(w.cleanup_evidence(&env.ns, &env.table).await.unwrap(), 3);
    assert_eq!(
        env.engine
            .evidence_footprint(&env.ns, &env.table)
            .await
            .unwrap(),
        baseline
    );
    // もう一度走らせても何もしない（新しい証跡を作らない）。
    assert_eq!(w.cleanup_evidence(&env.ns, &env.table).await.unwrap(), 0);
}

#[tokio::test]
async fn cleanup_keeps_the_evidence_of_unsettled_operations() {
    let Some(env) = Env::new(&[("A", "BIGINT")], None).await else {
        return;
    };
    // 台帳が知らない証跡（台帳の外で作ったテーブルの作成の印）は、確定を確かめられないので消さない。
    let baseline = env
        .engine
        .evidence_footprint(&env.ns, &env.table)
        .await
        .unwrap();
    let id = op();
    let req = SchemaChangeRequest {
        id,
        principal: "OWNER".into(),
        namespace: env.ns.clone(),
        table: env.table.clone(),
        change: SchemaChange::AddColumn(col("B", "BIGINT")),
    };
    let err = env
        .faulty(FaultPoint::BeforePublish)
        .change_schema(&req)
        .await
        .unwrap_err();
    assert!(is_injected_stop(&err));
    let before = env
        .engine
        .evidence_footprint(&env.ns, &env.table)
        .await
        .unwrap();
    // 確定を永続化していない操作の証跡は消さない。
    assert_eq!(
        env.worker(Faults::default())
            .cleanup_evidence(&env.ns, &env.table)
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        env.engine
            .evidence_footprint(&env.ns, &env.table)
            .await
            .unwrap(),
        before
    );
    env.worker(Faults::default())
        .change_schema(&req)
        .await
        .unwrap();
    assert_eq!(
        env.worker(Faults::default())
            .cleanup_evidence(&env.ns, &env.table)
            .await
            .unwrap(),
        before.0 - baseline.0
    );
    assert_eq!(
        env.engine
            .evidence_footprint(&env.ns, &env.table)
            .await
            .unwrap(),
        baseline
    );
}

#[tokio::test]
async fn a_write_that_fails_its_check_is_recorded_and_replayed() {
    let Some(env) = Env::new(&[("ID", "BIGINT")], Some("(1)")).await else {
        return;
    };
    let id = op();
    let req = env.write(id, "INSERT INTO DB.S.T VALUES ('not a number')");
    let first = env
        .worker(Faults::default())
        .execute(&req)
        .await
        .unwrap_err();
    assert_eq!(first.code, ErrorCode::InvalidValueForType);
    assert_eq!(env.state(id), Some(OperationState::Failed));
    // 再送は、最初の結果（同じエラー）を返し、再実行しない。
    let again = env
        .worker(Faults::default())
        .execute(&req)
        .await
        .unwrap_err();
    assert_eq!(again.code, first.code);
    // 同じ操作IDで内容が違う要求は拒否する。
    let other = env.write(id, "INSERT INTO DB.S.T VALUES (5)");
    assert_eq!(
        env.worker(Faults::default())
            .execute(&other)
            .await
            .unwrap_err()
            .code,
        ErrorCode::OperationIdConflict
    );
    assert_eq!(env.ids().await, vec![1]);
}

#[tokio::test]
async fn schema_change_on_a_table_with_data_records_its_snapshot() {
    let Some(env) = Env::new(&[("ID", "BIGINT")], Some("(1)")).await else {
        return;
    };
    let req = SchemaChangeRequest {
        id: op(),
        principal: "OWNER".into(),
        namespace: env.ns.clone(),
        table: env.table.clone(),
        change: SchemaChange::AddColumn(col("B", "BIGINT")),
    };
    let r = env
        .worker(Faults::default())
        .change_schema(&req)
        .await
        .unwrap();
    assert!(r.committed[0].snapshot_id.is_some());
    assert_eq!(r.committed[0].snapshot_id, env.snapshot().await);
    // 同じ操作IDを別のテーブルに使い回すと拒否する。
    let mut other = req.clone();
    other.table = table_name(ObjectId(fresh_id()));
    env.engine
        .create_table(
            &env.ns,
            &other.table,
            &[col("ID", "BIGINT")],
            Evidence {
                operation: op(),
                child: 0,
            },
        )
        .await
        .unwrap();
    env.worker(Faults::default())
        .adopt_table(&env.ns, &other.table, &[("ID", "BIGINT")])
        .await
        .unwrap();
    assert_eq!(
        env.worker(Faults::default())
            .change_schema(&other)
            .await
            .unwrap_err()
            .code,
        ErrorCode::OperationIdConflict
    );
}

#[tokio::test]
async fn create_table_with_an_invalid_type_fails_before_sending() {
    let Some(env) = Env::new(&[("X", "BIGINT")], None).await else {
        return;
    };
    let req = CreateTableRequest {
        id: op(),
        principal: "OWNER".into(),
        object: ObjectId(10),
        namespace: env.ns.clone(),
        physical_name: table_name(ObjectId(fresh_id())),
        columns: vec![col("A", "NO_SUCH_TYPE")],
    };
    let err = env
        .worker(Faults::default())
        .create_table(&req)
        .await
        .unwrap_err();
    assert_ne!(err.code, ErrorCode::OperationOutcomeUnknown, "{err}");
    assert_eq!(env.state(req.id), Some(OperationState::Failed));
    let again = env
        .worker(Faults::default())
        .create_table(&req)
        .await
        .unwrap_err();
    assert_eq!(again.code, err.code);
}

#[tokio::test]
async fn a_settled_operation_replays_without_reading_the_catalog() {
    let Some(env) = Env::new(&[("ID", "BIGINT")], Some("(1)")).await else {
        return;
    };
    let id = op();
    let req = env.write(id, "INSERT INTO DB.S.T VALUES (2)");
    let first = env.worker(Faults::default()).execute(&req).await.unwrap();
    assert_eq!(first.state, OperationState::Committed);
    // 決着の後に、物理的なテーブルが消えた（カタログから読めない）。
    let cfg = EngineConfig::from_env().unwrap();
    let prefix = env
        .engine
        .rest()
        .config()
        .prefix
        .clone()
        .unwrap_or_default();
    let url = format!(
        "{}/v1/{}/namespaces/{}/tables/{}?purgeRequested=false",
        cfg.catalog_uri.trim_end_matches('/'),
        prefix,
        env.ns,
        env.table
    );
    let resp = reqwest::Client::new().delete(&url).send().await.unwrap();
    assert!(resp.status().is_success(), "{}", resp.status());
    // 再送は、記録した結果をそのまま返す。
    let again = env.worker(Faults::default()).execute(&req).await.unwrap();
    assert_eq!(again, first);
    // 内容が違えば、記録があるので衝突。
    let other = env.write(id, "INSERT INTO DB.S.T VALUES (3)");
    assert_eq!(
        env.worker(Faults::default())
            .execute(&other)
            .await
            .unwrap_err()
            .code,
        ErrorCode::OperationIdConflict
    );
}

#[tokio::test]
async fn an_interrupted_dml_does_not_restart_on_an_unpublished_schema() {
    let Some(env) = Env::new(
        &[("ID", "BIGINT"), ("B", "BIGINT")],
        Some("(1, 10), (2, 20)"),
    )
    .await
    else {
        return;
    };
    // DMLが受付の直後に止まる。
    let id = op();
    let req = env.write(id, "UPDATE DB.S.T SET ID = ID + 1");
    let err = env
        .faulty(FaultPoint::AfterBegin)
        .execute(&req)
        .await
        .unwrap_err();
    assert!(is_injected_stop(&err));
    // 別の操作が列Bを物理的に削除し、公開の前に止まる。
    let drop = SchemaChangeRequest {
        id: op(),
        principal: "OWNER".into(),
        namespace: env.ns.clone(),
        table: env.table.clone(),
        change: SchemaChange::DropColumn("B".into()),
    };
    let err = env
        .faulty(FaultPoint::BeforePublish)
        .change_schema(&drop)
        .await
        .unwrap_err();
    assert!(is_injected_stop(&err));
    let before = env.snapshot().await;
    // 中断したDMLを再送しても、未公開の物理スキーマで書き直さない。
    let err = env
        .worker(Faults::default())
        .execute(&req)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::CatalogVersionChanged, "{err}");
    assert_eq!(env.snapshot().await, before);
    let batches = env.read("SELECT ID, B FROM DB.S.T").await;
    assert_eq!(ints(&batches, 1), vec![10, 20], "削除した列の値が残る");
}

#[tokio::test]
async fn cleanup_completion_is_recorded_even_if_the_evidence_is_already_gone() {
    let Some(env) = Env::new(&[("A", "BIGINT")], None).await else {
        return;
    };
    let id = op();
    let req = SchemaChangeRequest {
        id,
        principal: "OWNER".into(),
        namespace: env.ns.clone(),
        table: env.table.clone(),
        change: SchemaChange::AddColumn(col("B", "BIGINT")),
    };
    env.worker(Faults::default())
        .change_schema(&req)
        .await
        .unwrap();
    // 前回の掃除が証跡を消したが、応答を失って台帳を更新できなかった（台帳を通さずに消して再現する）。
    let store = Arc::clone(&env.store);
    env.engine
        .cleanup_evidence(&env.ns, &env.table, &move |e: &Evidence| {
            store.read(|l| l.evidence_removable(e.operation))
        })
        .await
        .unwrap();
    assert!(
        env.store
            .read(|l| l.operation(id).unwrap().needs_evidence_cleanup())
    );
    // 再開した掃除は、消すキーがなくても完了を記録する。
    assert_eq!(
        env.worker(Faults::default())
            .cleanup_evidence(&env.ns, &env.table)
            .await
            .unwrap(),
        0
    );
    assert!(
        !env.store
            .read(|l| l.operation(id).unwrap().needs_evidence_cleanup())
    );
}

#[tokio::test]
async fn administrative_reconciliation_finds_a_created_table() {
    let Some(env) = Env::new(&[("X", "BIGINT")], None).await else {
        return;
    };
    let physical = table_name(ObjectId(fresh_id()));
    let req = CreateTableRequest {
        id: op(),
        principal: "OWNER".into(),
        object: ObjectId(11),
        namespace: env.ns.clone(),
        physical_name: physical.clone(),
        columns: vec![col("A", "BIGINT")],
    };
    let err = env
        .faulty(FaultPoint::AfterSend)
        .create_table(&req)
        .await
        .unwrap_err();
    assert!(is_injected_stop(&err));
    // 管理者の再照合（作成の印で、作ったテーブルを見つける）。
    let r = env
        .worker(Faults::default())
        .reconcile(req.id, &env.ns, &physical)
        .await
        .unwrap();
    assert_eq!(r.state, OperationState::PublishPending);
    let uuid = env
        .engine
        .current_version(&env.ns, &physical)
        .await
        .unwrap()
        .table_uuid;
    assert_eq!(r.committed[0].table_uuid, uuid);
}

#[tokio::test]
async fn adding_a_not_null_column_is_rejected_before_commit() {
    let Some(env) = Env::new(&[("A", "BIGINT")], None).await else {
        return;
    };
    let mut c = col("B", "BIGINT");
    c.nullable = false;
    let req = SchemaChangeRequest {
        id: op(),
        principal: "OWNER".into(),
        namespace: env.ns.clone(),
        table: env.table.clone(),
        change: SchemaChange::AddColumn(c),
    };
    let before = env
        .engine
        .current_version(&env.ns, &env.table)
        .await
        .unwrap();
    let err = env
        .worker(Faults::default())
        .change_schema(&req)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::FeatureNotSupported, "{err}");
    assert_eq!(env.state(req.id), Some(OperationState::Failed));
    assert_eq!(
        env.engine
            .current_version(&env.ns, &env.table)
            .await
            .unwrap(),
        before
    );
}
