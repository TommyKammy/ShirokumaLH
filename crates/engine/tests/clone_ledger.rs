//! 台帳を通したCLONE（段階0の計画06aのローカルの受け入れ条件のうち、操作と公開に関わるもの。仕様書 §3.6、§7.2）。
//! Lakekeeper＋SeaweedFS に対して、複数のテーブルのCLONEを1つの操作として行い、子要求の結果が混在した場合、
//! 公開の直前に `REVOKE` した場合、登録の応答を失った場合、カタログの保守の前後を確かめる。
//!
//! `SHIROKUMA_CATALOG_URI` が設定されていなければ、何もせずに終わる。
//!
//! ```bash
//! deploy/native/up.sh
//! source deploy/native/env.sh
//! cargo test -p shirokuma-engine --test clone_ledger -- --nocapture
//! ```

use std::sync::Arc;

use datafusion::arrow::util::display::array_value_to_string;
use shirokuma_core::id::{ObjectId, OperationId};
use shirokuma_core::operation::{ChildState, LedgerConfig, OperationState, ReclaimItem};
use shirokuma_engine::clone::CloneMethod;
use shirokuma_engine::error::ErrorCode;
use shirokuma_engine::operations::{
    CloneTableItem, CloneTablesRequest, Coordinator, FaultPoint, Faults, FlagGate, LedgerStore,
    SystemClock, is_injected_stop,
};
use shirokuma_engine::physical::{namespace_name, table_name};
use shirokuma_engine::{Binding, ColumnSpec, Engine, EngineConfig, Evidence};

fn config() -> Option<EngineConfig> {
    if std::env::var("SHIROKUMA_CATALOG_URI").is_err() {
        eprintln!("SHIROKUMA_CATALOG_URI is not set; skipping clone ledger tests");
        return None;
    }
    let mut cfg = EngineConfig::from_env().unwrap();
    cfg.catalog_version = None;
    Some(cfg)
}

fn fresh_id() -> u128 {
    uuid::Uuid::now_v7().as_u128()
}

/// 複製元のデータベース（3つのテーブル）と、台帳・担当を作り直せる環境。
struct Env {
    engine: Arc<Engine>,
    store: Arc<LedgerStore>,
    gate: Arc<FlagGate>,
    source_ns: String,
    sources: Vec<String>,
    target_ns: String,
}

impl Env {
    async fn new() -> Option<Env> {
        let cfg = config()?;
        let engine = Arc::new(Engine::connect(&cfg).await.unwrap());
        let source_ns = namespace_name(ObjectId(fresh_id()));
        let mut sources = Vec::new();
        for i in 0..3i64 {
            let t = table_name(ObjectId(fresh_id()));
            let cols = vec![ColumnSpec {
                name: "ID".into(),
                logical_type: "BIGINT".into(),
                nullable: true,
            }];
            engine
                .create_table(&source_ns, &t, &cols, ev(fresh_id(), 0))
                .await
                .unwrap();
            engine
                .execute(
                    &format!(
                        "INSERT INTO DB.S.T VALUES ({}), ({})",
                        i * 10 + 1,
                        i * 10 + 2
                    ),
                    &[Binding::table("DB.S.T", &source_ns, &t)],
                    Some(ev(fresh_id(), 0)),
                )
                .await
                .unwrap();
            sources.push(t);
        }
        Some(Env {
            engine,
            store: Arc::new(LedgerStore::new(LedgerConfig::default())),
            gate: Arc::new(FlagGate::new(true)),
            source_ns,
            sources,
            target_ns: namespace_name(ObjectId(fresh_id())),
        })
    }

    fn worker(&self, faults: Faults) -> Coordinator {
        Coordinator::new(
            Arc::clone(&self.engine),
            Arc::clone(&self.store),
            Arc::new(SystemClock),
            Arc::new(faults),
            self.gate.clone(),
        )
    }

