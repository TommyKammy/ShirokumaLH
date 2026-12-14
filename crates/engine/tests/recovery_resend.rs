//! 冪等キーの再送による自動の決着（段階0の計画05b。仕様書 §3.6.4、§3.6.8）。
//!
//! カタログとの間に代理（`support/catalog_proxy.rs`）を置き、元の要求を止めておく・応答を落とす・再送の応答を
//! 差し替えることで、次を確かめる。
//!
//! - 元の要求が遅れて成功する場合、同じ操作IDの同時の再送、最初の応答が失われた場合に、一度分に収束する。
//! - DMLと列の追加で「復旧処理の応答も失う → 復旧の担当を再起動 → 元の要求が遅れて届く」の後に、成功が1回だけで、
//!   終わりの状態が正しく、参照されるファイルが残っている。
//! - 元は成功し、再送は403の場合と、元と再送が競合して409の場合に、不成立と判定されない。
//! - 操作Aの再送の応答が後続の書き込みBを含んでも、Aの確定した版はBを含まない（版は証跡から決める）。
//! - 冪等キーに対応しないカタログ・期限を過ぎた場合は、送り直さずに結果不明のまま止まる。
//!
//! 冪等キーを広告するカタログ（Lakekeeper）でだけ、再送の試験を流す。広告しないカタログ（Basin Catalog）では、
//! 送り直さないことだけを確かめる。`SHIROKUMA_CATALOG_URI` が設定されていなければ、何もせずに終わる。
//!
//! `SHIROKUMA_RECOVERY_BENCH=1` で、正常な書き手を並行して走らせ、復旧1件あたりの追加のコミット数・競合率・
//! 正常な書き手のp95を測る（`recovery_alongside_normal_writers`）。

mod support;

use std::sync::Arc;
use std::time::{Duration, Instant};

use datafusion::arrow::array::{AsArray, RecordBatch};
use datafusion::arrow::datatypes::Int64Type;
use serde_json::json;
use shirokuma_core::id::{ObjectId, OperationId};
use shirokuma_core::operation::{ChildState, LedgerConfig, OperationState};
use shirokuma_engine::error::ErrorCode;
use shirokuma_engine::operations::{
    Clock, Coordinator, FaultPoint, Faults, FixedClock, FlagGate, LedgerStore, SchemaChange,
    SchemaChangeRequest, SystemClock, WriteRequest, is_injected_stop,
};
use shirokuma_engine::physical::{namespace_name, table_name};
use shirokuma_engine::{Binding, ColumnSpec, Engine, EngineConfig, Evidence, StatementScope};
use support::catalog_proxy::{Action, CatalogProxy, forward_then_hold, hold, hold_then_respond};

const CATALOG: &str = "catalog-under-test";

fn fresh_id() -> u128 {
    uuid::Uuid::now_v7().as_u128()
}

fn op() -> OperationId {
    OperationId(fresh_id())
}

fn col(name: &str, ty: &str) -> ColumnSpec {
    ColumnSpec {
        name: name.into(),
        logical_type: ty.into(),
        nullable: true,
    }
}

/// 最初の子要求の冪等キー（子要求のIDは0から）。
fn key_of(id: OperationId) -> String {
    Evidence {
        operation: id,
        child: 0,
    }
    .idempotency_key()
}

struct Env {
    proxy: CatalogProxy,
    engine: Arc<Engine>,
    store: Arc<LedgerStore>,
    ns: String,
    table: String,
}

impl Env {
    /// 代理を通すエンジンと、BIGINTの列 `ID` だけの表を作る。`resend` が真なら、台帳にカタログの設定
    /// （Lakekeeper v0.15.1 の採取の結果）を書く。
    async fn new(resend: bool) -> Option<Env> {
        let Ok(mut cfg) = EngineConfig::from_env() else {
            eprintln!("SHIROKUMA_CATALOG_URI is not set; skipping");
            return None;
        };
        cfg.catalog_type = Some(if resend { "lakekeeper" } else { "basin" }.into());
        cfg.catalog_version = Some("0.15.1".into());
        let proxy = CatalogProxy::start(&cfg.catalog_uri).await;
        cfg.catalog_uri = proxy.uri.clone();
        let engine = Arc::new(Engine::connect(&cfg).await.unwrap());
        let ns = namespace_name(ObjectId(fresh_id()));
        let table = table_name(ObjectId(fresh_id()));
        engine
            .create_table(
                &ns,
                &table,
                &[col("ID", "BIGINT")],
                Evidence {
                    operation: op(),
                    child: 0,
                },
            )
            .await
            .unwrap();
        let store = Arc::new(LedgerStore::new(LedgerConfig::default()));
        let env = Env {
            proxy,
            engine,
            store,
            ns,
            table,
        };
        env.worker(Faults::default())
            .adopt_table(&env.ns, &env.table, &[("ID", "BIGINT")])
            .await
            .unwrap();
        Some(env)
    }

