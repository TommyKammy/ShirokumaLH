//! Internal engine transport used after binding in the authoritative account.
use super::*;
use shirokuma_engine::{PinnedVersion, snapshot::CommitBody};

#[derive(Deserialize)]
pub(super) struct Pin {
    #[serde(default)]
    ranges: std::collections::BTreeMap<String, shirokuma_engine::context::SequenceBlock>,
    /// Supplied by the account after rechecking the frozen DML binding.
    #[serde(default)]
    string_limits: Vec<(u32, u32)>,
    namespace: String,
    table: String,
    table_uuid: String,
    snapshot_id: Option<String>,
    schema_id: i32,
    prefixes: Vec<String>,
    input: Option<Box<InsertInput>>,
}

#[derive(Deserialize)]
struct InsertInput {
    request: String,
    plan: String,
}

#[derive(Deserialize)]
#[serde(tag = "stage", rename_all = "snake_case")]
pub(super) enum Insert {
    CheckCtasMappings {
        plan: String,
    },
    PrepareCtas {
        #[serde(flatten)]
        execution: Execution,
        operation: String,
        plan: String,
        pin: Pin,
    },
    PlanCtas {
        #[serde(flatten)]
        execution: Execution,
        request: String,
    },
    Inspect {
        request: Option<String>,
        #[serde(flatten)]
        execution: Execution,
        operation: String,
        namespace: String,
        table: String,
    },
    Prepare {
        copy: Option<shirokuma_engine::engine::CopyRead>,
        #[serde(flatten)]
        execution: Execution,
        operation: String,
        request: String,
        pin: Pin,
    },
    Send {
        statement: Option<String>,
        operation: String,
        namespace: String,
        table: String,
        table_uuid: String,
        body: String,
    },
}

#[derive(Deserialize)]
pub(super) struct Execution {
    query_id: Option<String>,
    timeout_ms: Option<u64>,
    queue_timeout_ms: Option<u64>,
}

impl Execution {
    async fn run<T: Send + 'static>(
        self,
        state: &AppState,
        work: impl std::future::Future<Output = Result<T, EngineError>> + Send + 'static,
    ) -> ApiResult<T> {
        let cancel = self
            .query_id
            .as_ref()
            .map(|id| state.running.register(id).ok_or_else(cancelled))
            .transpose()?;
        let _finish = Finish(&state.running, self.query_id);
        prepare_task(work, self.queue_timeout_ms, self.timeout_ms, cancel).await
    }
}

fn invalid() -> ApiError {
    ApiError(EngineError::syntax("Invalid durable INSERT request."))
}

pub(super) async fn run(
    State(state): State<AppState>,
    Json(input): Json<Insert>,
) -> ApiResult<Response> {
    let mut hidden = false;
    run_bound(state, input, &mut hidden)
        .await
        .map_err(|e| protected_error(e, hidden))
}