    fn request(&self, method: CloneMethod) -> CloneTablesRequest {
        CloneTablesRequest {
            id: OperationId(fresh_id()),
            principal: "CLONER".into(),
            method,
            source_namespace: self.source_ns.clone(),
            target_namespace: self.target_ns.clone(),
            snapshot_id: None,
            tables: self
                .sources
                .iter()
                .map(|s| CloneTableItem {
                    source_table: s.clone(),
                    object: ObjectId(fresh_id()),
                    physical_name: table_name(ObjectId(fresh_id())),
                })
                .collect(),
        }
    }

    fn states(&self, id: OperationId) -> (OperationState, Vec<ChildState>) {
        self.store.read(|l| {
            let op = l.operation(id).unwrap();
            (op.state, op.children.iter().map(|c| c.state).collect())
        })
    }

    fn reclaimed(&self, id: OperationId) -> Vec<String> {
        self.store.read(|l| {
            l.reclaim_items()
                .iter()
                .filter_map(|r| match r {
                    ReclaimItem::Table {
                        operation,
                        physical_name,
                        ..
                    } if *operation == id => Some(physical_name.clone()),
                    _ => None,
                })
                .collect()
        })
    }

    async fn ids(&self, ns: &str, table: &str) -> Vec<String> {
        let r = self
            .engine
            .execute(
                "SELECT ID FROM DB.S.T",
                &[Binding::table("DB.S.T", ns, table)],
                None,
            )
            .await
            .unwrap();
        let mut out: Vec<String> = r
            .batches
            .iter()
            .flat_map(|b| (0..b.num_rows()).map(|i| array_value_to_string(b.column(0), i).unwrap()))
            .collect();
        out.sort();
        out
    }

    async fn exists(&self, ns: &str, table: &str) -> bool {
        self.engine.load(ns, table).await.is_ok()
    }
}

fn ev(op: u128, child: u32) -> Evidence {
    Evidence {
        operation: OperationId(op),
        child,
    }
}

/// すべての子要求が確定すると、1回で公開される。
#[tokio::test]
async fn cloning_tables_publishes_once_when_every_child_commits() {
    for method in [
        CloneMethod::Register,
        CloneMethod::AddFiles,
        CloneMethod::Copy,
    ] {
        let Some(env) = Env::new().await else {
            return;
        };
        let req = env.request(method);
        let r = env
            .worker(Faults::default())
            .clone_tables(&req)
            .await
            .unwrap();
        assert_eq!(r.state, OperationState::Committed, "{method:?}");
        assert_eq!(r.committed.len(), 3);
        for (item, src) in req.tables.iter().zip(&env.sources) {
            assert_eq!(
                env.ids(&env.target_ns, &item.physical_name).await,
                env.ids(&env.source_ns, src).await,
                "{method:?}"
            );
        }
        assert!(env.reclaimed(req.id).is_empty());
    }
}

