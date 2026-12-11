//! Ordinary empty CREATE TABLE. The reservation and send claim share a journal entry.
use super::*;
use shirokuma_contracts::command::CreateMode;
use shirokuma_core::operation::{
    ChildSpec, ChildTarget, CommittedVersion, PublishedColumn, PublishedVersion,
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateProof {
    table_uuid: U128,
    schema_id: i32,
}

impl Account {
    pub(super) fn prepare_create(
        &mut self,
        session: &str,
        operation: U128,
        sql: &str,
        seed: U128,
        now: i64,
    ) -> Result<Applied> {
        let statement = parse(sql)?.statement;
        let (cmd, mode, context_parts) = match &statement {
            Statement::Command(cmd @ Command::CreateTable { mode, name, .. }) => {
                (cmd, mode, name.0.len())
            }
            Statement::Command(cmd @ Command::CreateTableLike { mode, name, source }) => {
                (cmd, mode, name.0.len().min(source.0.len()))
            }
            _ => {
                return Err(Error::new(
                    ErrorCode::FeatureNotSupported,
                    "Expected an empty CREATE TABLE.",
                ));
            }
        };
        if *mode == CreateMode::OrReplace {
            return Err(Error::new(
                ErrorCode::FeatureNotSupported,
                "CREATE OR REPLACE TABLE does not support operation IDs.",
            ));
        }
        let original = self.session(session)?.clone();
        let at = Timestamp(now.saturating_mul(1000));
        let id = OperationId(operation.0);
        let context = (
            if context_parts < 3 {
                original.database
            } else {
                None
            },
            if context_parts == 1 {
                original.schema
            } else {
                None
            },
        );
        let request = OperationRequest {
            id,
            principal: principal_key(original.user),
            kind: OperationKind::CreateTable,
            request_hash: request_hash(
                format!(
                    "{sql}\0{:?}\0{:?}\0{context:?}",
                    original.primary_role, original.secondary_roles
                )
                .as_bytes(),
            ),
            statement: Some(statement_label(cmd)),
            target_table: None,
            expected_version: 0,
        };
        let mut ledger = self.ledger.clone();
        let epoch = match ledger.begin(request, at)? {
            Begun::Existing(op) => {
                let reply = if op.state.is_decided() {
                    serde_json::from_str(
                        op.result
                            .as_deref()
                            .ok_or_else(|| internal("missing CREATE result"))?,
                    )
                    .map_err(|_| internal("invalid CREATE result"))?
                } else {
                    let child = op
                        .children
                        .first()
                        .ok_or_else(|| internal("missing CREATE child"))?;
                    let pending = self
                        .pending
                        .get(&operation.0)
                        .ok_or_else(|| internal("missing CREATE reservation"))?;
                    if self.usable_warehouse(session)? != child.catalog {
                        return Err(Error::new(
                            ErrorCode::InvalidState,
                            "Select the original warehouse to reconcile the creation.",
                        ));
                    }
                    json!({"kind":"durable_create","send":false,"pending":pending_json(pending),"warehouse":child.catalog})
                };
                return Ok(Applied {
                    changed: false,
                    reply,
                });
            }
            Begun::New { epoch } => epoch,
        };
        let prepared = self.apply_inner(&Entry::Execute {
            session: session.into(),
            sql: sql.into(),
            operation,
            seed,
            now,
            client_operation: false,
        });
        let reply = match prepared {
            Err(e) => {
                let reply = error_json(&e);
                ledger.fail_before_send(id, epoch, Some(reply.to_string()), at)?;
                reply
            }
            Ok(mut applied) if applied.reply["kind"] == "done" => {
                applied.reply["operation"] = json!(format_operation_id(id));
                ledger.finish_without_changes(id, epoch, Some(applied.reply.to_string()), at)?;
                applied.reply
            }
            Ok(_) => match self.usable_warehouse(session) {
                Err(e) => {
                    self.apply_inner(&Entry::AbandonTable {
                        session: session.into(),
                        operation,
                        now,
                    })?;
                    let reply = error_json(&e);
                    ledger.fail_before_send(id, epoch, Some(reply.to_string()), at)?;
                    reply
                }
                Ok(warehouse) => {
                    let pending = &self.pending[&operation.0];
                    let body = pending_json(pending);
                    let child = ledger.add_child(
                        id,
                        epoch,
                        ChildSpec {
                            target: ChildTarget::NewTable {
                                object: pending.table,
                                namespace: pending.namespace.clone(),
                                physical_name: pending.physical.clone(),
                            },
                            catalog: warehouse.clone(),
                            body: body.to_string(),
                            idempotency_key: None,
                        },
                        None,
                        Some(PublishedVersion {
                            schema_id: 0,
                            columns: pending
                                .columns
                                .iter()
                                .enumerate()
                                .map(|(i, column)| PublishedColumn {
                                    field_id: i as i32 + 1,
                                    name: column.name.clone(),
                                    logical_type: column.logical_type.clone(),
                                })
                                .collect(),
                        }),
                        at,
                    )?;
                    ledger.claim_send(id, epoch, child, None, at)?;
                    let identity = self
                        .catalog()?
                        .user_detail(original.user)
                        .ok_or_else(|| internal("missing CREATE principal"))?
                        .external_id
                        .clone();
                    self.create_sessions.insert(id, (original, identity));
                    json!({"kind":"durable_create","send":true,"pending":body,"warehouse":warehouse})
                }
            },
        };
        ledger.purge(at);
        self.ledger = ledger;
        Ok(Applied {
            changed: true,
            reply,
        })
    }

    pub(super) fn finish_create(
        &mut self,
        session: &str,
        operation: U128,
        proof: Option<&CreateProof>,
        now: i64,
    ) -> Result<Applied> {
        let id = OperationId(operation.0);
        let (original, _) = self
            .create_sessions
            .get(&id)
            .ok_or_else(|| internal("missing CREATE session"))?;
        let live_creator = self
            .sessions
            .get(session)
            .is_some_and(|s| s.user == original.user);
        self.record_create_proof(id, proof, live_creator, now)
    }

    pub(super) fn apply_admin_create_proof(
        &mut self,
        session: &str,
        actor: U128,
        operation: U128,
        proof: Option<&CreateProof>,
        now: i64,
    ) -> Result<Applied> {
        if self.admin_actor(session)? != actor {
            return Err(Error::new(
                ErrorCode::InsufficientPrivileges,
                "Administrator changed.",
            ));
        }
        let id = OperationId(operation.0);
        let Some((creator, original_identity)) = self.create_sessions.get(&id) else {
            return self.operation_rows(session, id);
        };
        let same_creator = self
            .catalog()?
            .user_detail(creator.user)
            .is_some_and(|detail| &detail.external_id == original_identity);
        let applied = self.record_create_proof(id, proof, same_creator, now)?;
        let mut rows = self.operation_rows(session, id)?;
        rows.changed = applied.changed;
        Ok(rows)
    }

    // The caller authenticates the observer. Publication always uses the creator recorded at admission.
    fn record_create_proof(
        &mut self,
        id: OperationId,
        proof: Option<&CreateProof>,
        creator_valid: bool,
        now: i64,
    ) -> Result<Applied> {
        let at = Timestamp(now.saturating_mul(1000));
        let (mut original, _) = self
            .create_sessions
            .get(&id)
            .cloned()
            .ok_or_else(|| internal("missing CREATE session"))?;
        let mut ledger = self.ledger.clone();
        let Some(proof) = proof else {
            ledger.settle(id, at)?;
            self.ledger = ledger;
            return Ok(Applied {
                changed: true,
                reply: error_json(&Error::new(
                    ErrorCode::OperationOutcomeUnknown,
                    "Physical creation has not been confirmed.",
                )),
            });
        };
        ledger.record_committed(
            id,
            0,
            CommittedVersion {
                table_uuid: uuid_string(proof.table_uuid.0),
                schema_id: proof.schema_id,
                snapshot_id: None,
            },
            at,
        )?;
        ledger.settle(id, at)?;
        let pending = &self.pending[&id.0];
        let mut ids = SeededIds {
            seed: id.0,
            next: 1 << 64,
        };
        let mut control = Control {
            catalog: self
                .catalog
                .as_mut()
                .ok_or_else(|| internal("missing catalog"))?,
            session: &mut original,
            ids: &mut ids,
            now: time_in(self.format, now),
        };
        let result = if creator_valid {
            pending
                .check_like_source(control.catalog, control.session.name_context())
                .and_then(|()| control.publish_table(pending, Some(proof.schema_id)))
        } else {
            Err(Error::new(
                ErrorCode::ObjectNotFound,
                "Session does not exist.",
            ))
        };
        let reply = match result {
            Ok(rows) => {
                if control.catalog.is_live(pending.table) {
                    ledger.publish(id, at)?;
                } else {
                    ledger.abandon_publish(id, at)?;
                }
                json!({"kind":"done","operation":format_operation_id(id),"rows":rows})
            }
            Err(e) => {
                control.abandon_table(pending)?;
                ledger.abandon_publish(id, at)?;
                error_json(&e)
            }
        };
        ledger.set_result(id, reply.to_string())?;
        self.pending.remove(&id.0);
        self.create_sessions.remove(&id);
        self.ledger = ledger;
        Ok(Applied {
            changed: true,
            reply,
        })
    }
}
