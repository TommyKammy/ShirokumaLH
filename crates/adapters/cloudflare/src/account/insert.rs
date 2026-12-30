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

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct StreamReservationSpec {
    pub(super) id: ObjectId,
    pub(super) source_table_uuid: String,
    pub(super) start: Option<i64>,
    pub(super) end: Option<i64>,
    pub(super) append_only: bool,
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
    pub(super) streams: Vec<StreamReservationSpec>,
}

fn boundary_value(v: Option<i64>) -> String {
    match v {
        Some(id) => id.to_string(),
        None => "empty".to_string(),
    }
}

fn planned_streams(pin: &InsertPin) -> Result<Vec<StreamReservationSpec>> {
    let Some(input) = &pin.input else {
        return Ok(Vec::new());
    };
    let plan: Json =
        serde_json::from_str(&input.plan).map_err(|_| internal("invalid frozen DML plan"))?;
    // Older/opaque plans in existing journals do not have the structured scope. They cannot
    // contain streams; a structured scope with a malformed stream list is rejected below.
    let Some(scope) = plan.get("scope") else {
        return Ok(Vec::new());
    };
    let Some(list) = scope.get("streams").and_then(Json::as_array) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for item in list {
        if !item.get("from").and_then(Json::as_bool).unwrap_or(true) {
            continue;
        }
        let id = item
            .get("stream_id")
            .and_then(Json::as_str)
            .and_then(|s| u128::from_str_radix(s, 16).ok())
            .map(ObjectId)
            .ok_or_else(|| internal("invalid stream identifier in plan"))?;
        let source_table_uuid = item
            .get("source_table_uuid")
            .and_then(Json::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| internal("invalid stream source identity in plan"))?
            .to_string();
        let parse_snapshot = |v: Option<&Json>| -> Result<Option<i64>> {
            match v {
                Some(Json::Null) | None => Ok(None),
                Some(Json::Number(n)) => n
                    .as_i64()
                    .map(Some)
                    .ok_or_else(|| internal("invalid stream snapshot in plan")),
                Some(Json::String(s)) => s
                    .parse::<i64>()
                    .map(Some)
                    .map_err(|_| internal("invalid stream snapshot in plan")),
                _ => Err(internal("invalid stream snapshot in plan")),
            }
        };
        let start = parse_snapshot(item.get("start_snapshot"))?;
        if item.get("end_fixed").and_then(Json::as_bool) != Some(true) {
            return Err(internal("stream end was not fixed during planning"));
        }
        let end = parse_snapshot(item.get("end_snapshot"))?;
        let frozen_snapshot = item
            .get("source")
            .and_then(|s| s.get("frozen"))
            .and_then(|f| f.get("snapshot_id"));
        let frozen_snapshot = match frozen_snapshot {
            Some(Json::Null) | None => None,
            Some(Json::Number(n)) => Some(
                n.as_i64()
                    .ok_or_else(|| internal("invalid frozen stream source snapshot"))?,
            ),
            Some(Json::String(s)) => Some(
                s.parse::<i64>()
                    .map_err(|_| internal("invalid frozen stream source snapshot"))?,
            ),
            _ => return Err(internal("invalid frozen stream source snapshot")),
        };
        if frozen_snapshot != end {
            return Err(internal(
                "stream end does not match the frozen source snapshot",
            ));
        }
        let append_only = item
            .get("append_only")
            .and_then(Json::as_bool)
            .ok_or_else(|| internal("invalid stream append-only flag in plan"))?;
        out.push(StreamReservationSpec {
            id,
            source_table_uuid,
            start,
            end,
            append_only,
        });
    }
    Ok(out)
}

fn validate_stream_plan(request: &Json, streams: &[StreamReservationSpec]) -> Result<()> {
    let request_streams = request
        .get("streams")
        .and_then(Json::as_array)
        .cloned()
        .unwrap_or_default();
    let consumed: Vec<&Json> = request_streams
        .iter()
        .filter(|s| s.get("from").and_then(Json::as_bool).unwrap_or(true))
        .collect();
    if consumed.len() != streams.len() {
        return Err(Error::new(
            ErrorCode::CatalogVersionChanged,
            "The stream binding changed during planning.",
        ));
    }
    for spec in streams {
        let id = format!("{:032x}", spec.id.0);
        let Some(item) = consumed
            .iter()
            .find(|s| s.get("stream_id").and_then(Json::as_str) == Some(id.as_str()))
        else {
            return Err(Error::new(
                ErrorCode::CatalogVersionChanged,
                "The stream binding changed during planning.",
            ));
        };
        let start = match item.get("start_snapshot") {
            Some(Json::Null) | None => None,
            Some(Json::Number(n)) => n.as_i64(),
            Some(Json::String(s)) => s.parse::<i64>().ok(),
            _ => None,
        };
        let append_only = item.get("append_only").and_then(Json::as_bool);
        let uuid = item.get("source_table_uuid").and_then(Json::as_str);
        if start != spec.start
            || append_only != Some(spec.append_only)
            || uuid != Some(spec.source_table_uuid.as_str())
        {
            return Err(Error::new(
                ErrorCode::CatalogVersionChanged,
                "The stream binding changed during planning.",
            ));
        }
    }
    Ok(())
}

