//! Task の実行制御（仕様書 §9.13.2）。定義と履歴はカタログ（コア）に、実行の送信・照合は
//! DML と同じ台帳（[`Account::admit_insert`] / [`Account::record_data_proof`]）を共有する。
use super::*;
use shirokuma_core::privilege::Privilege;
use shirokuma_sql::bind::Bound;

/// 実行の記録に対する制御プレーンの操作（条件判定・認可の失敗・スキップ）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "stage", rename_all = "snake_case")]
pub enum TaskStepAction {
    Skip,
    Fail { code: String },
}

impl Account {
    /// Task の所有ロールのアカウント権限 EXECUTE TASK を、新規送信の直前に現在の状態で確かめる。
    pub(super) fn check_task_execute(&self, session: &str) -> Result<()> {
        // Pipe runs execute copy under their owner role; COPY re-checks every
        // per-object privilege during admission.
        if session.starts_with("pipe:") {
            return Ok(());
        }
        let s = self.session(session)?;
        if !s.role_only {
            return Ok(());
        }
        let catalog = self.catalog()?;
        let roles = catalog.role_set(&catalog.principal(s))?;
        if catalog.has_account_privilege(&roles, Privilege::ExecuteTask) {
            Ok(())
        } else {
            Err(Error::new(
                ErrorCode::InsufficientPrivileges,
                "The task owner role does not have EXECUTE TASK.",
            ))
        }
    }

    pub(super) fn task_tick(&mut self, now: i64) -> Result<Applied> {
        let at = self.time(now);
        let catalog = self
            .catalog
            .as_mut()
            .ok_or_else(|| internal("the account is not bootstrapped"))?;
        let before = catalog.version();
        let runs = catalog.task_tick(at)?;
        let changed = catalog.version() != before;
        Ok(Applied {
            changed,
            reply: json!({
                "kind": "done",
                "runs": runs.iter().map(|id| format_operation_id(*id)).collect::<Vec<_>>(),
            }),
        })
    }

