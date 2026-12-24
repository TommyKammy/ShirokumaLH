//! Durable CREATE STREAM: reserve the pending catalog name, inspect the source table in the
//! warehouse, then publish with the exact source snapshot admitted by the engine.
use super::*;
use shirokuma_sql::control::{Control, Outcome, PendingStream};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamSource {
    pub table_uuid: String,
    pub snapshot_id: Option<String>,
    pub schema_id: i32,
}

pub(super) fn pending_stream_json(p: &PendingStream) -> Json {
    json!({
        "operation": format_operation_id(p.operation),
        "stream": format!("{:032x}", p.stream.0),
        "source": format!("{:032x}", p.source.0),
        "namespace": p.namespace,
        "table": p.table,
        "display": p.display,
        "append_only": p.append_only,
    })
}

fn validation_error(message: &str) -> Error {
    Error::new(ErrorCode::InvalidParameterValue, message)
}

fn decided_stream_reply(result: Option<&str>) -> Result<Json> {
    let reply: Json =
        serde_json::from_str(result.ok_or_else(|| internal("missing CREATE STREAM result"))?)
            .map_err(|_| internal("invalid CREATE STREAM result"))?;
    // Older journals stored an abandoned noticed only; replay it as a failure so
    // an edge resending the operation ID never turns it into INTERNAL_ERROR.
    if reply.get("kind").and_then(Json::as_str) == Some("abandoned") {
        return Ok(error_json(&Error::new(
            ErrorCode::CatalogVersionChanged,
            "The stream creation was abandoned before send.",
        )));
    }
    Ok(reply)
}

fn valid_failure(value: &Json) -> bool {
    value.get("code").and_then(Json::as_str).is_some()
        && value.get("sqlstate").and_then(Json::as_str).is_some()
        && value.get("message").and_then(Json::as_str).is_some()
        && value.get("status").and_then(Json::as_i64).is_some()
}

