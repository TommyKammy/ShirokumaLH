//! Time Travel (§7.1). Rebuild from the same admission and proof entries as the
//! operation ledger, independently of audit delivery and operation expiry.
use super::*;

pub(super) struct WriteIdentity {
    pub operation: U128,
    // Earlier journal entries did not record a query ID. Never invent one on replay.
    pub query_id: Option<U128>,
}

impl WriteIdentity {
    pub(super) fn new(operation: U128, query_id: Option<U128>) -> Self {
        Self {
            operation,
            query_id,
        }
    }
}

/// Only published snapshots are indexed. A missing parent means an empty table,
/// never the latest snapshot. The Iceberg timestamp is not the reconciliation time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatementSnapshot {
    pub operation: U128,
    pub namespace: String,
    pub table: String,
    pub table_uuid: String,
    pub snapshot_id: i64,
    pub parent_snapshot_id: Option<i64>,
    pub schema_id: i32,
    pub timestamp_ms: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct SnapshotFields {
    snapshot_id: i64,
    parent_snapshot_id: Option<i64>,
    schema_id: i32,
    timestamp_ms: i64,
}

impl SnapshotFields {
    fn read(snapshot: &Json) -> Result<Self> {
        Self::deserialize(snapshot).map_err(|_| internal("Invalid Iceberg snapshot fields"))
    }
}

impl Account {
    /// Internal control-plane lookup. SQL callers must first authorize the current
    /// table and check its identity, retention and current policies.
    pub fn statement_snapshot(&self, query_id: U128) -> Option<&StatementSnapshot> {
        self.statement_snapshots.get(&query_id)
    }

    /// Fail before sending a new commit if we could not index it on recovery.
    /// Legacy entries without a query ID keep their original replay rules.
    pub(super) fn check_prepared_snapshot(
        &self,
        query_id: Option<U128>,
        pin: &InsertPin,
        snapshot: &Json,
    ) -> Result<()> {
        let Some(query) = query_id else { return Ok(()) };
        let fields = SnapshotFields::read(snapshot)?;
        if self.statement_snapshots.contains_key(&query)
            || fields.schema_id != pin.schema_id
            || fields.parent_snapshot_id.map(|v| v.to_string()) != pin.snapshot_id
            || fields.parent_snapshot_id == Some(fields.snapshot_id)
        {
            return Err(internal("Snapshot does not match the admitted write"));
        }
        Ok(())
    }

    /// Use the immutable, proven commit body. The table may have advanced already
    /// when a lost response is reconciled. Snapshot IDs never pass through JS numbers.
    pub(super) fn snapshot_record(
        &self,
        query_id: Option<U128>,
        intent: &DataIntent,
        snapshot: &Json,
    ) -> Result<Option<(U128, StatementSnapshot)>> {
        let Some(query) = query_id else {
            return Ok(None);
        };
        if self.statement_snapshots.contains_key(&query) {
            return Err(internal("Query already has a committed snapshot"));
        }
        let SnapshotFields {
            snapshot_id,
            parent_snapshot_id,
            schema_id,
            timestamp_ms,
        } = SnapshotFields::read(snapshot)?;
        Ok(Some((
            query,
            StatementSnapshot {
                operation: intent.operation,
                namespace: intent.namespace.clone(),
                table: intent.table.clone(),
                table_uuid: intent.table_uuid.clone(),
                snapshot_id,
                parent_snapshot_id,
                schema_id,
                timestamp_ms,
            },
        )))
    }
}

