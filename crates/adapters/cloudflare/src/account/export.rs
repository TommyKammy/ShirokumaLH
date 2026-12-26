//! Durable unload (`COPY INTO @stage FROM ...`) planning and journal entries.

use super::*;
use shirokuma_contracts::command::CopyExportSpec;
use shirokuma_contracts::result::{ColumnType, Value};
use shirokuma_core::operation::{
    Begun, ChildSpec, ChildState, ChildTarget, CommittedVersion, OperationKind, OperationRequest,
    request_hash,
};
use shirokuma_sql::stage::{StagePrivilege, resolve_stage, resolve_stage_format};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportOptions {
    pub delimiter: String,
    pub quote: String,
    pub null_string: String,
    #[serde(default)]
    pub null_strings: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportPlan {
    pub select_sql: String,
    pub stage_id: String,
    pub stage_version: u64,
    pub revision: String,
    pub root: String,
    pub path: String,
    pub file: String,
    pub options: ExportOptions,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportResult {
    pub file: String,
    pub rows: u64,
    pub bytes: u64,
    /// SHA-256 of the exact CSV bytes written to the stage.
    pub sha256: String,
}

#[derive(Clone, Debug)]
pub struct PendingExport {
    pub sql: String,
    pub plan: ExportPlan,
    pub result: Option<ExportResult>,
}

fn unsupported(message: &str) -> Error {
    Error::new(ErrorCode::FeatureNotSupported, message)
}

fn null_tokens(options: &BTreeMap<String, String>) -> Result<Vec<String>> {
    let Some(raw) = options.get("NULL_IF") else {
        return Ok(vec!["\\N".into()]);
    };
    let inner = raw
        .trim()
        .strip_prefix('(')
        .and_then(|v| v.strip_suffix(')'))
        .ok_or_else(|| unsupported("Unsupported NULL_IF for COPY INTO @stage."))?;
    let mut out = Vec::new();
    let mut chars = inner.chars().peekable();
    loop {
        while chars.peek().is_some_and(|c| c.is_whitespace() || *c == ',') {
            chars.next();
        }
        if chars.peek().is_none() {
            break;
        }
        if chars.next() != Some('\'') {
            return Err(unsupported("Unsupported NULL_IF for COPY INTO @stage."));
        }
        let mut value = String::new();
        loop {
            match chars.next() {
                Some('\'') if chars.peek() == Some(&'\'') => {
                    chars.next();
                    value.push('\'');
                }
                Some('\'') => break,
                Some(c) => value.push(c),
                None => return Err(unsupported("Unsupported NULL_IF for COPY INTO @stage.")),
            }
        }
        out.push(value);
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
        match chars.next() {
            None => break,
            Some(',') => {}
            Some(_) => return Err(unsupported("Unsupported NULL_IF for COPY INTO @stage.")),
        }
    }
    if out.is_empty() {
        return Err(unsupported(
            "NULL_IF must list at least one string for COPY INTO @stage.",
        ));
    }
    Ok(out)
}

pub(super) fn build_export_plan(
    catalog: &Catalog,
    session: &Session,
    spec: &CopyExportSpec,
    operation: OperationId,
) -> Result<ExportPlan> {
    let stage = resolve_stage(
        catalog,
        session,
        spec.stage_kind,
        &spec.stage,
        &spec.path,
        StagePrivilege::Write,
    )?;
    if stage.external {
        return Err(unsupported("External stage writes are not supported yet."));
    }
    let format = resolve_stage_format(
        catalog,
        session,
        &stage,
        spec.format.as_ref(),
        Some(&spec.options),
    )?;
    if format.options.get("TYPE").map(String::as_str) != Some("CSV") {
        return Err(unsupported("Only uncompressed CSV export is supported."));
    }
    if format
        .options
        .get("COMPRESSION")
        .is_some_and(|v| !matches!(v.as_str(), "AUTO" | "NONE"))
    {
        return Err(unsupported("Only uncompressed CSV export is supported."));
    }
    for key in format.options.keys() {
        if !matches!(
            key.as_str(),
            "TYPE"
                | "COMPRESSION"
                | "FIELD_DELIMITER"
                | "FIELD_OPTIONALLY_ENCLOSED_BY"
                | "NULL_IF"
                | "EMPTY_FIELD_AS_NULL"
        ) {
            return Err(unsupported(&format!(
                "File format option {key} is not supported for COPY INTO @stage."
            )));
        }
    }
    if format
        .options
        .get("TRIM_SPACE")
        .is_some_and(|v| v == "TRUE")
    {
        return Err(unsupported(
            "TRIM_SPACE is not supported for COPY INTO @stage.",
        ));
    }
    let delimiter = match format
        .options
        .get("FIELD_DELIMITER")
        .map(String::as_str)
        .unwrap_or(",")
        .as_bytes()
    {
        [d] => (*d as char).to_string(),
        _ => {
            return Err(unsupported(
                "Unsupported FIELD_DELIMITER for COPY INTO @stage.",
            ));
        }
    };
    let quote = match format
        .options
        .get("FIELD_OPTIONALLY_ENCLOSED_BY")
        .map(String::as_str)
        .unwrap_or("\"")
        .as_bytes()
    {
        b"NONE" => {
            return Err(unsupported(
                "FIELD_OPTIONALLY_ENCLOSED_BY=NONE is not supported for export.",
            ));
        }
        [q] => (*q as char).to_string(),
        _ => {
            return Err(unsupported(
                "Unsupported quote character for COPY INTO @stage.",
            ));
        }
    };
    let null_strings = null_tokens(&format.options)?;
    if delimiter == quote
        || delimiter.chars().any(|c| matches!(c, '\r' | '\n' | '\0'))
        || quote.chars().any(|c| matches!(c, '\r' | '\n' | '\0'))
    {
        return Err(unsupported(
            "The CSV delimiter and quote must be distinct and cannot be line breaks.",
        ));
    }
    for token in &null_strings {
        if token.is_empty()
            || token.contains(delimiter.as_str())
            || token.contains(quote.as_str())
            || token.chars().any(|c| matches!(c, '\r' | '\n' | '\0'))
        {
            return Err(unsupported(
                "NULL_IF cannot be represented unambiguously in COPY INTO @stage.",
            ));
        }
    }
    let null_string = null_strings[0].clone();
    let select_sql = if let Some(query) = &spec.query {
        query.trim().to_string()
    } else if let Some(table) = &spec.from_table {
        let name = shirokuma_sql::names::object_name(table)?;
        format!("SELECT * FROM {}", name.to_sql())
    } else {
        return Err(Error::internal("COPY INTO @stage needs a source"));
    };
    let analysis = parse(&select_sql)?;
    if !matches!(analysis.statement, Statement::Query(_)) {
        return Err(unsupported("COPY INTO @stage expects a SELECT source."));
    }
    let filename = format!("data_{:032x}.csv", operation.0);
    let prefix = if spec.path.is_empty() || spec.path.ends_with('/') {
        spec.path.clone()
    } else {
        format!("{}/", spec.path)
    };
    let file = format!("{prefix}{filename}");
    Ok(ExportPlan {
        select_sql,
        stage_id: format!("{:032x}", stage.id.0),
        stage_version: stage.version,
        revision: shirokuma_sql::stage::revision_with_format(&stage, &format),
        root: stage.root,
        path: spec.path.clone(),
        file,
        options: ExportOptions {
            delimiter,
            quote,
            null_string,
            null_strings,
        },
    })
}

fn export_rows(result: &ExportResult) -> ResultSet {
    let mut rows = ResultSet::new(&[
        ("file", ColumnType::Text),
        ("status", ColumnType::Text),
        ("rows_unloaded", ColumnType::Int),
        ("input_bytes", ColumnType::Int),
        ("output_bytes", ColumnType::Int),
    ]);
    rows.push(vec![
        Value::Text(result.file.clone()),
        Value::Text("UNLOADED".into()),
        Value::Int(result.rows.min(i64::MAX as u64) as i64),
        Value::Int(result.bytes.min(i64::MAX as u64) as i64),
        Value::Int(result.bytes.min(i64::MAX as u64) as i64),
    ]);
    rows
}

impl Account {
    fn validate_export_source(&self, session: &str, select_sql: &str, now_ms: i64) -> Result<()> {
        // Re-bind with current state so source SELECT privileges and policies are current.
        let bound = self.bind_at(session, select_sql, U128(0), None, Some(now_ms))?;
        if bound["kind"] != "request" {
            return Err(unsupported("COPY INTO @stage expects a SELECT source."));
        }
        Ok(())
    }

    pub(super) fn prepare_export(
        &mut self,
        session: &str,
        operation: U128,
        sql: &str,
        now_ms: i64,
    ) -> Result<Applied> {
        let id = OperationId(operation.0);
        let at = self.time(now_ms);
        let s = self.session(session)?.clone();
        let parsed = parse(sql)?;
        let Statement::Command(Command::CopyExport { spec }) = &parsed.statement else {
            return Err(Error::new(
                ErrorCode::FeatureNotSupported,
                "Expected COPY INTO @stage.",
            ));
        };
        let request = OperationRequest {
            id,
            principal: principal_key(s.user),
            kind: OperationKind::Control,
            request_hash: request_hash(
                format!(
                    "{sql}\0{:?}\0{:?}\0{}",
                    s.primary_role,
                    s.secondary_roles,
                    request_context(self.catalog()?, &s)
                )
                .as_bytes(),
            ),
            statement: Some("COPY INTO STAGE".into()),
            target_table: None,
            expected_version: 0,
        };
        let mut ledger = self.ledger.clone();
        match ledger.begin(request, at)? {
            Begun::Existing(op) => {
                // Revalidate current stage WRITE, format, and source SELECT even for
                // completed work. A denied replay must not alter the recorded result.
                let current = build_export_plan(self.catalog()?, &s, spec, id)?;
                self.validate_export_source(session, &current.select_sql, now_ms)?;
                if op.state.is_decided() {
                    let reply = op
                        .result
                        .as_deref()
                        .and_then(|r| serde_json::from_str::<Json>(r).ok())
                        .ok_or_else(|| internal("the export operation has no recorded result"))?;
                    return Ok(Applied {
                        changed: false,
                        reply,
                    });
                }
                let pending = self
                    .exports
                    .get(&id)
                    .ok_or_else(|| internal("missing export reservation"))?;
                if pending.sql != sql {
                    return Err(Error::new(
                        ErrorCode::OperationIdConflict,
                        "Operation ID belongs to another request.",
                    ));
                }
                if current.revision != pending.plan.revision
                    || current.stage_id != pending.plan.stage_id
                    || current.root != pending.plan.root
                    || current.file != pending.plan.file
                {
                    return Err(Error::new(
                        ErrorCode::CatalogVersionChanged,
                        "The export stage changed before completion.",
                    ));
                }
                return Ok(Applied {
                    changed: false,
                    reply: json!({
                        "kind": "export_state",
                        "plan": pending.plan,
                        "result": pending.result,
                        "epoch": op.epoch,
                    }),
                });
            }
            Begun::New { epoch: _ } => {}
        }
        let plan = build_export_plan(self.catalog()?, &s, spec, id)?;
        self.validate_export_source(session, &plan.select_sql, now_ms)?;
        let reply = json!({
            "kind": "export_state",
            "plan": plan,
            "result": Json::Null,
        });
        self.exports.insert(
            id,
            PendingExport {
                sql: sql.to_string(),
                plan,
                result: None,
            },
        );
        self.ledger = ledger;
        Ok(Applied {
            changed: true,
            reply,
        })
    }

    pub(super) fn export_ready(
        &mut self,
        operation: U128,
        result: &ExportResult,
    ) -> Result<Applied> {
        let id = OperationId(operation.0);
        let pending = self
            .exports
            .get(&id)
            .ok_or_else(|| internal("missing export reservation"))?;
        if result.file != pending.plan.file {
            return Err(internal("export result does not match the planned file"));
        }
        if result.sha256.len() != 64
            || !result
                .sha256
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(internal("invalid export content hash"));
        }
        if let Some(existing) = &pending.result {
            if existing != result {
                return Err(Error::new(
                    ErrorCode::CatalogVersionChanged,
                    "The export result changed before upload.",
                ));
            }
            return Ok(Applied {
                changed: false,
                reply: json!({"kind": "done"}),
            });
        }
        let plan = pending.plan.clone();
        let op = self
            .ledger
            .operation(id)
            .cloned()
            .ok_or_else(|| internal("missing export operation"))?;
        let mut ledger = self.ledger.clone();
        if op.children.is_empty() {
            // Upload is only attempted after this record is durable. Claim the
            // send boundary in the same journal entry so a later reconciliation
            // can distinguish an unsent export from one whose PUT may be live.
            let at = op.updated_at;
            ledger.add_child(
                id,
                op.epoch,
                ChildSpec {
                    target: ChildTarget::Table {
                        table_uuid: export_target(&plan),
                    },
                    catalog: "stage".into(),
                    body: plan.file.clone(),
                    idempotency_key: None,
                },
                None,
                None,
                at,
            )?;
            ledger.claim_send(id, op.epoch, 0, None, at)?;
        } else if op.child(0).is_some_and(|c| c.state == ChildState::Unsent) {
            ledger.claim_send(id, op.epoch, 0, None, op.updated_at)?;
        }
        self.exports
            .get_mut(&id)
            .ok_or_else(|| internal("missing export reservation"))?
            .result = Some(result.clone());
        self.ledger = ledger;
        Ok(Applied {
            changed: true,
            reply: json!({"kind": "done"}),
        })
    }

    pub(super) fn finish_export(
        &mut self,
        session: &str,
        operation: U128,
        now_ms: i64,
    ) -> Result<Applied> {
        let id = OperationId(operation.0);
        let at = self.time(now_ms);
        let pending = self
            .exports
            .get(&id)
            .cloned()
            .ok_or_else(|| internal("missing export reservation"))?;
        let result = pending
            .result
            .ok_or_else(|| internal("missing export result"))?;
        let s = self.session(session)?.clone();
        let parsed = parse(&pending.sql)?;
        let Statement::Command(Command::CopyExport { spec }) = &parsed.statement else {
            return Err(internal("invalid export operation"));
        };
        let current = build_export_plan(self.catalog()?, &s, spec, id)?;
        if current.revision != pending.plan.revision
            || current.stage_id != pending.plan.stage_id
            || current.root != pending.plan.root
            || current.file != pending.plan.file
        {
            return Err(Error::new(
                ErrorCode::CatalogVersionChanged,
                "The export stage changed before completion.",
            ));
        }
        let reply = json!({
            "kind": "done",
            "rows": export_rows(&result),
            "operation": format_operation_id(id),
        });
        let op =
            self.ledger.operation(id).cloned().ok_or_else(|| {
                Error::new(ErrorCode::ObjectNotFound, "Operation does not exist.")
            })?;
        let mut ledger = self.ledger.clone();
        if op.children.is_empty() {
            ledger.finish_without_changes(id, op.epoch, Some(reply.to_string()), at)?;
        } else {
            let target = op
                .child(0)
                .and_then(|c| match &c.target {
                    ChildTarget::Table { table_uuid } => Some(table_uuid.clone()),
                    _ => None,
                })
                .ok_or_else(|| internal("missing export send target"))?;
            ledger.set_result(id, reply.to_string())?;
            ledger.record_committed(
                id,
                0,
                CommittedVersion {
                    table_uuid: target,
                    snapshot_id: None,
                    schema_id: 0,
                },
                at,
            )?;
            ledger.settle(id, at)?;
        }
        self.ledger = ledger;
        self.exports.remove(&id);
        Ok(Applied {
            changed: true,
            reply,
        })
    }

    pub(super) fn fail_export(
        &mut self,
        session: &str,
        operation: U128,
        error: &Json,
        now_ms: i64,
    ) -> Result<Applied> {
        let id = OperationId(operation.0);
        let at = self.time(now_ms);
        let reply = json!({"error": error});
        // Only the reservation owner may fail this export. A conflicting retry
        // with the same operation ID must not settle someone else's work.
        if !self.exports.contains_key(&id) {
            return Ok(Applied {
                changed: false,
                reply,
            });
        }
        if let Some(op) = self.ledger.operation(id).cloned() {
            if op.state.is_decided() {
                let existing = op
                    .result
                    .as_deref()
                    .and_then(|r| serde_json::from_str::<Json>(r).ok())
                    .unwrap_or(reply.clone());
                return Ok(Applied {
                    changed: false,
                    reply: existing,
                });
            }
            let s = self.session(session)?;
            if op.principal != principal_key(s.user) {
                return Ok(Applied {
                    changed: false,
                    reply,
                });
            }
            let mut ledger = self.ledger.clone();
            if op
                .children
                .iter()
                .all(|c| matches!(c.state, ChildState::Unsent | ChildState::Cancelled))
            {
                ledger.fail_before_send(id, op.epoch, Some(reply.to_string()), at)?;
            } else {
                // A definite storage rejection proves the PUT did not create an
                // object; a lost/ambiguous response never calls FailExport.
                ledger.set_result(id, reply.to_string())?;
                ledger.record_proven_failure(id, 0, at)?;
            }
            self.ledger = ledger;
        }
        self.exports.remove(&id);
        Ok(Applied {
            changed: true,
            reply,
        })
    }

    /// Reconcile an undecided stage export. No upload can start before
    /// ExportReady is durable, so a missing result proves the export unsent.
    /// With a stored result, the stage object must be checked by retrying the
    /// same operation ID; until then the operation stays protected.
    pub(super) fn reconcile_export(
        &mut self,
        session: &str,
        _actor: U128,
        id: OperationId,
        now: i64,
    ) -> Result<Applied> {
        let at = Timestamp(now.saturating_mul(1000));
        let pending = self
            .exports
            .get(&id)
            .cloned()
            .ok_or_else(|| internal("missing export reservation"))?;
        let op = self
            .ledger
            .operation(id)
            .cloned()
            .ok_or_else(|| internal("missing export operation"))?;
        if op.state.is_decided() {
            return self.operation_rows(session, id);
        }
        if pending.result.is_none() {
            let failure = error_json(&Error::new(
                ErrorCode::CatalogVersionChanged,
                "The export was abandoned before upload.",
            ));
            let mut ledger = self.ledger.clone();
            if op.state == OperationState::Running {
                ledger.fail_before_send(id, op.epoch, Some(failure.to_string()), at)?;
            }
            self.ledger = ledger;
            self.exports.remove(&id);
            let mut r = self.operation_rows(session, id)?;
            r.changed = true;
            return Ok(r);
        }
        let changed = if op.state == OperationState::Running
            && op
                .child(0)
                .is_some_and(|c| c.state == ChildState::MaybeSent)
        {
            let mut ledger = self.ledger.clone();
            ledger.mark_unknown(id, 0, at)?;
            ledger.settle(id, at)?;
            self.ledger = ledger;
            true
        } else {
            false
        };
        Ok(Applied {
            changed,
            reply: error_json(&Error::new(
                ErrorCode::OperationOutcomeUnknown,
                "The export outcome is unknown. Retry the same operation ID to verify the stage object.",
            )),
        })
    }
}

fn export_target(plan: &ExportPlan) -> String {
    format!("export:{}", plan.file)
}
