//! Pipe execution preparation and scheduler RPCs (spec §9.8.1).

use super::*;
use shirokuma_contracts::command::CopySpec;
use shirokuma_core::operation::OperationState;
use shirokuma_core::param::Params;
use shirokuma_core::privilege::Privilege;
use shirokuma_core::session::{SecondaryRoles, Session};
use shirokuma_sql::stage::{
    ResolvedStage, StageFormat, StagePrivilege, resolve_stage, resolve_stage_format,
    revision_with_format,
};

fn single_variant_columns(columns: &[shirokuma_core::catalog::Column]) -> bool {
    columns.len() == 1
        && columns[0]
            .logical_type
            .split('(')
            .next()
            .is_some_and(|base| {
                matches!(
                    base.trim().to_ascii_uppercase().as_str(),
                    "VARIANT" | "OBJECT" | "ARRAY"
                )
            })
}

fn json_single_variant(catalog: &Catalog, table: ObjectId) -> bool {
    let columns = catalog
        .object(table)
        .and_then(|object| object.detail.columns())
        .unwrap_or(&[]);
    single_variant_columns(columns)
}

impl Account {
    pub(super) fn pipe_tick(&mut self, now: i64, selected: Option<&[U128]>) -> Result<Applied> {
        let at = self.time(now);
        let selected_ids =
            selected.map(|pipes| pipes.iter().map(|id| ObjectId(id.0)).collect::<Vec<_>>());
        let catalog = self
            .catalog
            .as_mut()
            .ok_or_else(|| internal("the account is not bootstrapped"))?;
        let before = catalog.version();
        let runs = catalog.pipe_tick_selected(at, selected_ids.as_deref())?;
        let changed = catalog.version() != before;
        Ok(Applied {
            changed,
            reply: json!({
                "kind": "done",
                "runs": runs.iter().map(|id| format_operation_id(*id)).collect::<Vec<_>>(),
            }),
        })
    }

    pub(super) fn pipe_step(
        &mut self,
        run: U128,
        action: &TaskStepAction,
        now: i64,
    ) -> Result<Applied> {
        use shirokuma_core::operation::ChildState;
        let id = OperationId(run.0);
        match action {
            TaskStepAction::Skip => Ok(Applied {
                changed: false,
                reply: json!({"kind": "done"}),
            }),
            TaskStepAction::Fail { code } => {
                // A pipe failure must only update a real pipe run, never an unrelated
                // ledger operation whose ID happens to be passed here.
                if self.catalog()?.pipe_run(id).is_none() {
                    return Err(Error::not_found("PIPE RUN"));
                }
                if self.data_intents.contains_key(&id) {
                    // A sent intent must be reconciled with its proof, never overwritten by a pipe failure.
                    return Ok(Applied {
                        changed: false,
                        reply: json!({"kind": "done"}),
                    });
                }
                let at = self.time(now);
                let mut ledger = self.ledger.clone();
                let mut catalog = self.catalog()?.clone();
                let mut changed = false;
                if let Some(op) = self.ledger.operation(id).cloned() {
                    match op.state {
                        OperationState::Failed | OperationState::EndedUnpublished => {}
                        OperationState::Committed => {
                            return Ok(Applied {
                                changed: false,
                                reply: json!({"kind": "done"}),
                            });
                        }
                        OperationState::Running
                            if op.children.iter().all(|c| {
                                matches!(c.state, ChildState::Unsent | ChildState::Cancelled)
                            }) =>
                        {
                            // Nothing was sent. Persist the failure before send so the same run cannot be reused for a new send.
                            let reason = json!({
                                "status": 409,
                                "body": {
                                    "code": code,
                                    "sqlstate": "40001",
                                    "message": format!("The pipe execution failed ({code})."),
                                }
                            })
                            .to_string();
                            ledger.fail_before_send(id, op.epoch, Some(reason), at)?;
                            ledger.release_lease(id, at)?;
                            if let Some(saved) = self.inserts.get(&id) {
                                for spec in &saved.streams {
                                    catalog.release_stream_reservation(spec.id, id)?;
                                }
                            }
                            changed = true;
                        }
                        _ => {
                            // Unsettled or possibly sent operations stay protected until reconciliation.
                            return Ok(Applied {
                                changed: false,
                                reply: json!({"kind": "done"}),
                            });
                        }
                    }
                }
                let failed = catalog.pipe_fail(id, code, at)?;
                changed |= failed;
                if changed {
                    self.ledger = ledger;
                    self.catalog = Some(catalog);
                }
                Ok(Applied {
                    changed,
                    reply: json!({"kind": "done"}),
                })
            }
        }
    }