pub(super) fn validate_stream_summary(
    summary: &Json,
    operation: U128,
    streams: &[StreamReservationSpec],
) -> Result<()> {
    let op = format!("{:032x}", operation.0);
    let mut expected_keys = 0usize;
    for spec in streams {
        let id = format!("{:032x}", spec.id.0);
        let prefix = format!("shirokuma.stream.{id}.");
        let op_key = format!("{prefix}operation");
        let start_key = format!("{prefix}start");
        let end_key = format!("{prefix}end");
        if summary.get(&op_key).and_then(Json::as_str) != Some(op.as_str())
            || summary.get(&start_key).and_then(Json::as_str)
                != Some(boundary_value(spec.start).as_str())
            || summary.get(&end_key).and_then(Json::as_str)
                != Some(boundary_value(spec.end).as_str())
        {
            return Err(internal(
                "output commit does not match the reserved stream interval",
            ));
        }
        expected_keys += 3;
    }
    let actual_keys = summary
        .as_object()
        .map(|o| {
            o.keys()
                .filter(|k| k.starts_with("shirokuma.stream."))
                .count()
        })
        .unwrap_or(0);
    if actual_keys != expected_keys {
        return Err(internal("unexpected stream evidence in the output commit"));
    }
    Ok(())
}

fn conflict() -> Error {
    Error::new(
        ErrorCode::OperationIdConflict,
        "Operation ID belongs to another request.",
    )
}

fn maintenance_marker(statement: Option<&str>) -> Option<&'static str> {
    match statement {
        Some("CLUSTER BY") => Some("cluster"),
        Some("DROP CLUSTERING KEY") => Some("uncluster"),
        Some("COMPACT") => Some("compact"),
        _ => None,
    }
}

fn maintenance_default_sort_order(update: &Json) -> Option<i64> {
    let object = update.as_object()?;
    (object.len() == 2 && update["action"] == "set-default-sort-order")
        .then(|| update["sort-order-id"].as_i64())
        .flatten()
}

fn valid_maintenance_add_sort_order(update: &Json) -> bool {
    let Some(object) = update.as_object() else {
        return false;
    };
    if object.len() != 2 || update["action"] != "add-sort-order" {
        return false;
    }
    let Some(order) = update.get("sort-order").and_then(Json::as_object) else {
        return false;
    };
    if order.len() != 2
        || !order
            .get("order-id")
            .and_then(Json::as_i64)
            .is_some_and(|id| id > 0)
    {
        return false;
    }
    let Some(fields) = order.get("fields").and_then(Json::as_array) else {
        return false;
    };
    !fields.is_empty()
        && fields.iter().all(|field| {
            let Some(field) = field.as_object() else {
                return false;
            };
            field.len() == 4
                && field
                    .get("source-id")
                    .and_then(Json::as_i64)
                    .is_some_and(|id| id > 0)
                && field.get("transform").and_then(Json::as_str) == Some("identity")
                && field.get("direction").and_then(Json::as_str) == Some("asc")
                && field.get("null-order").and_then(Json::as_str) == Some("nulls-first")
        })
}

