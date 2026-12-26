//! Admission of an unpublished CTAS. The engine plan stays opaque across JS
//! so Iceberg snapshot IDs never pass through a floating point JSON number.
use super::*;
use shirokuma_contracts::command::{ColumnDef, CreateMode};
use shirokuma_sql::parser::parse_ctas;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CtasInput {
    request: String,
    plan: String,
    columns: Vec<CtasColumn>,
    previous: Option<Box<InsertPin>>,
    target_version: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct CtasColumn {
    name: String,
    logical_type: String,
    nullable: bool,
}

pub(super) struct CtasIntent {
    pub(super) query_id: Option<U128>,
    input: CtasInput,
    select: String,
    creator: Session,
    creator_identity: ExternalId,
    pin: Option<InsertPin>,
    profile: Option<String>,
    pub(super) data: Option<DataIntent>,
    pending: PendingTable,
    warehouse: String,
}

impl CtasIntent {
    pub(super) fn protects(&self, physical: &str) -> bool {
        self.input
            .previous
            .as_ref()
            .is_some_and(|p| p.table == physical)
    }

    pub(super) fn reply(&self) -> Json {
        let table = pending_json(&self.pending);
        let sequences = serde_json::from_str::<Json>(&self.input.request)
            .ok()
            .and_then(|mut v| v["security"].get_mut("sequences").map(Json::take));
        json!({"kind":"ctas_reserved","sequences":sequences, "plan":self.input.plan, "previous":self.input.previous, "pending":table, "warehouse":self.warehouse,"pin":self.pin,"intent":self.data})
    }
}

impl Account {
    /// CTAS is object creation: the primary role must authorize the source SELECT.
    pub(super) fn bind_ctas_select(&self, session: &Session, select: &str) -> Result<Json> {
        let statement = parse(select)?.statement;
        let mut primary = session.clone();
        primary.secondary_roles = shirokuma_core::session::SecondaryRoles::None;
        let Bound::Request(mut request) =
            shirokuma_sql::bind::bind(self.catalog()?, &primary, &statement, None)?
        else {
            return Err(internal("Expected a CTAS read request"));
        };
        if primary != *session {
            // Policies evaluate in the actual invoker context after checking read privileges.
            let Bound::Request(invoker) =
                shirokuma_sql::bind::bind(self.catalog()?, session, &statement, None)?
            else {
                return Err(internal("Expected a CTAS invoker binding"));
            };
            request = invoker;
        }
        if !request.streams.is_empty() {
            return Err(Error::new(
                ErrorCode::FeatureNotSupported,
                "Streams cannot be read by CTAS.",
            ));
        }
        if request
            .views
            .iter()
            .any(|v| v.metadata.is_some() || v.bindings.iter().any(|b| b.namespace == "__audit__"))
        {
            return Err(Error::new(
                ErrorCode::FeatureNotSupported,
                "System views cannot be used in CTAS.",
            ));
        }
        // 既存の CTAS 台帳で照合する SELECT の形を維持する。
        request.profile_owners.clear();
        request.result_cache = None;
        Ok(json!(request))
    }

    pub(super) fn admit_ctas(
        &mut self,
        session: &str,
        write: WriteIdentity,
        sql: &str,
        seed: U128,
        now: i64,
        input: Option<&CtasInput>,
    ) -> Result<Applied> {
        let WriteIdentity {
            operation,
            query_id,
        } = write;
        let (mode, name, select) = parse_ctas(sql)?;

        let mut original = self.session(session)?.clone();
        let id = OperationId(operation.0);
        let at = Timestamp(now.saturating_mul(1000));
        let mut ledger = self.ledger.clone();
        let req = OperationRequest {
            id,
            principal: principal_key(original.user),
            kind: OperationKind::CreateTable,
            request_hash: request_hash(format!("CTAS\0{sql}\0{original:?}").as_bytes()),
            statement: Some(
                match mode {
                    CreateMode::Create => "CREATE TABLE AS SELECT",
                    CreateMode::OrReplace => "CREATE OR REPLACE TABLE AS SELECT",
                    CreateMode::IfNotExists => "CREATE TABLE IF NOT EXISTS AS SELECT",
                }
                .into(),
            ),
            target_table: None,
            expected_version: 0,
        };
        let epoch = match ledger.begin(req, at)? {
            Begun::Existing(op) => {
                let reply = if op.state.is_decided() {
                    serde_json::from_str(
                        op.result
                            .as_deref()
                            .ok_or_else(|| internal("Missing CTAS result"))?,
                    )
                    .map_err(|_| internal("Invalid CTAS result"))?
                } else {
                    self.ctas
                        .get(&id)
                        .ok_or_else(|| internal("Missing CTAS reservation"))?
                        .reply()
                };
                return Ok(Applied {
                    changed: false,
                    reply,
                });
            }
            Begun::New { epoch } => epoch,
        };
        let admitted = (|| {
            self.usage.check_write().map_err(limit_error)?;
            let warehouse = self.usable_warehouse(session)?;
            let request = self.bind_ctas_select(&original, &select)?.to_string();
            let target = if mode != CreateMode::Create {
                let mut catalog = self.catalog()?.clone();
                catalog.purge_expired(at)?;
                catalog
                    .table_create_target(
                        &catalog.principal(&original),
                        original.name_context(),
                        &shirokuma_sql::names::object_name(&name)?,
                        shirokuma_sql::names::create_mode(mode),
                    )?
                    .map(|(db, old, version)| {
                        (
                            shirokuma_sql::control::physical_namespace(
                                catalog.table_database(old).unwrap_or(db),
                            ),
                            shirokuma_sql::control::physical_table(old),
                            version.to_string(),
                        )
                    })
            } else {
                None
            };
            if let Some((_, table, _)) = &target {
                if mode == CreateMode::IfNotExists {
                    let rows = ResultSet::status(format!(
                        "{} already exists, statement succeeded.",
                        name.last()
                    ));
                    let reply = json!({"kind":"done","rows":rows,"operation":uuid_string(id.0)});
                    ledger.finish_without_changes(id, epoch, Some(reply.to_string()), at)?;
                    return Ok(Applied {
                        changed: true,
                        reply,
                    });
                }
                self.check_physical_write(table)?;
            }
            let Some(input) = input else {
                return Ok(Applied {
                    changed: false,
                    reply: json!({"kind":"inspect_ctas","target":target.as_ref().map(|(namespace,table,version)| json!({ "namespace":namespace,"table":table,"version":version })), "warehouse":warehouse,"request":request}),
                });
            };
            let observed = input
                .previous
                .as_ref()
                .zip(input.target_version.as_ref())
                .map(|(pin, version)| (pin.namespace.clone(), pin.table.clone(), version.clone()));
            // A concurrent reservation can advance the account-wide grant counter.
            // Both bindings have passed authorization. Compare roles, object versions,
            // policies and all other inputs exactly, even when the counter changed.
            let binding_matches = input.request == request
                || (mode == CreateMode::IfNotExists
                    && planning_binding(&input.request)? == planning_binding(&request)?);
            if target != observed || !binding_matches {
                return Err(Error::new(
                    ErrorCode::CatalogVersionChanged,
                    "The CTAS query binding changed during planning.",
                ));
            }
            if input.columns.is_empty() {
                return Err(Error::new(
                    ErrorCode::InvalidParameterValue,
                    "CTAS needs an output column.",
                ));
            }
            let columns = input
                .columns
                .iter()
                .map(|c| ColumnDef {
                    name: c.name.clone(),
                    data_type: c.logical_type.clone(),
                    nullable: c.nullable,
                    default: None,
                    comment: None,
                    masking: None,
                })
                .collect();
            let time = self.time(now);
            let mut ids = SeededIds {
                seed: seed.0,
                next: 1,
            };
            let mut control = Control {
                catalog: self
                    .catalog
                    .as_mut()
                    .ok_or_else(|| internal("Missing catalog"))?,
                session: &mut original,
                ids: &mut ids,
                now: time,
            };
            let Outcome::CreateTable(pending) = control.execute(
                &Command::CreateTable {
                    keys: Vec::new(),
                    mode,
                    name,
                    columns,
                    comment: None,
                },
                id,
            )?
            else {
                return Err(internal("Expected an unpublished CTAS table"));
            };
            let intent = CtasIntent {
                query_id,
                input: input.clone(),
                select,
                creator_identity: self
                    .catalog()?
                    .user_detail(original.user)
                    .ok_or_else(|| internal("Missing CTAS principal"))?
                    .external_id
                    .clone(),
                creator: original,
                pin: None,
                profile: None,
                data: None,
                pending,
                warehouse,
            };
            let reply = intent.reply();
            self.gc_owned.insert(
                intent.pending.table,
                (
                    intent.pending.namespace.clone(),
                    format!("shirokuma.op.{:032x}.0", id.0),
                ),
            );
            self.ctas.insert(id, intent);
            Ok(Applied {
                changed: true,
                reply,
            })
        })();
        let applied = match admitted {
            Ok(a) if !a.changed => return Ok(a),
            Ok(a) => a,
            Err(e) => {
                let reply = error_json(&e);
                ledger.fail_before_send(id, epoch, Some(reply.to_string()), at)?;
                Applied {
                    changed: true,
                    reply,
                }
            }
        };
        ledger.purge(at);
        self.ledger = ledger;
        Ok(applied)
    }

    /// Administrator reconciliation for a CTAS reservation. A reservation or a
    /// committed create without a data send claim has no possible catalog write.
    pub(super) fn reconcile_ctas(
        &mut self,
        session: &str,
        actor: U128,
        id: OperationId,
        now: i64,
    ) -> Result<Applied> {
        let at = Timestamp(now.saturating_mul(1000));
        let op = self
            .ledger
            .operation(id)
            .cloned()
            .ok_or_else(|| internal("Missing CTAS operation"))?;
        if op.state.is_decided() {
            return self.operation_rows(session, id);
        }
        let child0 = op.child(0).map(|c| c.state);
        let (has_data, has_pin, pending_operation, pending_table) = {
            let ctas = self
                .ctas
                .get(&id)
                .ok_or_else(|| internal("Missing CTAS reservation"))?;
            (
                ctas.data.is_some(),
                ctas.pin.is_some(),
                ctas.pending.operation,
                ctas.pending.table,
            )
        };
        if child0.is_none() {
            if has_data || has_pin {
                return Ok(Applied {
                    changed: false,
                    reply: error_json(&Error::new(
                        ErrorCode::OperationOutcomeUnknown,
                        "The CTAS reservation is incomplete and requires reconciliation.",
                    )),
                });
            }
            let failure = error_json(&Error::new(
                ErrorCode::CatalogVersionChanged,
                "The CTAS reservation was abandoned before send.",
            ));
            let mut ledger = self.ledger.clone();
            ledger.fail_before_send(id, op.epoch, Some(failure.to_string()), at)?;
            let mut catalog = self.catalog()?.clone();
            catalog.abandon(pending_operation)?;
            self.ledger = ledger;
            self.catalog = Some(catalog);
            self.ctas.remove(&id);
            self.gc_owned.remove(&pending_table);
            self.refresh_quarantine();
            let mut r = self.operation_rows(session, id)?;
            r.changed = true;
            return Ok(r);
        }
        if child0 == Some(ChildState::Committed) && has_pin && !has_data && op.child(1).is_none() {
            // The create proof is committed, but the data child was never journaled
            // or claimed. Abandon the unpublished table and release the lease.
            let failure = Error::new(
                ErrorCode::CatalogVersionChanged,
                "The CTAS was abandoned before data send.",
            );
            let mut ledger = self.ledger.clone();
            ledger.settle(id, at)?;
            self.finish_ctas(id, ledger, now, None, Some(failure))?;
            let mut r = self.operation_rows(session, id)?;
            r.changed = true;
            return Ok(r);
        }
        let reservation = self
            .ctas
            .get(&id)
            .ok_or_else(|| internal("Missing CTAS reservation"))?
            .reply();
        Ok(Applied {
            changed: false,
            reply: json!({"kind":"reconcile_ctas", "actor":actor,
                "warehouse":self.usable_warehouse(session)?, "reservation":reservation}),
        })
    }
}

use shirokuma_core::operation::{
    ChildSpec, ChildState, ChildTarget, CommittedVersion, PublishedColumn, PublishedVersion,
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "stage", rename_all = "snake_case")]
pub enum CtasStep {
    ClaimCreate,
    Created {
        pin: InsertPin,
    },
    Prepared {
        body: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile: Option<String>,
    },
    Unknown {
        child: u32,
    },
    Finish {
        proof: String,
        mapping_access: bool,
        previous: Option<Box<InsertPin>>,
    },
    Abandon {
        created_uuid: Option<String>,
        message: String,
        code: Option<String>,
    },
}