    /// 冪等キーを広告するカタログでだけ流す試験の環境。
    async fn with_keys() -> Option<Env> {
        let env = Env::new(true).await?;
        if env.engine.idempotency_key_lifetime().is_none() {
            eprintln!("the catalog does not advertise idempotency keys; skipping");
            return None;
        }
        Some(env)
    }

    fn worker_at(&self, faults: Faults, clock: Arc<dyn Clock>) -> Coordinator {
        Coordinator::new(
            Arc::clone(&self.engine),
            Arc::clone(&self.store),
            clock,
            Arc::new(faults),
            Arc::new(FlagGate::new(true)),
        )
        .with_catalog(CATALOG)
    }

    /// 担当を作る（再起動は、担当を作り直すこと。台帳とカタログは残る）。
    fn worker(&self, faults: Faults) -> Coordinator {
        self.worker_at(faults, Arc::new(SystemClock))
    }

    fn faulty(&self, point: FaultPoint) -> Coordinator {
        let f = Faults::default();
        f.arm(point);
        self.worker(f)
    }

    fn binding(&self) -> Binding {
        Binding::table("DB.S.T", &self.ns, &self.table)
    }

    fn insert(&self, id: OperationId, values: &str) -> WriteRequest {
        WriteRequest {
            id,
            principal: "ANALYST_U".into(),
            sql: format!("INSERT INTO DB.S.T VALUES {values}"),
            scope: StatementScope {
                bindings: vec![self.binding()],
                ..Default::default()
            },
            namespace: self.ns.clone(),
            table: self.table.clone(),
        }
    }

    /// 台帳を通さない書き込み（別の書き手。対象の表の隔離に掛からない）。
    async fn outside_write(&self, values: &str) {
        self.engine
            .execute(
                &format!("INSERT INTO DB.S.T VALUES {values}"),
                &[self.binding()],
                Some(Evidence {
                    operation: op(),
                    child: 0,
                }),
            )
            .await
            .unwrap();
    }

    async fn ids(&self) -> Vec<i64> {
        let b = self
            .worker(Faults::default())
            .binding("DB.S.T", &self.ns, &self.table)
            .await
            .unwrap();
        ints(
            &self
                .engine
                .execute("SELECT ID FROM DB.S.T", &[b], None)
                .await
                .unwrap()
                .batches,
        )
    }