    pub(super) fn task_step(
        &mut self,
        run: U128,
        action: &TaskStepAction,
        now: i64,
    ) -> Result<Applied> {
        use shirokuma_core::operation::ChildState;
        let id = OperationId(run.0);
        match action {
            TaskStepAction::Skip => {
                // A skip is only valid before any operation/ledger entry was created for this run.
                if self.ledger.operation(id).is_some() || self.data_intents.contains_key(&id) {
                    return Ok(Applied {
                        changed: false,
                        reply: json!({"kind": "done"}),
                    });
                }
                let mut catalog = self.catalog()?.clone();
                let changed = catalog.task_skip(id)?;
                if changed {
                    self.catalog = Some(catalog);
                }
                Ok(Applied {
                    changed,
                    reply: json!({"kind": "done"}),
                })
            }
            TaskStepAction::Fail { code } => {
                if self.data_intents.contains_key(&id) {
                    // A sent intent must be reconciled with its proof, never overwritten by a task failure.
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
                                    "message": format!("The task execution failed ({code})."),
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
                let failed = catalog.task_fail(id, code)?;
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

    /// 送信済みの実行なら、認可や WHEN をやり直す前に保存済み intent の照合だけに使う情報を返す。
    pub fn task_recovery(&self, run: &U128) -> Result<Json> {
        use shirokuma_core::operation::OperationState as State;
        let id = OperationId(run.0);
        let catalog = self.catalog()?;
        catalog.task_run_running(id)?;
        if let Some(intent) = self.data_intents.get(&id) {
            let op = self
                .ledger
                .operation(id)
                .ok_or_else(|| internal("missing task operation"))?;
            return Ok(json!({
                "kind": "reconcile",
                "warehouse": intent.warehouse,
                "intent": intent,
                "epoch": op.epoch,
            }));
        }
        if let Some(op) = self.ledger.operation(id) {
            if op.has_unsettled_children() || op.state == State::Unknown {
                return Ok(json!({"kind": "unknown"}));
            }
            if !op.state.is_decided() {
                // An admitted/prepared but unsent operation continues only after fresh authorization,
                // without re-evaluating WHEN over the already-reserved interval.
                return Ok(json!({"kind": "continue"}));
            }
        }
        Ok(json!({"kind": "none"}))
    }

    /// 実行中の Task 実行の ID（スケジューラが再開する候補）と、監査をまだ記録していない終端の実行。
    pub fn task_pending(&self) -> Result<Json> {
        let catalog = self.catalog()?;
        Ok(json!({
            "runs": catalog
                .running_task_runs()
                .into_iter()
                .map(format_operation_id)
                .collect::<Vec<_>>(),
            "audits": catalog
                .pending_task_audits()
                .into_iter()
                .map(format_operation_id)
                .collect::<Vec<_>>(),
        }))
    }

    pub fn task_get(&self, run: &U128) -> Result<Json> {
        let catalog = self.catalog()?;
        let r = catalog
            .task_run(OperationId(run.0))
            .ok_or_else(|| Error::not_found("TASK RUN"))?;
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
            "owner_name": r.owner_name,
            "warehouse": format!("{:032x}", r.warehouse.0),
            "warehouse_name": r.warehouse_name,
            "profile": r.profile,
            "start_time_ms": r.started_at.0.div_euclid(1000),
            "audit_emitted": r.audit_emitted,
            "epoch": epoch,
        }))
    }

    /// 実行前の認可と本文の束縛、WHEN の判定に必要な固定情報を返す（ウェアハウスは起動しない）。
    /// 所有者ロールだけの権限で判定し、呼び出し元の追加ロールは使わない。
    pub fn task_prepare(&self, run: &U128) -> Result<Json> {
        let id = OperationId(run.0);
        let catalog = self.catalog()?;
        let r = catalog.task_run_running(id)?;
        let session = catalog.task_session(r);
        let roles = catalog.role_set(&catalog.principal(&session))?;
        if !catalog.has_account_privilege(&roles, Privilege::ExecuteTask) {
            return Err(Error::new(
                ErrorCode::InsufficientPrivileges,
                "The task owner role does not have EXECUTE TASK.",
            ));
        }
        if !catalog.is_live(r.warehouse) {
            return Err(Error::not_found("WAREHOUSE"));
        }
        catalog.check_privilege_with(&roles, r.warehouse, Privilege::Usage)?;
        if !catalog.is_live(r.schema_id) || !catalog.is_live(r.database_id) {
            return Err(Error::not_found("SCHEMA"));
        }
        let when = if let Some(stream_id) = r.when_stream {
            let detail = catalog
                .stream_detail(stream_id)
                .filter(|_| catalog.is_live(stream_id))
                .ok_or_else(|| Error::not_found("STREAM"))?
                .clone();
            catalog.check_privilege_with(&roles, stream_id, Privilege::Select)?;
            catalog.check_privilege_with(&roles, detail.source, Privilege::Select)?;
            let source = catalog
                .object(detail.source)
                .filter(|o| o.kind == ObjectKind::Table && catalog.is_live(detail.source))
                .ok_or_else(|| Error::not_found("TABLE"))?;
            let _ = source;
            let source_snapshot = catalog.source_snapshot(&detail.source_table_uuid);
            let has_data = match source_snapshot {
                Some(latest) => latest != detail.consumed,
                // No confirmed observation yet: avoid a false negative and run.
                None => true,
            };
            json!({
                "stream_id": format!("{:032x}", stream_id.0),
                "consumed_snapshot": detail.consumed.map(|v| v.to_string()),
                "source_known": source_snapshot.is_some(),
                "source_snapshot": source_snapshot
                    .map(|s| s.map(|v| v.to_string())),
                "has_data": has_data,
            })
        } else {
            Json::Null
        };
        let analysis = parse(&r.body)?;
        if analysis.route != Route::Warehouse || !analysis.task_write(&r.body)? {
            return Err(Error::new(
                ErrorCode::FeatureNotSupported,
                "A task body must be INSERT INTO ... SELECT, INSERT INTO ... VALUES or MERGE INTO.",
            ));
        }
        let Bound::Request(request) = shirokuma_sql::bind::bind(
            catalog,
            &session,
            &analysis.statement,
            Some(uuid_string(id.0)),
        )?
        else {
            return Err(Error::new(
                ErrorCode::FeatureNotSupported,
                "A task body must be a single write statement.",
            ));
        };
        // The Native join planner emits non-consuming HAS_DATA references
        // for every upstream cursor. Skip before claiming the child write.
        let parents_pending =
            r.body.contains(" AS LH_PARENT_PENDING")
                && request.streams.iter().filter(|s| !s.from).any(|s| {
                    catalog.source_snapshot(&s.source_table_uuid) != Some(s.start_snapshot)
                });
        Ok(json!({
            "parents_pending": parents_pending,
            "warehouse": format!("{:032x}", r.warehouse.0),
            "body": r.body,
            "when": when,
        }))
    }
}