/// 子要求が「確定・結果不明・未送信」の混在: 公開せず、何も回収せず、結果不明のまま止まる。
/// 再送しても、送信した可能性のある子要求は証跡が見えないので結果不明のまま、未送信の子要求は取り消される。
/// カタログの保守（証跡の掃除）の前後で、未照合の証跡が残る。
#[tokio::test]
async fn a_mix_of_committed_unknown_and_unsent_is_not_published() {
    let Some(env) = Env::new().await else {
        return;
    };
    let req = env.request(CloneMethod::AddFiles);
    // 2つ目の子要求を「送信した可能性あり」にした直後・送る前に止める。
    let faults = Faults::default();
    faults.arm_nth(FaultPoint::AfterClaim, 2);
    let e = env.worker(faults).clone_tables(&req).await.unwrap_err();
    assert!(is_injected_stop(&e), "{e:?}");
    assert_eq!(
        env.states(req.id),
        (
            OperationState::Running,
            vec![
                ChildState::Committed,
                ChildState::MaybeSent,
                ChildState::Unsent
            ]
        )
    );
    // 公開されず、決着していないので何も回収の手順に渡さない（作ったテーブルを残して保護する）。
    assert!(env.reclaimed(req.id).is_empty());
    let first = &req.tables[0].physical_name;
    assert!(env.exists(&env.target_ns, first).await);

    // 証跡の掃除（カタログの保守の代わり）の前後で、未照合の証跡が残る。
    let key = ev(req.id.0, 0).key();
    let has_evidence = |t: iceberg::table::Table| {
        let m = t.metadata();
        (
            m.properties().contains_key(&key),
            m.current_snapshot()
                .is_some_and(|s| s.summary().additional_properties.contains_key(&key)),
        )
    };
    assert_eq!(
        has_evidence(env.engine.load(&env.target_ns, first).await.unwrap()),
        (true, true)
    );
    env.worker(Faults::default())
        .cleanup_evidence(&env.target_ns, first)
        .await
        .unwrap();

    // 再送: 2つ目は証跡がないので結果不明、3つ目は取り消し。操作は結果不明のまま止まる。
    let e = env
        .worker(Faults::default())
        .clone_tables(&req)
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::OperationOutcomeUnknown, "{e:?}");
    assert_eq!(
        env.states(req.id),
        (
            OperationState::Unknown,
            vec![
                ChildState::Committed,
                ChildState::Unknown,
                ChildState::Cancelled
            ]
        )
    );
    assert!(env.reclaimed(req.id).is_empty());
    assert!(
        !env.exists(&env.target_ns, &req.tables[2].physical_name)
            .await
    );
    env.worker(Faults::default())
        .cleanup_evidence(&env.target_ns, first)
        .await
        .unwrap();
    assert_eq!(
        has_evidence(env.engine.load(&env.target_ns, first).await.unwrap()),
        (true, true),
        "unreconciled evidence must survive maintenance"
    );
}

/// 子要求が「確定・終端の失敗・未送信」の混在: 未公開で終了し、作ったテーブルが回収の手順に渡り、
/// 回収しても複製元と共有するファイルは残る。
#[tokio::test]
async fn a_mix_of_committed_failed_and_unsent_ends_unpublished() {
    for method in [CloneMethod::Register, CloneMethod::AddFiles] {
        let Some(env) = Env::new().await else {
            return;
        };
        let req = env.request(method);
        // 2つ目の複製先の物理名に、別の要求のテーブルを先に作っておく（登録・作成が409で不成立になる）。
        env.engine
            .create_table(
                &env.target_ns,
                &req.tables[1].physical_name,
                &[ColumnSpec {
                    name: "X".into(),
                    logical_type: "BIGINT".into(),
                    nullable: true,
                }],
                ev(fresh_id(), 0),
            )
            .await
            .unwrap();
        let e = env
            .worker(Faults::default())
            .clone_tables(&req)
            .await
            .unwrap_err();
        assert_ne!(
            e.code,
            ErrorCode::OperationOutcomeUnknown,
            "{method:?}: {e:?}"
        );
        assert_eq!(
            env.states(req.id),
            (
                OperationState::EndedUnpublished,
                vec![
                    ChildState::Committed,
                    ChildState::Failed,
                    ChildState::Cancelled
                ]
            ),
            "{method:?}"
        );
        let first = req.tables[0].physical_name.clone();
        assert_eq!(env.reclaimed(req.id), vec![first.clone()], "{method:?}");

        // 回収の手順: 作ったテーブルを回収しても、複製元は読める（共有するファイルを消さない）。
        let before = env.ids(&env.source_ns, &env.sources[0]).await;
        let report = env
            .engine
            .collect_table(
                &env.target_ns,
                &first,
                &[(env.source_ns.clone(), env.sources[0].clone())],
            )
            .await
            .unwrap();
        assert!(report.shared > 0, "{method:?}: {report:?}");
        assert_eq!(env.ids(&env.source_ns, &env.sources[0]).await, before);
        // 別の要求のテーブルには触れていない。
        assert!(
            env.exists(&env.target_ns, &req.tables[1].physical_name)
                .await
        );
    }
}

