use super::*;
use shirokuma_core::operation::{
    ChildSpec, ChildState, ChildTarget, CommittedVersion, OperationState,
};

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnPlan {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    checked_snapshot: Option<String>,
    table_uuid: String,
    base_schema_id: i32,
    schema_id: i32,
    added_field_id: Option<u32>,
    /// Internal marker for a reservation migrated from a journal that predated
    /// the operation ledger and column plans.
    #[serde(default, skip_serializing_if = "is_false")]
    legacy_orphan: bool,
    /// Legacy reservation awaiting discovery of the physical table UUID from
    /// the read-only prepare step (no physical commit has been sent yet).
    #[serde(default, skip_serializing_if = "is_false")]
    legacy_needs_uuid: bool,
}

impl ColumnPlan {
    pub(super) fn legacy_awaiting_uuid(&self) -> bool {
        self.legacy_orphan && self.legacy_needs_uuid
    }
}

use shirokuma_core::operation::{PublishedColumn, PublishedVersion};
pub(super) fn version(c: &Catalog, table: ObjectId, schema_id: i32) -> Result<PublishedVersion> {
    let columns = c
        .object(table)
        .and_then(|o| o.detail.columns())
        .ok_or_else(unknown)?;
    Ok(PublishedVersion {
        schema_id,
        columns: columns
            .iter()
            .map(|col| PublishedColumn {
                field_id: col.field_id as i32,
                name: col.name.as_str().into(),
                logical_type: col.logical_type.clone(),
            })
            .collect(),
    })
}

fn unknown() -> Error {
    Error::new(
        ErrorCode::OperationOutcomeUnknown,
        "The column change requires reconciliation.",
    )
}
impl Account {
    pub(super) fn check_column_target(&self, session: &str, cmd: &Command) -> Result<()> {
        let Command::AlterColumns { table: name, .. } = cmd else {
            return Err(internal("Expected column change"));
        };
        let s = self.session(session)?;
        let c = self.catalog()?;
        let p = c.principal(s);
        let table = c.resolve(
            &p,
            ObjectKind::Table,
            s.name_context(),
            &shirokuma_sql::names::object_name(name)?,
        )?;
        c.check_privilege(&p, table, shirokuma_core::privilege::Privilege::Ownership)?;
        // An admission alone may have been interrupted before the caller learned
        // the generated operation ID. Only claimed sends quarantine the table.
        // claim_columns checks both the version and the lock again after prepare.
        self.check_physical_write(&shirokuma_sql::control::physical_table(table))
    }

    pub(super) fn pending_column_reply(&self, session: &str, id: OperationId) -> Result<Applied> {
        let pending = self
            .pending_columns
            .get(&id.0)
            .ok_or_else(|| internal("Missing column intent"))?;
        Ok(Applied {
            changed: false,
            reply: json!({"kind":"column_step","warehouse":self.usable_warehouse(session)?,
            "pending":pending_columns_json(pending),"plan":self.column_plans.get(&id)}),
        })
    }