impl Account {
    /// Called only after resolving and authorizing the current table. Never
    /// distinguish an unknown query from one that belongs to another object.
    pub(super) fn historical_read(
        &self,
        session: &shirokuma_core::session::Session,
        id: ObjectId,
        selector: shirokuma_sql::time_travel::Selector,
        started_ms: i64,
    ) -> Result<shirokuma_contracts::scope::HistoricalRead> {
        use shirokuma_contracts::scope::{HistoricalRead, HistoryPoint};
        use shirokuma_core::param::ParamValue;
        use shirokuma_sql::time_travel::Point;
        let unavailable = || {
            Error::new(
                ErrorCode::TimeTravelDataNotAvailable,
                "Time Travel data is not available for this table at the requested point.",
            )
        };
        let catalog = self.catalog()?;
        let ParamValue::Int(days) = catalog.object_param(id, Param::DataRetentionTimeInDays) else {
            return Err(internal("Invalid retention"));
        };
        if days <= 0 {
            return Err(unavailable());
        }
        let created_ms = catalog
            .object(id)
            .ok_or_else(unavailable)?
            .created_at
            .0
            .div_euclid(1000);
        let earliest_ms = started_ms.saturating_sub(days * 86_400_000);
        let point = match selector.point {
            Point::Statement(query) => {
                let record = self
                    .statement_snapshot(U128(query))
                    .filter(|r| {
                        r.table == shirokuma_sql::control::physical_table(id)
                            && (earliest_ms..=started_ms).contains(&r.timestamp_ms)
                    })
                    .ok_or_else(unavailable)?;
                HistoryPoint::Statement {
                    table_uuid: record.table_uuid.clone(),
                    snapshot_id: record.snapshot_id.to_string(),
                    parent_snapshot_id: record.parent_snapshot_id.map(|s| s.to_string()),
                    timestamp_ms: record.timestamp_ms,
                }
            }
            Point::Offset(seconds) => {
                if seconds < -days * 86400 {
                    return Err(unavailable());
                }
                HistoryPoint::Offset { seconds }
            }
            Point::Timestamp(text) => HistoryPoint::Timestamp {
                text,
                timezone: catalog.session_param(session, Param::Timezone).display(),
                format: catalog
                    .session_param(session, Param::TimestampInputFormat)
                    .display(),
            },
        };
        let statement = matches!(&point, HistoryPoint::Statement { .. });
        let snapshot_visibility = if statement {
            Vec::new()
        } else {
            self.snapshot_visibility
                .get(&id)
                .map(|entries| {
                    entries
                        .iter()
                        .filter(|(_, ms)| **ms >= earliest_ms)
                        .map(|(snapshot, ms)| (snapshot.to_string(), *ms))
                        .collect()
                })
                .unwrap_or_default()
        };
        let pending_snapshots = if statement {
            Vec::new()
        } else {
            self.pending_wap_publish_snapshots(id)
        };
        Ok(HistoricalRead {
            schema_timeline: if statement {
                Vec::new()
            } else {
                catalog.schema_timeline(id, earliest_ms)
            },
            snapshot_visibility,
            pending_snapshots,
            point,
            before: selector.before,
            created_ms,
            started_ms,
            earliest_ms,
        })
    }
}

impl Account {
    pub(super) fn snapshot_rows(&self, s: &Session, id: ObjectId, now: i64) -> Result<ResultSet> {
        use shirokuma_contracts::result::{
            ColumnType::{Text, Timestamp},
            Value,
        };
        use shirokuma_core::{param::ParamValue, privilege::Privilege};
        let c = self.catalog()?;
        let roles = c.role_set(&c.principal(s))?;
        c.check_privilege_with(&roles, id, Privilege::Select)?;
        let mut rows = ResultSet::new(&[
            ("COMMITTED_AT", Timestamp),
            ("OPERATION", Text),
            ("USER_NAME", Text),
            ("QUERY_ID", Text),
        ]);
        let ParamValue::Int(days) = c.object_param(id, Param::DataRetentionTimeInDays) else {
            return Err(internal("Invalid retention"));
        };
        if days <= 0 {
            return Ok(rows);
        }
        let range = now.saturating_sub(days * 86_400_000)..=now;
        let table = shirokuma_sql::control::physical_table(id);
        let monitor = c.has_account_privilege(&roles, Privilege::MonitorExecution);
        let me = principal_key(s.user);
        for (query, record) in &self.statement_snapshots {
            if record.table != table || !range.contains(&record.timestamp_ms) {
                continue;
            }
            let op = self.ledger.operation(OperationId(record.operation.0));
            // Never guess an actor from a reused name or an expired operation.
            let user = op
                .filter(|o| monitor || o.principal == me)
                .and_then(|o| o.principal.strip_prefix('u'))
                .and_then(|key| u128::from_str_radix(key, 16).ok())
                .and_then(|key| c.object(ObjectId(key)))
                .filter(|o| o.kind == ObjectKind::User && c.is_live(o.id))
                .map_or(Value::Null, |o| o.name.as_str().into());
            rows.push(vec![
                record.timestamp_ms.saturating_mul(1000).into(),
                op.and_then(|o| o.statement.clone()).into(),
                user,
                uuid_string(query.0).into(),
            ]);
        }
        Ok(rows)
    }
}
