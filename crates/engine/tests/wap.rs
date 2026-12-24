//! WAP の Iceberg ブランチ書き込み・検査・公開・破棄（仕様書 §9.13.4）。
//! `SHIROKUMA_CATALOG_URI` が設定されていなければ何もしない。
use datafusion::arrow::array::AsArray;
use datafusion::arrow::datatypes::Int64Type;
use serde_json::Value as Json;
use shirokuma_core::id::{ObjectId, OperationId};
use shirokuma_engine::CommitOutcome;
use shirokuma_engine::engine::Engine;
use shirokuma_engine::error::ErrorCode;
use shirokuma_engine::physical::{namespace_name, table_name};
use shirokuma_engine::snapshot::write_prefixes;
use shirokuma_engine::wap::{WapProof, WapPublishRequest, WapWriteTarget, branch_name};
use shirokuma_engine::{
    Binding, ColumnSpec, EngineConfig, Evidence, SecurityContext, StatementResult, StatementScope,
};

fn config() -> Option<EngineConfig> {
    if std::env::var("SHIROKUMA_CATALOG_URI").is_err() {
        eprintln!("SHIROKUMA_CATALOG_URI is not set; skipping WAP engine tests");
        return None;
    }
    Some(EngineConfig::from_env().unwrap())
}

fn fresh_id() -> u128 {
    uuid::Uuid::now_v7().as_u128()
}

fn evidence(operation: OperationId) -> Evidence {
    Evidence {
        operation,
        child: 0,
    }
}

fn scope(ns: &str, table: &str) -> StatementScope {
    StatementScope {
        bindings: vec![Binding::table("DB.S.T", ns, table)],
        streams: vec![],
        stages: vec![],
        views: vec![],
        security: SecurityContext {
            ranges: Default::default(),
            sequences: Default::default(),
            functions: Default::default(),
            protected_function: false,
            formats: Default::default(),
            user: "OWNER".into(),
            role: "OWNER".into(),
            roles: vec!["OWNER".into()],
        },
    }
}

fn ints(batches: &[datafusion::arrow::record_batch::RecordBatch]) -> Vec<i64> {
    let mut out = Vec::new();
    for b in batches {
        let a = b.column(0).as_primitive::<Int64Type>();
        out.extend((0..a.len()).map(|i| a.value(i)));
    }
    out.sort_unstable();
    out
}

struct Fixture {
    engine: Engine,
    ns: String,
    table: String,
    uuid: String,
}

impl Fixture {
    async fn create(columns: &[(&str, &str)]) -> Option<Fixture> {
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
            .create_table_with_row_identity(
                &ns,
                &table,
                &cols,
                evidence(OperationId(fresh_id())),
                false,
            )
            .await
            .unwrap();
        let uuid = engine
            .load(&ns, &table)
            .await
            .unwrap()
            .metadata()
            .uuid()
            .to_string();
        Some(Fixture {
            engine,
            ns,
            table,
            uuid,
        })
    }

    async fn sql(&self, sql: &str) -> StatementResult {
        self.engine
            .execute(
                sql,
                &[Binding::table("DB.S.T", &self.ns, &self.table)],
                Some(evidence(OperationId(fresh_id()))),
            )
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"))
    }

    async fn ids(&self) -> Vec<i64> {
        ints(&self.sql("SELECT ID FROM DB.S.T ORDER BY ID").await.batches)
    }

    async fn base_snapshot(&self) -> Option<i64> {
        self.engine
            .current_version(&self.ns, &self.table)
            .await
            .unwrap()
            .snapshot_id
    }

