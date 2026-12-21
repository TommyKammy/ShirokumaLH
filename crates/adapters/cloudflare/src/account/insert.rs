use super::*;

/// Physical version and operation-specific file prefixes read from the catalog before admission.
/// The snapshot id crosses the JS boundary as decimal text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InsertPin {
    pub namespace: String,
    pub table: String,
    pub table_uuid: String,
    pub schema_id: i32,
    pub snapshot_id: Option<String>,
    pub prefixes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<Box<InsertInput>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InsertInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy: Option<shirokuma_contracts::command::CopyBatch>,
    pub request: String,
    pub plan: String,
}

// Keep persisted requests and opaque plans byte-compatible with pre-1A-05
// entries. Lengths can only widen without a schema ID change, so always
// enforce the original (possibly stricter) target limits at preparation.
fn take_limits(request: &mut Json) -> Option<Json> {
    request
        .get_mut("bindings")?
        .get_mut(0)?
        .as_object_mut()?
        .remove("string_limits")
}

impl AdmittedInsert {
    fn matches_binding(&self, current: &Json) -> bool {
        let mut current = current.clone();
        take_limits(&mut current);
        if self.pin.as_ref().is_some_and(|p| p.input.is_some()) {
            current["bindings"][0]["schema_id"] == self.request["bindings"][0]["schema_id"]
                && ctas::access_binding(current) == ctas::access_binding(self.request.clone())
        } else {
            current == self.request
        }
    }
}

pub(super) struct AdmittedInsert {
    pub(super) query_id: Option<U128>,
    upload_target: Option<U128>,
    pub primary_role: ObjectId,
    pub secondary_roles: shirokuma_core::session::SecondaryRoles,
    pub sql: String,
    pub request: Json,
    string_limits: Option<Json>,
    pub warehouse: String,
    pub pin: Option<InsertPin>,
}

fn conflict() -> Error {
    Error::new(
        ErrorCode::OperationIdConflict,
        "Operation ID belongs to another request.",
    )
}

impl Account {
    fn insert_result(&self, id: OperationId, changed: bool) -> Result<Applied> {
        let op = self.ledger.operation(id).ok_or_else(conflict)?;
        Ok(Applied {
            changed,
            reply: json!({"kind":"insert_result","state":op.state.name(),"statement":op.statement,"result":op.result}),
        })
    }