    /// 期限の来た未実行 Pipe が実際に実行を要するか、エッジが起動前に確認するための読み取り専用問い合わせ。
    /// 定義・権限の検証は実行時と同じ経路で行い、一覧取得はエッジに任せる。
    pub(super) fn pipe_preflight(&self, now: i64) -> Result<Applied> {
        let catalog = self.catalog()?;
        let at = self.time(now);
        let mut entries = Vec::new();
        for obj in catalog.objects() {
            if obj.kind != ObjectKind::Pipe || !obj.is_active() || !catalog.is_live(obj.id) {
                continue;
            }
            let Some(detail) = catalog.pipe_detail(obj.id) else {
                continue;
            };
            if detail.paused
                || !detail.next_check_at.is_some_and(|next| next <= at)
                || catalog.pipe_running(obj.id)
            {
                continue;
            }
            let pipe = format!("{:032x}", obj.id.0);
            let schema_id = obj.parent;
            let database_id = schema_id
                .and_then(|id| catalog.object(id))
                .and_then(|o| o.parent);
            let (Some(schema_id), Some(database_id)) = (schema_id, database_id) else {
                entries.push(json!({
                    "pipe": pipe,
                    "requires_run": true,
                }));
                continue;
            };
            let resolved = self.pipe_copy_definition(
                obj.owner,
                detail.warehouse,
                database_id,
                schema_id,
                &detail.body,
                detail.table,
                detail.stage,
                detail.format,
            );
            let plan = match resolved {
                Ok((_, spec, stage, format)) => {
                    let options = &format.options;
                    if options.get("TYPE").map(String::as_str) == Some("JSON")
                        && spec.match_by == "NONE"
                        && !json_single_variant(catalog, detail.table)
                    {
                        Err(Error::new(
                            ErrorCode::FeatureNotSupported,
                            "JSON COPY requires MATCH_BY_COLUMN_NAME.",
                        ))
                    } else {
                        Ok(json!({
                            "id": U128(stage.id.0),
                            "version": stage.version,
                            "revision": stage.revision,
                            "root": stage.root,
                            "integration": stage.integration.is_some(),
                            "action": "List",
                            "local": null,
                            "path": spec.path,
                            "pattern": spec.pattern,
                            "url": stage.url,
                            "sealed": stage.sealed,
                            "overwrite": false,
                            "copy": {
                                "stamp": revision_with_format(&stage, &format),
                                "files": spec.files,
                                "options": format.options,
                                "columns": spec.columns,
                                "on_error": spec.on_error,
                                "match_by": spec.match_by,
                            },
                        }))
                    }
                }
                Err(error) => Err(error),
            };
            match plan {
                Ok(plan) => {
                    let loads = catalog
                        .loads(detail.table)
                        .iter()
                        .filter(|l| l.retained(now) && l.status != "LOAD_FAILED")
                        .map(|l| {
                            json!({
                                "location": l.location,
                                "etag": l.etag,
                                "size": l.size,
                            })
                        })
                        .collect::<Vec<_>>();
                    let target_table = shirokuma_sql::control::physical_table(detail.table);
                    let mut reserved = Vec::new();
                    for (op, other) in &self.inserts {
                        if !self
                            .ledger
                            .operation(*op)
                            .is_some_and(|o| !o.state.is_decided())
                        {
                            continue;
                        }
                        if !other
                            .pin
                            .as_ref()
                            .is_some_and(|pin| pin.table == target_table)
                        {
                            continue;
                        }
                        let Some(batch) = other.batch() else {
                            continue;
                        };
                        for file in &batch.files {
                            reserved.push(json!({
                                "location": file.location,
                                "etag": file.etag,
                                "size": file.size,
                            }));
                        }
                    }
                    entries.push(json!({
                        "pipe": pipe,
                        "plan": plan,
                        "loads": loads,
                        "reserved": reserved,
                    }));
                }
                Err(_) => entries.push(json!({
                    "pipe": pipe,
                    "requires_run": true,
                })),
            }
        }
        Ok(Applied {
            changed: false,
            reply: json!({"kind": "pipe_preflight", "pipes": entries}),
        })
    }