/// 複数のテーブルのCLONEで、最後の子要求の成功の直後に `REVOKE` すると、未公開で終了する。
#[tokio::test]
async fn revoking_after_the_last_child_ends_unpublished() {
    let Some(env) = Env::new().await else {
        return;
    };
    let req = env.request(CloneMethod::Register);
    // 公開の時点の再認可が失敗する（最後の子要求の後、公開の前の REVOKE）。
    env.gate.set(false);
    let e = env
        .worker(Faults::default())
        .clone_tables(&req)
        .await
        .unwrap_err();
    assert_ne!(e.code, ErrorCode::OperationOutcomeUnknown, "{e:?}");
    assert_eq!(
        env.states(req.id),
        (
            OperationState::EndedUnpublished,
            vec![ChildState::Committed; 3]
        )
    );
    let mut reclaimed = env.reclaimed(req.id);
    reclaimed.sort();
    let mut created: Vec<String> = req.tables.iter().map(|t| t.physical_name.clone()).collect();
    created.sort();
    assert_eq!(reclaimed, created);
    // 権限を戻して再送しても、決着した操作は公開しない。
    env.gate.set(true);
    assert!(
        env.worker(Faults::default())
            .clone_tables(&req)
            .await
            .is_err()
    );
    assert_eq!(env.states(req.id).0, OperationState::EndedUnpublished);
}

/// registerTable の応答を落としても、再送で、複製先の物理名・テーブルUUID・子要求の証跡で照合して確定する。
/// 複製元の印（複製元の作成の証跡）と取り違えない。
#[tokio::test]
async fn a_lost_register_response_is_reconciled_by_name_uuid_and_evidence() {
    let Some(env) = Env::new().await else {
        return;
    };
    let req = env.request(CloneMethod::Register);
    let faults = Faults::default();
    faults.arm(FaultPoint::AfterSend);
    let e = env.worker(faults).clone_tables(&req).await.unwrap_err();
    assert!(is_injected_stop(&e), "{e:?}");
    assert_eq!(
        env.states(req.id).1,
        vec![
            ChildState::MaybeSent,
            ChildState::Unsent,
            ChildState::Unsent
        ]
    );
    // 登録は届いている。複製先には今回の子要求の印だけがあり、複製元の印はない。
    let first = &req.tables[0].physical_name;
    let t = env.engine.load(&env.target_ns, first).await.unwrap();
    let marks: Vec<&String> = t
        .metadata()
        .properties()
        .keys()
        .filter(|k| k.starts_with("shirokuma."))
        .collect();
    assert_eq!(marks, vec![&ev(req.id.0, 0).key()]);
    env.store.read(|l| {
        let lease = l.operation(req.id).unwrap().lease.as_ref().unwrap();
        assert_eq!(lease.sources.len(), 3);
        assert_eq!(lease.prefixes.len(), 3);
        for (uuid, snapshot) in &lease.sources {
            assert!(snapshot.is_some());
            assert!(!l.may_reclaim(Some(uuid), "any", shirokuma_core::id::Timestamp(i64::MAX)));
        }
        assert!(!l.may_reclaim(
            None,
            &lease.prefixes[0],
            shirokuma_core::id::Timestamp(i64::MAX)
        ));
    });
    let recorded_uuid = env.store.read(|l| {
        let body = l.operation(req.id).unwrap().children[0]
            .body
            .clone()
            .unwrap();
        serde_json::from_str::<serde_json::Value>(&body).unwrap()["table_uuid"]
            .as_str()
            .unwrap()
            .to_string()
    });
    assert_eq!(t.metadata().uuid().to_string(), recorded_uuid);

    // 再送で照合して確定し、残りを送って公開する。
    let r = env
        .worker(Faults::default())
        .clone_tables(&req)
        .await
        .unwrap();
    assert_eq!(r.state, OperationState::Committed);
    assert_eq!(r.committed[0].table_uuid, recorded_uuid);
    for (item, src) in req.tables.iter().zip(&env.sources) {
        assert_eq!(
            env.ids(&env.target_ns, &item.physical_name).await,
            env.ids(&env.source_ns, src).await
        );
    }
}