async fn run_bound(state: AppState, input: Insert, hidden: &mut bool) -> ApiResult<Response> {
    let engine = Arc::clone(&state.engine);
    let reply = match input {
        Insert::CheckCtasMappings { plan } => {
            let plan: shirokuma_engine::engine::CtasPlan =
                serde_json::from_str(&plan).map_err(|_| invalid())?;
            *hidden = plan.scope.security.protected_function;
            json!(plan.mapping_access_current(&engine).await?)
        }
        Insert::PrepareCtas {
            execution,
            operation,
            plan,
            pin,
        } => {
            let evidence = Evidence {
                operation: parse_operation(&operation)?,
                child: 1,
            };
            let mut plan: shirokuma_engine::engine::CtasPlan =
                serde_json::from_str(&plan).map_err(|_| invalid())?;
            *hidden = plan.scope.security.protected_function;
            plan.scope.security.ranges = pin.ranges;
            let body = execution
                .run(&state, async move {
                    engine
                        .prepare_ctas_data(
                            &plan,
                            &pin.namespace,
                            &pin.table,
                            &pin.table_uuid,
                            &pin.prefixes,
                            evidence,
                        )
                        .await
                })
                .await?;
            json!({"body":body.to_json()})
        }
        Insert::PlanCtas { execution, request } => {
            let req: ExecuteStatement = serde_json::from_str(&request).map_err(|_| invalid())?;
            *hidden = req.security.protected_function;
            let scope = StatementScope {
                bindings: req.bindings,
                views: req.views,
                security: req.security,
            };
            let plan = execution
                .run(
                    &state,
                    async move { engine.plan_ctas(req.sql, scope).await },
                )
                .await?;
            json!({"request":request,"plan":serde_json::to_string(&plan).map_err(|_|invalid())?,"columns":plan.columns})
        }
        Insert::Inspect {
            request,
            execution,
            operation,
            namespace,
            table,
        } => {
            let evidence = Evidence {
                operation: parse_operation(&operation)?,
                child: 0,
            };
            let inspection = if let Some(request) = request {
                let req: ExecuteStatement =
                    serde_json::from_str(&request).map_err(|_| invalid())?;
                *hidden = req.security.protected_function;
                Some((request, req))
            } else {
                None
            };
            execution
                .run(&state, async move {
                    // Only SELECT inspection enters the query queue. Hold its permit
                    // across both destination lookup and recursive input pinning.
                    let _ticket = if inspection.is_some() {
                        Some(shirokuma_engine::runtime::admit().await)
                    } else {
                        None
                    };
                    shirokuma_engine::cancel::admitted();
                    let handle = engine.load(&namespace, &table).await?;
                    let metadata = handle.metadata();
                    let mut reply = json!({
                        "namespace": namespace, "table": table, "table_uuid": metadata.uuid().to_string(),
                        "snapshot_id": metadata.current_snapshot_id().map(|s| s.to_string()),
                        "schema_id": metadata.current_schema_id(),
                        "prefixes": shirokuma_engine::snapshot::write_prefixes(&handle, &evidence)
                    });
                    if let Some((request,req)) = inspection {
                        let version = PinnedVersion { table_uuid: metadata.uuid().to_string(), schema_id: metadata.current_schema_id(), snapshot_id: metadata.current_snapshot_id() };
                        let scope = StatementScope { bindings: req.bindings, views: req.views, security: req.security };
                        let plan = engine.plan_frozen_dml(req.sql, scope, &version).await?;
                        reply["input"] = json!({"request":request,"plan":serde_json::to_string(&plan).map_err(|_| EngineError::internal("Invalid INSERT plan"))?});
                    }
                    Ok(reply)
                })
                .await?
        }
        Insert::Prepare {
            copy,
            execution,
            operation,
            request,
            pin,
        } => {
            let evidence = Evidence {
                operation: parse_operation(&operation)?,
                child: 0,
            };
            let req: ExecuteStatement = serde_json::from_str(&request).map_err(|_| invalid())?;
            *hidden = req.security.protected_function;
            let analysis = shirokuma_sql::parse(&req.sql).map_err(|_| invalid())?;
            let frozen = analysis.is_merge()
                || analysis.is_overwrite()
                || analysis.is_insert_select()
                || analysis.is_simple_delete()
                || analysis.is_simple_update();
            if !(analysis.is_insert_values() || analysis.is_truncate() || frozen)
                || frozen != pin.input.is_some()
                || req.child_id != 0
                || req
                    .operation_id
                    .as_deref()
                    .map(parse_operation)
                    .transpose()?
                    != Some(evidence.operation)
                || req.bindings.is_empty()
                || (!frozen && req.bindings.len() != 1)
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
            let mut scope = if let Some(input) = pin.input {
                let plan: shirokuma_engine::engine::CtasPlan =
                    serde_json::from_str(&input.plan).map_err(|_| invalid())?;
                if input.request != request
                    || plan.sql != req.sql
                    || !plan.matches_dml_scope(&scope)
                {
                    return Err(invalid());
                }
                plan.scope
            } else {
                scope
            };
            scope.security.ranges = pin.ranges;
            scope.bindings[0].string_limits = pin.string_limits;
            let version = PinnedVersion {
                table_uuid: pin.table_uuid,
                schema_id: pin.schema_id,
                snapshot_id: pin
                    .snapshot_id
                    .map(|s| s.parse())
                    .transpose()
                    .map_err(|_| invalid())?,
            };
            if let Some(copy) = copy {
                if !analysis.is_insert_select() {
                    return Err(invalid());
                }
                let (body, report) = execution
                    .run(&state, async move {
                        engine
                            .prepare_copy(&scope, evidence, &version, &pin.prefixes, copy)
                            .await
                    })
                    .await?;
                return Ok(
                    Json(json!({"body":body.map(|b|b.to_json()),"rows":report})).into_response()
                );
            }
            let Prepared::Write(w) = execution
                .run(&state, async move {
                    engine
                        .prepare_with_lease(
                            &req.sql,
                            &scope,
                            Some(evidence),
                            Some((&version, &pin.prefixes)),
                        )
                        .await
                })
                .await?
            else {
                return Err(invalid());
            };
            if analysis.is_truncate() {
                if w.rows.is_some() {
                    return Err(invalid());
                }
                return Ok(Json(json!({"body":w.body.map(|b| b.to_json()), "status":shirokuma_core::operation::STATEMENT_SUCCEEDED})).into_response());
            }
            let rows = w.rows.ok_or_else(invalid)?;
            if w.body.is_none() && rows != 0 {
                return Err(invalid());
            }
            let result = w
                .merge_counts
                .map_or_else(|| rows.to_string(), |counts| json!(counts).to_string());
            json!({"body": w.body.map(|b| b.to_json()), "rows": result})
        }
        Insert::Send {
            statement,
            operation,
            namespace,
            table,
            table_uuid,
            body,
        } => {
            let evidence = Evidence {
                operation: parse_operation(&operation)?,
                child: u32::from(statement.as_deref() == Some("CTAS")),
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
            let summary = &snap["summary"];
            let valid_change = match statement.as_deref().unwrap_or("INSERT") {
                "CTAS" => {
                    summary[evidence.key()] == "ctas"
                        && summary["operation"] == "append"
                        && snap["parent-snapshot-id"].is_null()
                }
                "COPY INTO" => {
                    summary[evidence.key()] == "copy"
                        && summary["operation"] == "append"
                        && summary["shirokuma.copy.files"].is_string()
                }
                "MERGE" | "INSERT OVERWRITE" => {
                    let marker = if statement.as_deref() == Some("MERGE") {
                        "merge"
                    } else {
                        "insert-overwrite"
                    };
                    summary[evidence.key()] == marker
                        && matches!(
                            summary["operation"].as_str(),
                            Some("append" | "delete" | "overwrite")
                        )
                }
                "INSERT" => summary[evidence.key()] == "insert" && summary["operation"] == "append",
                "UPDATE" => {
                    summary[evidence.key()] == "update"
                        && snap["parent-snapshot-id"].is_i64()
                        && summary["operation"] == "overwrite"
                        && ["deleted-data-files", "added-data-files"]
                            .iter()
                            .all(|&field| {
                                summary[field]
                                    .as_str()
                                    .and_then(|n| n.parse::<u64>().ok())
                                    .is_some_and(|n| n > 0)
                            })
                }
                "DELETE" => {
                    summary[evidence.key()] == "delete"
                        && snap["parent-snapshot-id"].is_i64()
                        && summary["deleted-data-files"]
                            .as_str()
                            .and_then(|n| n.parse::<u64>().ok())
                            .is_some_and(|n| n > 0)
                        && matches!(summary["operation"].as_str(), Some("delete" | "overwrite"))
                }
                "TRUNCATE" => {
                    summary[evidence.key()] == "truncate"
                        && matches!(summary["operation"].as_str(), Some("delete" | "append"))
                        && summary["added-data-files"] == "0"
                        && summary["added-records"] == "0"
                        && summary["added-files-size"] == "0"
                }
                _ => false,
            };
            if metadata.uuid().to_string() != table_uuid
                || snap["manifest-list"] != manifest
                || set.as_object().is_none_or(|object| object.len() != 4)
                || add["action"] != "add-snapshot"
                || !valid_change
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
