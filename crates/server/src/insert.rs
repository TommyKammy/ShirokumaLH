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
    PrepareWapWrite {
        #[serde(flatten)]
        execution: Execution,
        operation: String,
        request: String,
        pin: Pin,
        branch: String,
    },
    PrepareWapPublish {
        #[serde(flatten)]
        execution: Execution,
        operation: String,
        namespace: String,
        table: String,
        pin: Pin,
        branch: String,
        table_uuid: String,
        schema_id: i32,
        candidate_snapshot: String,
        base_snapshot: Option<String>,
    },
    PrepareWapDiscard {
        #[serde(flatten)]
        execution: Execution,
        operation: String,
        namespace: String,
        table: String,
        table_uuid: String,
        branch: String,
        candidate_snapshot: String,
    },
    AuditWap {
        #[serde(flatten)]
        execution: Execution,
        operation: String,
        namespace: String,
        table: String,
        table_uuid: String,
        branch: String,
        snapshot_id: String,
    },
    SendWap {
        operation: String,
        kind: String,
        namespace: String,
        table: String,
        table_uuid: String,
        branch: String,
        body: String,
    },
    ReconcileWap {
        #[serde(flatten)]
        execution: Execution,
        kind: String,
        operation: String,
        namespace: String,
        table: String,
        table_uuid: String,
        branch: String,
        base_snapshot: Option<String>,
        candidate_snapshot: Option<String>,
    },
    PrepareCtas {
        #[serde(flatten)]
        execution: Execution,
        operation: String,
        plan: String,
        pin: Pin,
        #[serde(default)]
        target: Option<String>,
    },
    PlanCtas {
        #[serde(flatten)]
        execution: Execution,
        request: String,
    },
    Inspect {
        #[serde(default)]
        preview: bool,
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
            .map(|id| {
                state
                    .running
                    .register(id)
                    .map_err(|reason| ApiError(cancelled(reason)))
            })
            .transpose()?;
        let _finish = Finish(&state.running, self.query_id);
        prepare_task(work, self.queue_timeout_ms, self.timeout_ms, cancel).await
    }
}

fn invalid() -> ApiError {
    ApiError(EngineError::syntax("Invalid durable INSERT request."))
}

fn set_default_sort_order_id(update: &serde_json::Value) -> Option<i64> {
    let object = update.as_object()?;
    (object.len() == 2 && update["action"] == "set-default-sort-order")
        .then(|| update["sort-order-id"].as_i64())
        .flatten()
}

fn valid_add_sort_order(update: &serde_json::Value) -> bool {
    let Some(object) = update.as_object() else {
        return false;
    };
    if object.len() != 2 || update["action"] != "add-sort-order" {
        return false;
    }
    let Some(order) = update
        .get("sort-order")
        .and_then(serde_json::Value::as_object)
    else {
        return false;
    };
    if order.len() != 2
        || !order
            .get("order-id")
            .and_then(serde_json::Value::as_i64)
            .is_some_and(|id| id > 0)
    {
        return false;
    }
    let Some(fields) = order.get("fields").and_then(serde_json::Value::as_array) else {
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
                    .and_then(serde_json::Value::as_i64)
                    .is_some_and(|id| id > 0)
                && field.get("transform").and_then(serde_json::Value::as_str) == Some("identity")
                && field.get("direction").and_then(serde_json::Value::as_str) == Some("asc")
                && field.get("null-order").and_then(serde_json::Value::as_str)
                    == Some("nulls-first")
        })
}

fn valid_maintenance_updates(statement: &str, updates: &[serde_json::Value]) -> bool {
    match statement {
        "COMPACT" => updates.len() == 2,
        "DROP CLUSTERING KEY" => {
            updates.len() == 3 && set_default_sort_order_id(&updates[2]) == Some(0)
        }
        "CLUSTER BY" => match updates.len() {
            3 => set_default_sort_order_id(&updates[2]).is_some_and(|id| id > 0),
            4 => {
                valid_add_sort_order(&updates[2])
                    && set_default_sort_order_id(&updates[3]) == Some(-1)
            }
            _ => false,
        },
        _ => false,
    }
}