    pub(super) fn admit_insert(
        &mut self,
        session: &str,
        write: WriteIdentity,
        sql: &str,
        pin: Option<&InsertPin>,
        ms: i64,
        upload_target: Option<U128>,
    ) -> Result<Applied> {
        let WriteIdentity {
            operation,
            query_id,
        } = write;
        let id = OperationId(operation.0);
        let actor = self.session(session)?;
        let principal = principal_key(actor.user);
        if let Some(op) = self.ledger.operation(id) {
            let saved = self.inserts.get(&id).ok_or_else(conflict)?;
            if op.principal != principal
                || saved.upload_target != upload_target
                || saved.sql != sql
                || saved.primary_role != actor.primary_role
                || saved.secondary_roles != actor.secondary_roles
            {
                return Err(conflict());
            }
            if self.usable_warehouse(session)? != saved.warehouse {
                return Err(conflict());
            }
            saved.check_copy(self, session)?;
            if let Some(pin) = &saved.pin {
                // Re-authorize against the live catalog. Reconciliation itself must work
                // even if this operation is the reason the table is quarantined.
                let Bound::Request(bound) = shirokuma_sql::bind::bind(
                    self.catalog()?,
                    actor,
                    &parse(sql)?.statement,
                    Some(uuid_string(operation.0)),
                )?
                else {
                    return Err(conflict());
                };
                if bound.bindings.is_empty()
                    || (pin.input.is_none() && bound.bindings.len() != 1)
                    || bound.bindings[0].namespace != pin.namespace
                    || bound.bindings[0].table != pin.table
                {
                    return Err(conflict());
                }
            }
            return self.write_state(id, false);
        }
        let analysis = parse(sql)?;
        if upload_target.is_some() && !analysis.is_insert_values() {
            return Err(conflict());
        }
        let copy = if let Statement::Command(Command::CopyInto { spec }) = &analysis.statement {
            self.copy_plan(session, spec)?;
            Some(spec)
        } else {
            None
        };
        let frozen = copy.is_some()
            || analysis.is_merge()
            || analysis.is_overwrite()
            || analysis.is_insert_select()
            || analysis.is_simple_delete()
            || analysis.is_simple_update();
        let statement = if analysis.is_merge() {
            "MERGE"
        } else if analysis.is_overwrite() {
            "INSERT OVERWRITE"
        } else if copy.is_some() {
            "COPY INTO"
        } else if analysis.is_simple_update() {
            "UPDATE"
        } else if analysis.is_simple_delete() {
            "DELETE"
        } else if analysis.is_truncate() {
            "TRUNCATE"
        } else {
            "INSERT"
        };
        if !analysis.is_truncate() && !analysis.is_insert_values() && !frozen {
            return Err(Error::new(
                ErrorCode::FeatureNotSupported,
                "Expected INSERT, COPY INTO, MERGE, DELETE, UPDATE or TRUNCATE.",
            ));
        }
        let bound = self.bind(session, sql, operation, None)?;
        let mut req = bound["request"].clone();
        let string_limits = take_limits(&mut req);
        let warehouse = self.usable_warehouse(session)?;
        let serialized = req.to_string();
        let missing_status = if analysis.is_truncate() && bound["kind"] == "done" {
            if pin.is_some() {
                return Err(conflict());
            }
            Some(
                bound["rows"]["rows"][0][0]
                    .as_str()
                    .ok_or_else(conflict)?
                    .to_owned(),
            )
        } else {
            let binding = req["bindings"]
                .as_array()
                .filter(|b| b.len() == 1 || frozen)
                .and_then(|b| b.first())
                .ok_or_else(|| {
                    Error::new(
                        ErrorCode::FeatureNotSupported,
                        "Expected a single physical target.",
                    )
                })?;
            // Check both before the catalog read and after it, in the same state
            // transition that authorizes the INSERT and reserves its operation ID.
            if let Some(target) = upload_target
                && binding["table"] != shirokuma_sql::control::physical_table(ObjectId(target.0))
            {
                return Err(Error::new(
                    ErrorCode::CatalogVersionChanged,
                    "Upload target changed. Reload the table details.",
                ));
            }
            let Some(pin) = pin else {
                let mut reply = json!({"kind":"inspect_insert","warehouse":warehouse,"namespace":binding["namespace"],"table":binding["table"]});
                if copy.is_some() {
                    reply["copy"] = json!(true);
                }
                if frozen {
                    reply["request"] = Json::String(serialized);
                }
                return Ok(Applied {
                    changed: false,
                    reply,
                });
            };
            if pin.input.is_some() != frozen
                || pin
                    .input
                    .as_ref()
                    .is_some_and(|i| i.request != serialized || i.plan.is_empty())
                || binding["namespace"] != pin.namespace
                || binding["table"] != pin.table
                || binding["schema_id"]
                    .as_i64()
                    .is_some_and(|s| s != i64::from(pin.schema_id))
                || binding["snapshot_id"]
                    .as_i64()
                    .is_some_and(|s| Some(s.to_string()) != pin.snapshot_id)
                || pin.table_uuid.is_empty()
                || pin.prefixes.is_empty()
                || pin.prefixes.iter().any(String::is_empty)
                || pin
                    .snapshot_id
                    .as_ref()
                    .is_some_and(|s| s.parse::<i64>().is_err())
            {
                return Err(Error::new(
                    ErrorCode::CatalogVersionChanged,
                    "The physical INSERT target changed.",
                ));
            }
            None
        };
        let now = Timestamp(ms.saturating_mul(1000));
        let request = if missing_status.is_some() {
            sql.to_owned()
        } else {
            serialized
        };
        let mut ledger = self.ledger.clone();
        let Begun::New { epoch } = ledger.begin(
            OperationRequest {
                id,
                principal,
                request_hash: request_hash(request.as_bytes()),
                kind: OperationKind::Data,
                statement: Some(statement.into()),
                target_table: pin.map(|p| p.table_uuid.clone()),
                expected_version: pin.map_or(0, |p| i64::from(p.schema_id)),
            },
            now,
        )?
        else {
            unreachable!()
        };
        if missing_status.is_some() {
            ledger.finish_without_changes(id, epoch, missing_status, now)?;
        }
        let mut selected = pin.cloned();
        if let Some(spec) = copy {
            let pin = selected.as_mut().ok_or_else(conflict)?;
            self.select_copy(session, spec, pin, ms)?;
            if pin
                .input
                .as_ref()
                .and_then(|i| i.copy.as_ref())
                .is_some_and(|b| b.files.is_empty())
            {
                ledger.finish_without_changes(id, epoch, Some("[]".into()), now)?;
            }
        } else if selected
            .as_ref()
            .and_then(|p| p.input.as_ref())
            .is_some_and(|i| i.copy.is_some())
        {
            return Err(conflict());
        }
        self.inserts.insert(
            id,
            AdmittedInsert {
                query_id,
                upload_target,
                primary_role: actor.primary_role,
                secondary_roles: actor.secondary_roles.clone(),
                sql: sql.into(),
                warehouse,
                pin: selected,
                request: req,
                string_limits,
            },
        );
        self.ledger = ledger;
        self.write_state(id, true)
    }