    async fn wap_write(&self, sql: &str) -> (OperationId, String, i64, Json) {
        let operation = OperationId(fresh_id());
        let evidence = evidence(operation);
        let branch = branch_name(operation);
        let handle = self.engine.load(&self.ns, &self.table).await.unwrap();
        let metadata = handle.metadata();
        let target = WapWriteTarget {
            table_uuid: self.uuid.clone(),
            base_snapshot: metadata.current_snapshot_id(),
            schema_id: metadata.current_schema_id(),
            prefixes: write_prefixes(&handle, &evidence),
            branch: branch.clone(),
        };
        let (body, snapshot_id, rows, _) = self
            .engine
            .prepare_wap_write_target(sql, &scope(&self.ns, &self.table), evidence, &target)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
        assert!(rows > 0);
        let outcome = self
            .engine
            .send_wap(&self.ns, &self.table, &body)
            .await
            .unwrap();
        assert_eq!(outcome, CommitOutcome::Committed);
        (
            operation,
            branch,
            snapshot_id,
            serde_json::to_value(&body).unwrap(),
        )
    }
}

#[tokio::test]
async fn wap_write_isolated_on_branch_then_publish_single_commit() {
    let Some(f) = Fixture::create(&[("ID", "BIGINT"), ("V", "VARCHAR")]).await else {
        return;
    };
    f.sql("INSERT INTO DB.S.T VALUES (1, 'a'), (2, 'b')").await;
    let base = f.base_snapshot().await;
    assert!(base.is_some());
    let (write_op, branch, candidate, write_body) =
        f.wap_write("INSERT INTO DB.S.T VALUES (3, 'c')").await;
    assert_eq!(
        write_body["updates"][0]["snapshot"]["parent-snapshot-id"].as_i64(),
        base
    );
    assert_eq!(
        write_body["updates"][1]["ref-name"],
        Json::String(branch.clone())
    );
    assert_eq!(f.base_snapshot().await, base, "WRITE must not move main");
    assert_eq!(f.ids().await, [1, 2], "unpublished rows stay isolated");
    assert_eq!(
        f.engine
            .wap_audit_count(&f.ns, &f.table, &f.uuid, &branch, candidate)
            .await
            .unwrap(),
        3
    );
    match f
        .engine
        .reconcile_wap_write(&f.ns, &f.table, &f.uuid, &branch, base, evidence(write_op))
        .await
        .unwrap()
    {
        WapProof::Committed { version } => {
            assert_eq!(version.table_uuid, f.uuid);
            assert_eq!(version.snapshot_id, Some(candidate.to_string()));
        }
        other => panic!("expected write evidence, got {other:?}"),
    }

    let publish_op = OperationId(fresh_id());
    let publish_evidence = evidence(publish_op);
    let request = WapPublishRequest {
        table_uuid: f.uuid.clone(),
        schema_id: f
            .engine
            .load(&f.ns, &f.table)
            .await
            .unwrap()
            .metadata()
            .current_schema_id(),
        branch: branch.clone(),
        candidate_snapshot: candidate,
        base_snapshot: base,
        evidence: publish_evidence,
    };
    let before = f.engine.load(&f.ns, &f.table).await.unwrap();
    let base_ts = before
        .metadata()
        .snapshot_by_id(base.unwrap())
        .unwrap()
        .timestamp_ms();
    let candidate_ts = before
        .metadata()
        .snapshot_by_id(candidate)
        .unwrap()
        .timestamp_ms();
    let prepared = f
        .engine
        .prepare_wap_publish(&f.ns, &f.table, &request)
        .await
        .unwrap();
    assert!(prepared.timestamp_ms > base_ts);
    assert!(prepared.timestamp_ms > candidate_ts);
    let updates = prepared.body.updates.as_array().unwrap();
    assert_eq!(
        updates
            .iter()
            .find(|u| u["action"] == "add-snapshot")
            .unwrap()["snapshot"]["snapshot-id"]
            .as_i64(),
        Some(prepared.snapshot_id)
    );
    assert!(updates.iter().any(|u| {
        u["action"] == "set-snapshot-ref"
            && u["ref-name"] == "main"
            && u["snapshot-id"].as_i64() == Some(prepared.snapshot_id)
    }));
    assert!(
        updates
            .iter()
            .any(|u| { u["action"] == "remove-snapshot-ref" && u["ref-name"] == branch })
    );
    assert!(updates.iter().any(|u| {
        u["action"] == "remove-snapshots"
            && u["snapshot-ids"]
                .as_array()
                .is_some_and(|a| a.iter().any(|v| v.as_i64() == Some(candidate)))
    }));
    assert_eq!(
        f.engine
            .reconcile_wap_publish(
                &f.ns,
                &f.table,
                &f.uuid,
                &branch,
                candidate,
                base,
                publish_evidence,
            )
            .await
            .unwrap(),
        WapProof::Unknown,
        "before send the publish evidence is not committed"
    );
    let outcome = f
        .engine
        .send_wap(&f.ns, &f.table, &prepared.body)
        .await
        .unwrap();
    assert_eq!(outcome, CommitOutcome::Committed);
    assert_eq!(f.base_snapshot().await, Some(prepared.snapshot_id));
    let after = f.engine.load(&f.ns, &f.table).await.unwrap();
    let metadata = after.metadata();
    let published = metadata.snapshot_by_id(prepared.snapshot_id).unwrap();
    assert_eq!(published.parent_snapshot_id(), base);
    assert_eq!(published.timestamp_ms(), prepared.timestamp_ms);
    assert_eq!(metadata.snapshots().len(), 2, "base + published only");
    let refs = serde_json::to_value(metadata).unwrap();
    assert!(refs["refs"].get(&branch).is_none());
    assert_eq!(
        refs["refs"]["main"]["snapshot-id"].as_i64(),
        Some(prepared.snapshot_id)
    );
    assert_eq!(f.ids().await, [1, 2, 3]);
    match f
        .engine
        .reconcile_wap_publish(
            &f.ns,
            &f.table,
            &f.uuid,
            &branch,
            candidate,
            base,
            publish_evidence,
        )
        .await
        .unwrap()
    {
        WapProof::Committed { version } => {
            assert_eq!(version.snapshot_id, Some(prepared.snapshot_id.to_string()));
            assert_eq!(version.timestamp_ms, Some(prepared.timestamp_ms));
        }
        other => panic!("expected publish evidence, got {other:?}"),
    }
}