impl Account {
    pub(super) fn apply_ctas_step(
        &mut self,
        session: &str,
        operation: U128,
        step: &CtasStep,
        now: i64,
        actor: Option<U128>,
    ) -> Result<Applied> {
        let id = OperationId(operation.0);
        if let Some(actor) = actor {
            if self.admin_actor(session)? != actor {
                return Err(Error::new(
                    ErrorCode::InsufficientPrivileges,
                    "Administrator changed.",
                ));
            }
            if self
                .ledger
                .operation(id)
                .and_then(|op| op.child(0))
                .is_none()
            {
                return Err(internal("Missing CTAS create claim"));
            }
        } else if self.ctas.get(&id).map(|c| c.creator.user) != Some(self.session(session)?.user) {
            return Err(Error::new(
                ErrorCode::InsufficientPrivileges,
                "CTAS belongs to a different user.",
            ));
        }
        let applied = self.step_ctas(operation, step, now)?;
        if actor.is_some()
            && (applied.reply.get("error").is_some() || applied.reply["kind"] == "done")
        {
            let mut rows = self.operation_rows(session, id)?;
            rows.changed = applied.changed;
            return Ok(rows);
        }
        Ok(applied)
    }

    fn step_ctas(&mut self, operation: U128, step: &CtasStep, now: i64) -> Result<Applied> {
        let id = OperationId(operation.0);
        let at = Timestamp(now.saturating_mul(1000));
        let original = self
            .ctas
            .get(&id)
            .ok_or_else(|| internal("Missing CTAS reservation"))?;
        let op = self
            .ledger
            .operation(id)
            .ok_or_else(|| internal("Missing CTAS operation"))?;
        let epoch = op.epoch;
        let mut ledger = self.ledger.clone();
        let reply = match step {
            CtasStep::ClaimCreate => {
                if op.child(0).is_some() {
                    return Ok(Applied {
                        changed: false,
                        reply: json!({"kind":"ctas_claim","send":false}),
                    });
                }
                let pending = &original.pending;
                let publish = PublishedVersion {
                    schema_id: 0,
                    columns: pending
                        .columns
                        .iter()
                        .enumerate()
                        .map(|(i, c)| PublishedColumn {
                            field_id: i as i32 + 1,
                            name: c.name.clone(),
                            logical_type: c.logical_type.clone(),
                        })
                        .collect(),
                };
                ledger.add_child(
                    id,
                    epoch,
                    ChildSpec {
                        target: ChildTarget::NewTable {
                            object: pending.table,
                            namespace: pending.namespace.clone(),
                            physical_name: pending.physical.clone(),
                        },
                        body: original.reply()["pending"].to_string(),
                        catalog: original.warehouse.clone(),
                        idempotency_key: None,
                    },
                    None,
                    Some(publish),
                    at,
                )?;
                ledger.claim_send(id, epoch, 0, None, at)?;
                json!({"kind":"ctas_claim","send":true})
            }
            CtasStep::Created { pin } => {
                if original.pin.is_some()
                    || pin.namespace != original.pending.namespace
                    || pin.table != original.pending.physical
                    || pin.schema_id != 0
                    || pin.snapshot_id.is_some()
                    || pin.prefixes.is_empty()
                {
                    return Err(internal("Invalid CTAS create proof or lease"));
                }
                ledger.record_committed(
                    id,
                    0,
                    CommittedVersion {
                        table_uuid: pin.table_uuid.clone(),
                        schema_id: 0,
                        snapshot_id: None,
                    },
                    at,
                )?;
                ledger.continue_ctas_after_create(id)?;
                ledger.register_lease(
                    id,
                    epoch,
                    pin.prefixes.clone(),
                    at.plus_seconds(3600),
                    at,
                )?;
                let intent = self.ctas.get_mut(&id).unwrap();
                intent.pin = Some(pin.clone());
                intent.reply()
            }
            CtasStep::Prepared { body, profile } => {
                let pin = original
                    .pin
                    .as_ref()
                    .ok_or_else(|| internal("Missing CTAS lease"))?;
                if original.data.is_some() {
                    return Err(internal("Duplicate CTAS data intent"));
                }
                let parsed: Json =
                    serde_json::from_str(body).map_err(|_| internal("Invalid CTAS body"))?;
                let snapshot = &parsed["updates"][0]["snapshot"];
                self.check_prepared_snapshot(original.query_id, pin, snapshot)?;
                let summary = &snapshot["summary"];
                if summary[format!("shirokuma.op.{:032x}.1", id.0)] != "ctas" {
                    return Err(internal("Missing CTAS evidence"));
                }
                let bytes = summary["added-files-size"]
                    .as_str()
                    .and_then(|v| v.parse::<u64>().ok())
                    .ok_or_else(|| internal("Missing CTAS size"))?;
                ledger.add_child(
                    id,
                    epoch,
                    ChildSpec {
                        target: ChildTarget::Table {
                            table_uuid: pin.table_uuid.clone(),
                        },
                        catalog: original.warehouse.clone(),
                        body: body.clone(),
                        idempotency_key: None,
                    },
                    None,
                    None,
                    at,
                )?;
                ledger.claim_send(id, epoch, 1, None, at)?;
                let data = DataIntent {
                    operation,
                    namespace: pin.namespace.clone(),
                    table: pin.table.clone(),
                    table_uuid: pin.table_uuid.clone(),
                    warehouse: original.warehouse.clone(),
                    prefixes: pin.prefixes.clone(),
                    body: body.clone(),
                    statement: "CTAS".into(),
                    bytes,
                };
                let intent = self.ctas.get_mut(&id).unwrap();
                intent.profile = profile.clone();
                intent.data = Some(data);
                intent.reply()
            }
            CtasStep::Unknown { child } => {
                let already = op.state == OperationState::Unknown
                    && op
                        .child(*child)
                        .is_some_and(|c| c.state == ChildState::Unknown);
                if !already {
                    ledger.mark_unknown(id, *child, at)?;
                    ledger.settle(id, at)?;
                }
                self.ledger = ledger;
                self.refresh_quarantine();
                return Ok(Applied {
                    changed: !already,
                    reply: error_json(&Error::new(
                        ErrorCode::OperationOutcomeUnknown,
                        "CTAS requires reconciliation.",
                    )),
                });
            }
            CtasStep::Finish {
                proof,
                mapping_access,
                previous,
            } => {
                let data = original
                    .data
                    .as_ref()
                    .ok_or_else(|| internal("Missing CTAS data intent"))?;
                let body: Json = serde_json::from_str(&data.body)
                    .map_err(|_| internal("Invalid saved CTAS body"))?;
                let snapshot = &body["updates"][0]["snapshot"];
                let proof: Json =
                    serde_json::from_str(proof).map_err(|_| internal("Invalid CTAS proof"))?;
                return match proof["kind"].as_str() {
                    Some("committed")
                        if proof["version"]["table_uuid"] == data.table_uuid
                            && proof["version"]["snapshot_id"] == snapshot["snapshot-id"]
                            && proof["version"]["schema_id"] == 0 =>
                    {
                        let snapshot_id = snapshot["snapshot-id"]
                            .as_i64()
                            .ok_or_else(|| internal("Invalid CTAS snapshot"))?;
                        ledger.record_committed(
                            id,
                            1,
                            CommittedVersion {
                                table_uuid: data.table_uuid.clone(),
                                schema_id: 0,
                                snapshot_id: Some(snapshot_id),
                            },
                            at,
                        )?;
                        ledger.settle(id, at)?;
                        self.finish_ctas(
                            id,
                            ledger,
                            now,
                            self.snapshot_record(original.query_id, data, snapshot)?,
                            (previous != &original.input.previous || !mapping_access).then(|| {
                                Error::new(
                                    ErrorCode::CatalogVersionChanged,
                                    "CTAS destination or policy mapping changed.",
                                )
                            }),
                        )
                    }
                    Some("invalidated") if proof["main"].as_i64().is_some_and(|n| n > 0) => {
                        ledger.record_proven_failure(id, 1, at)?;
                        self.finish_ctas(
                            id,
                            ledger,
                            now,
                            None,
                            Some(Error::new(
                                ErrorCode::CommitConflict,
                                "CTAS data commit was invalidated.",
                            )),
                        )
                    }
                    Some("unknown") => {
                        self.step_ctas(operation, &CtasStep::Unknown { child: 1 }, now)
                    }
                    _ => Err(internal("CTAS proof does not match the reserved snapshot")),
                };
            }
            CtasStep::Abandon {
                message,
                code,
                created_uuid,
            } => {
                if original.data.is_some() {
                    return Err(internal("CTAS data may already have been sent"));
                }
                if original.pin.is_none() {
                    // Cancellation during inspection: the create marker already proved child 0.
                    let uuid = created_uuid
                        .as_ref()
                        .ok_or_else(|| internal("Missing CTAS create proof"))?;
                    ledger.record_committed(
                        id,
                        0,
                        CommittedVersion {
                            table_uuid: uuid.clone(),
                            schema_id: 0,
                            snapshot_id: None,
                        },
                        at,
                    )?;
                }
                ledger.settle(id, at)?;
                return self.finish_ctas(
                    id,
                    ledger,
                    now,
                    None,
                    Some(Error::new(
                        ErrorCode::ALL
                            .iter()
                            .copied()
                            .find(|c| Some(c.as_str()) == code.as_deref())
                            .unwrap_or(ErrorCode::InvalidState),
                        message,
                    )),
                );
            }
        };
        self.ledger = ledger;
        self.refresh_quarantine();
        Ok(Applied {
            changed: true,
            reply,
        })
    }

