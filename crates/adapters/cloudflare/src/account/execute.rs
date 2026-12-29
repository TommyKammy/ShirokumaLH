//! 制御プレーンの文の実行と、操作台帳への受付・再送・確定（仕様書 §3.6）。
use super::*;

/// `Entry::Execute` / `Entry::ExecuteColumns` の適用に使う入力。
struct ExecuteCall<'a> {
    ddl_v2: bool,
    session: &'a str,
    sql: &'a str,
    operation: U128,
    seed: U128,
    now: i64,
    client_operation: bool,
    durable_columns: bool,
}

/// 文の種類から決まる、操作台帳と実行前検査の性質。
#[derive(Clone, Copy)]
struct CommandTraits {
    creates_table: bool,
    resumes: bool,
    aborts: bool,
}

/// 操作台帳の受付結果。
enum LedgerState {
    Unrecorded,
    Pending(Ledger, u32),
    Replay(Applied),
}

/// 実行後に応答を組み立て、台帳を確定するための状態。
struct OutcomeState {
    ledger_now: Timestamp,
    ledger: Option<(Ledger, u32)>,
    column_warehouse: Option<String>,
    gates_before: Vec<String>,
    identities: Vec<(ObjectId, Option<ExternalId>)>,
}

impl Account {
    pub(super) fn apply_execute(&mut self, entry: &Entry) -> Result<Applied> {
        let (Entry::ExecuteColumns {
            ddl_v2,
            session,
            sql,
            operation,
            seed,
            now,
            client_operation,
        }
        | Entry::Execute {
            ddl_v2,
            session,
            sql,
            operation,
            seed,
            now,
            client_operation,
        }) = entry
        else {
            return Err(internal("Expected EXECUTE entry"));
        };
        self.execute(ExecuteCall {
            ddl_v2: *ddl_v2,
            session: session.as_str(),
            sql: sql.as_str(),
            operation: *operation,
            seed: *seed,
            now: *now,
            client_operation: *client_operation,
            durable_columns: matches!(entry, Entry::ExecuteColumns { .. }),
        })
    }

    fn execute(&mut self, call: ExecuteCall<'_>) -> Result<Applied> {
        let analysis = parse_ddl_version(call.sql, call.ddl_v2)?;
        if analysis.route != Route::Control {
            return self.warehouse_reply(&call);
        }
        let Statement::Command(cmd) = &analysis.statement else {
            return Err(internal("invalid route"));
        };
        if let Some(session) = self.sessions.get(call.session)
            && session.read_only
            && !cmd.capabilities().is_subset_of(Capabilities::READ)
        {
            return Err(Error::new(
                ErrorCode::InsufficientPrivileges,
                "The session is read-only.",
            ));
        }
        // 台帳の時刻は、記録の形式によらず本当のマイクロ秒（エッジの `now` はミリ秒。操作IDの時刻と比べる）。
        let ledger_now = Timestamp(call.now.saturating_mul(1000));
        if let Some(applied) = self.execute_early(&call, cmd, ledger_now)? {
            return Ok(applied);
        }
        // Legacy unjournaled CREATE TABLE / column entries bypass the ledger.
        // Once such a reservation has been migrated, a same-ID resend must not
        // create a second pending object or repeat a physical change.
        if !call.durable_columns
            && matches!(
                cmd,
                Command::CreateTable { .. }
                    | Command::CreateTableLike { .. }
                    | Command::AlterColumns { .. }
            )
            && let Some(op) = self.ledger.operation(OperationId(call.operation.0))
        {
            if let Some(reply) = op
                .result
                .as_deref()
                .and_then(|r| serde_json::from_str::<Json>(r).ok())
            {
                return Ok(Applied {
                    changed: false,
                    reply,
                });
            }
            return Err(Error::new(
                ErrorCode::OperationIdConflict,
                "The operation ID is already in use.",
            ));
        }
        let traits = command_traits(cmd, call.durable_columns);
        self.check_control_admission(&call, cmd, traits)?;
        let ledger = match self.begin_control_ledger(&call, cmd, traits, ledger_now)? {
            LedgerState::Replay(applied) => return Ok(applied),
            LedgerState::Pending(ledger, epoch) => Some((ledger, epoch)),
            LedgerState::Unrecorded => None,
        };
        let identities = self.alter_user_identities(cmd)?;
        let column_warehouse = if call.durable_columns {
            let wh = self.usable_warehouse(call.session)?;
            self.check_column_target(call.session, cmd)?;
            Some(wh)
        } else {
            None
        };
        let gates_before = self.warehouse_ids(&warehouse_gates(cmd).0)?;
        let state = OutcomeState {
            ledger_now,
            ledger,
            column_warehouse,
            gates_before,
            identities,
        };
        self.run_control(&call, cmd, state)
    }

