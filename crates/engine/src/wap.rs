//! WAP（Write-Audit-Publish、仕様書 §9.13.4）のエンジン側。
//!
//! 候補は Iceberg の名前付きブランチに積み、main は更新しない。監査は固定したスナップショットを
//! 最後まで読んで行数を数える。公開は新しい時刻の公開用スナップショットを main に積み、
//! 同じコミットで私有ブランチと候補スナップショットを外す。破棄は main を変えずに両方を外す。
//! 結果が分からない送信は、スナップショットの summary の証跡と参照から決着させる。

use std::collections::HashMap;
use std::sync::Arc;

use iceberg::TableUpdate;
use iceberg::arrow::schema_to_arrow_schema;
use iceberg::spec::{
    ManifestListWriter, Operation, Snapshot, SnapshotReference, SnapshotRetention, Summary,
};
use iceberg::table::Table;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::dml;
use crate::engine::{CommitOutcome, Engine, StatementScope, commit_outcome};
use crate::error::{EngineError, ErrorCode, Result};
use crate::physical::Evidence;
use crate::pinned::PinnedVersion;
use crate::snapshot::{CommitBody, new_snapshot_id};

/// 候補の物理ブランチ名（操作IDから内部的に生成する）。
pub fn branch_name(operation: shirokuma_core::id::OperationId) -> String {
    shirokuma_core::wap::branch_name(operation)
}

/// 結果不明の WAP 操作の照合結果。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WapProof {
    Committed {
        version: WapVersion,
    },
    /// 要件が失効し、元の要求が後から成功し得ない。
    Invalidated {
        main: Option<String>,
    },
    Unknown,
}

/// WAP のコミットが確定させた版。スナップショットIDは文字列で運ぶ。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WapVersion {
    pub table_uuid: String,
    pub snapshot_id: Option<String>,
    pub schema_id: i32,
    #[serde(default)]
    pub timestamp_ms: Option<i64>,
    #[serde(default)]
    pub parent_snapshot_id: Option<String>,
}

impl WapVersion {
    fn of(table: &Table, snapshot_id: Option<i64>, schema_id: i32) -> WapVersion {
        let metadata = table.metadata();
        WapVersion {
            table_uuid: metadata.uuid().to_string(),
            snapshot_id: snapshot_id.map(|v| v.to_string()),
            schema_id,
            timestamp_ms: snapshot_id
                .and_then(|id| metadata.snapshot_by_id(id))
                .map(|s| s.timestamp_ms()),
            parent_snapshot_id: snapshot_id
                .and_then(|id| metadata.snapshot_by_id(id))
                .and_then(|s| s.parent_snapshot_id())
                .map(|v| v.to_string()),
        }
    }
}

/// WRITE の準備に渡す、固定した版と借用の確認。
pub struct WapWriteTarget {
    pub table_uuid: String,
    pub base_snapshot: Option<i64>,
    pub schema_id: i32,
    pub prefixes: Vec<String>,
    pub branch: String,
}

/// PUBLISH の準備。
pub struct WapPublishRequest {
    pub table_uuid: String,
    pub schema_id: i32,
    pub branch: String,
    pub candidate_snapshot: i64,
    pub base_snapshot: Option<i64>,
    pub evidence: Evidence,
}

/// PUBLISH の準備結果。
#[derive(Debug)]
pub struct PreparedWapPublish {
    pub body: CommitBody,
    pub snapshot_id: i64,
    pub timestamp_ms: i64,
    pub schema_id: i32,
}