    fn finish_ctas(
        &mut self,
        id: OperationId,
        mut ledger: Ledger,
        now: i64,
        record: Option<(U128, StatementSnapshot)>,
        failure: Option<Error>,
    ) -> Result<Applied> {
        let at = Timestamp(now.saturating_mul(1000));
        let original = &self.ctas[&id];
        let mut creator = original.creator.clone();
        let profile = original.profile.clone();
        let bytes = original.data.as_ref().map_or(0, |d| d.bytes);
        // Resolve the source again with current permissions before exposing the materialized rows.
        let access = failure.map_or_else(
            || {
                if !self
                    .catalog()?
                    .user_detail(creator.user)
                    .is_some_and(|detail| {
                        !detail.disabled && detail.external_id == original.creator_identity
                    })
                {
                    return Err(Error::new(
                        ErrorCode::InsufficientPrivileges,
                        "CTAS creator identity changed.",
                    ));
                }
                let current = self.bind_ctas_select(&creator, &original.select)?;
                let previous: Json = serde_json::from_str(&original.input.request)
                    .map_err(|_| internal("Invalid admitted CTAS request"))?;
                if access_binding(current) != access_binding(previous) {
                    return Err(Error::new(
                        ErrorCode::CatalogVersionChanged,
                        "CTAS source authorization changed.",
                    ));
                }
                Ok(())
            },
            Err,
        );
        let time = self.time(now);
        let mut ids = SeededIds {
            seed: id.0,
            next: 1 << 64,
        };
        let mut control = Control {
            catalog: self
                .catalog
                .as_mut()
                .ok_or_else(|| internal("Missing catalog"))?,
            session: &mut creator,
            ids: &mut ids,
            now: time,
        };
        let mut published = None;
        let reply = match access.and_then(|()| control.publish_table(&original.pending, Some(0))) {
            Ok(rows) => {
                // A concurrent creator can win after the data commit. Keep the SQL success
                // separate from the disposition of our unpublished physical table.
                if control.catalog.is_live(original.pending.table) {
                    ledger.publish(id, at)?;
                    if let Some((_, snapshot)) = &record {
                        control.catalog.observe_table_commit(
                            Some(original.pending.table),
                            &snapshot.table_uuid,
                            Some(snapshot.snapshot_id),
                            snapshot.parent_snapshot_id,
                            Some(snapshot.timestamp_ms),
                        )?;
                    }
                    published = record;
                } else {
                    ledger.abandon_publish(id, at)?;
                }
                let mut reply = json!({"kind":"done","rows":rows,"operation":uuid_string(id.0)});
                // The access profile is returned only to the completing execution.
                // Stored results omit it so an idempotent replay cannot fabricate access.
                if let Some(profile) = profile {
                    reply["profile"] = json!(profile);
                }
                reply
            }
            Err(e) => {
                control.abandon_table(&original.pending)?;
                if !ledger.operation(id).unwrap().state.is_decided() {
                    ledger.abandon_publish(id, at)?;
                }
                error_json(&e)
            }
        };
        let mut stored = reply.clone();
        if let Some(object) = stored.as_object_mut() {
            object.remove("profile");
        }
        ledger.set_result(id, stored.to_string())?;
        ledger.release_lease(id, at)?;
        if ledger
            .operation(id)
            .and_then(|op| op.child(1))
            .is_some_and(|child| child.committed.is_some())
        {
            self.usage.add_storage(bytes);
        }
        if let Some((query, snapshot)) = published {
            self.statement_snapshots.insert(query, snapshot);
        }
        self.ctas.remove(&id);
        self.ledger = ledger;
        self.refresh_quarantine();
        Ok(Applied {
            changed: true,
            reply,
        })
    }
}