    fn warehouse_reply(&self, call: &ExecuteCall<'_>) -> Result<Applied> {
        if call.client_operation {
            return Err(Error::new(
                ErrorCode::FeatureNotSupported,
                "Operation IDs for warehouse statements are not supported yet (planned for plan 1A-04).",
            ));
        }
        let info = self.session_info(call.session)?;
        Ok(Applied {
            changed: false,
            reply: json!({
                "kind": "warehouse",
                "warehouse": info["warehouse"].clone(),
                "warehouse_id": info["warehouse_id"].clone(),
            }),
        })
    }

    /// 通常の制御操作の受付前に分岐する制御プレーンの文（ML・Stream 作成・照合・SHOW）。
    fn execute_early(
        &mut self,
        call: &ExecuteCall<'_>,
        cmd: &Command,
        ledger_now: Timestamp,
    ) -> Result<Option<Applied>> {
        if matches!(
            cmd,
            Command::CreateMlModel { .. } | Command::AlterMlModel { .. }
        ) {
            return Err(Error::new(
                ErrorCode::FeatureNotSupported,
                "ML model training requires the ML execution path.",
            ));
        }
        if matches!(cmd, Command::CreateStream { .. }) {
            return self
                .prepare_stream(call.session, call.operation, call.sql, call.seed, call.now)
                .map(Some);
        }
        if let Command::ReconcileOperation { id } = cmd {
            return self
                .reconcile_operation(call.session, id, call.now)
                .map(Some);
        }
        if let Command::ShowLimits = cmd {
            let rows = self.show_limits(call.session, ledger_now)?;
            return Ok(Some(Applied {
                changed: false,
                reply: json!({ "kind": "done", "rows": rows }),
            }));
        }
        if let Command::ShowOperations { like, id } = cmd {
            let catalog = self.catalog()?;
            let p = catalog.principal(self.session(call.session)?);
            let rows = show_operations(
                catalog,
                &p,
                &self.ledger,
                like.as_deref(),
                id.as_deref(),
                ledger_now,
            )?;
            return Ok(Some(Applied {
                changed: false,
                reply: json!({ "kind": "done", "rows": rows }),
            }));
        }
        Ok(None)
    }

    /// 操作台帳に記録しない文か、受付前に拒否する文かを確かめる。
    fn check_control_admission(
        &self,
        call: &ExecuteCall<'_>,
        cmd: &Command,
        traits: CommandTraits,
    ) -> Result<()> {
        if call.durable_columns && !matches!(cmd, Command::AlterColumns { .. }) {
            return Err(internal("Expected ALTER COLUMN"));
        }
        if !call.durable_columns
            && !self.data_intents.is_empty()
            && let Command::AlterColumns { table: name, .. } = cmd
        {
            let c = self.catalog()?;
            let s = self.session(call.session)?;
            let principal = c.principal(s);
            let table = c.resolve(
                &principal,
                shirokuma_core::kind::ObjectKind::Table,
                s.name_context(),
                &shirokuma_sql::names::object_name(name)?,
            )?;
            c.check_privilege(
                &principal,
                table,
                shirokuma_core::privilege::Privilege::Ownership,
            )?;
            self.check_physical_write(&shirokuma_sql::control::physical_table(table))?;
        }
        if traits.creates_table && call.client_operation {
            return Err(Error::new(
                ErrorCode::FeatureNotSupported,
                "Operation IDs for CREATE TABLE and column changes are not supported yet (planned for plan 1A-04).",
            ));
        }
        // RESUME とサイズの変更の結果は実体の起動で決まる（起動できなければ文はエラーで、サイズは元に戻る）。
        // ここで成功を台帳に確定すると、再送が起動の失敗を成功として返してしまうので、外の子要求を持つ操作として
        // 1A-04で台帳に入れる。
        if traits.resumes && call.client_operation {
            return Err(Error::new(
                ErrorCode::FeatureNotSupported,
                "Operation IDs for ALTER WAREHOUSE ... RESUME and WAREHOUSE_SIZE changes are not supported yet (planned for plan 1A-04).",
            ));
        }
        // ABORT ALL QUERIES はカタログを変えず、中断はウェアハウスのDOが行う。結果を台帳に確定しない。
        if traits.aborts && call.client_operation {
            return Err(Error::new(
                ErrorCode::FeatureNotSupported,
                "Operation IDs for ALTER WAREHOUSE ... ABORT ALL QUERIES are not supported.",
            ));
        }
        Ok(())
    }

