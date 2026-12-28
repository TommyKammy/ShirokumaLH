use super::*;
use shirokuma_core::operation::{
    ChildSpec, ChildState, ChildTarget, CommittedVersion, OperationState,
};
use shirokuma_sql::operations::parse_operation_id;

/// Ledger principal for a migrated legacy reservation whose original executor
/// session is absent. It is never a real user and must never authorize publication.
pub(super) const LEGACY_UNKNOWN_PRINCIPAL: &str = "legacy:unknown";

/// Internal input to the account log. Keep Iceberg JSON opaque across JS (i64 snapshot IDs).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct DataIntent {
    pub operation: U128,
    pub namespace: String,
    pub table: String,
    pub table_uuid: String,
    pub warehouse: String,
    pub body: String,
    pub prefixes: Vec<String>,
    pub bytes: u64,
    pub statement: String,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum CatalogProof {
    Invalidated { main: i64 },
    Committed { version: Version },
    Unknown,
}

#[derive(Deserialize)]
struct Version {
    table_uuid: String,
    snapshot_id: i64,
    schema_id: i32,
}

pub(super) fn pending_commit() -> Error {
    Error::new(
        ErrorCode::OperationOutcomeUnknown,
        "A pending commit on this table requires reconciliation.",
    )
}

impl Account {
    pub(super) fn claim_data(
        &mut self,
        session: &str,
        intent: &DataIntent,
        ms: i64,
    ) -> Result<Applied> {
        let body: Json =
            serde_json::from_str(&intent.body).map_err(|_| internal("invalid DML intent body"))?;
        let summary = body["updates"]
            .as_array()
            .and_then(|updates| updates.iter().find(|u| u["action"] == "add-snapshot"))
            .and_then(|u| u["snapshot"]["summary"].as_object())
            .ok_or_else(|| internal("missing DML snapshot summary"))?;
        let bytes = summary
            .get("added-files-size")
            .and_then(|v| v.as_str()?.parse::<u64>().ok());
        if bytes != Some(intent.bytes) {
            return Err(internal("DML intent size does not match the snapshot"));
        }
        let now = Timestamp(ms.saturating_mul(1000));
        let id = OperationId(intent.operation.0);
        let principal = principal_key(self.session(session)?.user);
        let mut ledger = self.ledger.clone();
        let req = OperationRequest {
            id,
            principal,
            request_hash: request_hash(
                &serde_json::to_vec(intent).map_err(|_| internal("invalid intent"))?,
            ),
            kind: OperationKind::Data,
            statement: Some(intent.statement.clone()),
            target_table: Some(intent.table_uuid.clone()),
            expected_version: 0,
        };
        let Begun::New { epoch } = ledger.begin(req, now)? else {
            return Ok(Applied {
                changed: false,
                reply: json!({"kind":"done","claimed":false}),
            });
        };
        self.usage.check_write().map_err(limit_error)?;
        self.check_physical_write(&intent.table)?;
        ledger.register_lease(
            id,
            epoch,
            intent.prefixes.clone(),
            now.plus_seconds(3600),
            now,
        )?;
        let child = ledger.add_child(
            id,
            epoch,
            ChildSpec {
                target: ChildTarget::Table {
                    table_uuid: intent.table_uuid.clone(),
                },
                catalog: "default".into(),
                body: intent.body.clone(),
                idempotency_key: None,
            },
            None,
            None,
            now,
        )?;
        ledger.claim_send(id, epoch, child, None, now)?;
        self.ledger = ledger;
        self.data_intents.insert(id, intent.clone());
        self.refresh_quarantine();
        Ok(Applied {
            changed: true,
            reply: json!({"kind":"done","claimed":true}),
        })
    }

    pub(super) fn check_physical_write(&self, physical: &str) -> Result<()> {
        self.check_write_fence(physical, None)
    }

