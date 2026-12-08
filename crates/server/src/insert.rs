//! Internal engine transport used after binding in the authoritative account.
use super::*;
use shirokuma_engine::{PinnedVersion, snapshot::CommitBody};

#[derive(Deserialize)]
pub(super) struct Pin {
    namespace: String,
    table: String,
    table_uuid: String,
    snapshot_id: Option<String>,
    schema_id: i32,
    prefixes: Vec<String>,
}

#[derive(Deserialize)]
#[serde(tag = "stage", rename_all = "snake_case")]
pub(super) enum Insert {
    Inspect {
        operation: String,
        namespace: String,
        table: String,
    },
    Prepare {
        operation: String,
        request: String,
        pin: Pin,
    },
    Send {
        operation: String,
        namespace: String,
        table: String,
        table_uuid: String,
        body: String,
    },
}

fn invalid() -> ApiError {
    ApiError(EngineError::syntax("Invalid durable INSERT request."))
}

pub(super) async fn run(
    State(engine): State<Arc<Engine>>,
    Json(input): Json<Insert>,
) -> ApiResult<Response> {
    let reply = match input {
        Insert::Inspect {
            operation,
            namespace,
            table,
        } => {
            let evidence = Evidence {
                operation: parse_operation(&operation)?,
                child: 0,
            };
            let handle = engine.load(&namespace, &table).await?;
            let m = handle.metadata();
            json!({"namespace":namespace,"table":table,"table_uuid":m.uuid().to_string(),"snapshot_id":m.current_snapshot_id().map(|s|s.to_string()),"schema_id":m.current_schema_id(),"prefixes":shirokuma_engine::snapshot::write_prefixes(&handle,&evidence)})
        }
        Insert::Prepare {
            operation,
            request,
            pin,
        } => {
            let evidence = Evidence {
                operation: parse_operation(&operation)?,
                child: 0,
            };
            let req: ExecuteStatement = serde_json::from_str(&request).map_err(|_| invalid())?;
            if !shirokuma_sql::parse(&req.sql).is_ok_and(|a| a.is_insert_values())
                || req.child_id != 0
                || req
                    .operation_id
                    .as_deref()
                    .map(parse_operation)
                    .transpose()?
                    != Some(evidence.operation)
                || req.bindings.len() != 1
                || req.bindings[0].table != pin.table
                || req.bindings[0].namespace != pin.namespace
            {
                return Err(invalid());
            }
            let scope = StatementScope {
                bindings: req.bindings,
                security: req.security,
                views: req.views,
            };
            let version = PinnedVersion {
                table_uuid: pin.table_uuid,
                schema_id: pin.schema_id,
                snapshot_id: pin
                    .snapshot_id
                    .map(|s| s.parse())
                    .transpose()
                    .map_err(|_| invalid())?,
            };
            let Prepared::Write(w) = engine
                .prepare_with_lease(
                    &req.sql,
                    &scope,
                    Some(evidence),
                    Some((&version, &pin.prefixes)),
                )
                .await?
            else {
                return Err(invalid());
            };
            let rows = w.rows.ok_or_else(invalid)?;
            if w.body.is_none() && rows != 0 {
                return Err(invalid());
            }
            json!({"body": w.body.map(|b| b.to_json()), "rows": rows.to_string()})
        }
        Insert::Send {
            operation,
            namespace,
            table,
            table_uuid,
            body,
        } => {
            let evidence = Evidence {
                operation: parse_operation(&operation)?,
                child: 0,
            };
            let body = CommitBody::from_json(&body)?;
            let updates = body.updates.as_array().ok_or_else(invalid)?;
            let [add, set] = updates.as_slice() else {
                return Err(invalid());
            };
            let snap = &add["snapshot"];
            let snapshot_id = snap["snapshot-id"].as_i64().ok_or_else(invalid)?;
            let schema_id = snap["schema-id"].as_i64().ok_or_else(invalid)?;
            let handle = engine.load(&namespace, &table).await?;
            let metadata = handle.metadata();
            let manifest = format!(
                "{}/metadata/{:032x}-snap-{snapshot_id}.avro",
                metadata.location().trim_end_matches('/'),
                evidence.operation.0
            );
            let reqs = body.requirements.as_array().ok_or_else(invalid)?;
            if metadata.uuid().to_string() != table_uuid
                || snap["manifest-list"] != manifest
                || set.as_object().is_none_or(|object| object.len() != 4)
                || add["action"] != "add-snapshot"
                || snap["summary"][evidence.key()] != "insert"
                || snap["summary"]["operation"] != "append"
                || set["action"] != "set-snapshot-ref"
                || set["ref-name"] != "main"
                || set["type"] != "branch"
                || set["snapshot-id"] != snapshot_id
                || reqs.len() != 3
                || !reqs
                    .iter()
                    .any(|r| r["type"] == "assert-table-uuid" && r["uuid"] == table_uuid)
                || !reqs.iter().any(|r| {
                    r["type"] == "assert-current-schema-id" && r["current-schema-id"] == schema_id
                })
                || !reqs.iter().any(|r| {
                    r["type"] == "assert-ref-snapshot-id"
                        && r["ref"] == "main"
                        && r.get("snapshot-id").is_some()
                        && r["snapshot-id"] == snap["parent-snapshot-id"]
                })
            {
                return Err(invalid());
            }
            let response = engine.send_body(&namespace, &table, &body, None).await?;
            if (200..300).contains(&response.status) {
                json!({"kind":"committed","version":{"table_uuid":table_uuid,"schema_id":schema_id,"snapshot_id":snapshot_id}})
            } else {
                json!({"kind":"unknown"})
            }
        }
    };
    Ok(Json(reply).into_response())
}