    /// 状態を変える文の操作IDを受け付け、再送なら最初の結果を返す。
    fn begin_control_ledger(
        &self,
        call: &ExecuteCall<'_>,
        cmd: &Command,
        traits: CommandTraits,
        ledger_now: Timestamp,
    ) -> Result<LedgerState> {
        // 状態を変える文は、操作の台帳に記録する（CREATE TABLE はIceberg側の子要求を持つので、1A-04で）。
        if cmd.capabilities() != Capabilities::ADMIN
            || traits.creates_table
            || traits.resumes
            || traits.aborts
        {
            return Ok(LedgerState::Unrecorded);
        }
        let s = self.session(call.session)?;
        // 再送の同一性は、文とロールの文脈で決める。現在のデータベース・スキーマは含めない
        // （CREATE DATABASE・CREATE SCHEMA・現在のデータベースの DROP は、文そのものがセッションの
        // 文脈を変えるので、同じセッションからの再送が別の要求に見えてしまう）。
        // ただし列変更は名前解決の文脈が要るため、`control_request_hash` でデータベース・スキーマを含める。
        let request = OperationRequest {
            id: OperationId(call.operation.0),
            principal: principal_key(s.user),
            request_hash: control_request_hash(cmd, call.sql, s),
            kind: if call.durable_columns {
                OperationKind::SchemaChange
            } else {
                OperationKind::Control
            },
            statement: Some(statement_label(cmd)),
            target_table: None,
            expected_version: 0,
        };
        let mut working = self.ledger.control_stage(request.id);
        match working.begin(request, ledger_now) {
            Ok(Begun::Existing(op)) => {
                if call.durable_columns && !op.state.is_decided() {
                    return self
                        .pending_column_reply(call.session, op.id)
                        .map(LedgerState::Replay);
                }
                // 再送: 文を実行し直さずに、最初の結果を返す。
                let reply = op
                    .result
                    .as_deref()
                    .and_then(|r| serde_json::from_str::<Json>(r).ok())
                    .ok_or_else(|| internal("the operation has no recorded result"))?;
                Ok(LedgerState::Replay(Applied {
                    changed: false,
                    reply,
                }))
            }
            Ok(Begun::New { epoch }) => Ok(LedgerState::Pending(working, epoch)),
            // クライアントの操作IDの誤り（形・期限・時計・別の内容）は、文を実行せずに返す。
            Err(e) if call.client_operation || call.durable_columns => Err(e),
            // エッジが作った操作IDで受け付けられなければ、記録せずに実行する（古い記録の再生を壊さない）。
            Err(_) => Ok(LedgerState::Unrecorded),
        }
    }

    fn alter_user_identities(&self, cmd: &Command) -> Result<Vec<(ObjectId, Option<ExternalId>)>> {
        if !matches!(cmd, Command::AlterUser { .. }) {
            return Ok(Vec::new());
        }
        let c = self.catalog()?;
        let mut users: Vec<ObjectId> = self.sessions.values().map(|s| s.user).collect();
        users.sort_unstable();
        users.dedup();
        Ok(users
            .into_iter()
            .map(|u| (u, c.user_detail(u).map(|d| d.external_id.clone())))
            .collect())
    }