/// 同じ物理名に、記録したUUIDと違うテーブルがある（証跡が同じでも）なら、自分の登録とみなさない。
#[tokio::test]
async fn a_table_with_another_uuid_is_not_taken_as_the_registration() {
    let Some(env) = Env::new().await else {
        return;
    };
    let mut req = env.request(CloneMethod::Register);
    req.tables.truncate(1);
    // 応答を落とす前に止め（送らない）、その間に同じ物理名・同じ証跡で別のUUIDのテーブルを登録する。
    let faults = Faults::default();
    faults.arm(FaultPoint::AfterClaim);
    let e = env.worker(faults).clone_tables(&req).await.unwrap_err();
    assert!(is_injected_stop(&e));
    let other = shirokuma_engine::clone::CloneRequest {
        source_namespace: env.source_ns.clone(),
        source_table: env.sources[0].clone(),
        snapshot_id: None,
        target_namespace: env.target_ns.clone(),
        target_table: req.tables[0].physical_name.clone(),
        method: CloneMethod::Register,
        evidence: ev(req.id.0, 0),
    };
    env.engine.clone_table(&other).await.unwrap();
    let e = env
        .worker(Faults::default())
        .clone_tables(&req)
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::OperationOutcomeUnknown, "{e:?}");
    assert_eq!(env.states(req.id).1, vec![ChildState::Unknown]);
}

/// 空のデータベース・スキーマのCLONE（テーブルが0個）も、公開の時点の再認可を通って公開される。
#[tokio::test]
async fn an_empty_clone_is_published() {
    let Some(env) = Env::new().await else {
        return;
    };
    let mut req = env.request(CloneMethod::Register);
    req.tables.clear();
    let r = env
        .worker(Faults::default())
        .clone_tables(&req)
        .await
        .unwrap();
    assert_eq!(r.state, OperationState::Committed);
    // 再認可に失敗すれば、空でも公開しない。
    let mut req = env.request(CloneMethod::Register);
    req.tables.clear();
    env.gate.set(false);
    assert!(
        env.worker(Faults::default())
            .clone_tables(&req)
            .await
            .is_err()
    );
    assert_eq!(env.states(req.id).0, OperationState::EndedUnpublished);
}

/// 存在しない時点を指定すると、何も送らずに終端のエラー（Time Travel）になり、結果不明にならない。
#[tokio::test]
async fn a_missing_snapshot_fails_before_anything_is_sent() {
    for method in [
        CloneMethod::Register,
        CloneMethod::AddFiles,
        CloneMethod::Copy,
    ] {
        let Some(env) = Env::new().await else {
            return;
        };
        let mut req = env.request(method);
        req.snapshot_id = Some(42);
        let e = env
            .worker(Faults::default())
            .clone_tables(&req)
            .await
            .unwrap_err();
        assert_eq!(
            e.code,
            ErrorCode::TimeTravelDataNotAvailable,
            "{method:?}: {e:?}"
        );
        let (state, children) = env.states(req.id);
        assert_eq!(state, OperationState::Failed, "{method:?}");
        assert!(
            children.iter().all(|c| *c == ChildState::Cancelled),
            "{method:?}: {children:?}"
        );
    }
}