    pub fn pipe_pending(&self) -> Result<Json> {
        let catalog = self.catalog()?;
        Ok(json!({
            "runs": catalog
                .running_pipe_runs()
                .into_iter()
                .map(format_operation_id)
                .collect::<Vec<_>>(),
            "audits": catalog
                .pending_pipe_audits()
                .into_iter()
                .map(format_operation_id)
                .collect::<Vec<_>>(),
        }))
    }

    pub fn pipe_get(&self, run: &U128) -> Result<Json> {
        let catalog = self.catalog()?;
        let r = catalog
            .pipe_run(OperationId(run.0))
            .ok_or_else(|| Error::not_found("PIPE RUN"))?;
        let owner_name = catalog
            .object(r.owner)
            .map(|o| o.name.as_str().to_string())
            .unwrap_or_default();
        let warehouse_name = catalog
            .object(r.warehouse)
            .map(|o| o.name.as_str().to_string())
            .unwrap_or_default();
        let epoch = self
            .ledger
            .operation(r.run_id)
            .map(|op| op.epoch)
            .unwrap_or(0);
        Ok(json!({
            "run_id": format_operation_id(r.run_id),
            "query_id": format_operation_id(r.query_id),
            "state": r.state.name(),
            "error_code": r.error_code,
            "body": r.body,
            "owner": format!("{:032x}", r.owner.0),
            "owner_name": owner_name,
            "warehouse": format!("{:032x}", r.warehouse.0),
            "warehouse_name": warehouse_name,
            "profile": r.profile,
            "start_time_ms": r.started_at.0.div_euclid(1000),
            "end_time_ms": r.ended_at.map(|at| at.0.div_euclid(1000)),
            "audit_emitted": r.audit_emitted,
            "epoch": epoch,
        }))
    }

    pub fn pipe_recovery(&self, run: &U128) -> Result<Json> {
        let id = OperationId(run.0);
        let catalog = self.catalog()?;
        catalog
            .pipe_run(id)
            .ok_or_else(|| Error::not_found("PIPE RUN"))?;
        if let Some(intent) = self.data_intents.get(&id) {
            let op = self
                .ledger
                .operation(id)
                .ok_or_else(|| internal("missing pipe operation"))?;
            return Ok(json!({
                "kind": "reconcile",
                "warehouse": intent.warehouse,
                "intent": intent,
                "epoch": op.epoch,
            }));
        }
        if let Some(op) = self.ledger.operation(id) {
            if op.has_unsettled_children() || op.state == OperationState::Unknown {
                return Ok(json!({"kind": "unknown"}));
            }
            if !op.state.is_decided() {
                return Ok(json!({"kind": "continue"}));
            }
        }
        Ok(json!({"kind": "none"}))
    }