    /// Control を実行し、成功時は応答を組み立て、失敗時はセッションを戻して不成立を記録する。
    fn run_control(
        &mut self,
        call: &ExecuteCall<'_>,
        cmd: &Command,
        state: OutcomeState,
    ) -> Result<Applied> {
        let executed = {
            let catalog = self
                .catalog
                .as_mut()
                .ok_or_else(|| internal("the account is not bootstrapped"))?;
            let session = self
                .sessions
                .get_mut(call.session)
                .ok_or_else(|| Error::new(ErrorCode::ObjectNotFound, "Session does not exist."))?;
            let before_version = catalog.version();
            let before_session = session.clone();
            let mut ids = SeededIds {
                seed: call.seed.0,
                next: 0,
            };
            let outcome = Control {
                catalog,
                session,
                now: time_in(self.format, call.now),
                ids: &mut ids,
            }
            .execute(cmd, OperationId(call.operation.0));
            match outcome {
                Ok(outcome) => {
                    let changed = catalog.version() != before_version || *session != before_session;
                    Ok((outcome, changed))
                }
                Err(e) => {
                    // コアのカタログの変更は作業用の複製に対して行う（失敗したら何も変えない）。
                    // セッションも元に戻す。
                    *session = before_session;
                    Err(e)
                }
            }
        };
        match executed {
            Ok((outcome, changed)) => self.finish_outcome(call, cmd, changed, outcome, state),
            Err(e) => self.record_control_failure(call, state, e),
        }
    }

    /// クライアントの操作IDで失敗した制御操作を「不成立」として記録し、同じエラー応答を返す。
    fn record_control_failure(
        &mut self,
        call: &ExecuteCall<'_>,
        state: OutcomeState,
        error: Error,
    ) -> Result<Applied> {
        let OutcomeState {
            ledger_now, ledger, ..
        } = state;
        if let (Some((mut working, epoch)), true) = (ledger, call.client_operation) {
            // クライアントの操作IDの失敗は「不成立」として記録し、再送には同じエラーを返す。
            let reply = error_json(&error);
            working.fail_before_send(
                OperationId(call.operation.0),
                epoch,
                Some(reply.to_string()),
                ledger_now,
            )?;
            self.ledger.publish_control(working)?;
            self.ledger.purge(ledger_now);
            return Ok(Applied {
                changed: true,
                reply,
            });
        }
        Err(error)
    }

    fn finish_outcome(
        &mut self,
        call: &ExecuteCall<'_>,
        cmd: &Command,
        changed: bool,
        outcome: Outcome,
        state: OutcomeState,
    ) -> Result<Applied> {
        match outcome {
            Outcome::Done(rows) => self.finish_done(call, cmd, rows, changed, state),
            Outcome::ExecuteTask { rows, runs } => {
                self.finish_task(call, rows, runs, changed, state)
            }
            Outcome::CreateTable(pending) => self.finish_create_table(call, pending),
            Outcome::CreateStream(pending) => self.finish_create_stream(call, pending),
            Outcome::AlterColumns(pending) => self.finish_alter_columns(call, pending, state),
        }
    }

    fn finish_done(
        &mut self,
        call: &ExecuteCall<'_>,
        cmd: &Command,
        mut rows: ResultSet,
        changed: bool,
        state: OutcomeState,
    ) -> Result<Applied> {
        if matches!(
            cmd,
            Command::Show {
                kind: shirokuma_contracts::command::ShowKind::ResourceMonitors,
                ..
            }
        ) {
            Self::fill_resource_monitor_rows(
                self.catalog()?,
                &self.usage,
                &mut rows,
                time_in(self.format, call.now),
            )?;
        }
        let mut reply = json!({ "kind": "done", "rows": rows });
        {
            let catalog = self.catalog()?;
            let state = self
                .sessions
                .get(call.session)
                .ok_or_else(|| Error::new(ErrorCode::ObjectNotFound, "Session does not exist."))?;
            if matches!(cmd, Command::Show { .. }) {
                reply["show"] = json!(show_access(catalog, state, &rows)?);
            }
            // Resolve the ID in the same synchronous catalog read as the visible
            // column list. It is sent as response metadata, not a DESCRIBE column.
            if let Command::Describe {
                object_type: shirokuma_contracts::command::ObjectType::Table,
                name,
                ..
            } = cmd
            {
                let table = catalog.resolve(
                    &catalog.principal(state),
                    ObjectKind::Table,
                    state.name_context(),
                    &shirokuma_sql::names::object_name(name)?,
                )?;
                reply["rows"]["object_id"] = json!(U128(table.0));
            }
            if let Some(name) = aborted_warehouse(cmd) {
                // 中断するウェアハウスのDO（名前で引く）。`IF EXISTS` で見えない・ないウェアハウスの
                // 文は何もしないで成功するので、OPERATE を確かめ直し、通ったときだけ中断する（見えない
                // ウェアハウスの文を、名前を知るだけで中断させない）。
                let p = catalog.principal(state);
                let authorized = shirokuma_sql::names::ident(&name).ok().and_then(|n| {
                    catalog
                        .authorize_warehouse(&p, &n, shirokuma_core::privilege::Privilege::Operate)
                        .ok()
                        .map(|id| (n, id))
                });
                if let Some((_, id)) = authorized {
                    // ウェアハウスのDOはオブジェクトIDで引く（改名の後も同じDO）。
                    let id = format!("{:032x}", id.0);
                    reply["abort"] = json!([id.clone()]);
                    reply["abort_id"] = json!(id);
                }
            }
        }
        self.append_warehouse_reconciliation(cmd, state.gates_before, &mut reply)?;
        let changed = self.invalidate_moved_sessions(call.session, state.identities, changed)?;
        self.finish_ledger(
            call.operation,
            reply,
            changed,
            state.ledger,
            state.ledger_now,
        )
    }