impl Account {
    pub(super) fn prepare_stream(
        &mut self,
        session: &str,
        operation: U128,
        sql: &str,
        seed: U128,
        now: i64,
    ) -> Result<Applied> {
        let id = OperationId(operation.0);
        let at = Timestamp(now.saturating_mul(1000));
        let original = self.session(session)?.clone();
        let analysis = parse(sql)?;
        let Statement::Command(cmd @ Command::CreateStream { name, source, .. }) =
            &analysis.statement
        else {
            return Err(Error::new(
                ErrorCode::FeatureNotSupported,
                "Expected CREATE STREAM.",
            ));
        };
        let context_parts = name.0.len().min(source.0.len());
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
            kind: OperationKind::Control,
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
                    decided_stream_reply(op.result.as_deref())?
                } else {
                    let pending = self
                        .pending_streams
                        .get(&operation.0)
                        .ok_or_else(|| internal("missing stream reservation"))?;
                    json!({
                        "kind": "create_stream",
                        "send": false,
                        "pending": pending_stream_json(pending),
                        "warehouse": self.usable_warehouse(session)?,
                    })
                };
                return Ok(Applied {
                    changed: false,
                    reply,
                });
            }
            Begun::New { epoch } => epoch,
        };
        let applied = (|| -> Result<Json> {
            let warehouse = self.usable_warehouse(session)?;
            let mut catalog = self.catalog()?.clone();
            let mut state = original.clone();
            let mut ids = SeededIds {
                seed: seed.0,
                next: 0,
            };
            let outcome = Control {
                catalog: &mut catalog,
                session: &mut state,
                now: self.time(now),
                ids: &mut ids,
            }
            .execute(cmd, id)?;
            match outcome {
                Outcome::CreateStream(pending) => {
                    let reply = json!({
                        "kind": "create_stream",
                        "send": true,
                        "pending": pending_stream_json(&pending),
                        "warehouse": warehouse,
                    });
                    self.catalog = Some(catalog);
                    self.pending_streams.insert(operation.0, pending);
                    Ok(reply)
                }
                Outcome::Done(rows) => {
                    let reply = json!({
                        "kind": "done",
                        "operation": format_operation_id(id),
                        "rows": rows,
                    });
                    ledger.finish_without_changes(id, epoch, Some(reply.to_string()), at)?;
                    Ok(reply)
                }
                _ => Err(internal("unexpected CREATE STREAM outcome")),
            }
        })();
        let reply = match applied {
            Ok(reply) => reply,
            Err(e) => {
                let reply = error_json(&e);
                ledger.fail_before_send(id, epoch, Some(reply.to_string()), at)?;
                reply
            }
        };
        ledger.purge(at);
        self.ledger = ledger;
        Ok(Applied {
            changed: true,
            reply,
        })
    }

    pub(super) fn abandon_stream(
        &mut self,
        session: &str,
        operation: U128,
        failure: Option<&Json>,
        now: i64,
    ) -> Result<Applied> {
        let id = OperationId(operation.0);
        let at = Timestamp(now.saturating_mul(1000));
        let principal = principal_key(self.session(session)?.user);
        // Validate the principal and target operation before touching pending names or the ledger.
        let op =
            self.ledger.operation(id).cloned().ok_or_else(|| {
                Error::new(ErrorCode::ObjectNotFound, "Operation does not exist.")
            })?;
        if op.principal != principal || op.statement.as_deref() != Some("CREATE STREAM") {
            return Err(Error::new(
                ErrorCode::OperationIdConflict,
                "Operation ID belongs to another request.",
            ));
        }
        if op.state.is_decided() {
            let reply = decided_stream_reply(op.result.as_deref())?;
            return Ok(Applied {
                changed: false,
                reply,
            });
        }
        if op.state != OperationState::Running {
            return Err(Error::new(
                ErrorCode::InvalidState,
                "The stream operation cannot be abandoned.",
            ));
        }
        let pending = self
            .pending_streams
            .get(&operation.0)
            .cloned()
            .ok_or_else(|| {
                Error::new(
                    ErrorCode::ObjectNotFound,
                    "the pending stream does not exist",
                )
            })?;
        if pending.operation != id {
            return Err(Error::new(
                ErrorCode::OperationIdConflict,
                "Operation ID belongs to another request.",
            ));
        }
        let failure_reply = if let Some(value) = failure {
            if !valid_failure(value) {
                return Err(validation_error("Invalid stream failure."));
            }
            json!({"error": value})
        } else {
            error_json(&Error::new(
                ErrorCode::CatalogVersionChanged,
                "The stream creation was abandoned before send.",
            ))
        };
        let mut ledger = self.ledger.clone();
        let mut catalog = self.catalog()?.clone();
        ledger.fail_before_send(id, op.epoch, Some(failure_reply.to_string()), at)?;
        catalog.abandon(pending.operation)?;
        self.ledger = ledger;
        self.catalog = Some(catalog);
        self.pending_streams.remove(&operation.0);
        Ok(Applied {
            changed: true,
            reply: json!({"kind":"abandoned","objects":[]}),
        })
    }

    pub(super) fn publish_stream(
        &mut self,
        session: &str,
        operation: U128,
        source: &StreamSource,
        now: i64,
    ) -> Result<Applied> {
        let id = OperationId(operation.0);
        let at = Timestamp(now.saturating_mul(1000));
        let s = self.session(session)?.clone();
        let principal = principal_key(s.user);
        // Check the ledger and principal before reading or mutating the pending reservation.
        let op =
            self.ledger.operation(id).cloned().ok_or_else(|| {
                Error::new(ErrorCode::ObjectNotFound, "Operation does not exist.")
            })?;
        if op.principal != principal || op.statement.as_deref() != Some("CREATE STREAM") {
            return Err(Error::new(
                ErrorCode::OperationIdConflict,
                "Operation ID belongs to another request.",
            ));
        }
        if op.state.is_decided() {
            let reply = decided_stream_reply(op.result.as_deref())?;
            return Ok(Applied {
                changed: false,
                reply,
            });
        }
        if op.state != OperationState::Running {
            return Err(Error::new(
                ErrorCode::InvalidState,
                "The stream operation is not running.",
            ));
        }
        let pending = self
            .pending_streams
            .get(&operation.0)
            .cloned()
            .ok_or_else(|| {
                Error::new(
                    ErrorCode::ObjectNotFound,
                    "the pending stream does not exist",
                )
            })?;
        if pending.operation != id {
            return Err(Error::new(
                ErrorCode::OperationIdConflict,
                "Operation ID belongs to another request.",
            ));
        }
        let snapshot = source
            .snapshot_id
            .as_deref()
            .map(str::parse::<i64>)
            .transpose()
            .map_err(|_| validation_error("Invalid stream source snapshot."))?;
        if source.table_uuid.is_empty()
            || !source
                .table_uuid
                .bytes()
                .all(|b| b.is_ascii_hexdigit() || b == b'-')
            || source.schema_id < 0
        {
            return Err(validation_error("Invalid stream source version."));
        }
        let mut catalog = self.catalog()?.clone();
        let mut state = s.clone();
        let mut ids = SeededIds {
            seed: id.0,
            next: 1 << 64,
        };
        let result = Control {
            catalog: &mut catalog,
            session: &mut state,
            now: self.time(now),
            ids: &mut ids,
        }
        .publish_stream(&pending, &source.table_uuid, snapshot);
        let mut ledger = self.ledger.clone();
        match result {
            Ok(rows) => {
                let reply = json!({
                    "kind": "done",
                    "operation": format_operation_id(id),
                    "rows": rows,
                });
                let epoch = ledger
                    .operation(id)
                    .ok_or_else(|| internal("missing CREATE STREAM operation"))?
                    .epoch;
                ledger.finish_without_changes(id, epoch, Some(reply.to_string()), at)?;
                self.catalog = Some(catalog);
                self.ledger = ledger;
                self.pending_streams.remove(&operation.0);
                Ok(Applied {
                    changed: true,
                    reply,
                })
            }
            Err(e) => {
                let reply = error_json(&e);
                let op = ledger
                    .operation(id)
                    .cloned()
                    .ok_or_else(|| internal("missing CREATE STREAM operation"))?;
                ledger.fail_before_send(id, op.epoch, Some(reply.to_string()), at)?;
                let mut catalog = self.catalog()?.clone();
                let _ = catalog.abandon(pending.operation);
                self.catalog = Some(catalog);
                self.ledger = ledger;
                self.pending_streams.remove(&operation.0);
                Ok(Applied {
                    changed: true,
                    reply,
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_abandoned_stream_result_replays_as_a_failure() {
        let reply = decided_stream_reply(Some(r#"{"kind":"abandoned","objects":[]}"#)).unwrap();
        assert_eq!(reply["error"]["code"], "CATALOG_VERSION_CHANGED");
    }
}