    async fn snapshot(&self) -> Option<i64> {
        self.engine
            .current_version(&self.ns, &self.table)
            .await
            .unwrap()
            .snapshot_id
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

    fn committed_snapshot(&self, id: OperationId) -> Option<i64> {
        self.store.read(|l| {
            l.operation(id)?
                .children
                .first()?
                .committed
                .as_ref()?
                .snapshot_id
        })
    }

    /// 冪等キーの付いた要求のうち、カタログまで届いたものの数。
    fn sent_with_key(&self, id: OperationId) -> usize {
        self.proxy
            .seen(&key_of(id))
            .iter()
            .filter(|s| s.upstream_status.is_some())
            .count()
    }
}

fn ints(batches: &[RecordBatch]) -> Vec<i64> {
    let mut out: Vec<i64> = batches
        .iter()
        .flat_map(|b| {
            let a = b.column(0).as_primitive::<Int64Type>();
            (0..a.len()).map(|i| a.value(i)).collect::<Vec<_>>()
        })
        .collect();
    out.sort();
    out
}

fn unknown(e: &shirokuma_engine::error::EngineError) -> bool {
    e.code == ErrorCode::OperationOutcomeUnknown
}

#[tokio::test]
async fn a_claimed_but_unsent_request_is_committed_by_resending_with_its_key() {
    let Some(env) = Env::with_keys().await else {
        return;
    };
    let id = op();
    let req = env.insert(id, "(1)");
    // 「送信した可能性あり」に移した直後・送る前に止める（05aでは結果不明のまま止まった場合）。
    let err = env
        .faulty(FaultPoint::AfterClaim)
        .execute(&req)
        .await
        .unwrap_err();
    assert!(is_injected_stop(&err));
    assert_eq!(env.sent_with_key(id), 0);
    // 再送: 証跡がないので、期限内に同じキーで送り直し、証跡を確かめて確定にする。
    let r = env.worker(Faults::default()).execute(&req).await.unwrap();
    assert_eq!(r.state, OperationState::Committed);
    assert_eq!(env.sent_with_key(id), 1);
    assert_eq!(env.ids().await, vec![1]);
    assert_eq!(env.evidence_snapshots(id).await, 1);
    // 決着した後の再送は、カタログに送らずに最初の結果を返す。
    env.worker(Faults::default()).execute(&req).await.unwrap();
    assert_eq!(env.sent_with_key(id), 1);
    assert!(env.store.read(|l| l.operation(id).unwrap().lease.is_none()));
}

#[tokio::test]
async fn a_lost_first_response_is_settled_by_evidence_without_resending() {
    let Some(env) = Env::with_keys().await else {
        return;
    };
    let id = op();
    let req = env.insert(id, "(1)");
    // 元の要求は届き、応答だけを失う。
    env.proxy.on_key(&key_of(id), Action::DropResponse);
    let err = env
        .worker(Faults::default())
        .execute(&req)
        .await
        .unwrap_err();
    assert!(unknown(&err), "{err:?}");
    // 証跡で確定する。送り直さない。
    let r = env.worker(Faults::default()).execute(&req).await.unwrap();
    assert_eq!(r.state, OperationState::Committed);
    assert_eq!(env.sent_with_key(id), 1);
    assert_eq!(env.ids().await, vec![1]);
    assert_eq!(env.evidence_snapshots(id).await, 1);
}

#[tokio::test]
async fn a_delayed_original_and_a_resend_commit_once() {
    let Some(env) = Env::with_keys().await else {
        return;
    };
    let id = op();
    let req = env.insert(id, "(1)");
    let (action, mut original) = hold();
    env.proxy.on_key(&key_of(id), action);
    let a = {
        let w = env.worker(Faults::default());
        let req = req.clone();
        tokio::spawn(async move { w.execute(&req).await })
    };
    original.arrived().await;
    // 元の要求はまだカタログに届いていない。別の担当（再起動）が同じキーで送り直して確定させる。
    let r = env.worker(Faults::default()).execute(&req).await.unwrap();
    assert_eq!(r.state, OperationState::Committed);
    let committed = env.committed_snapshot(id);
    // 元の要求が遅れて届く: カタログは同じキーの2回目を実行しない。
    original.release();
    let late = a.await.unwrap().unwrap();
    assert_eq!(late.state, OperationState::Committed);
    let seen = env.proxy.seen(&key_of(id));
    assert_eq!(seen.len(), 2);
    assert!(seen.iter().all(|s| s.status == 200), "{seen:?}");
    assert_eq!(env.ids().await, vec![1]);
    assert_eq!(env.evidence_snapshots(id).await, 1);
    assert_eq!(env.committed_snapshot(id), committed);
}

#[tokio::test]
async fn concurrent_resends_of_the_same_operation_converge_to_one_execution() {
    let Some(env) = Env::with_keys().await else {
        return;
    };
    // 同じ担当への同時の再送: 1つだけが進み、ほかはその結果を待つ（送り直しは1回）。
    let id = op();
    let req = env.insert(id, "(1)");
    env.faulty(FaultPoint::AfterClaim)
        .execute(&req)
        .await
        .unwrap_err();
    let w = Arc::new(env.worker(Faults::default()));
    let tasks: Vec<_> = (0..4)
        .map(|_| {
            let w = Arc::clone(&w);
            let req = req.clone();
            tokio::spawn(async move { w.execute(&req).await })
        })
        .collect();
    for t in tasks {
        assert_eq!(t.await.unwrap().unwrap().state, OperationState::Committed);
    }
    assert_eq!(env.sent_with_key(id), 1);
    assert_eq!(env.evidence_snapshots(id).await, 1);

    // 別々の担当（別のプロセス）からの同時の再送: カタログが同じキーを1回だけ実行する。処理中の応答を受けた
    // 担当は結果不明を返し、次の再送で確定する。
    let id = op();
    let req = env.insert(id, "(2)");
    env.faulty(FaultPoint::AfterClaim)
        .execute(&req)
        .await
        .unwrap_err();
    let tasks: Vec<_> = (0..4)
        .map(|_| {
            let w = env.worker(Faults::default());
            let req = req.clone();
            tokio::spawn(async move { w.execute(&req).await })
        })
        .collect();
    for t in tasks {
        match t.await.unwrap() {
            Ok(r) => assert_eq!(r.state, OperationState::Committed),
            Err(e) => assert!(unknown(&e), "{e:?}"),
        }
    }
    assert_ne!(env.state(id), Some(OperationState::Failed));
    let r = env.worker(Faults::default()).execute(&req).await.unwrap();
    assert_eq!(r.state, OperationState::Committed);
    assert_eq!(env.ids().await, vec![1, 2]);
    assert_eq!(env.evidence_snapshots(id).await, 1);
    let seen = env.proxy.seen(&key_of(id));
    eprintln!(
        "separate workers: {:?}",
        seen.iter()
            .map(|s| (s.status, s.error_type.clone()))
            .collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn a_lost_recovery_response_a_restart_and_a_late_original_commit_once() {
    let Some(env) = Env::with_keys().await else {
        return;
    };
    let id = op();
    let req = env.insert(id, "(1), (2)");
    let (action, mut original) = hold();
    env.proxy.on_key(&key_of(id), action);
    // 復旧の再送はカタログに届くが、応答を失う。
    env.proxy.on_key(&key_of(id), Action::DropResponse);
    let a = {
        let w = env.worker(Faults::default());
        let req = req.clone();
        tokio::spawn(async move { w.execute(&req).await })
    };
    original.arrived().await;
    let recovered = env.worker(Faults::default()).execute(&req).await.unwrap();
    assert_eq!(recovered.state, OperationState::Committed);
    // 復旧の担当を再起動する: 証跡で確定する（送り直さない）。
    let r = env.worker(Faults::default()).execute(&req).await.unwrap();
    assert_eq!(r.state, OperationState::Committed);
    // 元の要求が遅れて届く。
    original.release();
    a.await.unwrap().unwrap();
    assert_eq!(env.sent_with_key(id), 2, "元と、応答を失った再送だけ");
    assert_eq!(env.evidence_snapshots(id).await, 1);
    assert_eq!(env.state(id), Some(OperationState::Committed));
    // 参照されるファイルが残っている（読める）。借用は解かれ、回収の対象に渡していない。
    assert_eq!(env.ids().await, vec![1, 2]);
    assert!(env.store.read(|l| l.operation(id).unwrap().lease.is_none()));
    assert!(env.store.read(|l| l.reclaim_items().is_empty()));
}

#[tokio::test]
async fn adding_a_column_with_a_lost_recovery_response_and_a_late_original_leaves_one_column() {
    let Some(env) = Env::with_keys().await else {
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
    let (action, mut original) = hold();
    env.proxy.on_key(&key_of(id), action);
    env.proxy.on_key(&key_of(id), Action::DropResponse);
    let a = {
        let w = env.worker(Faults::default());
        let req = req.clone();
        tokio::spawn(async move { w.change_schema(&req).await })
    };
    original.arrived().await;
    let err = env
        .worker(Faults::default())
        .change_schema(&req)
        .await
        .unwrap_err();
    assert!(unknown(&err), "{err:?}");
    let r = env
        .worker(Faults::default())
        .change_schema(&req)
        .await
        .unwrap();
    assert_eq!(r.state, OperationState::Committed);
    original.release();
    let _ = a.await.unwrap();
    assert_eq!(env.state(id), Some(OperationState::Committed));
    assert_eq!(env.sent_with_key(id), 2);
    let t = env.engine.load(&env.ns, &env.table).await.unwrap();
    let fields: Vec<String> = t
        .metadata()
        .current_schema()
        .as_struct()
        .fields()
        .iter()
        .map(|f| f.name.clone())
        .collect();
    assert_eq!(fields, vec!["ID", "B"], "列が一組だけ");
    let published = env
        .store
        .read(|l| l.published(&t.metadata().uuid().to_string()).cloned())
        .unwrap();
    let names: Vec<&str> = published.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, vec!["ID", "B"]);
    assert_eq!(
        published.schema_id,
        t.metadata().current_schema().schema_id()
    );
}

#[tokio::test]
async fn a_forbidden_resend_is_not_a_failure() {
    let Some(env) = Env::with_keys().await else {
        return;
    };
    let id = op();
    let req = env.insert(id, "(1)");
    let (action, mut original) = hold();
    env.proxy.on_key(&key_of(id), action);
    // 元の要求の後に権限が取り消され、再送は403になる。
    env.proxy.on_key(
        &key_of(id),
        Action::Respond(
            403,
            json!({"error": {"code": 403, "type": "ForbiddenException", "message": "revoked"}}),
        ),
    );
    // The same revoked catalog credentials cannot install the fence either.
    env.proxy.on_key(
        &format!("shirokuma.fence.{:032x}.0", id.0),
        Action::Respond(403, json!({})),
    );
    let a = {
        let w = env.worker(Faults::default());
        let req = req.clone();
        tokio::spawn(async move { w.execute(&req).await })
    };
    original.arrived().await;
    let err = env
        .worker(Faults::default())
        .execute(&req)
        .await
        .unwrap_err();
    assert!(unknown(&err), "{err:?}");
    assert_eq!(env.state(id), Some(OperationState::Unknown));
    // 元の要求は成功する。
    original.release();
    assert_eq!(a.await.unwrap().unwrap().state, OperationState::Committed);
    assert_eq!(env.ids().await, vec![1]);
    assert_eq!(env.evidence_snapshots(id).await, 1);
}

#[tokio::test]
async fn an_inconclusive_same_key_resend_allows_a_fence_before_expiry() {
    let Some(env) = Env::with_keys().await else {
        return;
    };
    let id = op();
    let req = env.insert(id, "(1)");
    let (action, mut original) = hold();
    env.proxy.on_key(&key_of(id), action);
    // カタログが元の要求を処理している間の再送（Lakekeeper の処理中の応答）。
    env.proxy.on_key(
        &key_of(id),
        Action::Respond(
            409,
            json!({"error": {"code": 409, "type": "RequestInProgress",
                   "message": "A request with this idempotency key is currently being processed. Please retry later."}}),
        ),
    );
    let a = {
        let w = env.worker(Faults::default());
        let req = req.clone();
        tokio::spawn(async move { w.execute(&req).await })
    };
    original.arrived().await;
    let err = env
        .worker(Faults::default())
        .execute(&req)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::CommitConflict);
    assert_eq!(env.state(id), Some(OperationState::Failed));
    original.release();
    assert_eq!(
        a.await.unwrap().unwrap_err().code,
        ErrorCode::CommitConflict
    );
    assert_eq!(env.evidence_snapshots(id).await, 0);
}

#[tokio::test]
async fn a_resend_conflict_is_settled_by_the_other_writers_snapshot() {
    let Some(env) = Env::with_keys().await else {
        return;
    };
    let id = op();
    let req = env.insert(id, "(1)");
    let (action, mut original) = hold();
    env.proxy.on_key(&key_of(id), action);
    let a = {
        let w = env.worker(Faults::default());
        let req = req.clone();
        tokio::spawn(async move { w.execute(&req).await })
    };
    original.arrived().await;
    // 別の書き手が先にコミットし、元の要求の要件（mainのスナップショット）が満たされなくなる。
    env.outside_write("(9)").await;
    // 再送はカタログで要件の不一致（409）になるが、Lakekeeper は終端の失敗を保存しないので、立証できない。
    let err = env
        .worker(Faults::default())
        .execute(&req)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::CommitConflict);
    assert_eq!(env.state(id), Some(OperationState::Failed));
    let seen = env.proxy.seen(&key_of(id));
    assert_eq!(seen.last().unwrap().status, 409);
    assert_eq!(
        seen.last().unwrap().error_type.as_deref(),
        Some("CatalogCommitConflicts")
    );
    // The late original cannot satisfy its immutable main requirement.
    original.release();
    let e = a.await.unwrap().unwrap_err();
    assert_eq!(e.code, ErrorCode::CommitConflict);
    assert_eq!(env.state(id), Some(OperationState::Failed));
    assert!(env.store.read(|l| !l.reclaim_items().is_empty()));
    assert_eq!(env.evidence_snapshots(id).await, 0);
    assert_eq!(env.ids().await, vec![9]);
}

#[tokio::test]
async fn an_original_that_loses_the_race_to_the_resend_is_not_a_failure() {
    let Some(env) = Env::with_keys().await else {
        return;
    };
    let id = op();
    let req = env.insert(id, "(1)");
    // 元の要求はカタログで再送に負け、要件の不一致（409）で拒まれる。再送はコミットするが、応答が遅い。
    let (first, mut original) = hold_then_respond(
        409,
        json!({"error": {"code": 409, "type": "CatalogCommitConflicts",
               "message": "Requirement failed: Branch or tag main's snapshot has changed"}}),
    );
    let (second, mut resend) = forward_then_hold();
    env.proxy.on_key(&key_of(id), first);
    env.proxy.on_key(&key_of(id), second);
    let a = {
        let w = env.worker(Faults::default());
        let req = req.clone();
        tokio::spawn(async move { w.execute(&req).await })
    };
    original.arrived().await;
    let b = {
        let w = env.worker(Faults::default());
        let req = req.clone();
        tokio::spawn(async move { w.execute(&req).await })
    };
    resend.arrived().await;
    // 再送はコミット済み（応答は止めてある）。元の要求の拒否が先に届いても、不成立にしない。
    original.release();
    let e = a.await.unwrap().unwrap_err();
    assert!(unknown(&e), "{e:?}");
    assert_eq!(env.state(id), Some(OperationState::Unknown));
    assert!(
        env.store.read(|l| l.reclaim_items().is_empty()),
        "ファイルを回収に渡さない"
    );
    // 再送の応答が届き、証跡で確定する。
    resend.release();
    assert_eq!(b.await.unwrap().unwrap().state, OperationState::Committed);
    assert_eq!(env.state(id), Some(OperationState::Committed));
    assert_eq!(env.ids().await, vec![1]);
    assert_eq!(env.evidence_snapshots(id).await, 1);
    assert!(env.store.read(|l| l.reclaim_items().is_empty()));
}

#[tokio::test]
async fn the_committed_version_comes_from_evidence_not_from_a_newer_resend_response() {
    let Some(env) = Env::with_keys().await else {
        return;
    };
    let id = op();
    let req = env.insert(id, "(1)");
    let (first, mut original) = hold();
    let (second, mut resend) = hold();
    env.proxy.on_key(&key_of(id), first);
    env.proxy.on_key(&key_of(id), second);
    let a = {
        let w = env.worker(Faults::default());
        let req = req.clone();
        tokio::spawn(async move { w.execute(&req).await })
    };
    original.arrived().await;
    // 復旧の担当は証跡を探し（まだない）、同じキーで送り直す。その再送を止めておく。
    let b = {
        let w = env.worker(Faults::default());
        let req = req.clone();
        tokio::spawn(async move { w.execute(&req).await })
    };
    resend.arrived().await;
    // 元の要求が確定し、その後に別の書き込みBが進む。
    original.release();
    assert_eq!(a.await.unwrap().unwrap().state, OperationState::Committed);
    let mine = env.committed_snapshot(id);
    env.outside_write("(2)").await;
    let after_b = env.snapshot().await;
    assert_ne!(mine, after_b);
    // 再送の応答（保存した成功）は、Bを含む新しい状態を返すが、確定した版は証跡のスナップショットのまま。
    resend.release();
    assert_eq!(b.await.unwrap().unwrap().state, OperationState::Committed);
    assert_eq!(env.committed_snapshot(id), mine);
    assert_eq!(env.evidence_snapshots(id).await, 1);
    let seen = env.proxy.seen(&key_of(id));
    assert_eq!(seen.len(), 2);
    assert!(seen.iter().all(|s| s.status == 200), "{seen:?}");
}

#[tokio::test]
async fn without_resend_or_after_expiry_an_empty_fence_releases_quarantine() {
    // カタログの設定がない（冪等キーに対応しないカタログ。Basin Catalog を含む）。
    if let Some(env) = Env::new(false).await {
        let id = op();
        let req = env.insert(id, "(1)");
        env.faulty(FaultPoint::AfterClaim)
            .execute(&req)
            .await
            .unwrap_err();
        let err = env
            .worker(Faults::default())
            .execute(&req)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::CommitConflict);
        assert_eq!(env.state(id), Some(OperationState::Failed));
        assert_eq!(env.sent_with_key(id), 0, "送り直さない");
        // The empty fence permits a new operation and releases the lease.
        assert!(!env.store.read(|l| l.may_rerun(id)));
        assert!(env.store.read(|l| l.operation(id).unwrap().lease.is_none()));
        assert_eq!(env.evidence_snapshots(id).await, 0);
        assert_eq!(env.ids().await, Vec::<i64>::new());
    }

