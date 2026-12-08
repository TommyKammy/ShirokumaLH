//! Reconcile one durable DML intent against a freshly loaded Iceberg main branch.
use std::collections::HashSet;

use iceberg::table::Table;
use serde::{Deserialize, Serialize};

use crate::PinnedVersion;
use crate::engine::Engine;
use crate::error::Result;
use crate::physical::Evidence;
use crate::snapshot::{CommitBody, fence_body};

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Proof {
    Committed { version: PinnedVersion },
    Invalidated { main: i64 },
    Unknown,
}

fn original_parent(body: &CommitBody, uuid: &str, evidence: &Evidence) -> Option<Option<i64>> {
    let reqs = body.requirements.as_array()?;
    if !reqs
        .iter()
        .any(|r| r["type"] == "assert-table-uuid" && r["uuid"] == uuid)
        || !body.updates.as_array()?.iter().any(|u| {
            u["action"] == "add-snapshot" && u["snapshot"]["summary"].get(evidence.key()).is_some()
        })
    {
        return None;
    }
    let mut refs = reqs
        .iter()
        .filter(|r| r["type"] == "assert-ref-snapshot-id" && r["ref"] == "main");
    let value = refs.next()?.get("snapshot-id")?;
    if refs.next().is_some() {
        return None;
    }
    if value.is_null() {
        Some(None)
    } else {
        value.as_i64().map(Some)
    }
}

fn inspect(table: &Table, parent: Option<i64>, evidence: &Evidence) -> Proof {
    let metadata = table.metadata();
    let Some(main) = metadata.current_snapshot_id() else {
        return Proof::Unknown;
    };
    let mut cursor = Some(main);
    let mut visited = HashSet::new();
    while cursor != parent {
        let Some(id) = cursor else {
            return Proof::Unknown;
        };
        let Some(snapshot) = metadata.snapshot_by_id(id) else {
            return Proof::Unknown;
        };
        if !visited.insert(id) {
            return Proof::Unknown;
        }
        if snapshot
            .summary()
            .additional_properties
            .contains_key(&evidence.key())
        {
            let Some(schema_id) = snapshot.schema_id() else {
                return Proof::Unknown;
            };
            return Proof::Committed {
                version: PinnedVersion {
                    table_uuid: metadata.uuid().to_string(),
                    snapshot_id: Some(id),
                    schema_id,
                },
            };
        }
        cursor = snapshot.parent_snapshot_id();
    }
    if Some(main) == parent || parent.is_some_and(|id| metadata.snapshot_by_id(id).is_none()) {
        return Proof::Unknown;
    }
    Proof::Invalidated { main }
}

impl Engine {
    pub async fn reconcile_data(
        &self,
        namespace: &str,
        name: &str,
        uuid: &str,
        body: &CommitBody,
        evidence: &Evidence,
        allow_fence: bool,
    ) -> Result<Proof> {
        let Some(parent) = original_parent(body, uuid, evidence) else {
            return Ok(Proof::Unknown);
        };
        let table = self.load(namespace, name).await?;
        if table.metadata().uuid().to_string() != uuid {
            return Ok(Proof::Unknown);
        }
        if !allow_fence || table.metadata().current_snapshot_id() != parent {
            return Ok(inspect(&table, parent, evidence));
        }
        let fence = fence_body(&table, evidence).await?;
        // Success, conflict and a lost reply all require the same fresh ancestry check.
        let _ = self.send_body(namespace, name, &fence, None).await;
        let current = self.load(namespace, name).await?;
        if current.metadata().uuid().to_string() != uuid {
            return Ok(Proof::Unknown);
        }
        Ok(inspect(&current, parent, evidence))
    }
}