#[tokio::test]
async fn wap_main_conflict_blocks_publish_and_allows_discard() {
    let Some(f) = Fixture::create(&[("ID", "BIGINT"), ("V", "VARCHAR")]).await else {
        return;
    };
    f.sql("INSERT INTO DB.S.T VALUES (1, 'a')").await;
    let base = f.base_snapshot().await;
    let (_write_op, branch, candidate, _) = f
        .wap_write("INSERT INTO DB.S.T VALUES (2, 'candidate')")
        .await;
    f.sql("INSERT INTO DB.S.T VALUES (3, 'concurrent')").await;
    let advanced = f.base_snapshot().await;
    assert_ne!(advanced, base);
    let request = WapPublishRequest {
        table_uuid: f.uuid.clone(),
        schema_id: f
            .engine
            .load(&f.ns, &f.table)
            .await
            .unwrap()
            .metadata()
            .current_schema_id(),
        branch: branch.clone(),
        candidate_snapshot: candidate,
        base_snapshot: base,
        evidence: evidence(OperationId(fresh_id())),
    };
    let err = f
        .engine
        .prepare_wap_publish(&f.ns, &f.table, &request)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::CatalogVersionChanged);
    assert_eq!(f.base_snapshot().await, advanced);
    assert_eq!(
        f.ids().await,
        [1, 3],
        "failed publish does not overwrite main"
    );

    let discard = f
        .engine
        .prepare_wap_discard(&f.ns, &f.table, &f.uuid, &branch, candidate)
        .await
        .unwrap();
    let updates = discard.updates.as_array().unwrap();
    assert!(
        updates
            .iter()
            .any(|u| { u["action"] == "remove-snapshot-ref" && u["ref-name"] == branch })
    );
    assert!(updates.iter().any(|u| {
        u["action"] == "remove-snapshots"
            && u["snapshot-ids"]
                .as_array()
                .is_some_and(|a| a.iter().any(|v| v.as_i64() == Some(candidate)))
    }));
    assert!(!updates.iter().any(|u| u["action"] == "add-snapshot"));
    assert!(!updates.iter().any(|u| u["ref-name"] == "main"));
    assert_eq!(
        f.engine.send_wap(&f.ns, &f.table, &discard).await.unwrap(),
        CommitOutcome::Committed
    );
    assert_eq!(f.base_snapshot().await, advanced);
    assert_eq!(f.ids().await, [1, 3]);
    let metadata = f.engine.load(&f.ns, &f.table).await.unwrap();
    assert!(metadata.metadata().snapshot_by_id(candidate).is_none());
    let refs = serde_json::to_value(metadata.metadata()).unwrap();
    assert!(refs["refs"].get(&branch).is_none());

    match f
        .engine
        .reconcile_wap_discard(&f.ns, &f.table, &f.uuid, &branch, candidate)
        .await
        .unwrap()
    {
        WapProof::Committed { version } => assert_eq!(version.table_uuid, f.uuid),
        other => panic!("expected discard evidence, got {other:?}"),
    }
}