    fn write_state(&self, id: OperationId, changed: bool) -> Result<Applied> {
        let op = self.ledger.operation(id).ok_or_else(conflict)?;
        let mut reply = json!({"kind":"insert_state","epoch":op.epoch,"state":op.state.name(),"statement":op.statement,
                "missing":op.target_table.is_none(),"children":op.children.len(),"result":op.result});
        // Recheck policy inputs only for a prepared child that has never been sent.
        if !op.children.is_empty()
            && !op.state.is_decided()
            && !self.data_intents.contains_key(&id)
            && let Some(saved) = self.inserts.get(&id)
            && let Some(input) = saved.pin.as_ref().and_then(|p| p.input.as_ref())
        {
            reply["mapping_check"] = json!({"warehouse":saved.warehouse,"plan":input.plan});
        }
        Ok(Applied { changed, reply })
    }

    pub(super) fn lease_insert(
        &mut self,
        session: &str,
        operation: U128,
        expected: u32,
        ms: i64,
    ) -> Result<Applied> {
        let id = OperationId(operation.0);
        let saved = self.inserts.get(&id).ok_or_else(conflict)?;
        let pin = saved.pin.as_ref().ok_or_else(conflict)?;
        let op = self.ledger.operation(id).ok_or_else(conflict)?;
        if op.principal != principal_key(self.session(session)?.user) {
            return Err(conflict());
        }
        if op.epoch != expected || !op.children.is_empty() {
            return Err(Error::new(
                ErrorCode::CommitConflict,
                "INSERT preparation was already claimed.",
            ));
        }
        saved.check_copy(self, session)?;
        let bound = self.bind(session, &saved.sql, operation, None)?;
        if !saved.matches_binding(&bound["request"])
            || self.usable_warehouse(session)? != saved.warehouse
        {
            return Err(conflict());
        }
        let now = Timestamp(ms.saturating_mul(1000));
        let mut ledger = self.ledger.clone();
        let epoch = ledger.take_over(id, now)?;
        ledger.register_lease(id, epoch, pin.prefixes.clone(), now.plus_seconds(3600), now)?;
        self.ledger = ledger;
        let mut prepare_pin = json!(pin);
        if let Some(limits) = &saved.string_limits {
            prepare_pin["string_limits"] = limits.clone();
        }
        Ok(Applied {
            changed: true,
            reply: json!({"kind":"prepare_insert","sequences":saved.request["security"]["sequences"],"epoch":epoch,"pin":prepare_pin,"request":saved.request.to_string(),"warehouse":saved.warehouse}),
        })
    }
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(tag = "stage", rename_all = "snake_case")]
pub enum InsertAction {
    Prepared {
        body: Option<String>,
        rows: String,
    },
    PreparedStatus {
        body: Option<String>,
        status: String,
    },
    Claim,
    Proof {
        proof: String,
    },
    Fail {
        reason: String,
    },
}