    // 冪等キーの期限を過ぎた（期限の手前の余裕を含む）。
    let Some(env) = Env::with_keys().await else {
        return;
    };
    let lifetime = shirokuma_engine::operations::parse_duration_seconds(
        env.engine.idempotency_key_lifetime().unwrap(),
    )
    .unwrap();
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let clock = Arc::new(FixedClock::at_millis(now_ms));
    let id = op();
    let req = env.insert(id, "(1)");
    let f = Faults::default();
    f.arm(FaultPoint::AfterClaim);
    env.worker_at(f, clock.clone())
        .execute(&req)
        .await
        .unwrap_err();
    clock.set_millis(now_ms + (lifetime - 120) * 1000);
    let err = env
        .worker_at(Faults::default(), clock.clone())
        .execute(&req)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::CommitConflict);
    assert_eq!(env.sent_with_key(id), 0, "期限を過ぎた子要求を送り直さない");
    let child = env
        .store
        .read(|l| l.operation(id).unwrap().children[0].state);
    assert_eq!(child, ChildState::Failed);
    assert_eq!(env.ids().await, Vec::<i64>::new());
}

// ---- 正常な書き手と並行させた測定 ----

fn p95(mut xs: Vec<Duration>) -> Duration {
    if xs.is_empty() {
        return Duration::ZERO;
    }
    xs.sort();
    xs[((xs.len() as f64) * 0.95).ceil() as usize - 1]
}

