use super::*;
use shirokuma_core::operation::{ChildSpec, ChildTarget, CommittedVersion, OperationState};
use shirokuma_sql::operations::parse_operation_id;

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
        if self.column_plans.keys().any(|id| {
            self.pending_columns
                .get(&id.0)
                .is_some_and(|p| p.physical == physical)
        }) || self.data_intents.values().any(|i| i.table == physical)
        {
            return Err(Error::new(
                ErrorCode::OperationOutcomeUnknown,
                "A pending commit on this table requires reconciliation.",
            ));
        }
        Ok(())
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
        if self
            .inserts
            .get(&id)
            .and_then(AdmittedInsert::batch)
            .is_some()
            && !self.data_intents.contains_key(&id)
            && let Some(op) = self.ledger.operation(id)
            && !op.state.is_decided()
        {
            let time = Timestamp(now.saturating_mul(1000));
            self.ledger.fail_before_send(
                id,
                op.epoch,
                Some("COPY abandoned before send.".into()),
                time,
            )?;
            self.ledger.release_lease(id, time)?;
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
        if self.column_plans.contains_key(&id) {
            let mut result = self.pending_column_reply(session, id)?;
            result.reply["actor"] = json!(actor);
            return Ok(result);
        }
        if let Some(ctas) = self.ctas.get(&id) {
            // A reservation alone is not evidence that the creator sent anything.
            if self
                .ledger
                .operation(id)
                .and_then(|op| op.child(0))
                .is_none()
            {
                return self.operation_rows(session, id);
            }
            return Ok(Applied {
                changed: false,
                reply: json!({"kind":"reconcile_ctas", "actor":actor,
                    "warehouse":self.usable_warehouse(session)?, "reservation":ctas.reply()}),
            });
        }
        if self.create_sessions.contains_key(&id) {
            let pending = self
                .pending
                .get(&id.0)
                .ok_or_else(|| internal("missing CREATE reservation"))?;
            return Ok(Applied {
                changed: false,
                reply: json!({
                    "kind":"reconcile_create", "actor":actor, "pending":pending_json(pending),
                    "warehouse":self.usable_warehouse(session)?,
                }),
            });
        }
        if let Some(intent) = self.data_intents.get(&id) {
            Ok(Applied {
                changed: true,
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
        let intent = self
            .data_intents
            .get(&id)
            .ok_or_else(|| internal("missing pending data intent"))?;
        let mut ledger = self.ledger.clone();
        let mut record = None;
        let mut history = None;
        match serde_json::from_str(proof).map_err(|_| internal("invalid recovery proof"))? {
            CatalogProof::Invalidated { main } if main > 0 => {
                ledger.record_proven_failure(id, 0, now)?;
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
        if state != OperationState::Unknown {
            ledger.release_lease(id, now)?;
            if state == OperationState::Committed {
                if let Some((table, rows)) = history {
                    self.catalog
                        .as_mut()
                        .ok_or_else(|| internal("Missing catalog"))?
                        .record_loads(table, rows, ms);
                }
                self.usage.add_storage(intent.bytes);
                if let Some((query, snapshot)) = record {
                    self.statement_snapshots.insert(query, snapshot);
                }
            }
            self.data_intents.remove(&id);
        }
        self.ledger = ledger;
        self.refresh_quarantine();
        Ok(state)
    }
}