    pub(super) fn check_write_fence(
        &self,
        physical: &str,
        rewrite: Option<OperationId>,
    ) -> Result<()> {
        if self.wap_blocks_physical(physical)
            || self.column_plans.keys().any(|id| {
                self.pending_columns
                    .get(&id.0)
                    .is_some_and(|p| p.physical == physical)
            })
        {
            return Err(pending_commit());
        }
        if let Some((owner, _)) = self.data_intents.iter().find(|(_, i)| i.table == physical) {
            // Only report a serialization conflict for a different, unsent
            // rewrite. Never turn recovery of the sender into a new write.
            if let Some(id) = rewrite
                && id != *owner
                && !self.data_intents.contains_key(&id)
                && self
                    .ledger
                    .operation(*owner)
                    .is_some_and(|op| op.state == OperationState::Running)
                && self.ledger.operation(id).is_none_or(|op| {
                    op.state == OperationState::Running
                        && op.children.iter().all(|c| c.state == ChildState::Unsent)
                })
            {
                return Err(Error::new(
                    ErrorCode::CommitConflict,
                    "Another write is committing. This rewrite has not been sent.",
                ));
            }
            return Err(pending_commit());
        }
        Ok(())
    }

    /// Result-cache hits must not cross a write whose commit is not yet proven in the account.
    pub(super) fn table_has_pending_write(&self, physical: &str) -> bool {
        self.wap_blocks_physical(physical)
            || self.data_intents.values().any(|i| i.table == physical)
            || self
                .pending_columns
                .values()
                .any(|p| p.physical == physical)
            || self.ctas.values().any(|c| c.protects(physical))
    }

    pub(super) fn refresh_quarantine(&mut self) {
        self.usage.set_quarantined(
            self.data_intents
                .values()
                .chain(self.ctas.values().filter_map(|c| c.data.as_ref()))
                .fold(0u64, |sum, i| sum.saturating_add(i.bytes)),
        );
    }

    pub(super) fn admin_actor(&self, session: &str) -> Result<U128> {
        let catalog = self.catalog()?;
        let session = self.session(session)?;
        if !catalog
            .role_set(&catalog.principal(session))?
            .contains(catalog.system_roles().accountadmin)
        {
            return Err(Error::new(
                ErrorCode::InsufficientPrivileges,
                "ALTER OPERATION requires ACCOUNTADMIN.",
            ));
        }
        Ok(U128(session.user.0))
    }

    pub(super) fn operation_rows(&self, session: &str, id: OperationId) -> Result<Applied> {
        use shirokuma_contracts::result::{ColumnType, Value};
        let _ = self.admin_actor(session)?;
        let op = self
            .ledger
            .operation(id)
            .ok_or_else(|| Error::new(ErrorCode::ObjectNotFound, "Operation does not exist."))?;
        let mut rows = ResultSet::new(&[
            ("operation_id", ColumnType::Text),
            ("state", ColumnType::Text),
        ]);
        rows.push(vec![
            Value::from(format_operation_id(id)),
            Value::from(op.state.name()),
        ]);
        Ok(Applied {
            changed: false,
            reply: json!({"kind":"done","rows":rows}),
        })
    }