#[derive(Default, Debug)]
struct WriterStats {
    latencies: Vec<Duration>,
    ok: usize,
    conflicts: usize,
    quarantined: usize,
    other: usize,
    other_codes: std::collections::BTreeMap<String, usize>,
}

/// 正常な書き手 `writers` 人が、それぞれ `rounds` 回 INSERT する。
async fn run_writers(env: &Arc<Env>, writers: usize, rounds: usize, base: i64) -> WriterStats {
    let tasks: Vec<_> = (0..writers)
        .map(|w| {
            let env = Arc::clone(env);
            tokio::spawn(async move {
                let mut s = WriterStats::default();
                for r in 0..rounds {
                    let v = base + (w * 1000 + r) as i64;
                    let started = Instant::now();
                    let res = env
                        .worker(Faults::default())
                        .execute(&env.insert(op(), &format!("({v})")))
                        .await;
                    s.latencies.push(started.elapsed());
                    match res {
                        Ok(_) => s.ok += 1,
                        Err(e) if e.code == ErrorCode::CommitConflict => s.conflicts += 1,
                        Err(e) if e.code == ErrorCode::OperationOutcomeUnknown => {
                            s.quarantined += 1
                        }
                        Err(e) => {
                            s.other += 1;
                            *s.other_codes.entry(format!("{:?}", e.code)).or_default() += 1;
                        }
                    }
                }
                s
            })
        })
        .collect();
    let mut all = WriterStats::default();
    for t in tasks {
        let s = t.await.unwrap();
        all.latencies.extend(s.latencies);
        all.ok += s.ok;
        all.conflicts += s.conflicts;
        all.quarantined += s.quarantined;
        all.other += s.other;
        for (k, v) in s.other_codes {
            *all.other_codes.entry(k).or_default() += v;
        }
    }
    all
}