/// 送信した可能性のある子要求が残っている間の再送は、世代を進めない（元の担当の応答で決着できるように）。
#[tokio::test]
async fn a_retry_keeps_the_epoch_while_a_child_may_have_been_sent() {
    let Some(env) = Env::new().await else {
        return;
    };
    let req = env.request(CloneMethod::Copy);
    let faults = Faults::default();
    faults.arm(FaultPoint::AfterClaim);
    assert!(env.worker(faults).clone_tables(&req).await.is_err());
    let epoch = env.store.read(|l| l.operation(req.id).unwrap().epoch);
    let e = env
        .worker(Faults::default())
        .clone_tables(&req)
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::OperationOutcomeUnknown, "{e:?}");
    assert_eq!(
        env.store.read(|l| l.operation(req.id).unwrap().epoch),
        epoch
    );
    assert_eq!(
        env.states(req.id).1,
        vec![
            ChildState::Unknown,
            ChildState::Cancelled,
            ChildState::Cancelled
        ]
    );
}

/// 応答を失った後の照合は、複製を終えた印（証跡の値 `clone`）で確定する。0行のコピー（スナップショットが
/// できない）と、スナップショットのない複製元のファイルの追加も、照合で確定できる。
#[tokio::test]
async fn lost_responses_of_empty_copies_and_add_files_are_reconciled() {
    let Some(env) = Env::new().await else {
        return;
    };
    // 1つ目: 全行を等値削除した表（スナップショットはあるが0行）。
    env.engine
        .commit_equality_deletes(
            &env.source_ns,
            &env.sources[0],
            "ID",
            Arc::new(datafusion::arrow::array::Int64Array::from(vec![1, 2])),
            ev(fresh_id(), 0),
        )
        .await
        .unwrap();
    // 2つ目: スナップショットのない表（列を足してスキーマを進化させる）。
    let empty = table_name(ObjectId(fresh_id()));
    env.engine
        .create_table(
            &env.source_ns,
            &empty,
            &[ColumnSpec {
                name: "ID".into(),
                logical_type: "BIGINT".into(),
                nullable: true,
            }],
            ev(fresh_id(), 0),
        )
        .await
        .unwrap();
    let t = env.engine.load(&env.source_ns, &empty).await.unwrap();
    let resp = env
        .engine
        .rest()
        .commit(
            &env.source_ns,
            &empty,
            serde_json::json!([{ "type": "assert-table-uuid", "uuid": t.metadata().uuid() }]),
            serde_json::json!([
                { "action": "add-schema", "last-column-id": 2, "schema": {
                    "type": "struct", "schema-id": 1, "fields": [
                        { "id": 1, "name": "ID", "required": false, "type": "long" },
                        { "id": 2, "name": "SCORE", "required": false, "type": "long" },
                    ]}},
                { "action": "set-current-schema", "schema-id": -1 },
            ]),
            None,
        )
        .await
        .unwrap();
    assert_eq!(resp.status, 200, "{}", resp.body);

    for (method, source) in [
        (CloneMethod::Copy, env.sources[0].clone()),
        (CloneMethod::AddFiles, empty.clone()),
    ] {
        let mut req = env.request(method);
        req.tables.truncate(1);
        req.tables[0].source_table = source;
        let faults = Faults::default();
        faults.arm(FaultPoint::AfterSend);
        let e = env.worker(faults).clone_tables(&req).await.unwrap_err();
        assert!(is_injected_stop(&e), "{method:?}: {e:?}");
        let r = env
            .worker(Faults::default())
            .clone_tables(&req)
            .await
            .unwrap();
        assert_eq!(r.state, OperationState::Committed, "{method:?}");
        let c = env
            .engine
            .load(&env.target_ns, &req.tables[0].physical_name)
            .await
            .unwrap();
        if method == CloneMethod::AddFiles {
            let names: Vec<String> = c
                .metadata()
                .current_schema()
                .as_struct()
                .fields()
                .iter()
                .map(|f| f.name.clone())
                .collect();
            assert_eq!(names, vec!["ID", "SCORE"]);
        }
    }
}