    /// 文の前と後に、その名前だったウェアハウス（削除・置き換えで前のIDの実体を止め、作成で新しいIDの
    /// 実体を起動する）。
    fn append_warehouse_reconciliation(
        &self,
        cmd: &Command,
        gates_before: Vec<String>,
        reply: &mut Json,
    ) -> Result<()> {
        let (names, resume) = warehouse_gates(cmd);
        let mut gates = gates_before;
        for id in self.warehouse_ids(&names)? {
            if !gates.contains(&id) {
                gates.push(id);
            }
        }
        if !gates.is_empty() {
            // 実体の起動・停止を合わせるウェアハウスのDO（オブジェクトIDで引く）。
            reply["reconcile"] = json!(gates);
            if resume {
                reply["resume"] = json!(true);
            }
        }
        Ok(())
    }

    /// ALTER USER で外部IDを付け替えたら、その利用者のSQLのセッションを終える（前の外部IDの人が、
    /// 開いていたセッションで使い続けないため。ログインし直せば、新しい外部IDの人がセッションを開く）。
    fn invalidate_moved_sessions(
        &mut self,
        session: &str,
        identities: Vec<(ObjectId, Option<ExternalId>)>,
        changed: bool,
    ) -> Result<bool> {
        if identities.is_empty() {
            return Ok(changed);
        }
        let c = self.catalog()?;
        let moved: Vec<ObjectId> = identities
            .iter()
            .filter(|(u, before)| c.user_detail(*u).map(|d| &d.external_id) != before.as_ref())
            .map(|(u, _)| *u)
            .collect();
        if moved.is_empty() {
            return Ok(changed);
        }
        // 文を実行したセッションは残す（付け替えたのはその持ち主で、応答もこのセッションで作る）。
        self.sessions
            .retain(|k, s| k == session || !moved.contains(&s.user));
        Ok(true)
    }

    fn finish_task(
        &mut self,
        call: &ExecuteCall<'_>,
        rows: ResultSet,
        runs: Vec<OperationId>,
        changed: bool,
        state: OutcomeState,
    ) -> Result<Applied> {
        let mut reply = json!({ "kind": "done", "rows": rows });
        if !runs.is_empty() {
            reply["task_runs"] = json!(
                runs.iter()
                    .map(|id| format_operation_id(*id))
                    .collect::<Vec<_>>()
            );
        }
        let changed = changed || !runs.is_empty();
        self.finish_ledger(
            call.operation,
            reply,
            changed,
            state.ledger,
            state.ledger_now,
        )
    }

    /// 成功した制御操作の結果を台帳に確定する（Done と ExecuteTask の共通処理）。
    fn finish_ledger(
        &mut self,
        operation: U128,
        mut reply: Json,
        changed: bool,
        ledger: Option<(Ledger, u32)>,
        ledger_now: Timestamp,
    ) -> Result<Applied> {
        let mut changed = changed;
        if let Some((mut working, epoch)) = ledger {
            let id = OperationId(operation.0);
            reply["operation"] = json!(format_operation_id(id));
            working.finish_without_changes(id, epoch, Some(reply.to_string()), ledger_now)?;
            self.ledger.publish_control(working)?;
            self.ledger.purge(ledger_now);
            changed = true;
        }
        Ok(Applied { changed, reply })
    }