/// 送る前に止まった操作を `n` 件作り、それぞれ少し後に再送で決着させる。止められた操作のIDと、決着までの時間。
async fn run_recoveries(env: &Arc<Env>, n: usize, base: i64) -> (Vec<OperationId>, Vec<Duration>) {
    let mut ids = Vec::new();
    let mut times = Vec::new();
    for i in 0..n {
        let id = op();
        let req = env.insert(id, &format!("({})", base + i as i64));
        // 送る前に止まった操作だけを数える（受付の時点で隔離や競合で断られたものは除く）。
        let stopped = env
            .faulty(FaultPoint::AfterClaim)
            .execute(&req)
            .await
            .err()
            .is_some_and(|e| is_injected_stop(&e));
        if !stopped {
            continue;
        }
        ids.push(id);
        tokio::time::sleep(Duration::from_millis(100)).await;
        let started = Instant::now();
        let _ = env.worker(Faults::default()).execute(&req).await;
        times.push(started.elapsed());
    }
    (ids, times)
}

async fn report_recoveries(
    label: &str,
    env: &Env,
    ids: &[OperationId],
    times: Vec<Duration>,
) -> usize {
    let mut extra_commits = 0usize;
    let mut resends = 0usize;
    let mut states = std::collections::BTreeMap::<String, usize>::new();
    for id in ids {
        extra_commits += env.evidence_snapshots(*id).await.saturating_sub(1);
        resends += env.sent_with_key(*id);
        *states
            .entry(format!("{:?}", env.state(*id).unwrap()))
            .or_default() += 1;
    }
    let held = env.worker(Faults::default()).quarantined_bytes();
    eprintln!(
        "RECOVERY_BENCH {label} recoveries: started={} states={states:?} resends_sent={resends} \
         resends_per_recovery={:.2} extra_commits={extra_commits} recovery_p95_ms={} quarantined_bytes={held}",
        ids.len(),
        resends as f64 / ids.len().max(1) as f64,
        p95(times).as_millis()
    );
    extra_commits
}