/// 書き込みのアクセスプロファイルから、実際に書いた列名を取り出す。
fn wap_access_columns(access: Option<&str>) -> Vec<String> {
    let Some(access) = access else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(access) else {
        return Vec::new();
    };
    value["modified"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|object| object["columns"].as_array())
        .flatten()
        .filter_map(|column| column["columnName"].as_str())
        .map(str::to_string)
        .collect()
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
        Insert::PrepareWapWrite {
            execution,
            operation,
            request,
            pin,
            branch,
        } => {
            let evidence = Evidence {
                operation: parse_operation(&operation)?,
                child: 0,
            };
            let req: ExecuteStatement = serde_json::from_str(&request).map_err(|_| invalid())?;
            *hidden = req.security.protected_function;
            let mut scope = StatementScope {
                bindings: req.bindings,
                streams: req.streams,
                stages: req.stages,
                views: req.views,
                security: req.security,
            };
            scope.security.ranges = pin.ranges;
            let base_snapshot = pin
                .snapshot_id
                .as_deref()
                .map(|s| s.parse::<i64>().map_err(|_| invalid()))
                .transpose()?;
            if pin.table_uuid.is_empty()
                || pin.schema_id < 0
                || pin.prefixes.is_empty()
                || pin.prefixes.iter().any(String::is_empty)
                || pin.input.is_some()
                || pin.namespace.is_empty()
                || pin.table.is_empty()
            {
                return Err(invalid());
            }
            let target = shirokuma_engine::wap::WapWriteTarget {
                table_uuid: pin.table_uuid.clone(),
                base_snapshot,
                schema_id: pin.schema_id,
                prefixes: pin.prefixes.clone(),
                branch: branch.clone(),
            };
            let engine = Arc::clone(&engine);
            let (body, snapshot_id, rows, access) = execution
                .run(&state, async move {
                    engine
                        .prepare_wap_write_target(&req.sql, &scope, evidence, &target)
                        .await
                })
                .await?;
            json!({
                "body": body.to_json(),
                "snapshot_id": snapshot_id.to_string(),
                "rows": rows.to_string(),
                "columns": wap_access_columns(access.as_deref()),
            })
        }
        Insert::PrepareWapPublish {
            execution,
            operation,
            namespace,
            table,
            pin,
            branch,
            table_uuid,
            schema_id,
            candidate_snapshot,
            base_snapshot,
        } => {
            let evidence = Evidence {
                operation: parse_operation(&operation)?,
                child: 0,
            };
            let candidate: i64 = candidate_snapshot.parse().map_err(|_| invalid())?;
            let base = base_snapshot
                .as_deref()
                .map(|s| s.parse::<i64>().map_err(|_| invalid()))
                .transpose()?;
            if table_uuid.is_empty()
                || pin.table_uuid != table_uuid
                || pin.namespace != namespace
                || pin.table != table
                || pin.schema_id != schema_id
                || pin.snapshot_id.as_deref() != base_snapshot.as_deref()
                || pin.prefixes.is_empty()
                || pin.prefixes.iter().any(String::is_empty)
            {
                return Err(invalid());
            }
            let req = shirokuma_engine::wap::WapPublishRequest {
                table_uuid: table_uuid.clone(),
                schema_id,
                branch: branch.clone(),
                candidate_snapshot: candidate,
                base_snapshot: base,
                evidence,
            };
            let engine = Arc::clone(&engine);
            let prepared = execution
                .run(&state, async move {
                    engine.prepare_wap_publish(&namespace, &table, &req).await
                })
                .await?;
            json!({
                "body": prepared.body.to_json(),
                "snapshot_id": prepared.snapshot_id.to_string(),
                "timestamp_ms": prepared.timestamp_ms,
            })
        }
        Insert::PrepareWapDiscard {
            execution,
            operation,
            namespace,
            table,
            table_uuid,
            branch,
            candidate_snapshot,
        } => {
            let _ = parse_operation(&operation)?;
            let candidate: i64 = candidate_snapshot.parse().map_err(|_| invalid())?;
            let body = execution
                .run(&state, async move {
                    engine
                        .prepare_wap_discard(&namespace, &table, &table_uuid, &branch, candidate)
                        .await
                })
                .await?;
            json!({"body": body.to_json()})
        }
        Insert::AuditWap {
            execution,
            operation,
            namespace,
            table,
            table_uuid,
            branch,
            snapshot_id,
        } => {
            let _ = parse_operation(&operation)?;
            let snapshot: i64 = snapshot_id.parse().map_err(|_| invalid())?;
            let rows = execution
                .run(&state, async move {
                    engine
                        .wap_audit_count(&namespace, &table, &table_uuid, &branch, snapshot)
                        .await
                })
                .await?;
            json!({"rows": rows.to_string()})
        }
        Insert::SendWap {
            operation,
            kind,
            namespace,
            table,
            table_uuid,
            branch,
            body,
        } => {
            let evidence = Evidence {
                operation: parse_operation(&operation)?,
                child: 0,
            };
            let body = CommitBody::from_json(&body)?;
            let handle = engine.load(&namespace, &table).await?;
            let metadata = handle.metadata();
            let reqs = body.requirements.as_array().ok_or_else(invalid)?;
            let updates = body.updates.as_array().ok_or_else(invalid)?;
            if metadata.uuid().to_string() != table_uuid
                || !reqs
                    .iter()
                    .any(|r| r["type"] == "assert-table-uuid" && r["uuid"] == table_uuid)
            {
                return Err(invalid());
            }
            let key = evidence.key();
            let valid =
                match kind.as_str() {
                    "write" => {
                        let snapshot = updates
                            .iter()
                            .find(|u| u["action"] == "add-snapshot")
                            .map(|u| &u["snapshot"])
                            .ok_or_else(invalid)?;
                        let set = updates
                            .iter()
                            .find(|u| u["action"] == "set-snapshot-ref")
                            .ok_or_else(invalid)?;
                        let snapshot_id = snapshot["snapshot-id"].as_i64().ok_or_else(invalid)?;
                        snapshot["summary"][&key] == "wap"
                            && snapshot["summary"]["operation"] == "append"
                            && set["ref-name"] == branch
                            && set["type"] == "branch"
                            && set["snapshot-id"] == snapshot_id
                            && reqs.iter().any(|r| {
                                r["type"] == "assert-ref-snapshot-id"
                                    && r["ref"] == "main"
                                    && r.get("snapshot-id").is_some()
                            })
                            && reqs.iter().any(|r| {
                                r["type"] == "assert-ref-snapshot-id"
                                    && r["ref"] == branch
                                    && r["snapshot-id"].is_null()
                            })
                            && !updates.iter().any(|u| {
                                u["action"] == "set-snapshot-ref" && u["ref-name"] == "main"
                            })
                    }
                    "publish" => {
                        let snapshot = updates
                            .iter()
                            .find(|u| u["action"] == "add-snapshot")
                            .map(|u| &u["snapshot"])
                            .ok_or_else(invalid)?;
                        let snapshot_id = snapshot["snapshot-id"].as_i64().ok_or_else(invalid)?;
                        let set_main = updates.iter().any(|u| {
                            u["action"] == "set-snapshot-ref"
                                && u["ref-name"] == "main"
                                && u["snapshot-id"] == snapshot_id
                        });
                        let remove_branch = updates.iter().any(|u| {
                            u["action"] == "remove-snapshot-ref" && u["ref-name"] == branch
                        });
                        let remove_candidate = updates.iter().any(|u| {
                            u["action"] == "remove-snapshots"
                                && u["snapshot-ids"].as_array().is_some_and(|a| !a.is_empty())
                        });
                        snapshot["summary"][&key] == "wap-publish"
                            && snapshot["summary"]["operation"] == "append"
                            && set_main
                            && remove_branch
                            && remove_candidate
                            && reqs.iter().any(|r| {
                                r["type"] == "assert-ref-snapshot-id" && r["ref"] == "main"
                            })
                            && reqs.iter().any(|r| {
                                r["type"] == "assert-ref-snapshot-id"
                                    && r["ref"] == branch
                                    && r["snapshot-id"].is_i64()
                            })
                    }
                    "discard" => {
                        updates.iter().any(|u| {
                            u["action"] == "remove-snapshot-ref" && u["ref-name"] == branch
                        }) && updates.iter().any(|u| {
                            u["action"] == "remove-snapshots"
                                && u["snapshot-ids"].as_array().is_some_and(|a| !a.is_empty())
                        }) && !updates
                            .iter()
                            .any(|u| u["action"] == "set-snapshot-ref" && u["ref-name"] == "main")
                            && !updates.iter().any(|u| u["action"] == "add-snapshot")
                    }
                    _ => false,
                };
            if !valid {
                return Err(invalid());
            }
            let outcome = engine.send_wap(&namespace, &table, &body).await?;
            match outcome {
                shirokuma_engine::CommitOutcome::Committed => json!({"kind": "committed"}),
                shirokuma_engine::CommitOutcome::Rejected => json!({"kind": "rejected"}),
                shirokuma_engine::CommitOutcome::Unknown => json!({"kind": "unknown"}),
            }
        }
        Insert::ReconcileWap {
            execution,
            kind,
            operation,
            namespace,
            table,
            table_uuid,
            branch,
            base_snapshot,
            candidate_snapshot,
        } => {
            let evidence = Evidence {
                operation: parse_operation(&operation)?,
                child: 0,
            };
            let base = base_snapshot
                .as_deref()
                .map(|s| s.parse::<i64>().map_err(|_| invalid()))
                .transpose()?;
            let candidate = candidate_snapshot
                .as_deref()
                .map(|s| s.parse::<i64>().map_err(|_| invalid()))
                .transpose()?;
            let proof = execution
                .run(&state, async move {
                    let bad =
                        || shirokuma_engine::EngineError::syntax("Invalid durable INSERT request.");
                    match kind.as_str() {
                        "write" => {
                            engine
                                .reconcile_wap_write(
                                    &namespace,
                                    &table,
                                    &table_uuid,
                                    &branch,
                                    base,
                                    evidence,
                                )
                                .await
                        }
                        "publish" => {
                            let candidate = candidate.ok_or_else(bad)?;
                            engine
                                .reconcile_wap_publish(
                                    &namespace,
                                    &table,
                                    &table_uuid,
                                    &branch,
                                    candidate,
                                    base,
                                    evidence,
                                )
                                .await
                        }
                        "discard" => {
                            let candidate = candidate.ok_or_else(bad)?;
                            engine
                                .reconcile_wap_discard(
                                    &namespace,
                                    &table,
                                    &table_uuid,
                                    &branch,
                                    candidate,
                                )
                                .await
                        }
                        _ => Err(bad()),
                    }
                })
                .await?;
            json!({"proof": serde_json::to_string(&proof).map_err(|_| EngineError::internal("Invalid WAP proof"))?})
        }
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
            target,
        } => {
            let evidence = Evidence {
                operation: parse_operation(&operation)?,
                child: 1,
            };
            let mut plan: shirokuma_engine::engine::CtasPlan =
                serde_json::from_str(&plan).map_err(|_| invalid())?;
            *hidden = plan.scope.security.protected_function;
            plan.scope.security.ranges = pin.ranges;
            let (body, access) = execution
                .run(&state, async move {
                    engine
                        .prepare_ctas_data_with_access(
                            &plan,
                            &pin.namespace,
                            &pin.table,
                            &pin.table_uuid,
                            &pin.prefixes,
                            target.as_deref(),
                            evidence,
                        )
                        .await
                })
                .await?;
            let profile = access
                .and_then(|a| access_profile(Some(r#"{"route":"warehouse"}"#.into()), Some(&a)));
            let mut reply = json!({"body":body.to_json()});
            if let Some(profile) = profile {
                reply["profile"] = json!(profile);
            }
            reply
        }
        Insert::PlanCtas { execution, request } => {
            let req: ExecuteStatement = serde_json::from_str(&request).map_err(|_| invalid())?;
            *hidden = req.security.protected_function;
            let scope = StatementScope {
                bindings: req.bindings,
                streams: req.streams,
                stages: req.stages,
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
            preview,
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
                        let scope = StatementScope {
                            bindings: req.bindings,
                            streams: req.streams,
                            stages: req.stages,
                            views: req.views,
                            security: req.security,
                        };
                        let plan = engine.plan_frozen_dml(req.sql, scope, &version).await?;
                        if preview {
                            let _ = engine.preview_update(&handle, &plan, evidence).await;
                        }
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
            let maintaining = req
                .sql
                .strip_prefix(shirokuma_engine::engine::MAINTAIN_PREFIX)
                .is_some();
            let analysis = if maintaining {
                None
            } else {
                Some(shirokuma_sql::parse(&req.sql).map_err(|_| invalid())?)
            };
            let frozen = analysis.as_ref().is_some_and(|analysis| {
                analysis.is_merge()
                    || analysis.is_overwrite()
                    || analysis.is_insert_select()
                    || analysis.is_simple_delete()
                    || analysis.is_simple_update()
            });
            if !(maintaining
                || analysis.as_ref().is_some_and(|analysis| {
                    analysis.is_insert_values() || analysis.is_truncate() || frozen
                }))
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
                streams: req.streams,
                stages: req.stages,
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
                if !analysis
                    .as_ref()
                    .is_some_and(|analysis| analysis.is_insert_select())
                {
                    return Err(invalid());
                }
                let (body, report, access) = execution
                    .run(&state, async move {
                        engine
                            .prepare_copy_with_access(
                                &scope,
                                evidence,
                                &version,
                                &pin.prefixes,
                                copy,
                            )
                            .await
                    })
                    .await?;
                let profile = access.and_then(|a| {
                    access_profile(Some(r#"{"route":"warehouse"}"#.into()), Some(&a))
                });
                let mut reply = json!({"body":body.map(|b|b.to_json()),"rows":report});
                if let Some(profile) = profile {
                    reply["profile"] = json!(profile);
                }
                return Ok(Json(reply).into_response());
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
            let access = w.access.clone();
            let profile = access
                .and_then(|a| access_profile(Some(r#"{"route":"warehouse"}"#.into()), Some(&a)));
            if maintaining
                || analysis
                    .as_ref()
                    .is_some_and(|analysis| analysis.is_truncate())
            {
                if w.rows.is_some() || (maintaining && w.body.is_none()) {
                    return Err(invalid());
                }
                let mut reply = json!({"body":w.body.map(|b| b.to_json()), "status":shirokuma_core::operation::STATEMENT_SUCCEEDED});
                if let Some(profile) = profile {
                    reply["profile"] = json!(profile);
                }
                return Ok(Json(reply).into_response());
            }
            let rows = w.rows.ok_or_else(invalid)?;
            if w.body.is_none() && rows != 0 {
                return Err(invalid());
            }
            let result = w
                .merge_counts
                .map_or_else(|| rows.to_string(), |counts| json!(counts).to_string());
            let mut reply = json!({"body": w.body.map(|b| b.to_json()), "rows": result});
            if let Some(profile) = profile {
                reply["profile"] = json!(profile);
            }
            reply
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
            let maintenance = matches!(
                statement.as_deref(),
                Some("CLUSTER BY" | "DROP CLUSTERING KEY" | "COMPACT")
            );
            if updates.len() < 2 || (!maintenance && updates.len() != 2) {
                return Err(invalid());
            }
            if maintenance
                && !valid_maintenance_updates(statement.as_deref().unwrap_or_default(), updates)
            {
                return Err(invalid());
            }
            let add = &updates[0];
            let set = &updates[1];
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
                "CLUSTER BY" => {
                    summary[evidence.key()] == "cluster" && summary["operation"] == "replace"
                }
                "DROP CLUSTERING KEY" => {
                    summary[evidence.key()] == "uncluster" && summary["operation"] == "replace"
                }
                "COMPACT" => {
                    summary[evidence.key()] == "compact" && summary["operation"] == "replace"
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

#[cfg(test)]
mod wap_tests {
    use super::*;
    use serde_json::{Value, json};

    fn pin() -> Value {
        json!({
            "namespace": "d_00000000000000000000000000000001",
            "table": "t_00000000000000000000000000000002",
            "table_uuid": "00000000-0000-4000-8000-000000000003",
            "snapshot_id": null,
            "schema_id": 0,
            "prefixes": ["warehouse/data/x", "warehouse/metadata/x"]
        })
    }

    #[test]
    fn wap_insert_stages_deserialize_from_the_edge_protocol() {
        let operation = "0192a000-0000-7000-8000-000000000001";
        let pin = pin();
        let cases = [
            (
                "prepare_wap_write",
                json!({
                    "stage": "prepare_wap_write",
                    "query_id": operation,
                    "operation": operation,
                    "request": "{}",
                    "pin": pin,
                    "branch": "wap_00000000000000000000000000000001"
                }),
            ),
            (
                "prepare_wap_publish",
                json!({
                    "stage": "prepare_wap_publish",
                    "operation": operation,
                    "namespace": "d_1",
                    "table": "t_2",
                    "pin": pin,
                    "branch": "wap_1",
                    "table_uuid": "00000000-0000-4000-8000-000000000003",
                    "schema_id": 0,
                    "candidate_snapshot": "100",
                    "base_snapshot": null
                }),
            ),
            (
                "prepare_wap_discard",
                json!({
                    "stage": "prepare_wap_discard",
                    "operation": operation,
                    "namespace": "d_1",
                    "table": "t_2",
                    "table_uuid": "00000000-0000-4000-8000-000000000003",
                    "branch": "wap_1",
                    "candidate_snapshot": "100"
                }),
            ),
            (
                "audit_wap",
                json!({
                    "stage": "audit_wap",
                    "operation": operation,
                    "namespace": "d_1",
                    "table": "t_2",
                    "table_uuid": "00000000-0000-4000-8000-000000000003",
                    "branch": "wap_1",
                    "snapshot_id": "100"
                }),
            ),
            (
                "send_wap",
                json!({
                    "stage": "send_wap",
                    "operation": operation,
                    "kind": "write",
                    "namespace": "d_1",
                    "table": "t_2",
                    "table_uuid": "00000000-0000-4000-8000-000000000003",
                    "branch": "wap_1",
                    "body": "{}"
                }),
            ),
            (
                "reconcile_wap",
                json!({
                    "stage": "reconcile_wap",
                    "operation": operation,
                    "kind": "publish",
                    "namespace": "d_1",
                    "table": "t_2",
                    "table_uuid": "00000000-0000-4000-8000-000000000003",
                    "branch": "wap_1",
                    "base_snapshot": null,
                    "candidate_snapshot": "100"
                }),
            ),
        ];
        for (stage, body) in cases {
            let input: Insert =
                serde_json::from_value(body).unwrap_or_else(|e| panic!("{stage}: {e}"));
            let matched = matches!(
                input,
                Insert::PrepareWapWrite { .. }
                    | Insert::PrepareWapPublish { .. }
                    | Insert::PrepareWapDiscard { .. }
                    | Insert::AuditWap { .. }
                    | Insert::SendWap { .. }
                    | Insert::ReconcileWap { .. }
            );
            assert!(matched, "{stage}");
        }
    }
}

#[cfg(test)]
mod maintenance_tests {
    use super::*;
    use serde_json::json;

    fn snapshot_updates(extras: Vec<serde_json::Value>) -> Vec<serde_json::Value> {
        let mut updates = vec![
            json!({"action": "add-snapshot", "snapshot": {}}),
            json!({"action": "set-snapshot-ref", "ref-name": "main"}),
        ];
        updates.extend(extras);
        updates
    }

    #[test]
    fn maintenance_commit_updates_only_accept_the_fixed_shapes() {
        let compact = snapshot_updates(vec![]);
        assert!(valid_maintenance_updates("COMPACT", &compact));
        assert!(!valid_maintenance_updates(
            "COMPACT",
            &snapshot_updates(vec![
                json!({"action": "set-default-sort-order", "sort-order-id": 0})
            ])
        ));
        let uncluster = snapshot_updates(vec![
            json!({"action": "set-default-sort-order", "sort-order-id": 0}),
        ]);
        assert!(valid_maintenance_updates("DROP CLUSTERING KEY", &uncluster));
        assert!(!valid_maintenance_updates(
            "DROP CLUSTERING KEY",
            &snapshot_updates(vec![
                json!({"action": "set-default-sort-order", "sort-order-id": 1})
            ])
        ));
        assert!(!valid_maintenance_updates(
            "DROP CLUSTERING KEY",
            &snapshot_updates(vec![
                json!({"action": "add-sort-order", "sort-order": {"order-id": 1}}),
                json!({"action": "set-default-sort-order", "sort-order-id": 0}),
            ])
        ));

        let add = json!({
            "action": "add-sort-order",
            "sort-order": {
                "order-id": 2,
                "fields": [{
                    "source-id": 1,
                    "transform": "identity",
                    "direction": "asc",
                    "null-order": "nulls-first"
                }]
            }
        });
        let cluster_new = snapshot_updates(vec![
            add.clone(),
            json!({"action": "set-default-sort-order", "sort-order-id": -1}),
        ]);
        assert!(valid_maintenance_updates("CLUSTER BY", &cluster_new));
        let cluster_existing = snapshot_updates(vec![
            json!({"action": "set-default-sort-order", "sort-order-id": 2}),
        ]);
        assert!(valid_maintenance_updates("CLUSTER BY", &cluster_existing));

        let bad_direction = snapshot_updates(vec![
            json!({
                "action": "add-sort-order",
                "sort-order": {
                    "order-id": 2,
                    "fields": [{
                        "source-id": 1,
                        "transform": "identity",
                        "direction": "desc",
                        "null-order": "nulls-first"
                    }]
                }
            }),
            json!({"action": "set-default-sort-order", "sort-order-id": -1}),
        ]);
        assert!(!valid_maintenance_updates("CLUSTER BY", &bad_direction));
        let bad_existing = snapshot_updates(vec![
            json!({"action": "set-default-sort-order", "sort-order-id": 0}),
        ]);
        assert!(!valid_maintenance_updates("CLUSTER BY", &bad_existing));
        let wrong_default_id = snapshot_updates(vec![
            add,
            json!({"action": "set-default-sort-order", "sort-order-id": 2}),
        ]);
        assert!(!valid_maintenance_updates("CLUSTER BY", &wrong_default_id));
    }
}
