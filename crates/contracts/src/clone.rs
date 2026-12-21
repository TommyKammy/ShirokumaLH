//! Internal account → catalog messages. Snapshot IDs must survive JavaScript.
use crate::scope::HistoricalRead;
use alloc::string::String;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloneTable {
    pub namespace: String,
    pub table: String,
    pub target_namespace: String,
    pub target: String,
    pub evidence: String,
    pub schema_id: Option<i32>,
    pub history: Option<HistoricalRead>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClonePlan {
    pub source_uuid: String,
    pub metadata: String,
    pub snapshot: Option<String>,
    pub schema_id: i32,
    pub uuid: String,
    pub root: String,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "stage", rename_all = "snake_case")]
pub enum CloneStep {
    Plan { table: CloneTable },
    Register { table: CloneTable, plan: ClonePlan },
    Inspect { table: CloneTable, plan: ClonePlan },
}