#[tokio::test]
async fn wap_discard_drops_only_candidate_files_from_catalog_references() {
    let Some(f) = Fixture::create(&[("ID", "BIGINT"), ("V", "VARCHAR")]).await else {
        return;
    };
    f.sql("INSERT INTO DB.S.T VALUES (1, 'a')").await;
    let base = f.base_snapshot().await;
    let (write_op, branch, candidate, _) = f
        .wap_write("INSERT INTO DB.S.T VALUES (2, 'discard')")
        .await;
    let before = f.engine.referenced_files(&f.ns, &f.table).await.unwrap();
    let discard = f
        .engine
        .prepare_wap_discard(&f.ns, &f.table, &f.uuid, &branch, candidate)
        .await
        .unwrap();
    assert_eq!(
        f.engine.send_wap(&f.ns, &f.table, &discard).await.unwrap(),
        CommitOutcome::Committed
    );
    let after = f.engine.referenced_files(&f.ns, &f.table).await.unwrap();
    assert_eq!(f.base_snapshot().await, base);
    let removed: Vec<&String> = before.difference(&after).collect();
    assert!(
        !removed.is_empty(),
        "candidate manifests/data must stop being referenced"
    );
    assert!(
        removed
            .iter()
            .any(|p| p.contains("metadata/") && p.ends_with(".avro")),
        "candidate manifest list should be removed: {removed:?}"
    );
    assert_eq!(f.ids().await, [1]);
    assert_eq!(
        f.engine
            .reconcile_wap_write(&f.ns, &f.table, &f.uuid, &branch, base, evidence(write_op))
            .await
            .unwrap(),
        WapProof::Unknown,
        "write evidence requires the branch reference to match"
    );
}