/// 候補の参照を確かめる（内部生成のブランチが指定スナップショットを指すか）。
fn ref_snapshot(table: &Table, name: &str) -> Result<Option<i64>> {
    let raw = serde_json::to_value(table.metadata())?;
    Ok(raw
        .get("refs")
        .and_then(|refs| refs.get(name))
        .and_then(|branch| branch.get("snapshot-id"))
        .and_then(Value::as_i64))
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn conflict(message: &str) -> EngineError {
    EngineError::new(ErrorCode::CatalogVersionChanged, message)
}

fn parse_snapshot(value: Option<&str>) -> Result<Option<i64>> {
    value
        .map(|v| {
            v.parse::<i64>().map_err(|_| {
                EngineError::new(ErrorCode::InvalidParameterValue, "Invalid snapshot ID.")
            })
        })
        .transpose()
}

impl Engine {
    /// WRITE WAP のデータと監査用ブランチのコミット本文を作る。
    pub async fn prepare_wap_write_target(
        &self,
        sql: &str,
        scope: &StatementScope,
        evidence: Evidence,
        target: &WapWriteTarget,
    ) -> Result<(CommitBody, i64, i64, Option<String>)> {
        if target.branch != branch_name(evidence.operation) {
            return Err(EngineError::internal("Invalid WAP branch"));
        }
        let version = PinnedVersion {
            table_uuid: target.table_uuid.clone(),
            snapshot_id: target.base_snapshot,
            schema_id: target.schema_id,
        };
        let prepared = self
            .prepare_wap_write(
                sql,
                scope,
                evidence,
                (&version, &target.prefixes),
                &target.branch,
            )
            .await?;
        let body = prepared
            .body
            .ok_or_else(|| EngineError::internal("WRITE WAP produced no commit"))?;
        let snapshot_id = prepared
            .snapshot_id
            .ok_or_else(|| EngineError::internal("WRITE WAP produced no snapshot"))?;
        let rows = prepared.rows.unwrap_or(0);
        Ok((body, snapshot_id, rows, prepared.access))
    }

    /// 監査用ブランチの固定したスナップショット全体を読み、総行数を返す。
    pub async fn wap_audit_count(
        &self,
        namespace: &str,
        table: &str,
        table_uuid: &str,
        branch: &str,
        snapshot_id: i64,
    ) -> Result<u64> {
        let t = self.load(namespace, table).await?;
        let metadata = t.metadata();
        if metadata.uuid().to_string() != table_uuid {
            return Err(conflict("The WAP target table changed."));
        }
        if ref_snapshot(&t, branch)? != Some(snapshot_id) {
            return Err(conflict("The WAP candidate reference changed."));
        }
        let snapshot = metadata
            .snapshot_by_id(snapshot_id)
            .ok_or_else(|| conflict("The WAP candidate snapshot is missing."))?;
        if snapshot
            .summary()
            .additional_properties
            .values()
            .all(|v| v != "wap")
        {
            return Err(conflict("The WAP candidate snapshot has no WAP evidence."));
        }
        let schema_id = snapshot
            .schema_id()
            .unwrap_or_else(|| metadata.current_schema_id());
        let schema = metadata
            .schema_by_id(schema_id)
            .ok_or_else(|| conflict("The WAP candidate schema is missing."))?;
        let physical = Arc::new(schema_to_arrow_schema(schema)?);
        let batches = dml::read_snapshot(&t, Some(snapshot_id), &physical).await?;
        let rows = batches
            .iter()
            .try_fold(0u64, |acc, b| acc.checked_add(b.num_rows() as u64))
            .ok_or_else(|| EngineError::internal("Row count overflow"))?;
        Ok(rows)
    }

    /// PUBLISH のコミット本文を作る。main への新しい公開スナップショットの追加と、
    /// 私有ブランチ・候補スナップショットの除去を同じコミットに含める。
    pub async fn prepare_wap_publish(
        &self,
        namespace: &str,
        table: &str,
        req: &WapPublishRequest,
    ) -> Result<PreparedWapPublish> {
        let t = self.load(namespace, table).await?;
        let metadata = t.metadata();
        if metadata.uuid().to_string() != req.table_uuid {
            return Err(conflict("The WAP target table changed."));
        }
        if metadata.current_schema_id() != req.schema_id {
            return Err(conflict("The WAP table schema changed."));
        }
        if metadata.current_snapshot_id() != req.base_snapshot {
            return Err(conflict(
                "The table main changed since the WAP candidate was written.",
            ));
        }
        if ref_snapshot(&t, &req.branch)? != Some(req.candidate_snapshot) {
            return Err(conflict("The WAP candidate reference changed."));
        }
        let candidate = metadata
            .snapshot_by_id(req.candidate_snapshot)
            .ok_or_else(|| conflict("The WAP candidate snapshot is missing."))?;
        if candidate.parent_snapshot_id() != req.base_snapshot {
            return Err(conflict("The WAP candidate base changed."));
        }
        let list = t.manifest_list_reader(candidate).load().await?;
        let base_ts = req
            .base_snapshot
            .and_then(|id| metadata.snapshot_by_id(id))
            .map(|s| s.timestamp_ms())
            .unwrap_or(0);
        let timestamp = now_millis()
            .max(base_ts.saturating_add(1))
            .max(candidate.timestamp_ms().saturating_add(1));
        let publish_id = new_snapshot_id();
        let sequence = metadata.last_sequence_number() + 1;
        let location = metadata.location().trim_end_matches('/').to_string();
        let tag = crate::snapshot::operation_tag(&req.evidence);
        let list_path = format!("{location}/metadata/{tag}-wappub-{publish_id}.avro");
        let file_io = t.file_io();
        let mut list_writer = ManifestListWriter::v2(
            file_io.new_output(&list_path)?.writer().await?,
            publish_id,
            req.base_snapshot,
            sequence,
        );
        list_writer.add_manifests(list.entries().iter().cloned())?;
        list_writer.close().await?;
        let snapshot = Snapshot::builder()
            .with_snapshot_id(publish_id)
            .with_parent_snapshot_id(req.base_snapshot)
            .with_sequence_number(sequence)
            .with_timestamp_ms(timestamp)
            .with_manifest_list(list_path)
            .with_summary(Summary {
                operation: Operation::Append,
                additional_properties: HashMap::from([
                    (req.evidence.key(), "wap-publish".to_string()),
                    ("added-files-size".to_string(), "0".to_string()),
                ]),
            })
            .with_schema_id(req.schema_id)
            .build();
        let requirements = json!([
            { "type": "assert-table-uuid", "uuid": req.table_uuid },
            { "type": "assert-current-schema-id", "current-schema-id": req.schema_id },
            { "type": "assert-ref-snapshot-id", "ref": "main", "snapshot-id": req.base_snapshot },
            { "type": "assert-ref-snapshot-id", "ref": req.branch, "snapshot-id": req.candidate_snapshot },
        ]);
        let mut updates = serde_json::to_value(vec![
            TableUpdate::AddSnapshot {
                snapshot: snapshot.clone(),
            },
            TableUpdate::SetSnapshotRef {
                ref_name: "main".to_string(),
                reference: SnapshotReference {
                    snapshot_id: publish_id,
                    retention: SnapshotRetention::branch(None, None, None),
                },
            },
        ])?;
        if let Some(arr) = updates.as_array_mut() {
            arr.push(json!({"action": "remove-snapshot-ref", "ref-name": req.branch}));
            arr.push(
                json!({"action": "remove-snapshots", "snapshot-ids": [req.candidate_snapshot]}),
            );
        }
        Ok(PreparedWapPublish {
            body: CommitBody {
                requirements,
                updates,
            },
            snapshot_id: publish_id,
            timestamp_ms: timestamp,
            schema_id: req.schema_id,
        })
    }

    /// DISCARD のコミット本文を作る。main は変えず、私有ブランチと候補スナップショットを同じコミットで外す。
    pub async fn prepare_wap_discard(
        &self,
        namespace: &str,
        table: &str,
        table_uuid: &str,
        branch: &str,
        candidate_snapshot: i64,
    ) -> Result<CommitBody> {
        let t = self.load(namespace, table).await?;
        let metadata = t.metadata();
        if metadata.uuid().to_string() != table_uuid {
            return Err(conflict("The WAP target table changed."));
        }
        if ref_snapshot(&t, branch)? != Some(candidate_snapshot) {
            return Err(conflict("The WAP candidate reference changed."));
        }
        if metadata.snapshot_by_id(candidate_snapshot).is_none() {
            return Err(conflict("The WAP candidate snapshot is missing."));
        }
        Ok(CommitBody {
            requirements: json!([
                { "type": "assert-table-uuid", "uuid": table_uuid },
                { "type": "assert-ref-snapshot-id", "ref": branch, "snapshot-id": candidate_snapshot },
            ]),
            updates: json!([
                { "action": "remove-snapshot-ref", "ref-name": branch },
                { "action": "remove-snapshots", "snapshot-ids": [candidate_snapshot] },
            ]),
        })
    }

    /// 既存のテーブルへ WAP のコミット本文を送る（書き込みの承認は制御プレーンの台帳）。
    pub async fn send_wap(
        &self,
        namespace: &str,
        table: &str,
        body: &CommitBody,
    ) -> Result<CommitOutcome> {
        let resp = self.send_body(namespace, table, body, None).await?;
        Ok(commit_outcome(&resp))
    }

    /// WRITE WAP の結果を証跡から照合する。main が基点から先へ進み証跡がなければ失効。
    pub async fn reconcile_wap_write(
        &self,
        namespace: &str,
        table: &str,
        table_uuid: &str,
        branch: &str,
        base_snapshot: Option<i64>,
        evidence: Evidence,
    ) -> Result<WapProof> {
        let t = match self.load(namespace, table).await {
            Ok(t) => t,
            Err(e) if e.code == ErrorCode::ObjectNotFound => return Ok(WapProof::Unknown),
            Err(e) => return Err(e),
        };
        let metadata = t.metadata();
        if metadata.uuid().to_string() != table_uuid {
            return Ok(WapProof::Unknown);
        }
        let key = evidence.key();
        for snapshot in metadata.snapshots() {
            let snapshot_id = snapshot.snapshot_id();
            if snapshot
                .summary()
                .additional_properties
                .get(&key)
                .map(String::as_str)
                == Some("wap")
                && ref_snapshot(&t, branch)? == Some(snapshot_id)
            {
                let schema_id = snapshot
                    .schema_id()
                    .unwrap_or_else(|| metadata.current_schema_id());
                return Ok(WapProof::Committed {
                    version: WapVersion::of(&t, Some(snapshot_id), schema_id),
                });
            }
        }
        if metadata.current_snapshot_id() != base_snapshot {
            return Ok(WapProof::Invalidated {
                main: metadata.current_snapshot_id().map(|v| v.to_string()),
            });
        }
        Ok(WapProof::Unknown)
    }

    /// PUBLISH の結果を証跡から照合する。
    #[allow(clippy::too_many_arguments)]
    pub async fn reconcile_wap_publish(
        &self,
        namespace: &str,
        table: &str,
        table_uuid: &str,
        branch: &str,
        candidate_snapshot: i64,
        base_snapshot: Option<i64>,
        evidence: Evidence,
    ) -> Result<WapProof> {
        let t = match self.load(namespace, table).await {
            Ok(t) => t,
            Err(e) if e.code == ErrorCode::ObjectNotFound => return Ok(WapProof::Unknown),
            Err(e) => return Err(e),
        };
        let metadata = t.metadata();
        if metadata.uuid().to_string() != table_uuid {
            return Ok(WapProof::Unknown);
        }
        let key = evidence.key();
        for snapshot in metadata.snapshots() {
            if snapshot
                .summary()
                .additional_properties
                .get(&key)
                .map(String::as_str)
                == Some("wap-publish")
            {
                let schema_id = snapshot
                    .schema_id()
                    .unwrap_or_else(|| metadata.current_schema_id());
                return Ok(WapProof::Committed {
                    version: WapVersion::of(&t, Some(snapshot.snapshot_id()), schema_id),
                });
            }
        }
        let branch_now = ref_snapshot(&t, branch)?;
        let candidate_present = metadata.snapshot_by_id(candidate_snapshot).is_some();
        let requirements_hold = metadata.current_snapshot_id() == base_snapshot
            && branch_now == Some(candidate_snapshot)
            && candidate_present;
        if requirements_hold {
            Ok(WapProof::Unknown)
        } else {
            Ok(WapProof::Invalidated {
                main: metadata.current_snapshot_id().map(|v| v.to_string()),
            })
        }
    }

    /// DISCARD の結果を参照から照合する。
    pub async fn reconcile_wap_discard(
        &self,
        namespace: &str,
        table: &str,
        table_uuid: &str,
        branch: &str,
        candidate_snapshot: i64,
    ) -> Result<WapProof> {
        let t = match self.load(namespace, table).await {
            Ok(t) => t,
            Err(e) if e.code == ErrorCode::ObjectNotFound => return Ok(WapProof::Unknown),
            Err(e) => return Err(e),
        };
        let metadata = t.metadata();
        if metadata.uuid().to_string() != table_uuid {
            return Ok(WapProof::Unknown);
        }
        let branch_now = ref_snapshot(&t, branch)?;
        let candidate_present = metadata.snapshot_by_id(candidate_snapshot).is_some();
        if branch_now.is_none() && !candidate_present {
            let schema_id = metadata.current_schema_id();
            return Ok(WapProof::Committed {
                version: WapVersion {
                    table_uuid: table_uuid.to_string(),
                    snapshot_id: metadata.current_snapshot_id().map(|v| v.to_string()),
                    schema_id,
                    timestamp_ms: None,
                    parent_snapshot_id: None,
                },
            });
        }
        if branch_now == Some(candidate_snapshot) && candidate_present {
            return Ok(WapProof::Unknown);
        }
        Ok(WapProof::Invalidated {
            main: metadata.current_snapshot_id().map(|v| v.to_string()),
        })
    }
}

/// サーバーの入力（ピン）から版を作る。
pub fn version_from_pin(
    table_uuid: &str,
    snapshot_id: Option<&str>,
    schema_id: i32,
) -> Result<PinnedVersion> {
    let snapshot_id = parse_snapshot(snapshot_id)?;
    if table_uuid.is_empty() || schema_id < 0 {
        return Err(EngineError::new(
            ErrorCode::InvalidParameterValue,
            "Invalid WAP pin.",
        ));
    }
    Ok(PinnedVersion {
        table_uuid: table_uuid.to_string(),
        snapshot_id,
        schema_id,
    })
}

/// ピンが現在のカタログの版とファイルの借用に一致するか。
pub async fn verify_wap_pin(
    engine: &Engine,
    namespace: &str,
    table: &str,
    target: &WapWriteTarget,
    evidence: Evidence,
) -> Result<()> {
    let t: Table = engine.load(namespace, table).await?;
    let metadata = t.metadata();
    if metadata.uuid().to_string() != target.table_uuid
        || metadata.current_snapshot_id() != target.base_snapshot
        || metadata.current_schema_id() != target.schema_id
        || crate::snapshot::write_prefixes(&t, &evidence) != target.prefixes
    {
        return Err(conflict("The WAP target or file lease changed."));
    }
    Ok(())
}