    fn remember_legacy_session(&mut self, session: &str, operation: OperationId) {
        if self.create_sessions.contains_key(&operation) {
            return;
        }
        let Some(original) = self.session(session).cloned().ok() else {
            return;
        };
        let Some(identity) = self
            .catalog()
            .ok()
            .and_then(|catalog| catalog.user_detail(original.user))
            .map(|detail| detail.external_id.clone())
        else {
            return;
        };
        self.create_sessions.insert(operation, (original, identity));
    }

    fn finish_create_table(
        &mut self,
        call: &ExecuteCall<'_>,
        pending: PendingTable,
    ) -> Result<Applied> {
        let reply = json!({
            "kind": "create_table",
            "pending": pending_json(&pending),
        });
        self.remember_legacy_session(call.session, pending.operation);
        self.gc_owned.insert(
            pending.table,
            (
                pending.namespace.clone(),
                format!("shirokuma.op.{:032x}.0", pending.operation.0),
            ),
        );
        self.pending.insert(pending.operation.0, pending);
        Ok(Applied {
            changed: true,
            reply,
        })
    }

    fn finish_create_stream(
        &mut self,
        call: &ExecuteCall<'_>,
        pending: shirokuma_sql::control::PendingStream,
    ) -> Result<Applied> {
        let reply = json!({
            "kind": "create_stream",
            "send": false,
            "pending": stream_pending_json(&pending),
            "warehouse": self.usable_warehouse(call.session)?,
        });
        self.pending_streams.insert(pending.operation.0, pending);
        Ok(Applied {
            changed: true,
            reply,
        })
    }

    fn finish_alter_columns(
        &mut self,
        call: &ExecuteCall<'_>,
        pending: PendingColumns,
        state: OutcomeState,
    ) -> Result<Applied> {
        if let (Some(wh), Some((working, _))) = (state.column_warehouse, state.ledger) {
            let reply = json!({"kind":"column_step","warehouse":wh,"pending":pending_columns_json(&pending)});
            self.ledger.publish_control(working)?;
            self.pending_columns.insert(pending.operation.0, pending);
            return Ok(Applied {
                changed: true,
                reply,
            });
        }
        self.remember_legacy_session(call.session, pending.operation);
        let reply = json!({
            "kind": "alter_columns",
            "pending": pending_columns_json(&pending),
        });
        self.pending_columns.insert(pending.operation.0, pending);
        Ok(Applied {
            changed: true,
            reply,
        })
    }
}

fn command_traits(cmd: &Command, durable_columns: bool) -> CommandTraits {
    CommandTraits {
        creates_table: matches!(
            cmd,
            Command::CreateTable { .. }
                | Command::CreateTableLike { .. }
                | Command::AlterColumns { .. } if !durable_columns
        ),
        resumes: warehouse_gates(cmd).1,
        aborts: matches!(
            cmd,
            Command::AlterWarehouse {
                change: shirokuma_contracts::command::WarehouseChange::AbortAllQueries,
                ..
            }
        ),
    }
}

fn control_request_hash(cmd: &Command, sql: &str, s: &Session) -> u128 {
    // A newly sealed copy has a fresh nonce. Compare the keyed
    // fingerprint of the original SQL on a client retry.
    let sql: &str = match cmd {
        Command::Storage { settings, .. } if let Some(creds) = &settings.credentials => {
            &creds.values["AWS_KEY_ID"]
        }
        _ => sql,
    };
    let mut key = format!("{sql}\u{0}{:?}\u{0}{:?}", s.primary_role, s.secondary_roles);
    if let Command::AlterColumns { table, .. } = cmd {
        // 列変更は名前解決のため、現在のデータベース・スキーマも同一性に含める。
        let context = (
            if table.0.len() < 3 { s.database } else { None },
            if table.0.len() == 1 { s.schema } else { None },
        );
        key.push_str(&format!("\0{context:?}"));
    }
    request_hash(key.as_bytes())
}