#[tokio::test]
async fn wap_empty_table_write_audit_publish() {
    let Some(f) = Fixture::create(&[("ID", "BIGINT")]).await else {
        return;
    };
    assert_eq!(f.base_snapshot().await, None);
    let (_write_op, branch, candidate, write_body) =
        f.wap_write("INSERT INTO DB.S.T VALUES (10)").await;
    let reqs = write_body["requirements"].as_array().unwrap();
    assert!(reqs.iter().any(|r| {
        r["type"] == "assert-ref-snapshot-id" && r["ref"] == "main" && r["snapshot-id"].is_null()
    }));
    assert!(reqs.iter().any(|r| {
        r["type"] == "assert-ref-snapshot-id" && r["ref"] == branch && r["snapshot-id"].is_null()
    }));
    assert_eq!(
        f.engine
            .wap_audit_count(&f.ns, &f.table, &f.uuid, &branch, candidate)
            .await
            .unwrap(),
        1
    );
    let request = WapPublishRequest {
        table_uuid: f.uuid.clone(),
        schema_id: f
            .engine
            .load(&f.ns, &f.table)
            .await
            .unwrap()
            .metadata()
            .current_schema_id(),
        branch,
        candidate_snapshot: candidate,
        base_snapshot: None,
        evidence: evidence(OperationId(fresh_id())),
    };
    let prepared = f
        .engine
        .prepare_wap_publish(&f.ns, &f.table, &request)
        .await
        .unwrap();
    assert_eq!(
        f.engine
            .send_wap(&f.ns, &f.table, &prepared.body)
            .await
            .unwrap(),
        CommitOutcome::Committed
    );
    assert_eq!(f.base_snapshot().await, Some(prepared.snapshot_id));
    assert_eq!(f.ids().await, [10]);
    let metadata = f.engine.load(&f.ns, &f.table).await.unwrap();
    let snapshot = metadata
        .metadata()
        .snapshot_by_id(prepared.snapshot_id)
        .unwrap();
    assert_eq!(snapshot.parent_snapshot_id(), None);
}

#[tokio::test]
async fn wap_publish_requires_fixed_candidate_and_rejects_second_publish() {
    let Some(f) = Fixture::create(&[("ID", "BIGINT")]).await else {
        return;
    };
    f.sql("INSERT INTO DB.S.T VALUES (1)").await;
    let base = f.base_snapshot().await;
    let (_write_op, branch, candidate, _) = f.wap_write("INSERT INTO DB.S.T VALUES (2)").await;
    let schema_id = f
        .engine
        .load(&f.ns, &f.table)
        .await
        .unwrap()
        .metadata()
        .current_schema_id();
    // A wrong candidate snapshot or base is rejected without changing main.
    let wrong_candidate = WapPublishRequest {
        table_uuid: f.uuid.clone(),
        schema_id,
        branch: branch.clone(),
        candidate_snapshot: candidate + 1,
        base_snapshot: base,
        evidence: evidence(OperationId(fresh_id())),
    };
    assert_eq!(
        f.engine
            .prepare_wap_publish(&f.ns, &f.table, &wrong_candidate)
            .await
            .unwrap_err()
            .code,
        ErrorCode::CatalogVersionChanged
    );
    let wrong_base = WapPublishRequest {
        table_uuid: f.uuid.clone(),
        schema_id,
        branch: branch.clone(),
        candidate_snapshot: candidate,
        base_snapshot: None,
        evidence: evidence(OperationId(fresh_id())),
    };
    assert_eq!(
        f.engine
            .prepare_wap_publish(&f.ns, &f.table, &wrong_base)
            .await
            .unwrap_err()
            .code,
        ErrorCode::CatalogVersionChanged
    );
    let request = WapPublishRequest {
        table_uuid: f.uuid.clone(),
        schema_id,
        branch: branch.clone(),
        candidate_snapshot: candidate,
        base_snapshot: base,
        evidence: evidence(OperationId(fresh_id())),
    };
    let prepared = f
        .engine
        .prepare_wap_publish(&f.ns, &f.table, &request)
        .await
        .unwrap();
    assert_eq!(
        f.engine
            .send_wap(&f.ns, &f.table, &prepared.body)
            .await
            .unwrap(),
        CommitOutcome::Committed
    );
    // The candidate reference and snapshot are gone, so neither another publish nor discard works.
    let second = WapPublishRequest {
        table_uuid: f.uuid.clone(),
        schema_id,
        branch: branch.clone(),
        candidate_snapshot: candidate,
        base_snapshot: base,
        evidence: evidence(OperationId(fresh_id())),
    };
    assert!(
        f.engine
            .prepare_wap_publish(&f.ns, &f.table, &second)
            .await
            .is_err()
    );
    assert!(
        f.engine
            .prepare_wap_discard(&f.ns, &f.table, &f.uuid, &branch, candidate)
            .await
            .is_err()
    );
}