impl Account {
    pub(super) fn insert_step(
        &mut self,
        session: &str,
        operation: U128,
        epoch: u32,
        action: &InsertAction,
        ms: i64,
    ) -> Result<Applied> {
        use shirokuma_core::operation::{ChildSpec, ChildState, ChildTarget};
        let id = OperationId(operation.0);
        let now = Timestamp(ms.saturating_mul(1000));
        let op = self.ledger.operation(id).ok_or_else(conflict)?;
        let saved = self.inserts.get(&id).ok_or_else(conflict)?;
        let pin = saved.pin.as_ref().ok_or_else(conflict)?;
        if principal_key(self.session(session)?.user) != op.principal || epoch != op.epoch {
            return Err(conflict());
        }
        if op.state.is_decided() {
            return self.insert_result(id, false);
        }
        let check_binding = || -> Result<()> {
            saved.check_copy(self, session)?;
            if !saved.matches_binding(&self.bind(session, &saved.sql, operation, None)?["request"])
                || self.usable_warehouse(session)? != saved.warehouse
            {
                return Err(conflict());
            }
            Ok(())
        };
        match action {
            InsertAction::Prepared { body, rows: result }
            | InsertAction::PreparedStatus {
                body,
                status: result,
            } => {
                let copying = saved.batch().is_some();
                let merging = op.statement.as_deref() == Some("MERGE");
                if merging {
                    let counts: [u64; 3] = serde_json::from_str(result).map_err(|_| conflict())?;
                    if result.bytes().any(|b| b.is_ascii_whitespace())
                        || counts.iter().any(|&n| n > i64::MAX as u64)
                        || body.is_none() != (counts == [0; 3])
                    {
                        return Err(conflict());
                    }
                }
                let truncate = op.statement.as_deref() == Some("TRUNCATE");
                if truncate != matches!(action, InsertAction::PreparedStatus { .. })
                    || (truncate && result != shirokuma_core::operation::STATEMENT_SUCCEEDED)
                    || (!truncate && !copying && !merging && result.parse::<u64>().is_err())
                {
                    return Err(conflict());
                }
                check_binding()?;
                if op.lease.is_none() || !op.children.is_empty() {
                    return Err(conflict());
                }
                let Some(body) = body else {
                    if (!truncate && !copying && !merging && result != "0")
                        || (truncate && pin.snapshot_id.is_some())
                    {
                        return Err(internal("missing INSERT body for nonzero rows"));
                    }
                    let history = if copying {
                        Some((
                            copy::target_id(&pin.table)?,
                            saved.outcomes(result, ms, None)?,
                        ))
                    } else {
                        None
                    };
                    self.ledger
                        .finish_without_changes(id, epoch, Some(result.clone()), now)?;
                    self.ledger.release_lease(id, now)?;
                    if let Some((table, rows)) = history {
                        self.catalog
                            .as_mut()
                            .ok_or_else(conflict)?
                            .record_loads(table, rows, ms);
                    }
                    return self.insert_result(id, true);
                };
                let parsed: Json =
                    serde_json::from_str(body).map_err(|_| internal("invalid prepared INSERT"))?;
                let snapshot = &parsed["updates"][0]["snapshot"];
                self.check_prepared_snapshot(saved.query_id, pin, snapshot)?;
                let marker = match op.statement.as_deref() {
                    Some(statement @ ("DELETE" | "UPDATE")) => {
                        if result == "0"
                            || pin.snapshot_id.is_none()
                            || snapshot["parent-snapshot-id"]
                                .as_i64()
                                .map(|v| v.to_string())
                                != pin.snapshot_id
                            || snapshot["schema-id"].as_i64() != Some(i64::from(pin.schema_id))
                        {
                            return Err(internal(
                                "Rewrite does not match the admitted table version",
                            ));
                        }
                        if statement == "UPDATE" {
                            "update"
                        } else {
                            "delete"
                        }
                    }
                    Some("TRUNCATE") => "truncate",
                    Some("COPY INTO") if copying => {
                        saved.outcomes(result, ms, Some(snapshot))?;
                        "copy"
                    }
                    Some("MERGE") => "merge",
                    Some("INSERT OVERWRITE") => "insert-overwrite",
                    Some("INSERT") => "insert",
                    _ => return Err(conflict()),
                };
                if snapshot["summary"][format!("shirokuma.op.{:032x}.0", operation.0)] != marker
                    || snapshot["summary"]["added-files-size"]
                        .as_str()
                        .and_then(|v| v.parse::<u64>().ok())
                        .is_none()
                {
                    return Err(internal("invalid DML evidence"));
                }
                self.ledger.add_child(
                    id,
                    epoch,
                    ChildSpec {
                        target: ChildTarget::Table {
                            table_uuid: pin.table_uuid.clone(),
                        },
                        catalog: "default".into(),
                        body: body.clone(),
                        idempotency_key: None,
                    },
                    Some(result.clone()),
                    None,
                    now,
                )?;
                self.insert_result(id, true)
            }
            InsertAction::Claim => {
                if let Some(intent) = self.data_intents.get(&id) {
                    return Ok(Applied {
                        changed: false,
                        reply: json!({"kind":"insert_dispatch","send":false,"intent":intent,"warehouse":self.usable_warehouse(session)?}),
                    });
                }
                check_binding()?;
                let child = op
                    .children
                    .first()
                    .filter(|c| c.state == ChildState::Unsent)
                    .ok_or_else(conflict)?;
                let body = child.body.as_ref().ok_or_else(conflict)?;
                let parsed: Json =
                    serde_json::from_str(body).map_err(|_| internal("invalid saved INSERT"))?;
                let bytes = parsed["updates"][0]["snapshot"]["summary"]["added-files-size"]
                    .as_str()
                    .and_then(|s| s.parse().ok())
                    .ok_or_else(conflict)?;
                let intent = DataIntent {
                    operation,
                    namespace: pin.namespace.clone(),
                    table: pin.table.clone(),
                    table_uuid: pin.table_uuid.clone(),
                    warehouse: saved.warehouse.clone(),
                    body: body.clone(),
                    prefixes: pin.prefixes.clone(),
                    bytes,
                    statement: op.statement.clone().ok_or_else(conflict)?,
                };
                self.ledger.claim_send(id, epoch, 0, None, now)?;
                let reply = json!({"kind":"insert_dispatch","send":true,"intent":intent,"warehouse":intent.warehouse});
                self.data_intents.insert(id, intent);
                self.refresh_quarantine();
                Ok(Applied {
                    changed: true,
                    reply,
                })
            }
            InsertAction::Proof { proof } => {
                self.record_data_proof(id, proof, ms)?;
                self.insert_result(id, true)
            }
            InsertAction::Fail { reason } => {
                self.ledger
                    .fail_before_send(id, epoch, Some(reason.clone()), now)?;
                self.ledger.release_lease(id, now)?;
                self.insert_result(id, true)
            }
        }
    }
}
