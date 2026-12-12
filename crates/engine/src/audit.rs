//! Native audit sink. The account sends sanitized events in stable batches.
//! No event value is interpolated into SQL.
use std::collections::HashSet;
use std::sync::Arc;

use datafusion::arrow::array::{ArrayRef, Int64Array, RecordBatch, StringArray};
use iceberg::arrow::schema_to_arrow_schema;
use iceberg::table::Table;
use serde::{Deserialize, Serialize};
use shirokuma_core::id::OperationId;
use uuid::Uuid;

use crate::error::{EngineError, ErrorCode, Result};
use crate::snapshot::{SnapshotChange, build_commit};
use crate::{ColumnSpec, CommitOutcome, Engine, Evidence, commit_outcome, dml};

const TABLE: &str = "events";

// The field order defines both Iceberg field IDs and the physical Arrow batch.
// Keep these names and types aligned with the Pipelines stream.
macro_rules! audit_schema {
    (text: [$($text:ident),+], int: [$($int:ident),+]) => {
        #[derive(Deserialize, Serialize)]
        #[serde(deny_unknown_fields)]
        pub struct AuditEvent {
            $($text: String,)+
            $($int: i64,)+
        }

        fn columns() -> Vec<ColumnSpec> {
            vec![
                $(ColumnSpec { name: stringify!($text).into(), logical_type: "VARCHAR".into(), nullable: false },)+
                $(ColumnSpec { name: stringify!($int).into(), logical_type: "BIGINT".into(), nullable: false },)+
            ]
        }

        fn arrays(events: &[AuditEvent]) -> Vec<ArrayRef> {
            vec![
                $(Arc::new(StringArray::from_iter_values(events.iter().map(|e| e.$text.as_str()))),)+
                $(Arc::new(Int64Array::from_iter_values(events.iter().map(|e| e.$int))),)+
            ]
        }
    };
}

audit_schema! {
    text: [
        event_id, event_type, route, query_id, operation_id, user_id, user_name, role_name,
        warehouse_id, warehouse_name, query_tag, query_text, execution_status, error_code,
        object_name, grantee_name, privilege, profile
    ],
    int: [start_time, end_time, bytes_scanned]
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AuditBatch {
    namespace: String,
    events: Vec<AuditEvent>,
}

impl AuditBatch {
    fn validate(&self) -> Result<()> {
        let mut ids = HashSet::new();
        if !self.namespace.strip_prefix("audit_").is_some_and(|s| {
            s.len() == 32
                && s.bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        }) || self.events.len() > 1024
            || self.events.iter().any(|event| {
                !Uuid::parse_str(&event.event_id).is_ok_and(|u| u.to_string() == event.event_id)
                    || !ids.insert(&event.event_id)
                    || event.start_time < 0
                    || event.end_time < event.start_time
                    || event.bytes_scanned < -1
            })
        {
            return Err(EngineError::new(
                ErrorCode::InvalidParameterValue,
                "Invalid audit batch.",
            ));
        }
        Ok(())
    }
}

fn check_schema(table: &Table) -> Result<()> {
    let schema = table.metadata().current_schema();
    let fields = schema.as_struct().fields();
    let expected = columns();
    if fields.len() != expected.len()
        || !table.metadata().default_partition_spec().is_unpartitioned()
    {
        return Err(EngineError::internal("Unexpected audit table layout."));
    }
    for (index, (field, spec)) in fields.iter().zip(expected).enumerate() {
        if field.id != index as i32 + 1
            || !field.required
            || field.name != spec.name
            || *field.field_type != crate::types::iceberg_type(&spec.logical_type)?
        {
            return Err(EngineError::internal("Unexpected audit column."));
        }
    }
    Ok(())
}

impl Engine {
    async fn audit_table(&self, namespace: &str) -> Result<Table> {
        match self.load(namespace, TABLE).await {
            Ok(table) => Ok(table),
            Err(e) if e.code == ErrorCode::ObjectNotFound => {
                let evidence = Evidence {
                    operation: OperationId(Uuid::now_v7().as_u128()),
                    child: 0,
                };
                // A parallel initializer may win, or the creation reply may be lost.
                // Only the subsequently loaded table with our exact schema is usable.
                if let Err(err) = self
                    .create_table(namespace, TABLE, &columns(), evidence)
                    .await
                {
                    return self.load(namespace, TABLE).await.map_err(|_| err);
                }
                self.load(namespace, TABLE).await
            }
            Err(e) => Err(e),
        }
    }

    /// Commit a whole batch or return an error so the durable sender retains it.
    /// The same payload can be retried even after a server restart. Readers also
    /// deduplicate event IDs because a sender may regroup outstanding events.
    pub async fn append_audit(&self, batch: AuditBatch) -> Result<usize> {
        batch.validate()?;
        let ns = &batch.namespace;
        let mut table = self.audit_table(ns).await?;
        check_schema(&table)?;
        let count = batch.events.len();
        if count == 0 {
            return Ok(0);
        }

        let op = Uuid::new_v5(&Uuid::NAMESPACE_OID, &serde_json::to_vec(&batch)?);
        let evidence = Evidence {
            operation: OperationId(op.as_u128()),
            child: 0,
        };
        let marker = evidence.key();
        let uuid = table.metadata().uuid();
        let committed = |t: &Table| {
            t.metadata()
                .snapshots()
                .any(|s| s.summary().additional_properties.contains_key(&marker))
        };
        if committed(&table) {
            return Ok(count);
        }

        let schema = Arc::new(schema_to_arrow_schema(table.metadata().current_schema())?);
        let records = RecordBatch::try_new(schema, arrays(&batch.events))?;
        let added_data = dml::write_data_files(&table, vec![records], &evidence).await?;
        for _ in 0..4 {
            let change = SnapshotChange {
                added_data: added_data.clone(),
                ..SnapshotChange::default()
            };
            let commit = build_commit(&table, change, &evidence, "audit").await?;
            // The commit asserts UUID, schema and parent snapshot. A concurrent
            // append can advance the parent; only rebase on a confirmed conflict.
            match self.send_body(ns, TABLE, &commit.body, None).await {
                Ok(r) if commit_outcome(&r) == CommitOutcome::Committed => return Ok(count),
                Ok(r) if r.status == 409 && commit_outcome(&r) == CommitOutcome::Rejected => {}
                _ => {
                    if self.find_evidence(ns, TABLE, &evidence).await?.is_some() {
                        return Ok(count);
                    }
                    return Err(EngineError::new(
                        ErrorCode::OperationOutcomeUnknown,
                        "Audit commit unconfirmed.",
                    ));
                }
            }
            table = self.load(ns, TABLE).await?;
            check_schema(&table)?;
            if table.metadata().uuid() != uuid {
                break;
            }
            if committed(&table) {
                return Ok(count);
            }
        }
        Err(EngineError::new(
            ErrorCode::CommitConflict,
            "Audit table changed during append.",
        ))
    }
}