fn validate_maintenance_commit(statement: &str, pin: &InsertPin, parsed: &Json) -> Result<()> {
    let invalid = || internal("invalid maintenance commit");
    let marker = maintenance_marker(Some(statement)).ok_or_else(invalid)?;
    let snapshot = &parsed["updates"][0]["snapshot"];
    if snapshot["summary"]["operation"] != "replace" {
        return Err(internal("maintenance snapshot must be a replace operation"));
    }
    let snapshot_id = snapshot["snapshot-id"].as_i64().ok_or_else(invalid)?;
    let schema_id = snapshot["schema-id"].as_i64().ok_or_else(invalid)?;
    if schema_id != i64::from(pin.schema_id) {
        return Err(invalid());
    }
    let parent = match &snapshot["parent-snapshot-id"] {
        Json::Null => None,
        Json::Number(n) => Some(n.as_i64().ok_or_else(invalid)?),
        _ => return Err(invalid()),
    };
    let expected_parent = match &pin.snapshot_id {
        None => None,
        Some(value) => Some(value.parse::<i64>().map_err(|_| invalid())?),
    };
    if parent != expected_parent {
        return Err(invalid());
    }
    let reqs = parsed["requirements"]
        .as_array()
        .filter(|reqs| reqs.len() == 3)
        .ok_or_else(invalid)?;
    let (mut uuid, mut schema_req, mut main) = (0u8, 0u8, 0u8);
    for req in reqs {
        match req["type"].as_str() {
            Some("assert-table-uuid") => {
                if req["uuid"].as_str() != Some(pin.table_uuid.as_str()) {
                    return Err(invalid());
                }
                uuid += 1;
            }
            Some("assert-current-schema-id") => {
                if req["current-schema-id"].as_i64() != Some(schema_id) {
                    return Err(invalid());
                }
                schema_req += 1;
            }
            Some("assert-ref-snapshot-id") => {
                if req["ref"] != "main" {
                    return Err(invalid());
                }
                let ok = match expected_parent {
                    Some(id) => req["snapshot-id"].as_i64() == Some(id),
                    None => req.get("snapshot-id").is_some_and(Json::is_null),
                };
                if !ok {
                    return Err(invalid());
                }
                main += 1;
            }
            _ => return Err(invalid()),
        }
    }
    if (uuid, schema_req, main) != (1, 1, 1) {
        return Err(invalid());
    }
    let updates = parsed["updates"].as_array().ok_or_else(invalid)?;
    if updates.len() < 2 {
        return Err(invalid());
    }
    if updates[0]["action"] != "add-snapshot" || !snapshot.is_object() {
        return Err(invalid());
    }
    let set = &updates[1];
    if set["action"] != "set-snapshot-ref"
        || set["ref-name"] != "main"
        || set["type"] != "branch"
        || set["snapshot-id"].as_i64() != Some(snapshot_id)
    {
        return Err(invalid());
    }
    let extras = &updates[2..];
    match marker {
        "compact" => {
            if !extras.is_empty() {
                return Err(invalid());
            }
        }
        "uncluster" => {
            if extras.len() != 1 || maintenance_default_sort_order(&extras[0]) != Some(0) {
                return Err(invalid());
            }
        }
        "cluster" => match extras {
            [add, default]
                if valid_maintenance_add_sort_order(add)
                    && maintenance_default_sort_order(default) == Some(-1) => {}
            [default] if maintenance_default_sort_order(default).is_some_and(|id| id > 0) => {}
            _ => return Err(invalid()),
        },
        _ => return Err(invalid()),
    }
    Ok(())
}