    /// Migrate a legacy column reservation into an inspect-only reconciliation
    /// step. The ledger principal is the recorded original user, or an explicit
    /// non-user sentinel when executor information is absent; the reconciling
    /// administrator is never substituted as the operation principal.
    pub(super) fn reconcile_legacy_column(
        &mut self,
        session: &str,
        actor: U128,
        id: OperationId,
        now: i64,
    ) -> Result<Applied> {
        let at = Timestamp(now.saturating_mul(1000));
        let pending = self
            .pending_columns
            .get(&id.0)
            .cloned()
            .ok_or_else(|| internal("Missing column intent"))?;
        let table_uuid = {
            let catalog = self.catalog()?;
            catalog
                .table_data_pin(pending.table)
                .map(|pin| pin.table_uuid)
                .or_else(|| {
                    self.ledger
                        .operations()
                        .flat_map(|op| op.children.iter())
                        .find_map(|child| match &child.target {
                            ChildTarget::NewTable { object, .. } if *object == pending.table => {
                                child.committed.as_ref().map(|v| v.table_uuid.clone())
                            }
                            _ => None,
                        })
                })
                .or_else(|| {
                    self.data_intents
                        .values()
                        .find(|intent| intent.table == pending.physical)
                        .map(|intent| intent.table_uuid.clone())
                })
                .or_else(|| {
                    self.statement_snapshots
                        .values()
                        .find(|snapshot| snapshot.table == pending.physical)
                        .map(|snapshot| snapshot.table_uuid.clone())
                })
                .filter(|uuid| !uuid.is_empty())
        };
        let mut ledger = self.ledger.clone();
        let epoch = match ledger.operation(id).cloned() {
            Some(op) => {
                if op.state.is_decided() {
                    return self.operation_rows(session, id);
                }
                if op.kind != OperationKind::SchemaChange {
                    return Err(internal(
                        "legacy column reservation conflicts with another operation",
                    ));
                }
                if !op.children.is_empty() {
                    return Ok(Applied {
                        changed: false,
                        reply: error_json(&Error::new(
                            ErrorCode::OperationOutcomeUnknown,
                            "The legacy column reservation requires reconciliation.",
                        )),
                    });
                }
                op.epoch
            }
            None => {
                let principal = self
                    .create_sessions
                    .get(&id)
                    .map(|(creator, _)| principal_key(creator.user))
                    .unwrap_or_else(|| super::recovery::LEGACY_UNKNOWN_PRINCIPAL.to_string());
                let request = OperationRequest {
                    id,
                    principal,
                    kind: OperationKind::SchemaChange,
                    request_hash: request_hash(format!("legacy-column\0{:032x}", id.0).as_bytes()),
                    statement: Some("ALTER TABLE".into()),
                    target_table: None,
                    expected_version: 0,
                };
                let Begun::New { epoch } = ledger.begin_legacy_migration(request, at)? else {
                    unreachable!()
                };
                epoch
            }
        };
        let base = pending.expected_schema.unwrap_or(0);
        let mut catalog = self.catalog()?.clone();
        catalog.lock_column_send(id)?;
        if let Some(table_uuid) = table_uuid {
            ledger.pin_schema_change(id, &table_uuid, base)?;
            if pending.expected_schema.is_none() {
                catalog.record_published_schema(pending.table, base)?;
            }
            ledger.register_published(&table_uuid, version(&catalog, pending.table, base)?);
            let plan = ColumnPlan {
                checked_snapshot: None,
                table_uuid: table_uuid.clone(),
                base_schema_id: base,
                schema_id: base.wrapping_add(1),
                added_field_id: None,
                legacy_orphan: true,
                legacy_needs_uuid: false,
            };
            ledger.add_child(
                id,
                epoch,
                ChildSpec {
                    target: ChildTarget::Table {
                        table_uuid: table_uuid.clone(),
                    },
                    catalog: "iceberg".into(),
                    body: json!({"pending":pending_columns_json(&pending),"plan":plan}).to_string(),
                    idempotency_key: None,
                },
                None,
                None,
                at,
            )?;
            ledger.claim_send(id, epoch, 0, None, at)?;
            self.catalog = Some(catalog);
            self.column_plans.insert(id, plan.clone());
            self.ledger = ledger;
            self.create_sessions.remove(&id);
            let reply = json!({
                "kind":"column_step", "actor":actor,
                "warehouse":self.usable_warehouse(session)?,
                "pending":pending_columns_json(&pending), "plan":plan,
            });
            return Ok(Applied {
                changed: true,
                reply,
            });
        }
        // The physical table UUID is missing. Keep the legacy reservation
        // protected and let the read-only prepare step discover the UUID via
        // `column_step` with a null plan; `claim_columns` records it without
        // sending a commit and stops before JS can enter commit mode.
        let plan = ColumnPlan {
            checked_snapshot: None,
            table_uuid: String::new(),
            base_schema_id: base,
            schema_id: base.wrapping_add(1),
            added_field_id: None,
            legacy_orphan: true,
            legacy_needs_uuid: true,
        };
        self.catalog = Some(catalog);
        self.column_plans.insert(id, plan);
        self.ledger = ledger;
        self.create_sessions.remove(&id);
        Ok(Applied {
            changed: true,
            reply: json!({
                "kind":"column_step", "actor":actor,
                "warehouse":self.usable_warehouse(session)?,
                "pending":pending_columns_json(&pending), "plan": Json::Null,
            }),
        })
    }