    pub(super) fn reconcile_operation(
        &mut self,
        session: &str,
        text: &str,
        now: i64,
    ) -> Result<Applied> {
        let actor = self.admin_actor(session)?;
        let id = parse_operation_id(text)
            .ok_or_else(|| Error::new(ErrorCode::ObjectNotFound, "Operation does not exist."))?;
        if let Some(applied) = self.reconcile_wap_operation(session, id, now, actor)? {
            return Ok(applied);
        }
        // A prepared CREATE STREAM has not sent anything until it publishes in this same
        // authoritative account. Once it is decided, a late publication is rejected.
        if let Some(pending) = self.pending_streams.get(&id.0).cloned()
            && let Some(op) = self.ledger.operation(id).cloned()
            && op.state == OperationState::Running
        {
            if pending.operation != id {
                return Err(internal("stream reservation does not match the operation"));
            }
            let time = Timestamp(now.saturating_mul(1000));
            let failure = error_json(&Error::new(
                ErrorCode::CatalogVersionChanged,
                "The stream creation was abandoned before send.",
            ));
            let mut ledger = self.ledger.clone();
            let mut catalog = self.catalog()?.clone();
            ledger.fail_before_send(id, op.epoch, Some(failure.to_string()), time)?;
            catalog.abandon(pending.operation)?;
            self.ledger = ledger;
            self.catalog = Some(catalog);
            self.pending_streams.remove(&id.0);
            let mut r = self.operation_rows(session, id)?;
            r.changed = true;
            return Ok(r);
        }
        if let Some(saved) = self.inserts.get(&id)
            && !self.data_intents.contains_key(&id)
            && let Some(op) = self.ledger.operation(id).cloned()
            && op.state == OperationState::Running
            && op
                .children
                .iter()
                .all(|c| matches!(c.state, ChildState::Unsent | ChildState::Cancelled))
        {
            let copying = saved.batch().is_some();
            let streams = saved.streams.clone();
            let time = Timestamp(now.saturating_mul(1000));
            let is_task = self
                .catalog
                .as_ref()
                .is_some_and(|c| c.task_run(id).is_some());
            let is_pipe = self
                .catalog
                .as_ref()
                .is_some_and(|c| c.pipe_run(id).is_some());
            let reason = if copying {
                "COPY abandoned before send.".to_string()
            } else if !streams.is_empty() || is_task || is_pipe {
                json!({
                    "status": 409,
                    "body": {
                        "code": "COMMIT_CONFLICT",
                        "sqlstate": "40001",
                        "message": "The stream consumption was abandoned before send.",
                    }
                })
                .to_string()
            } else {
                json!({
                    "status": 409,
                    "body": {
                        "code": "COMMIT_CONFLICT",
                        "sqlstate": "40001",
                        "message": "The write was abandoned before send.",
                    }
                })
                .to_string()
            };
            let mut ledger = self.ledger.clone();
            ledger.fail_before_send(id, op.epoch, Some(reason), time)?;
            ledger.release_lease(id, time)?;
            let mut catalog_update = None;
            if !streams.is_empty() || is_task || is_pipe {
                let mut catalog = self.catalog()?.clone();
                for spec in &streams {
                    catalog.release_stream_reservation(spec.id, id)?;
                }
                if is_task {
                    catalog.task_fail(id, "COMMIT_CONFLICT")?;
                }
                if is_pipe {
                    catalog.pipe_fail(id, "COMMIT_CONFLICT", self.time(now))?;
                }
                catalog_update = Some(catalog);
            }
            self.ledger = ledger;
            if let Some(catalog) = catalog_update {
                self.catalog = Some(catalog);
            }
            let mut r = self.operation_rows(session, id)?;
            r.changed = true;
            return Ok(r);
        }
        if let Some(res) = self.clones.get(&id) {
            if self
                .ledger
                .operation(id)
                .and_then(|op| op.child(0))
                .is_none()
            {
                // No send claim exists. This also fences a stale planner.
                return self.step_clone(
                    session,
                    U128(id.0),
                    &CloneAction::Failed {
                        code: "CATALOG_VERSION_CHANGED".into(),
                    },
                    Some(actor),
                    now,
                );
            }
            return Ok(Applied {
                changed: false,
                reply: res.reply(id, false, Some(actor)),
            });
        }
        if let Some(plan) = self.column_plans.get(&id) {
            if plan.legacy_awaiting_uuid() {
                let pending = self
                    .pending_columns
                    .get(&id.0)
                    .ok_or_else(|| internal("Missing column intent"))?;
                return Ok(Applied {
                    changed: false,
                    reply: json!({
                        "kind":"column_step", "actor":actor,
                        "warehouse":self.usable_warehouse(session)?,
                        "pending":pending_columns_json(pending), "plan": Json::Null,
                    }),
                });
            }
            let mut result = self.pending_column_reply(session, id)?;
            result.reply["actor"] = json!(actor);
            return Ok(result);
        }
        if self.pending_columns.contains_key(&id.0) {
            if let Some(op) = self.ledger.operation(id)
                && op.kind == OperationKind::SchemaChange
                && op.state == OperationState::Running
                && op.children.is_empty()
            {
                // A durable column admission is journaled before the client prepares or
                // claims a send. With no child or intent recorded, nothing was sent.
                let time = Timestamp(now.saturating_mul(1000));
                let failure = error_json(&Error::new(
                    ErrorCode::CatalogVersionChanged,
                    "The column change was abandoned before send.",
                ));
                let epoch = op.epoch;
                let mut ledger = self.ledger.clone();
                ledger.fail_before_send(id, epoch, Some(failure.to_string()), time)?;
                let mut catalog = self.catalog()?.clone();
                catalog.abandon_column_change(id, None)?;
                self.ledger = ledger;
                self.catalog = Some(catalog);
                self.pending_columns.remove(&id.0);
                let mut r = self.operation_rows(session, id)?;
                r.changed = true;
                return Ok(r);
            }
            return self.reconcile_legacy_column(session, actor, id, now);
        }
        if self.ctas.contains_key(&id) {
            return self.reconcile_ctas(session, actor, id, now);
        }
        if self.pending.contains_key(&id.0) {
            return self.reconcile_legacy_create(session, actor, id, now);
        }
        if self.exports.contains_key(&id) {
            return self.reconcile_export(session, actor, id, now);
        }
        if let Some(intent) = self.data_intents.get(&id) {
            Ok(Applied {
                changed: false,
                reply: json!({"kind":"reconcile_data","actor":actor,"intent":intent,"warehouse":self.usable_warehouse(session)?}),
            })
        } else {
            self.operation_rows(session, id)
        }
    }