/// 作成だけ済んだ（複製を終えていない）テーブルは、証跡があっても照合で確定にしない。
#[tokio::test]
async fn a_pending_clone_is_not_taken_as_done() {
    let Some(env) = Env::new().await else {
        return;
    };
    let e = ev(fresh_id(), 0);
    let name = table_name(ObjectId(fresh_id()));
    env.engine.ensure_namespace(&env.target_ns).await.unwrap();
    let resp = env
        .engine
        .rest()
        .create_table(
            &env.target_ns,
            &serde_json::json!({
                "name": name,
                "schema": { "type": "struct", "schema-id": 0, "fields": [
                    { "id": 1, "name": "ID", "required": false, "type": "long" }]},
                "properties": { e.key(): shirokuma_engine::clone::CLONE_PENDING },
            }),
        )
        .await
        .unwrap();
    assert_eq!(resp.status, 200, "{}", resp.body);
    assert!(
        env.engine
            .find_cloned(&env.target_ns, &name, e, None)
            .await
            .unwrap()
            .is_none()
    );
}

/// 複数のテーブルを作ったCLONEの証跡の掃除は、すべてのテーブルで消し終えるまで完了にしない。
#[tokio::test]
async fn evidence_cleanup_of_a_clone_covers_every_table() {
    let Some(env) = Env::new().await else {
        return;
    };
    let req = env.request(CloneMethod::Register);
    env.worker(Faults::default())
        .clone_tables(&req)
        .await
        .unwrap();
    let pending = || {
        env.store
            .read(|l| l.operation(req.id).unwrap().needs_evidence_cleanup())
    };
    assert!(pending());
    for (i, item) in req.tables.iter().enumerate() {
        env.worker(Faults::default())
            .cleanup_evidence(&env.target_ns, &item.physical_name)
            .await
            .unwrap();
        let (_, keys) = env
            .engine
            .evidence_keys(&env.target_ns, &item.physical_name)
            .await
            .unwrap();
        assert!(keys.iter().all(|k| k.operation != req.id));
        assert_eq!(pending(), i + 1 < req.tables.len(), "after table {i}");
    }
}

/// コピーで、行を書くコミットまで済んで印を進める前に止まった（または行のコミットの応答を失った）場合も、
/// 照合で、証跡を持つスナップショットを確かめて印を進め、確定にする。
#[tokio::test]
async fn a_copy_stopped_after_its_rows_is_completed_by_reconciliation() {
    let Some(env) = Env::new().await else {
        return;
    };
    let e = ev(fresh_id(), 0);
    let name = table_name(ObjectId(fresh_id()));
    env.engine.ensure_namespace(&env.target_ns).await.unwrap();
    let resp = env
        .engine
        .rest()
        .create_table(
            &env.target_ns,
            &serde_json::json!({
                "name": name,
                "schema": { "type": "struct", "schema-id": 0, "fields": [
                    { "id": 1, "name": "ID", "required": false, "type": "long" }]},
                "properties": { e.key(): shirokuma_engine::clone::CLONE_PENDING },
            }),
        )
        .await
        .unwrap();
    assert_eq!(resp.status, 200, "{}", resp.body);
    // 行を書くコミット（証跡つき）だけを済ませる。
    env.engine
        .execute(
            "INSERT INTO CLONE.S.DST SELECT * FROM CLONE.S.SRC",
            &[
                Binding::table("CLONE.S.SRC", &env.source_ns, &env.sources[0]),
                Binding::table("CLONE.S.DST", &env.target_ns, &name),
            ],
            Some(e),
        )
        .await
        .unwrap();
    let v = env
        .engine
        .find_cloned(&env.target_ns, &name, e, None)
        .await
        .unwrap();
    assert!(v.is_some());
    let t = env.engine.load(&env.target_ns, &name).await.unwrap();
    assert_eq!(
        t.metadata().properties().get(&e.key()).map(String::as_str),
        Some(shirokuma_engine::clone::CLONE_DONE)
    );
    assert_eq!(
        env.ids(&env.target_ns, &name).await,
        env.ids(&env.source_ns, &env.sources[0]).await
    );
}