    pub(super) fn claim_columns(
        &mut self,
        id: OperationId,
        plan: Option<&ColumnPlan>,
        failure: Option<&Json>,
        now: Timestamp,
    ) -> Result<Applied> {
        let pending = self
            .pending_columns
            .get(&id.0)
            .cloned()
            .ok_or_else(unknown)?;
        let placeholder = self
            .column_plans
            .get(&id)
            .filter(|stored| stored.legacy_awaiting_uuid())
            .cloned();
        if self.column_plans.contains_key(&id) && placeholder.is_none() {
            return Err(unknown());
        }
        let mut ledger = self.ledger.clone();
        let epoch = ledger.operation(id).ok_or_else(unknown)?.epoch;
        let mut catalog = self.catalog()?.clone();
        if placeholder.is_some() {
            let mut reply = json!({"kind":"column_claim"});
            let check = || -> Result<()> {
                catalog.validate_column_send(id)?;
                let p = plan.ok_or_else(|| {
                    Error::new(ErrorCode::InvalidState, "Column preparation failed")
                })?;
                if p.table_uuid.is_empty() {
                    return Err(internal("Missing physical table identity"));
                }
                if pending
                    .expected_schema
                    .is_some_and(|base| base != p.base_schema_id)
                {
                    return Err(Error::new(
                        ErrorCode::CatalogVersionChanged,
                        "Column base changed",
                    ));
                }
                Ok(())
            };
            if let Err(e) = check() {
                reply = failure
                    .map(|err| json!({"error":err}))
                    .unwrap_or_else(|| error_json(&e));
                ledger.fail_before_send(id, epoch, Some(reply.to_string()), now)?;
                catalog.abandon_column_change(id, None)?;
                self.pending_columns.remove(&id.0);
                self.column_plans.remove(&id);
                self.catalog = Some(catalog);
                self.ledger = ledger;
                self.create_sessions.remove(&id);
                return Ok(Applied {
                    changed: true,
                    reply,
                });
            }
            let p = plan.expect("checked plan");
            ledger.pin_schema_change(id, &p.table_uuid, p.base_schema_id)?;
            if pending.expected_schema.is_none() {
                catalog.record_published_schema(pending.table, p.base_schema_id)?;
            }
            ledger.register_published(
                &p.table_uuid,
                version(&catalog, pending.table, p.base_schema_id)?,
            );
            let stored = ColumnPlan {
                checked_snapshot: None,
                table_uuid: p.table_uuid.clone(),
                base_schema_id: p.base_schema_id,
                schema_id: if p.schema_id == p.base_schema_id {
                    p.base_schema_id.wrapping_add(1)
                } else {
                    p.schema_id
                },
                added_field_id: p.added_field_id,
                legacy_orphan: true,
                legacy_needs_uuid: false,
            };
            ledger.add_child(
                id,
                epoch,
                ChildSpec {
                    target: ChildTarget::Table {
                        table_uuid: p.table_uuid.clone(),
                    },
                    catalog: "iceberg".into(),
                    body: json!({"pending":pending_columns_json(&pending),"plan":stored})
                        .to_string(),
                    idempotency_key: None,
                },
                None,
                None,
                now,
            )?;
            ledger.claim_send(id, epoch, 0, None, now)?;
            catalog.lock_column_send(id)?;
            self.column_plans.insert(id, stored);
            self.catalog = Some(catalog);
            self.ledger = ledger;
            self.create_sessions.remove(&id);
            // Stop the client before it enters the commit branch. The caller
            // reconciles the same operation ID again; the next pass is
            // inspect-only and never sends a new metadata commit.
            return Ok(Applied {
                changed: true,
                reply: error_json(&Error::new(
                    ErrorCode::OperationOutcomeUnknown,
                    "The physical table identity was recorded; reconcile the operation again to inspect column evidence.",
                )),
            });
        }
        let mut reply = json!({"kind":"column_claim"});
        let check = || -> Result<()> {
            catalog.validate_column_send(id)?;
            self.check_physical_write(&pending.physical)?;
            let p = plan
                .ok_or_else(|| Error::new(ErrorCode::InvalidState, "Column preparation failed"))?;
            if pending
                .expected_schema
                .is_some_and(|base| base != p.base_schema_id)
            {
                return Err(Error::new(
                    ErrorCode::CatalogVersionChanged,
                    "Column base changed",
                ));
            }
            Ok(())
        };
        if let Err(e) = check() {
            reply = failure
                .map(|err| json!({"error":err}))
                .unwrap_or_else(|| error_json(&e));
            ledger.fail_before_send(id, epoch, Some(reply.to_string()), now)?;
            catalog.abandon_column_change(id, None)?;
            self.pending_columns.remove(&id.0);
            self.column_plans.remove(&id);
        } else if let Some(p) = plan {
            ledger.pin_schema_change(id, &p.table_uuid, p.base_schema_id)?;
            if pending.expected_schema.is_none() {
                catalog.record_published_schema(pending.table, p.base_schema_id)?;
            }
            // Old column changes predate the ledger. Synchronize from the verified catalog baseline.
            ledger.register_published(
                &p.table_uuid,
                version(&catalog, pending.table, p.base_schema_id)?,
            );
            if p.schema_id == p.base_schema_id {
                ledger.ready_without_children(id, epoch, now)?;
            } else {
                let mut preview = catalog.clone();
                preview.publish_column_change(id, p.schema_id, p.added_field_id, now)?;
                ledger.add_child(
                    id,
                    epoch,
                    ChildSpec {
                        target: ChildTarget::Table {
                            table_uuid: p.table_uuid.clone(),
                        },
                        catalog: "iceberg".into(),
                        body: json!({"pending":pending_columns_json(&pending),"plan":p})
                            .to_string(),
                        idempotency_key: None,
                    },
                    None,
                    Some(version(&preview, pending.table, p.schema_id)?),
                    now,
                )?;
                ledger.claim_send(id, epoch, 0, None, now)?;
            }
            catalog.lock_column_send(id)?;
            let mut stored = p.clone();
            stored.legacy_orphan = false;
            stored.legacy_needs_uuid = false;
            self.column_plans.insert(id, stored);
        }
        self.catalog = Some(catalog);
        self.ledger = ledger;
        self.create_sessions.remove(&id);
        Ok(Applied {
            changed: true,
            reply,
        })
    }