fn report_writers(label: &str, s: &WriterStats) {
    let n = (s.ok + s.conflicts + s.quarantined + s.other).max(1) as f64;
    eprintln!(
        "RECOVERY_BENCH {label} writers: ok={} conflicts={} quarantined={} other={} conflict_rate={:.3} \
         quarantine_rate={:.3} p95_ms={} other_codes={:?}",
        s.ok,
        s.conflicts,
        s.quarantined,
        s.other,
        s.conflicts as f64 / n,
        s.quarantined as f64 / n,
        p95(s.latencies.clone()).as_millis(),
        s.other_codes
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn recovery_alongside_normal_writers() {
    if std::env::var("SHIROKUMA_RECOVERY_BENCH").is_err() {
        eprintln!("SHIROKUMA_RECOVERY_BENCH is not set; skipping");
        return;
    }
    let (Some(rec), Some(wr)) = (Env::with_keys().await, Env::with_keys().await) else {
        return;
    };
    let (rec, wr) = (Arc::new(rec), Arc::new(wr));
    let writers: usize = 4;
    let rounds: usize = 15;
    let recoveries: usize = 10;
    let mut extra = 0;

    // A: 競合する書き手のいない表で、送る前に止まった操作を再送で決着させる。
    let (ids, times) = run_recoveries(&rec, recoveries, 1_000_000).await;
    extra += report_recoveries("A_alone", &rec, &ids, times).await;

    // B: 別の表の正常な書き手（基準と、復旧と並行）。
    let baseline = run_writers(&wr, writers, rounds, 2_000_000).await;
    report_writers("B_baseline", &baseline);
    let r = {
        let rec = Arc::clone(&rec);
        tokio::spawn(async move { run_recoveries(&rec, recoveries, 3_000_000).await })
    };
    let during = run_writers(&wr, writers, rounds, 4_000_000).await;
    let (ids, times) = r.await.unwrap();
    report_writers("B_other_table", &during);
    extra += report_recoveries("B_other_table", &rec, &ids, times).await;

    // C: 同じ表の正常な書き手と並行（止まった操作の要件が、ほかの書き手のコミットで満たされなくなる）。
    let r = {
        let wr = Arc::clone(&wr);
        tokio::spawn(async move { run_recoveries(&wr, recoveries, 5_000_000).await })
    };
    let same = run_writers(&wr, writers, rounds, 6_000_000).await;
    let (ids, times) = r.await.unwrap();
    report_writers("C_same_table", &same);
    extra += report_recoveries("C_same_table", &wr, &ids, times).await;

    assert_eq!(extra, 0, "同じ操作が2回コミットされない");
}

#[test]
fn basin_concurrent_update_without_proof_is_unknown() {
    use shirokuma_engine::engine::{CommitOutcome, commit_outcome};
    use shirokuma_engine::rest::CommitResponse;
    assert_eq!(
        commit_outcome(&CommitResponse {
            status: 409,
            body: serde_json::json!({"error": {"type": "ConcurrentUpdateError"}})
        }),
        CommitOutcome::Unknown
    );
}

#[tokio::test]
async fn lost_fence_reply_and_an_original_winning_the_race_are_resolved_by_reread() {
    for original_wins in [false, true] {
        let Some(env) = Env::new(false).await else {
            return;
        };
        let id = op();
        let req = env.insert(id, "(1)");
        env.faulty(FaultPoint::AfterClaim)
            .execute(&req)
            .await
            .unwrap_err();
        let marker = format!("shirokuma.fence.{:032x}.0", id.0);
        let recovery = env.worker(Faults::default());
        if original_wins {
            let (action, mut held) = hold();
            env.proxy.on_key(&marker, action);
            let future = recovery.reconcile(id, &env.ns, &env.table);
            let send_original = async {
                held.arrived().await;
                let body = env
                    .store
                    .read(|l| l.operation(id).unwrap().children[0].body.clone().unwrap());
                let body = shirokuma_engine::snapshot::CommitBody::from_json(&body).unwrap();
                assert_eq!(
                    env.engine
                        .send_body(&env.ns, &env.table, &body, None)
                        .await
                        .unwrap()
                        .status,
                    200
                );
                held.release();
            };
            let (r, ()) = tokio::join!(future, send_original);
            assert_eq!(r.unwrap().state, OperationState::Committed);
            assert_eq!(env.ids().await, vec![1]);
            assert_eq!(env.proxy.seen(&marker)[0].upstream_status, Some(409));
        } else {
            env.proxy.on_key(&marker, Action::DropResponse);
            assert_eq!(
                recovery
                    .reconcile(id, &env.ns, &env.table)
                    .await
                    .unwrap()
                    .state,
                OperationState::Failed
            );
            assert_eq!(
                recovery
                    .reconcile(id, &env.ns, &env.table)
                    .await
                    .unwrap()
                    .state,
                OperationState::Failed
            );
            let seen = env.proxy.seen(&marker);
            assert_eq!(seen.len(), 1);
            assert_eq!((seen[0].status, seen[0].upstream_status), (502, Some(200)));
            assert!(env.ids().await.is_empty());
        }
    }
}

/// 1A-10。実時間で広告期限を超えるため、通常のCIでは固定時計の境界試験を使う。
#[tokio::test]
#[ignore = "requires local Lakekeeper v0.15.1 and 30 minutes"]
async fn recovery_after_real_lakekeeper_expiry() {
    let sent = Env::with_keys().await.expect("Lakekeeper required");
    let unsent = Env::with_keys().await.unwrap();
    let lifetime = shirokuma_engine::operations::parse_duration_seconds(
        sent.engine.idempotency_key_lifetime().unwrap(),
    )
    .unwrap();
    assert_eq!(lifetime, 1800);
    let a = op();
    let b = op();
    let accepted = sent.insert(a, "(1)");
    let claimed = unsent.insert(b, "(2)");
    sent.proxy.on_key(&key_of(a), Action::DropResponse);
    let err = sent
        .worker(Faults::default())
        .execute(&accepted)
        .await
        .unwrap_err();
    assert!(unknown(&err));
    unsent
        .faulty(FaultPoint::AfterClaim)
        .execute(&claimed)
        .await
        .unwrap_err();
    assert_eq!(sent.sent_with_key(a), 1);
    assert_eq!(unsent.sent_with_key(b), 0);

    eprintln!("waiting past Lakekeeper's {lifetime}s key lifetime");
    tokio::time::sleep(Duration::from_secs(lifetime as u64 + 1)).await;

    let result = sent
        .worker(Faults::default())
        .execute(&accepted)
        .await
        .unwrap();
    assert_eq!(result.state, OperationState::Committed);
    assert_eq!(sent.sent_with_key(a), 1);
    assert_eq!(sent.evidence_snapshots(a).await, 1);
    assert_eq!(sent.ids().await, vec![1]);

    let err = unsent
        .worker(Faults::default())
        .execute(&claimed)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::CommitConflict);
    assert_eq!(unsent.state(b), Some(OperationState::Failed));
    assert_eq!(unsent.sent_with_key(b), 0);
    assert_eq!(unsent.evidence_snapshots(b).await, 0);
    assert!(unsent.ids().await.is_empty());
}