fn insert_failure_code(reason: &str) -> String {
    if let Ok(v) = serde_json::from_str::<Json>(reason) {
        for path in [&v["body"]["code"], &v["error"]["code"], &v["code"]] {
            if let Some(code) = path.as_str() {
                return code.to_string();
            }
        }
    }
    "COMMIT_CONFLICT".to_string()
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
        self.check_task_execute(session)?;
        let actor = self.session(session)?.clone();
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
                    &actor,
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
        let maintenance_statement = analysis.maintenance_statement();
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
            maintenance_statement.unwrap_or("INSERT")
        };
        if !analysis.is_truncate()
            && maintenance_statement.is_none()
            && !analysis.is_insert_values()
            && !frozen
        {
            return Err(Error::new(
                ErrorCode::FeatureNotSupported,
                "Expected INSERT, COPY INTO, MERGE, DELETE, UPDATE, TRUNCATE or table maintenance.",
            ));
        }
        let bound = match self.bind(session, sql, operation, None) {
            Err(e)
                if e.code == ErrorCode::CommitConflict
                    && (analysis.is_simple_update() || analysis.is_simple_delete()) =>
            {
                // A journal can still say Running after a crash. Identify the
                // blocker for the local edge, without granting a pin or lease.
                let unknown = super::recovery::pending_commit;
                let Bound::Request(request) = shirokuma_sql::bind::bind(
                    self.catalog()?,
                    &actor,
                    &analysis.statement,
                    Some(uuid_string(operation.0)),
                )?
                else {
                    return Err(unknown());
                };
                let target = request.bindings.first().ok_or_else(unknown)?;
                let (owner, _) = self
                    .data_intents
                    .iter()
                    .find(|(_, i)| i.table == target.table)
                    .ok_or_else(unknown)?;
                let now = Timestamp(ms.saturating_mul(1000));
                let lease = self
                    .ledger
                    .operation(*owner)
                    .filter(|op| op.state == OperationState::Running)
                    .and_then(|op| op.lease.as_ref())
                    .filter(|l| l.expires_at > now)
                    .ok_or_else(unknown)?;
                return Ok(Applied {
                    changed: false,
                    reply: json!({"kind":"rewrite_busy", "owner":uuid_string(owner.0),
                        "expires":lease.expires_at.0 / 1000, "table":target.table,
                        "namespace":target.namespace, "error_info":error_json(&e)["error"]}),
                });
            }
            other => other?,
        };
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
        let stream_specs = match pin {
            Some(p) if p.input.is_some() => planned_streams(p)?,
            _ => Vec::new(),
        };
        if pin.is_some() {
            validate_stream_plan(&req, &stream_specs)?;
        }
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
                let is_task = self
                    .catalog
                    .as_ref()
                    .is_some_and(|c| c.task_run(id).is_some());
                let is_pipe = self
                    .catalog
                    .as_ref()
                    .is_some_and(|c| c.pipe_run(id).is_some());
                if is_task || is_pipe {
                    let mut catalog = self.catalog()?.clone();
                    if is_task {
                        catalog.task_succeed(id, self.time(ms))?;
                    }
                    if is_pipe {
                        catalog.pipe_succeed(id, self.time(ms))?;
                    }
                    self.catalog = Some(catalog);
                }
            }
        } else if selected
            .as_ref()
            .and_then(|p| p.input.as_ref())
            .is_some_and(|i| i.copy.is_some())
        {
            return Err(conflict());
        }
        let mut catalog_update = None;
        if !stream_specs.is_empty() {
            let mut catalog = self.catalog()?.clone();
            for spec in &stream_specs {
                let detail = catalog
                    .stream_detail(spec.id)
                    .filter(|_| catalog.is_live(spec.id))
                    .ok_or_else(|| Error::not_found("STREAM"))?;
                if detail.source_table_uuid != spec.source_table_uuid
                    || detail.append_only != spec.append_only
                {
                    return Err(Error::new(
                        ErrorCode::CatalogVersionChanged,
                        "The stream changed during INSERT admission.",
                    ));
                }
                catalog.reserve_stream(spec.id, id, spec.start, spec.end)?;
            }
            catalog_update = Some(catalog);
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
                streams: stream_specs,
            },
        );
        self.ledger = ledger;
        if let Some(catalog) = catalog_update {
            self.catalog = Some(catalog);
        }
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
        self.check_task_execute(session)?;
        let saved = self.inserts.get(&id).ok_or_else(conflict)?;
        let pin = saved.pin.as_ref().ok_or_else(conflict)?;
        let op = self.ledger.operation(id).ok_or_else(conflict)?;
        if op.principal != principal_key(self.session(session)?.user) {
            return Err(conflict());
        }
        if op.state.is_decided() {
            return Err(Error::new(
                ErrorCode::CommitConflict,
                "INSERT preparation was already settled.",
            ));
        }
        if op.epoch != expected || !op.children.is_empty() {
            return Err(Error::new(
                ErrorCode::CommitConflict,
                "INSERT preparation was already claimed.",
            ));
        }
        saved.check_copy(self, session)?;
        let bound = match self.bind(session, &saved.sql, operation, None) {
            Ok(bound) => bound,
            Err(e) if e.code == ErrorCode::CommitConflict => {
                let mut failed = self.reject_unsent(session, operation, expected, e.clone(), ms)?;
                failed.reply = error_json(&e);
                return Ok(failed);
            }
            Err(e) => return Err(e),
        };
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
    /// Task のアクセスプロファイルを送信前に台帳へ残す。
    TaskProfile {
        profile: String,
    },
    /// Task 実行の監査を記録したことを台帳へ残す。
    TaskAuditAck,
    /// Pipe のアクセスプロファイルを送信前に台帳へ残す。
    PipeProfile {
        profile: String,
    },
    /// Pipe 実行の監査を記録したことを台帳へ残す。
    PipeAuditAck,
}