    pub(super) fn reject_columns(&mut self, id: OperationId, now: Timestamp) -> Result<Applied> {
        let mut ledger = self.ledger.clone();
        let epoch = ledger.operation(id).ok_or_else(unknown)?.epoch;
        if !self.column_plans.contains_key(&id) || !ledger.record_rejected(id, epoch, 0, now)? {
            return Err(unknown());
        }
        let reply = error_json(&Error::new(
            ErrorCode::CatalogVersionChanged,
            "Column commit was rejected",
        ));
        ledger.set_result(id, reply.to_string())?;
        ledger.settle(id, now)?;
        self.catalog
            .as_mut()
            .ok_or_else(unknown)?
            .abandon_column_change(id, None)?;
        self.pending_columns.remove(&id.0);
        self.column_plans.remove(&id);
        self.create_sessions.remove(&id);
        self.ledger = ledger;
        Ok(Applied {
            changed: true,
            reply,
        })
    }

    pub(super) fn admin_column_proof(
        &mut self,
        session: &str,
        actor: U128,
        id: OperationId,
        proof: Option<&ColumnPlan>,
        now: Timestamp,
    ) -> Result<Applied> {
        if self.admin_actor(session)? != actor {
            return Err(Error::new(
                ErrorCode::InsufficientPrivileges,
                "Administrator changed.",
            ));
        }
        if !self.column_plans.contains_key(&id) {
            return self.operation_rows(session, id);
        }
        // Publication validates the original principal stored by the catalog.
        let result = self.column_proof(session, id, proof, now)?;
        let mut reply = self.operation_rows(session, id)?;
        reply.changed = result.changed;
        Ok(reply)
    }