    pub(super) fn apply_data_proof(
        &mut self,
        session: &str,
        actor: U128,
        id: OperationId,
        proof: &str,
        ms: i64,
    ) -> Result<Applied> {
        if self.admin_actor(session)? != actor {
            return Err(Error::new(
                ErrorCode::InsufficientPrivileges,
                "Administrator changed.",
            ));
        }
        if !self.data_intents.contains_key(&id) {
            return self.operation_rows(session, id);
        }
        if serde_json::from_str::<CatalogProof>(proof)
            .is_ok_and(|p| matches!(p, CatalogProof::Unknown))
            && self.ledger.operation(id).is_some_and(|op| {
                op.state == OperationState::Unknown
                    && op.child(0).is_some_and(|c| c.state == ChildState::Unknown)
            })
        {
            return self.operation_rows(session, id);
        }
        self.record_data_proof(id, proof, ms)?;
        let mut r = self.operation_rows(session, id)?;
        r.changed = true;
        Ok(r)
    }

    pub(super) fn record_data_proof(
        &mut self,
        id: OperationId,
        proof: &str,
        ms: i64,
    ) -> Result<OperationState> {
        let now = Timestamp(ms.saturating_mul(1000));
        let task_time = self.time(ms);
        let intent = self
            .data_intents
            .get(&id)
            .ok_or_else(|| internal("missing pending data intent"))?;
        let streams = self
            .inserts
            .get(&id)
            .map(|a| a.streams.clone())
            .unwrap_or_default();
        let parse_i64 = |v: &Json| -> Option<i64> {
            v.as_i64()
                .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
        };
        let (observed_parent, observed_time) = serde_json::from_str::<Json>(&intent.body)
            .ok()
            .and_then(|body| {
                let snapshot = &body["updates"][0]["snapshot"];
                snapshot.is_object().then(|| {
                    (
                        parse_i64(&snapshot["parent-snapshot-id"]),
                        parse_i64(&snapshot["timestamp-ms"]),
                    )
                })
            })
            .unwrap_or((None, None));
        type ObservedSource = (String, Option<i64>, Option<i64>, Option<i64>);
        let mut committed_source: Option<ObservedSource> = None;
        let mut ledger = self.ledger.clone();
        let mut record = None;
        let mut history = None;
        let mut failure_code = "COMMIT_CONFLICT";
        match serde_json::from_str(proof).map_err(|_| internal("invalid recovery proof"))? {
            CatalogProof::Invalidated { main } if main > 0 => {
                ledger.record_proven_failure(id, 0, now)?;
                failure_code = "COMMIT_CONFLICT";
            }
            CatalogProof::Committed { version } if version.table_uuid == intent.table_uuid => {
                if let Some(admission) = self.inserts.get(&id) {
                    let body: Json = serde_json::from_str(&intent.body)
                        .map_err(|_| internal("invalid saved INSERT"))?;
                    let snapshot = &body["updates"][0]["snapshot"];
                    if snapshot["snapshot-id"] != version.snapshot_id
                        || snapshot["schema-id"] != version.schema_id
                    {
                        return Err(internal(
                            "catalog proof disagrees with the saved INSERT snapshot",
                        ));
                    }
                    super::insert::validate_stream_summary(
                        &snapshot["summary"],
                        intent.operation,
                        &streams,
                    )?;
                    if admission.batch().is_some() {
                        let result = ledger
                            .operation(id)
                            .and_then(|op| op.result.as_deref())
                            .ok_or_else(|| internal("Missing COPY report"))?;
                        let at = snapshot["timestamp-ms"]
                            .as_i64()
                            .ok_or_else(|| internal("Missing COPY timestamp"))?;
                        history = Some((
                            copy::target_id(&intent.table)?,
                            admission.outcomes(result, at, Some(snapshot))?,
                        ));
                    }
                    record = self.snapshot_record(admission.query_id, intent, snapshot)?;
                }
                committed_source = Some((
                    version.table_uuid.clone(),
                    Some(version.snapshot_id),
                    observed_parent,
                    observed_time,
                ));
                ledger.record_committed(
                    id,
                    0,
                    CommittedVersion {
                        table_uuid: version.table_uuid,
                        snapshot_id: Some(version.snapshot_id),
                        schema_id: version.schema_id,
                    },
                    now,
                )?;
            }
            CatalogProof::Unknown => ledger.mark_unknown(id, 0, now)?,
            _ => {
                return Err(internal(
                    "recovery proof does not match the pending operation",
                ));
            }
        }
        let state = ledger.settle(id, now)?;
        let is_task = self
            .catalog
            .as_ref()
            .is_some_and(|c| c.task_run(id).is_some());
        let is_pipe = self
            .catalog
            .as_ref()
            .is_some_and(|c| c.pipe_run(id).is_some());
        let mut catalog_update = None;
        if state != OperationState::Unknown {
            ledger.release_lease(id, now)?;
            if state == OperationState::Committed {
                if !streams.is_empty()
                    || history.is_some()
                    || is_task
                    || is_pipe
                    || committed_source.is_some()
                {
                    let mut catalog = self.catalog()?.clone();
                    for spec in &streams {
                        catalog.advance_stream(spec.id, id, spec.end)?;
                    }
                    if let Some((table, rows)) = history {
                        catalog.record_loads(table, rows, ms);
                    }
                    if let Some((uuid, snapshot, parent, time)) = &committed_source {
                        catalog.observe_table_commit(
                            copy::target_id(&intent.table).ok(),
                            uuid,
                            *snapshot,
                            *parent,
                            *time,
                        )?;
                    }
                    if is_task {
                        catalog.task_succeed(id, task_time)?;
                    }
                    if is_pipe {
                        catalog.pipe_succeed(id, task_time)?;
                    }
                    catalog_update = Some(catalog);
                }
                self.usage.add_storage(intent.bytes);
                if let Some((query, snapshot)) = record {
                    self.statement_snapshots.insert(query, snapshot);
                }
            } else if matches!(
                state,
                OperationState::Failed | OperationState::EndedUnpublished
            ) && (!streams.is_empty() || is_task || is_pipe)
            {
                let mut catalog = self.catalog()?.clone();
                for spec in &streams {
                    catalog.release_stream_reservation(spec.id, id)?;
                }
                if is_task {
                    catalog.task_fail(id, failure_code)?;
                }
                if is_pipe {
                    catalog.pipe_fail(id, failure_code, task_time)?;
                }
                catalog_update = Some(catalog);
            }
            self.data_intents.remove(&id);
        }
        if let Some(catalog) = catalog_update {
            self.catalog = Some(catalog);
        }
        self.ledger = ledger;
        self.refresh_quarantine();
        Ok(state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const TEST_NOW: i64 = 1_800_000_000_000;

    fn execute_sql(account: &mut Account, sql: &str, now: i64, serial: u128) -> Json {
        let reply = account
            .apply(&Entry::Execute {
                ddl_v2: true,
                session: "admin".into(),
                sql: sql.into(),
                operation: U128(serial),
                seed: U128(serial + 1000),
                now,
                client_operation: false,
            })
            .unwrap()
            .reply;
        assert!(reply.get("error").is_none(), "{sql}: {reply}");
        reply
    }

    fn test_account() -> Account {
        let mut account = Account::new();
        account
            .apply(&Entry::Bootstrap {
                account: "ACME".into(),
                admin_user: "ADMIN".into(),
                issuer: "test".into(),
                seed: U128(0xabc << 64),
                now: TEST_NOW - 100,
                setup_credential: false,
                format: LOG_FORMAT,
                admin_subject: None,
            })
            .unwrap();
        account
            .apply(&Entry::OpenSession {
                key: "admin".into(),
                user: "ADMIN".into(),
            })
            .unwrap();
        for (i, sql) in [
            "USE ROLE ACCOUNTADMIN",
            "USE SECONDARY ROLES NONE",
            "CREATE WAREHOUSE wh",
            "USE WAREHOUSE wh",
            "CREATE DATABASE d",
            "CREATE SCHEMA d.s",
            "USE SCHEMA d.s",
        ]
        .into_iter()
        .enumerate()
        {
            execute_sql(&mut account, sql, TEST_NOW, i as u128 + 1);
        }
        account
    }

    fn reconcile(account: &mut Account, target: U128, now: i64) -> Applied {
        account
            .apply(&Entry::Execute {
                ddl_v2: true,
                session: "admin".into(),
                sql: format!("ALTER OPERATION '{}' RECONCILE", uuid_string(target.0)),
                operation: U128(900_000 + (now as u128 % 1000)),
                seed: U128(901_000),
                now,
                client_operation: false,
            })
            .unwrap()
    }

    fn admin_actor(account: &Account) -> U128 {
        serde_json::from_value(account.session_info("admin").unwrap()["user_id"].clone()).unwrap()
    }

    #[test]
    fn legacy_create_without_executor_info_never_publishes_as_reconciler() {
        let mut account = test_account();
        let operation = U128((TEST_NOW as u128) << 80 | (7u128 << 76) | (2u128 << 62) | 701);
        let created = account
            .apply(&Entry::Execute {
                ddl_v2: true,
                session: "admin".into(),
                sql: "CREATE TABLE d.s.missing_executor (id BIGINT)".into(),
                operation,
                seed: U128(701),
                now: TEST_NOW,
                client_operation: false,
            })
            .unwrap()
            .reply;
        assert_eq!(created["kind"], "create_table");
        account.create_sessions.remove(&OperationId(operation.0));
        let migrated = reconcile(&mut account, operation, TEST_NOW + 1);
        assert!(migrated.changed);
        assert_eq!(migrated.reply["kind"], "reconcile_create");
        let op = account
            .ledger
            .operation(OperationId(operation.0))
            .unwrap()
            .clone();
        let admin_user = u128::from_str_radix(
            account.session_info("admin").unwrap()["user_id"]
                .as_str()
                .unwrap(),
            16,
        )
        .unwrap();
        assert_eq!(op.principal, LEGACY_UNKNOWN_PRINCIPAL);
        assert_ne!(
            op.principal,
            principal_key(shirokuma_core::id::ObjectId(admin_user))
        );
        assert!(
            !account
                .create_sessions
                .contains_key(&OperationId(operation.0))
        );

        let actor = admin_actor(&account);
        let unknown = account
            .apply(&Entry::AdminCreateProof {
                session: "admin".into(),
                actor,
                operation,
                proof: None,
                now: TEST_NOW + 2,
            })
            .unwrap();
        assert_eq!(
            unknown.reply["rows"]["rows"][0][1],
            json!("UNKNOWN"),
            "{}",
            unknown.reply
        );
        assert!(
            account
                .gc_inventory(TEST_NOW + 2)
                .unwrap()
                .get("busy")
                .is_some()
        );

        let proof: Entry = serde_json::from_value(json!({
            "type":"admin_create_proof", "session":"admin", "actor":actor,
            "operation":operation,
            "proof":{"table_uuid":"00000000-0000-0000-0000-000000000701","schema_id":0},
            "now":TEST_NOW + 3,
        }))
        .unwrap();
        let done = account.apply(&proof).unwrap();
        assert_eq!(
            done.reply["rows"]["rows"][0][1],
            json!("ENDED_UNPUBLISHED"),
            "{}",
            done.reply
        );
        assert!(!account.pending.contains_key(&operation.0));
        assert!(
            account
                .catalog()
                .unwrap()
                .pending_operations()
                .next()
                .is_none()
        );
        assert!(
            account
                .bind(
                    "admin",
                    "SELECT id FROM d.s.missing_executor",
                    U128(1),
                    None
                )
                .is_err()
        );
        assert!(
            account
                .gc_inventory(TEST_NOW + 3)
                .unwrap()
                .get("busy")
                .is_none()
        );
        assert_eq!(
            account
                .ledger
                .operation(OperationId(operation.0))
                .unwrap()
                .principal,
            LEGACY_UNKNOWN_PRINCIPAL
        );
    }

    #[test]
    fn legacy_column_without_executor_info_uses_sentinel_and_original_catalog_authority() {
        let mut account = test_account();
        let create_op = U128((TEST_NOW as u128) << 80 | (7u128 << 76) | (2u128 << 62) | 711);
        let created = account
            .apply(&Entry::Execute {
                ddl_v2: true,
                session: "admin".into(),
                sql: "CREATE TABLE d.s.legacy_col (id BIGINT)".into(),
                operation: create_op,
                seed: U128(711),
                now: TEST_NOW,
                client_operation: false,
            })
            .unwrap()
            .reply;
        let table =
            U128(u128::from_str_radix(created["pending"]["table"].as_str().unwrap(), 16).unwrap());
        account
            .apply(&Entry::PublishTable {
                session: "admin".into(),
                operation: create_op,
                now: TEST_NOW + 1,
                schema_id: Some(0),
            })
            .unwrap();
        let table_uuid = uuid_string(create_op.0);
        account
            .apply(&Entry::RegisterTableData {
                table,
                table_uuid: table_uuid.clone(),
            })
            .unwrap();

        let operation = U128((TEST_NOW as u128) << 80 | (7u128 << 76) | (2u128 << 62) | 712);
        let altered = account
            .apply(&Entry::Execute {
                ddl_v2: true,
                session: "admin".into(),
                sql: "ALTER TABLE d.s.legacy_col ADD COLUMN flag BIGINT".into(),
                operation,
                seed: U128(712),
                now: TEST_NOW,
                client_operation: false,
            })
            .unwrap()
            .reply;
        assert_eq!(altered["kind"], "alter_columns");
        account.create_sessions.remove(&OperationId(operation.0));

        let migrated = reconcile(&mut account, operation, TEST_NOW + 2);
        assert_eq!(migrated.reply["kind"], "column_step");
        assert_eq!(migrated.reply["plan"]["table_uuid"], json!(table_uuid));
        assert_eq!(
            account
                .ledger
                .operation(OperationId(operation.0))
                .unwrap()
                .principal,
            LEGACY_UNKNOWN_PRINCIPAL
        );
        let actor = admin_actor(&account);
        let proof: Entry = serde_json::from_value(json!({
            "type":"column_proof", "actor":actor, "session":"admin",
            "operation":operation,
            "proof":{
                "table_uuid":table_uuid, "base_schema_id":0,
                "schema_id":1, "added_field_id":7
            },
            "now":TEST_NOW + 3,
        }))
        .unwrap();
        let done = account.apply(&proof).unwrap();
        assert_eq!(
            done.reply["rows"]["rows"][0][1],
            json!("COMMITTED"),
            "{}",
            done.reply
        );
        let description = execute_sql(
            &mut account,
            "DESCRIBE TABLE d.s.legacy_col",
            TEST_NOW + 4,
            950,
        );
        assert!(
            description["rows"]["rows"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row[0] == "FLAG"),
            "{description}"
        );
        assert!(
            account
                .gc_inventory(TEST_NOW + 4)
                .unwrap()
                .get("busy")
                .is_none()
        );
    }
}
