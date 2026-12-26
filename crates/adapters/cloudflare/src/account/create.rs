//! Ordinary empty CREATE TABLE. The reservation and send claim share a journal entry.
use super::*;
use shirokuma_core::operation::{
    ChildSpec, ChildState, ChildTarget, CommittedVersion, PublishedColumn, PublishedVersion,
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
        ddl_v2: bool,
    ) -> Result<Applied> {
        let statement = parse_ddl_version(sql, ddl_v2)?.statement;
        let (cmd, context_parts) = match &statement {
            Statement::Command(cmd @ Command::CreateTable { name, .. }) => (cmd, name.0.len()),
            Statement::Command(cmd @ Command::CreateTableLike { name, source, .. }) => {
                (cmd, name.0.len().min(source.0.len()))
            }
            _ => {
                return Err(Error::new(
                    ErrorCode::FeatureNotSupported,
                    "Expected an empty CREATE TABLE.",
                ));
            }
        };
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
            ddl_v2,
            session: session.into(),
            sql: sql.into(),
            operation,
            seed,
            now,
            client_operation: false,
        });
        let reply = match prepared {
            Err(e) => {
                self.create_sessions.remove(&id);
                let reply = error_json(&e);
                ledger.fail_before_send(id, epoch, Some(reply.to_string()), at)?;
                reply
            }
            Ok(mut applied) if applied.reply["kind"] == "done" => {
                self.create_sessions.remove(&id);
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
                    self.create_sessions.remove(&id);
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

    /// Migrate an old-format CREATE TABLE reservation (which never entered the
    /// operation ledger) into a recoverable CreateTable operation. Old journals
    /// predate the send boundary, so the synthetic child is recorded as
    /// maybe-sent and only physical evidence may settle or publish it. When the
    /// original executor session is absent, the reconciling administrator is
    /// never substituted as the creator/principal; the operation can only be
    /// ended unpublished or kept protected.
    pub(super) fn reconcile_legacy_create(
        &mut self,
        session: &str,
        actor: U128,
        id: OperationId,
        now: i64,
    ) -> Result<Applied> {
        let pending = self
            .pending
            .get(&id.0)
            .cloned()
            .ok_or_else(|| internal("missing CREATE reservation"))?;
        let at = Timestamp(now.saturating_mul(1000));
        let warehouse = self.usable_warehouse(session)?;
        let changed = if self.ledger.operation(id).is_none() {
            let principal = match self.create_sessions.get(&id) {
                Some((creator, _)) => principal_key(creator.user),
                None => super::recovery::LEGACY_UNKNOWN_PRINCIPAL.to_string(),
            };
            let request = OperationRequest {
                id,
                principal,
                kind: OperationKind::CreateTable,
                request_hash: request_hash(format!("legacy-create\0{:032x}", id.0).as_bytes()),
                statement: Some("CREATE TABLE".into()),
                target_table: None,
                expected_version: 0,
            };
            let mut ledger = self.ledger.clone();
            let Begun::New { epoch } = ledger.begin_legacy_migration(request, at)? else {
                unreachable!()
            };
            let body = pending_json(&pending);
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
            self.ledger = ledger;
            true
        } else {
            false
        };
        Ok(Applied {
            changed,
            reply: json!({
                "kind":"reconcile_create", "actor":actor, "pending":pending_json(&pending),
                "warehouse":warehouse,
            }),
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
        if !self.pending.contains_key(&id.0) {
            return Err(Error::new(
                ErrorCode::ObjectNotFound,
                "the pending table does not exist",
            ));
        }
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
        if !self.pending.contains_key(&id.0) {
            return self.operation_rows(session, id);
        }
        let applied = if let Some((creator, original_identity)) = self.create_sessions.get(&id) {
            let same_creator = self
                .catalog()?
                .user_detail(creator.user)
                .is_some_and(|detail| !detail.disabled && &detail.external_id == original_identity);
            self.record_create_proof(id, proof, same_creator, now)?
        } else if self
            .ledger
            .operation(id)
            .is_some_and(|op| op.principal == super::recovery::LEGACY_UNKNOWN_PRINCIPAL)
        {
            self.record_unidentified_legacy_create_proof(id, proof, now)?
        } else {
            return self.operation_rows(session, id);
        };
        let mut rows = self.operation_rows(session, id)?;
        rows.changed = applied.changed;
        Ok(rows)
    }

    /// Legacy CREATE TABLE with no recorded original executor. Physical proof
    /// can never publish the table without proving the original principal, so
    /// a confirmed physical creation ends unpublished; an absent proof protects.
    fn record_unidentified_legacy_create_proof(
        &mut self,
        id: OperationId,
        proof: Option<&CreateProof>,
        now: i64,
    ) -> Result<Applied> {
        let at = Timestamp(now.saturating_mul(1000));
        let pending = self
            .pending
            .get(&id.0)
            .cloned()
            .ok_or_else(|| internal("missing CREATE reservation"))?;
        let current = self
            .ledger
            .operation(id)
            .cloned()
            .ok_or_else(|| internal("missing CREATE operation"))?;
        let mut ledger = self.ledger.clone();
        let Some(proof) = proof else {
            let already = current.state == OperationState::Unknown
                && current
                    .child(0)
                    .is_some_and(|c| c.state == ChildState::Unknown);
            if !already {
                ledger.settle(id, at)?;
                self.ledger = ledger;
            }
            return Ok(Applied {
                changed: !already,
                reply: error_json(&Error::new(
                    ErrorCode::OperationOutcomeUnknown,
                    "The original CREATE TABLE executor is unavailable and physical creation has not been confirmed.",
                )),
            });
        };
        if !current.state.is_decided() {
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
        }
        let mut catalog = self.catalog()?.clone();
        if let Err(e) = catalog.abandon(pending.operation)
            && e.code != ErrorCode::ObjectNotFound
        {
            return Err(e);
        }
        if !ledger.operation(id).is_some_and(|op| op.state.is_decided()) {
            ledger.abandon_publish(id, at)?;
        }
        let reply = error_json(&Error::new(
            ErrorCode::InsufficientPrivileges,
            "The original CREATE TABLE executor is unavailable; the table remained unpublished.",
        ));
        ledger.set_result(id, reply.to_string())?;
        self.catalog = Some(catalog);
        self.pending.remove(&id.0);
        self.create_sessions.remove(&id);
        self.ledger = ledger;
        Ok(Applied {
            changed: true,
            reply,
        })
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
        let current = self
            .ledger
            .operation(id)
            .cloned()
            .ok_or_else(|| internal("missing CREATE operation"))?;
        let mut ledger = self.ledger.clone();
        let Some(proof) = proof else {
            let already = current.state == OperationState::Unknown
                && current
                    .child(0)
                    .is_some_and(|c| c.state == ChildState::Unknown);
            if !already {
                ledger.settle(id, at)?;
                self.ledger = ledger;
            }
            return Ok(Applied {
                changed: !already,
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
                    control.catalog.register_table_data(
                        pending.table,
                        &uuid_string(proof.table_uuid.0),
                        None,
                    )?;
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