fn planning_binding(request: &str) -> Result<Json> {
    let mut value: Json =
        serde_json::from_str(request).map_err(|_| internal("Invalid CTAS binding"))?;
    if let Some(auth) = value["result_authorization"].as_object_mut() {
        auth.remove("grants_version");
    }
    if let Some(object) = value.as_object_mut() {
        object.remove("result_cache");
    }
    Ok(value)
}

pub(super) fn access_binding(mut request: Json) -> Json {
    // The bound SQL and policy definitions identify the authorized read. Schema IDs and
    // logical type metadata may advance on an additive source-schema change; execution
    // still reads the original frozen schema and uses its frozen type metadata.
    fn strip_schema(node: &mut Json) {
        match node {
            Json::Object(fields) => {
                fields.remove("schema_id");
                fields.remove("variant_columns");
                fields.remove("column_types");
                for v in fields.values_mut() {
                    strip_schema(v)
                }
            }
            Json::Array(items) => {
                for v in items {
                    strip_schema(v)
                }
            }
            _ => {}
        }
    }
    if let Some(auth) = request["result_authorization"].as_object_mut() {
        auth.remove("grants_version");
        auth.remove("object_versions");
    }
    if let Some(object) = request.as_object_mut() {
        object.remove("result_cache");
    }
    strip_schema(&mut request);
    request
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variant_access_binding_ignores_frozen_type_metadata_but_keeps_authorization() {
        let old = json!({
            "sql": "SELECT \"ID\" FROM \"D\".\"S\".\"SRC\"",
            "bindings": [{
                "name": "D.S.SRC",
                "namespace": "ns",
                "table": "src",
                "snapshot_id": null,
                "schema_id": 0,
                "policies": {
                    "row_access": null,
                    "masks": [{
                        "policy": "MASK",
                        "column": "ID",
                        "body": "ID > 0",
                        "args": [],
                        "visible": true
                    }],
                    "mapping": [{
                        "name": "D.S.MAP",
                        "namespace": "ns",
                        "table": "map",
                        "snapshot_id": null,
                        "schema_id": 0,
                        "policies": null
                    }]
                }
            }],
            "views": [{
                "name": "D.S.V",
                "sql": "SELECT \"ID\" FROM \"D\".\"S\".\"SRC\"",
                "secure": false,
                "visible": true,
                "bindings": [{
                    "name": "D.S.SRC",
                    "namespace": "ns",
                    "table": "src",
                    "snapshot_id": null,
                    "schema_id": 0,
                    "policies": null
                }],
                "views": [],
                "row_access": null,
                "row_access_mapping": []
            }],
            "security": {
                "user": "ALICE",
                "role": "WRITER",
                "roles": ["WRITER"]
            },
            "operation_id": null,
            "child_id": 0,
            "rows_per_resultset": 0,
            "result_authorization": {
                "user_id": "u",
                "primary_role_id": "r",
                "effective_role_ids": ["r"],
                "grants_version": 1,
                "object_versions": [["o", 1]],
                "time_dependent_policy": false
            }
        });
        let mut current = old.clone();
        current["bindings"][0]["schema_id"] = json!(1);
        current["bindings"][0]["column_types"] =
            json!([["ID", "BIGINT"], ["LATER", "BIGINT"], ["EXTRA", "VARIANT"]]);
        current["bindings"][0]["variant_columns"] = json!([["EXTRA", "VARIANT"]]);
        current["bindings"][0]["policies"]["mapping"][0]["schema_id"] = json!(1);
        current["bindings"][0]["policies"]["mapping"][0]["column_types"] =
            json!([["K", "BIGINT"], ["V", "VARIANT"]]);
        current["bindings"][0]["policies"]["mapping"][0]["variant_columns"] =
            json!([["V", "VARIANT"]]);
        current["views"][0]["schema_id"] = json!(1);
        current["views"][0]["column_types"] = json!([["ID", "VARCHAR"], ["EXTRA", "VARIANT"]]);
        current["views"][0]["bindings"][0]["schema_id"] = json!(1);
        current["views"][0]["bindings"][0]["column_types"] =
            json!([["ID", "BIGINT"], ["EXTRA", "VARIANT"]]);
        current["views"][0]["bindings"][0]["variant_columns"] = json!([["EXTRA", "VARIANT"]]);
        current["result_authorization"]["grants_version"] = json!(2);
        current["result_authorization"]["object_versions"] = json!([["o", 2]]);
        assert_eq!(access_binding(old.clone()), access_binding(current.clone()));

        // Type columns themselves are execution-only metadata and do not authorize a read.
        let mut types = old.clone();
        types["bindings"][0]["column_types"] = json!([["ID", "VARIANT"]]);
        types["bindings"][0]["variant_columns"] = json!([["ID", "VARIANT"]]);
        assert_eq!(access_binding(old.clone()), access_binding(types));

        let mut sql = current.clone();
        sql["sql"] = json!("SELECT \"ID\" + 1 FROM \"D\".\"S\".\"SRC\"");
        assert_ne!(access_binding(current.clone()), access_binding(sql));
        let mut policy = current.clone();
        policy["bindings"][0]["policies"]["masks"][0]["body"] = json!("FALSE");
        assert_ne!(access_binding(current.clone()), access_binding(policy));
        let mut role = current.clone();
        role["security"]["role"] = json!("OTHER");
        assert_ne!(access_binding(current.clone()), access_binding(role));
        let mut target = current.clone();
        target["bindings"][0]["table"] = json!("other");
        assert_ne!(access_binding(current.clone()), access_binding(target));
    }
}