impl Account {
    // Finish the current ID in the same journal transition as the fence
    // check. A new attempt must never race a later replay of an unsent child.
    fn reject_unsent(
        &mut self,
        session: &str,
        operation: U128,
        epoch: u32,
        error: Error,
        ms: i64,
    ) -> Result<Applied> {
        if error.code != ErrorCode::CommitConflict {
            return Err(error);
        }
        self.insert_step(
            session,
            operation,
            epoch,
            &InsertAction::Fail {
                reason: error.message,
            },
            ms,
        )
    }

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
        if let InsertAction::TaskAuditAck = action {
            let mut catalog = self.catalog()?.clone();
            let changed = catalog.task_audit_emitted(id)?;
            if changed {
                self.catalog = Some(catalog);
            }
            return Ok(Applied {
                changed,
                reply: json!({"kind": "done"}),
            });
        }
        if let InsertAction::TaskProfile { profile } = action {
            let mut catalog = self.catalog()?.clone();
            let changed = catalog.task_set_profile(id, profile)?;
            if changed {
                self.catalog = Some(catalog);
            }
            return Ok(Applied {
                changed,
                reply: json!({"kind": "done"}),
            });
        }
        if let InsertAction::PipeAuditAck = action {
            let mut catalog = self.catalog()?.clone();
            let changed = catalog.pipe_audit_emitted(id)?;
            if changed {
                self.catalog = Some(catalog);
            }
            return Ok(Applied {
                changed,
                reply: json!({"kind": "done"}),
            });
        }
        if let InsertAction::PipeProfile { profile } = action {
            let mut catalog = self.catalog()?.clone();
            let changed = catalog.pipe_set_profile(id, profile)?;
            if changed {
                self.catalog = Some(catalog);
            }
            return Ok(Applied {
                changed,
                reply: json!({"kind": "done"}),
            });
        }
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
                        || body.is_none() != (counts == [0; 3] && saved.streams.is_empty())
                    {
                        return Err(conflict());
                    }
                }
                let truncate = op.statement.as_deref() == Some("TRUNCATE");
                let maintenance = maintenance_marker(op.statement.as_deref()).is_some();
                let status_only = truncate || maintenance;
                if status_only != matches!(action, InsertAction::PreparedStatus { .. })
                    || (status_only && result != shirokuma_core::operation::STATEMENT_SUCCEEDED)
                    || (!status_only && !copying && !merging && result.parse::<u64>().is_err())
                {
                    return Err(conflict());
                }
                if op.lease.is_none() || !op.children.is_empty() {
                    return Err(conflict());
                }
                if let Err(e) = check_binding() {
                    return self.reject_unsent(session, operation, epoch, e, ms);
                }
                let Some(body) = body else {
                    if maintenance {
                        return Err(internal("missing maintenance commit body"));
                    }
                    if (!truncate && !copying && !merging && result != "0")
                        || (truncate && pin.snapshot_id.is_some())
                        || !saved.streams.is_empty()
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
                    let is_task = self
                        .catalog
                        .as_ref()
                        .is_some_and(|c| c.task_run(id).is_some());
                    let is_pipe = self
                        .catalog
                        .as_ref()
                        .is_some_and(|c| c.pipe_run(id).is_some());
                    if history.is_some() || is_task || is_pipe {
                        let mut catalog = self.catalog()?.clone();
                        if let Some((table, rows)) = history {
                            catalog.record_loads(table, rows, ms);
                        }
                        if is_task {
                            catalog.task_succeed(id, self.time(ms))?;
                        }
                        if is_pipe {
                            catalog.pipe_succeed(id, self.time(ms))?;
                        }
                        self.catalog = Some(catalog);
                    }
                    return self.insert_result(id, true);
                };
                let parsed: Json =
                    serde_json::from_str(body).map_err(|_| internal("invalid prepared INSERT"))?;
                let snapshot = &parsed["updates"][0]["snapshot"];
                self.check_prepared_snapshot(saved.query_id, pin, snapshot)?;
                let marker = if let Some(marker) = maintenance_marker(op.statement.as_deref()) {
                    marker
                } else {
                    match op.statement.as_deref() {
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
                    }
                };
                if snapshot["summary"][format!("shirokuma.op.{:032x}.0", operation.0)] != marker
                    || snapshot["summary"]["added-files-size"]
                        .as_str()
                        .and_then(|v| v.parse::<u64>().ok())
                        .is_none()
                {
                    return Err(internal("invalid DML evidence"));
                }
                if maintenance {
                    validate_maintenance_commit(
                        op.statement.as_deref().unwrap_or_default(),
                        pin,
                        &parsed,
                    )?;
                }
                validate_stream_summary(&snapshot["summary"], operation, &saved.streams)?;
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
                // A task run must not start a new send after the owner role lost EXECUTE TASK.
                self.check_task_execute(session)?;
                let child = op
                    .children
                    .first()
                    .filter(|c| c.state == ChildState::Unsent)
                    .ok_or_else(conflict)?;
                if let Err(e) = check_binding() {
                    return self.reject_unsent(session, operation, epoch, e, ms);
                }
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
                let is_task = self
                    .catalog
                    .as_ref()
                    .is_some_and(|c| c.task_run(id).is_some());
                let is_pipe = self
                    .catalog
                    .as_ref()
                    .is_some_and(|c| c.pipe_run(id).is_some());
                if !saved.streams.is_empty() || is_task || is_pipe {
                    let mut catalog = self.catalog()?.clone();
                    for spec in &saved.streams {
                        catalog.release_stream_reservation(spec.id, id)?;
                    }
                    let code = insert_failure_code(reason);
                    if is_task {
                        catalog.task_fail(id, &code)?;
                    }
                    if is_pipe {
                        catalog.pipe_fail(id, &code, self.time(ms))?;
                    }
                    self.catalog = Some(catalog);
                }
                self.insert_result(id, true)
            }
            InsertAction::TaskProfile { .. }
            | InsertAction::TaskAuditAck
            | InsertAction::PipeProfile { .. }
            | InsertAction::PipeAuditAck => {
                unreachable!("task and pipe audit actions are handled before insert state checks")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_audit_actions_use_the_edge_protocol_tags() {
        let profile = InsertAction::TaskProfile {
            profile: r#"{"route":"warehouse"}"#.into(),
        };
        let value = serde_json::to_value(&profile).unwrap();
        assert_eq!(
            value,
            json!({"stage": "task_profile", "profile": r#"{"route":"warehouse"}"#})
        );
        assert_eq!(
            serde_json::from_value::<InsertAction>(value).unwrap(),
            profile
        );
        let ack = InsertAction::TaskAuditAck;
        let value = serde_json::to_value(&ack).unwrap();
        assert_eq!(value, json!({"stage": "task_audit_ack"}));
        assert_eq!(serde_json::from_value::<InsertAction>(value).unwrap(), ack);
    }

    #[test]
    fn variant_frozen_insert_binding_ignores_type_metadata_but_checks_target_schema() {
        let request = json!({
            "sql": "INSERT INTO \"D\".\"S\".\"DST\" (\"ID\") SELECT \"ID\" FROM \"D\".\"S\".\"SRC\"",
            "bindings": [
                {
                    "name": "D.S.DST",
                    "namespace": "ns",
                    "table": "dst",
                    "snapshot_id": null,
                    "schema_id": 0,
                    "column_types": [["ID", "BIGINT"]]
                },
                {
                    "name": "D.S.SRC",
                    "namespace": "ns",
                    "table": "src",
                    "snapshot_id": null,
                    "schema_id": 0,
                    "column_types": [["ID", "BIGINT"]]
                }
            ],
            "security": {
                "user": "ALICE",
                "role": "WRITER",
                "roles": ["WRITER"]
            }
        });
        let admitted = |pin: Option<InsertPin>, request: Json| AdmittedInsert {
            query_id: None,
            upload_target: None,
            primary_role: ObjectId(1),
            secondary_roles: shirokuma_core::session::SecondaryRoles::None,
            sql: "INSERT INTO D.S.DST (ID) SELECT ID FROM D.S.SRC".into(),
            request,
            string_limits: None,
            warehouse: "WH".into(),
            pin,
            streams: Vec::new(),
        };
        let pin = Some(InsertPin {
            namespace: "ns".into(),
            table: "dst".into(),
            table_uuid: "dst-uuid".into(),
            schema_id: 0,
            snapshot_id: None,
            prefixes: vec!["operation".into()],
            input: Some(Box::new(InsertInput {
                copy: None,
                request: request.to_string(),
                plan: "{}".into(),
            })),
        });
        let frozen = admitted(pin, request.clone());
        let mut current = request.clone();
        current["bindings"][1]["schema_id"] = json!(1);
        current["bindings"][1]["column_types"] =
            json!([["ID", "BIGINT"], ["LATER", "BIGINT"], ["EXTRA", "VARIANT"]]);
        current["bindings"][1]["variant_columns"] = json!([["EXTRA", "VARIANT"]]);
        assert!(frozen.matches_binding(&current));

        let mut target_schema = current.clone();
        target_schema["bindings"][0]["schema_id"] = json!(1);
        assert!(!frozen.matches_binding(&target_schema));

        let mut sql = current.clone();
        sql["sql"] = json!("SELECT 1");
        assert!(!frozen.matches_binding(&sql));

        let mut role = current.clone();
        role["security"]["role"] = json!("OTHER");
        assert!(!frozen.matches_binding(&role));

        let mut policy = current.clone();
        policy["bindings"][1]["policies"] = json!({"row_access":null,"masks":[],"mapping":[]});
        assert!(!frozen.matches_binding(&policy));

        // Non-frozen DML keeps the exact request comparison.
        let plain = admitted(None, request.clone());
        let mut normal = request;
        normal["bindings"][1]["schema_id"] = json!(1);
        normal["bindings"][1]["column_types"] = json!([["ID", "BIGINT"], ["LATER", "BIGINT"]]);
        assert!(!plain.matches_binding(&normal));
    }

    fn maintenance_pin(snapshot_id: Option<&str>) -> InsertPin {
        InsertPin {
            namespace: "ns".into(),
            table: "t_1".into(),
            table_uuid: "uuid-1".into(),
            schema_id: 3,
            snapshot_id: snapshot_id.map(str::to_string),
            prefixes: vec!["op".into()],
            input: None,
        }
    }

    fn maintenance_body(parent: Option<i64>, extras: Json, summary_operation: &str) -> Json {
        let parent_json = parent.map_or(Json::Null, Json::from);
        let mut updates = vec![
            json!({
                "action": "add-snapshot",
                "snapshot": {
                    "snapshot-id": 20,
                    "parent-snapshot-id": parent_json,
                    "schema-id": 3,
                    "summary": {
                        "operation": summary_operation,
                        "added-files-size": "0"
                    }
                }
            }),
            json!({
                "action": "set-snapshot-ref",
                "ref-name": "main",
                "snapshot-id": 20,
                "type": "branch"
            }),
        ];
        if let Json::Array(items) = extras {
            updates.extend(items);
        }
        json!({
            "requirements": [
                {"type": "assert-table-uuid", "uuid": "uuid-1"},
                {"type": "assert-ref-snapshot-id", "ref": "main", "snapshot-id": parent_json},
                {"type": "assert-current-schema-id", "current-schema-id": 3}
            ],
            "updates": updates
        })
    }

    #[test]
    fn maintenance_commit_validation_accepts_contract_shapes() {
        let pin = maintenance_pin(Some("10"));
        let add_order = json!({
            "action": "add-sort-order",
            "sort-order": {
                "order-id": 1,
                "fields": [{
                    "transform": "identity",
                    "source-id": 1,
                    "direction": "asc",
                    "null-order": "nulls-first"
                }]
            }
        });
        let cluster_new = maintenance_body(
            Some(10),
            json!([add_order, {"action": "set-default-sort-order", "sort-order-id": -1}]),
            "replace",
        );
        validate_maintenance_commit("CLUSTER BY", &pin, &cluster_new).unwrap();

        let cluster_existing = maintenance_body(
            Some(10),
            json!([{"action": "set-default-sort-order", "sort-order-id": 7}]),
            "replace",
        );
        validate_maintenance_commit("CLUSTER BY", &pin, &cluster_existing).unwrap();

        let uncluster = maintenance_body(
            Some(10),
            json!([{"action": "set-default-sort-order", "sort-order-id": 0}]),
            "replace",
        );
        validate_maintenance_commit("DROP CLUSTERING KEY", &pin, &uncluster).unwrap();

        let compact = maintenance_body(Some(10), json!([]), "replace");
        validate_maintenance_commit("COMPACT", &pin, &compact).unwrap();
        assert_eq!(maintenance_marker(Some("CLUSTER BY")), Some("cluster"));
        assert_eq!(
            maintenance_marker(Some("DROP CLUSTERING KEY")),
            Some("uncluster")
        );
        assert_eq!(maintenance_marker(Some("COMPACT")), Some("compact"));
        assert_eq!(maintenance_marker(Some("TRUNCATE")), None);
    }

    #[test]
    fn maintenance_commit_validation_rejects_invalid_bodies() {
        let pin = maintenance_pin(Some("10"));
        let old_pin = maintenance_pin(Some("11"));
        let empty_pin = maintenance_pin(None);
        let default_order =
            |id: i64| json!([{"action": "set-default-sort-order", "sort-order-id": id}]);
        let add_order = json!([{
            "action": "add-sort-order",
            "sort-order": {
                "order-id": 1,
                "fields": [{
                    "transform": "identity",
                    "source-id": 1,
                    "direction": "asc",
                    "null-order": "nulls-first"
                }]
            }
        }, {"action": "set-default-sort-order", "sort-order-id": -1}]);

        // Wrong operation or target version.
        let append = maintenance_body(Some(10), add_order.clone(), "append");
        assert!(validate_maintenance_commit("CLUSTER BY", &pin, &append).is_err());
        let compact_append = maintenance_body(Some(10), json!([]), "append");
        assert!(validate_maintenance_commit("COMPACT", &pin, &compact_append).is_err());
        assert!(
            validate_maintenance_commit(
                "CLUSTER BY",
                &old_pin,
                &maintenance_body(Some(10), add_order.clone(), "replace")
            )
            .is_err()
        );
        let empty_compact = maintenance_body(None, json!([]), "replace");
        validate_maintenance_commit("COMPACT", &empty_pin, &empty_compact).unwrap();
        assert!(
            validate_maintenance_commit(
                "COMPACT",
                &empty_pin,
                &maintenance_body(Some(10), json!([]), "replace")
            )
            .is_err()
        );

        // Wrong requirements.
        let mut bad_uuid = maintenance_body(Some(10), add_order.clone(), "replace");
        bad_uuid["requirements"][0]["uuid"] = json!("other");
        assert!(validate_maintenance_commit("CLUSTER BY", &pin, &bad_uuid).is_err());
        let mut bad_schema = maintenance_body(Some(10), add_order.clone(), "replace");
        bad_schema["requirements"][2]["current-schema-id"] = json!(4);
        assert!(validate_maintenance_commit("CLUSTER BY", &pin, &bad_schema).is_err());
        let mut bad_ref = maintenance_body(Some(10), add_order.clone(), "replace");
        bad_ref["requirements"][1]["snapshot-id"] = json!(11);
        assert!(validate_maintenance_commit("CLUSTER BY", &pin, &bad_ref).is_err());
        let mut extra_req = maintenance_body(Some(10), add_order.clone(), "replace");
        extra_req["requirements"]
            .as_array_mut()
            .unwrap()
            .push(json!({"type": "assert-default-sort-order-id", "default-sort-order-id": 0}));
        assert!(validate_maintenance_commit("CLUSTER BY", &pin, &extra_req).is_err());

        // Wrong extra updates.
        assert!(
            validate_maintenance_commit(
                "CLUSTER BY",
                &pin,
                &maintenance_body(Some(10), json!([]), "replace")
            )
            .is_err()
        );
        assert!(
            validate_maintenance_commit(
                "CLUSTER BY",
                &pin,
                &maintenance_body(Some(10), default_order(-1), "replace")
            )
            .is_err()
        );
        assert!(
            validate_maintenance_commit(
                "CLUSTER BY",
                &pin,
                &maintenance_body(Some(10), default_order(0), "replace")
            )
            .is_err()
        );
        assert!(
            validate_maintenance_commit(
                "DROP CLUSTERING KEY",
                &pin,
                &maintenance_body(Some(10), json!([]), "replace")
            )
            .is_err()
        );
        assert!(
            validate_maintenance_commit(
                "DROP CLUSTERING KEY",
                &pin,
                &maintenance_body(Some(10), default_order(1), "replace")
            )
            .is_err()
        );
        assert!(
            validate_maintenance_commit(
                "COMPACT",
                &pin,
                &maintenance_body(Some(10), default_order(0), "replace")
            )
            .is_err()
        );
        let mut remove = maintenance_body(Some(10), json!([]), "replace");
        remove["updates"].as_array_mut().unwrap().push(json!({
            "action": "remove-snapshots",
            "snapshot-ids": [20]
        }));
        assert!(validate_maintenance_commit("COMPACT", &pin, &remove).is_err());

        // Reordered updates or a wrong main ref.
        let mut wrong_set = maintenance_body(Some(10), add_order, "replace");
        wrong_set["updates"][1]["snapshot-id"] = json!(21);
        assert!(validate_maintenance_commit("CLUSTER BY", &pin, &wrong_set).is_err());
        let mut wrong_add = maintenance_body(Some(10), default_order(0), "replace");
        wrong_add["updates"][0]["snapshot"]["snapshot-id"] = json!(21);
        assert!(validate_maintenance_commit("DROP CLUSTERING KEY", &pin, &wrong_add).is_err());
    }
}