    #[allow(clippy::too_many_arguments)]
    fn pipe_copy_definition(
        &self,
        owner: ObjectId,
        warehouse: ObjectId,
        database_id: ObjectId,
        schema_id: ObjectId,
        body: &str,
        table_id: ObjectId,
        stage_id: ObjectId,
        format_id: Option<ObjectId>,
    ) -> Result<(Session, CopySpec, ResolvedStage, StageFormat)> {
        let catalog = self.catalog()?;
        let session = Session {
            user: owner,
            primary_role: owner,
            secondary_roles: SecondaryRoles::None,
            warehouse: Some(warehouse),
            database: Some(database_id),
            schema: Some(schema_id),
            role_only: true,
            fixed_role: false,
            read_only: false,
            params: Params::new(),
        };
        let roles = catalog.role_set(&catalog.principal(&session))?;
        // Creation-time object IDs must still be live. A same-name replacement has a different ID.
        for (id, kind) in [
            (warehouse, ObjectKind::Warehouse),
            (table_id, ObjectKind::Table),
            (stage_id, ObjectKind::Stage),
        ] {
            let ok = catalog
                .object(id)
                .is_some_and(|o| o.kind == kind && o.is_active() && catalog.is_live(id));
            if !ok {
                return Err(Error::not_found(kind.keyword()));
            }
        }
        if let Some(fid) = format_id {
            let ok = catalog.object(fid).is_some_and(|o| {
                o.kind == ObjectKind::FileFormat && o.is_active() && catalog.is_live(fid)
            });
            if !ok {
                return Err(Error::not_found("FILE FORMAT"));
            }
        }
        catalog.check_privilege_with(&roles, warehouse, Privilege::Usage)?;
        if !catalog.is_live(database_id) || !catalog.is_live(schema_id) {
            return Err(Error::not_found("SCHEMA"));
        }
        let analysis = parse(body)?;
        let Statement::Command(Command::CopyInto { spec }) = &analysis.statement else {
            return Err(Error::new(
                ErrorCode::FeatureNotSupported,
                "A pipe body must be COPY INTO.",
            ));
        };
        if spec.force {
            return Err(Error::new(
                ErrorCode::FeatureNotSupported,
                "FORCE is not allowed in a pipe definition.",
            ));
        }
        let table = catalog.resolve(
            &catalog.principal(&session),
            ObjectKind::Table,
            session.name_context(),
            &shirokuma_sql::names::object_name(&spec.target)?,
        )?;
        if table != table_id {
            return Err(Error::new(
                ErrorCode::CatalogVersionChanged,
                "The pipe target table was replaced.",
            ));
        }
        catalog.check_privilege_with(&roles, table, Privilege::Insert)?;
        let stage = resolve_stage(
            catalog,
            &session,
            spec.stage_kind,
            &spec.stage,
            &spec.path,
            StagePrivilege::Read,
        )?;
        if stage.id != stage_id {
            return Err(Error::new(
                ErrorCode::CatalogVersionChanged,
                "The pipe stage was replaced.",
            ));
        }
        let format = resolve_stage_format(
            catalog,
            &session,
            &stage,
            spec.format.as_ref(),
            Some(&spec.options),
        )?;
        if format.format != format_id {
            return Err(Error::new(
                ErrorCode::CatalogVersionChanged,
                "The pipe file format was replaced.",
            ));
        }
        Ok((session, (**spec).clone(), stage, format))
    }

    pub fn pipe_prepare(&self, run: &U128) -> Result<Json> {
        let id = OperationId(run.0);
        let catalog = self.catalog()?;
        let r = catalog
            .pipe_run(id)
            .filter(|r| r.state == shirokuma_core::catalog::PipeRunState::Running)
            .ok_or_else(|| Error::not_found("PIPE RUN"))?;
        let detail = catalog
            .pipe_detail(r.pipe)
            .filter(|_| catalog.is_live(r.pipe))
            .ok_or_else(|| Error::not_found("PIPE"))?
            .clone();
        self.pipe_copy_definition(
            r.owner,
            r.warehouse,
            r.database_id,
            r.schema_id,
            &r.body,
            detail.table,
            detail.stage,
            detail.format,
        )?;
        let owner_name = catalog
            .object(r.owner)
            .map(|o| o.name.as_str().to_string())
            .unwrap_or_default();
        let warehouse_name = catalog
            .object(r.warehouse)
            .map(|o| o.name.as_str().to_string())
            .unwrap_or_default();
        Ok(json!({
            "warehouse": format!("{:032x}", r.warehouse.0),
            "body": r.body,
            "owner": format!("{:032x}", r.owner.0),
            "owner_name": owner_name,
            "warehouse_name": warehouse_name,
        }))
    }
}