    pub(super) fn column_proof(
        &mut self,
        session: &str,
        id: OperationId,
        proof: Option<&ColumnPlan>,
        now: Timestamp,
    ) -> Result<Applied> {
        let stored = self.column_plans.get(&id).cloned().ok_or_else(unknown)?;
        let legacy = stored.legacy_orphan;
        let mut ledger = self.ledger.clone();
        let mut catalog = self.catalog()?.clone();
        let state = ledger.operation(id).ok_or_else(unknown)?.state;
        let valid_legacy = |p: &ColumnPlan| {
            p.table_uuid == stored.table_uuid && p.base_schema_id == stored.base_schema_id
        };
        let mut plan = stored.clone();
        if legacy && let Some(p) = proof.filter(|p| valid_legacy(p)) {
            plan = p.clone();
        }
        // Even a previously proven commit must still match the current physical schema.
        if state == OperationState::PhysicallyChangedUnpublished
            && stored.schema_id != stored.base_schema_id
            && if legacy {
                !proof.is_some_and(valid_legacy)
            } else {
                proof != Some(&stored)
            }
        {
            return Err(unknown());
        }
        if matches!(state, OperationState::Running | OperationState::Unknown) {
            let accepted = if legacy {
                proof.filter(|p| valid_legacy(p))
            } else {
                proof.filter(|p| *p == &stored)
            };
            let Some(accepted) = accepted else {
                let already = state == OperationState::Unknown
                    && ledger
                        .operation(id)
                        .and_then(|op| op.child(0))
                        .is_some_and(|c| c.state == ChildState::Unknown);
                if !already {
                    ledger.mark_unknown(id, 0, now)?;
                    ledger.settle(id, now)?;
                    self.ledger = ledger;
                }
                return Ok(Applied {
                    changed: !already,
                    reply: error_json(&unknown()),
                });
            };
            plan = accepted.clone();
            ledger.record_committed(
                id,
                0,
                CommittedVersion {
                    table_uuid: plan.table_uuid.clone(),
                    schema_id: plan.schema_id,
                    snapshot_id: None,
                },
                now,
            )?;
            ledger.settle(id, now)?;
        }
        let pending_table = self.pending_columns.get(&id.0).map(|p| p.table);
        let mut changed = true;
        let reply = match self.session(session).and_then(|_| {
            catalog.publish_column_change(id, plan.schema_id, plan.added_field_id, now)
        }) {
            Ok(()) => {
                let reply = json!({"kind":"done","rows":ResultSet::status("Statement executed successfully."),"operation":format_operation_id(id)});
                ledger.set_result(id, reply.to_string())?;
                ledger.publish(id, now)?;
                if legacy && let Some(table) = pending_table {
                    ledger.register_published(
                        &plan.table_uuid,
                        version(&catalog, table, plan.schema_id)?,
                    );
                }
                self.pending_columns.remove(&id.0);
                self.column_plans.remove(&id);
                self.create_sessions.remove(&id);
                reply
            }
            Err(e) => {
                if state != OperationState::PhysicallyChangedUnpublished {
                    ledger.abandon_publish(id, now)?;
                } else {
                    changed = false;
                }
                error_json(&e)
            }
        };
        self.ledger = ledger;
        self.catalog = Some(catalog);
        Ok(Applied { changed, reply })
    }
}
