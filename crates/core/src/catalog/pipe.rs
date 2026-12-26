//! Pipe の定義・状態・実行履歴（仕様書 §9.8.1）。
//!
//! 自動取り込みは通常の `COPY INTO` を所有ロールの権限で起動する。定義は作成時の
//! 表・ステージ・書式・ウェアハウスの ID を保持し、同名での再作成に追従しない。

use super::*;
use crate::operation::{derived_operation_id, operation_id_millis};
use crate::session::{SecondaryRoles, Session};
use alloc::string::ToString;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PipeRunState {
    Running,
    Succeeded,
    Failed,
}

impl PipeRunState {
    pub fn name(self) -> &'static str {
        match self {
            PipeRunState::Running => "RUNNING",
            PipeRunState::Succeeded => "SUCCEEDED",
            PipeRunState::Failed => "FAILED",
        }
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct PipeDetail {
    pub warehouse: ObjectId,
    pub table: ObjectId,
    pub stage: ObjectId,
    pub format: Option<ObjectId>,
    pub body: String,
    pub paused: bool,
    /// 次にステージを確認する予定時刻。
    pub next_check_at: Option<Timestamp>,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct PipeRun {
    pub run_id: OperationId,
    /// 監査・履歴に使う問い合わせID。実行ID（run_id）とは別に固定する。
    pub query_id: OperationId,
    pub pipe: ObjectId,
    pub name: String,
    pub database_name: String,
    pub schema_name: String,
    pub database_id: ObjectId,
    pub schema_id: ObjectId,
    pub owner: ObjectId,
    pub warehouse: ObjectId,
    pub body: String,
    pub scheduled_at: Timestamp,
    pub started_at: Timestamp,
    /// RUNNING から終端へ初めて遷移した時刻。再適用では上書きしない。
    pub ended_at: Option<Timestamp>,
    pub state: PipeRunState,
    pub error_code: Option<String>,
    /// 送信前に永続化するアクセスプロファイル。成功・失敗の監査に使う。
    pub profile: Option<String>,
    /// 終端の監査を記録したか。
    pub audit_emitted: bool,
}

impl Catalog {
    pub fn pipe_detail(&self, id: ObjectId) -> Option<&PipeDetail> {
        match &self.objects.get(&id)?.detail {
            Detail::Pipe(detail) => Some(detail),
            _ => None,
        }
    }

    pub fn pipe_runs(&self) -> impl Iterator<Item = &PipeRun> {
        self.pipe_runs.values()
    }

    pub fn pipe_run(&self, id: OperationId) -> Option<&PipeRun> {
        self.pipe_runs.get(&id)
    }

    pub fn pipe_running(&self, pipe: ObjectId) -> bool {
        self.pipe_runs
            .values()
            .any(|r| r.pipe == pipe && r.state == PipeRunState::Running)
    }

    /// Pipe 実行の役割だけのセッション。起動者の追加ロールは引き継がない。
    pub fn pipe_session(&self, run: &PipeRun) -> Session {
        Session {
            user: run.owner,
            primary_role: run.owner,
            secondary_roles: SecondaryRoles::None,
            warehouse: Some(run.warehouse),
            database: Some(run.database_id),
            schema: Some(run.schema_id),
            params: Params::new(),
            role_only: true,
            fixed_role: false,
            read_only: false,
        }
    }

    fn pipe_unique_run_id(&self, now: Timestamp, salt: u128, label: &[u8]) -> Result<OperationId> {
        for n in 0..1024u128 {
            let id = derived_operation_id(
                now,
                salt.wrapping_add(n.wrapping_mul(0x9e37_79b9_7f4a_7c15)),
                label,
            );
            if !self.pipe_runs.contains_key(&id) && !self.task_runs.contains_key(&id) {
                return Ok(id);
            }
        }
        Err(Error::internal("pipe run ID collision"))
    }

    fn pipe_run_snapshot(
        &self,
        pipe: ObjectId,
        detail: &PipeDetail,
        run_id: OperationId,
        scheduled_at: Timestamp,
        started_at: Timestamp,
    ) -> Result<PipeRun> {
        let pipe_obj = self
            .objects
            .get(&pipe)
            .filter(|o| o.is_active() && o.kind == ObjectKind::Pipe)
            .ok_or_else(|| Error::not_found("PIPE"))?;
        let schema_id = pipe_obj
            .parent
            .ok_or_else(|| Error::internal("pipe without schema"))?;
        let schema = self
            .objects
            .get(&schema_id)
            .filter(|o| o.is_active())
            .ok_or_else(|| Error::not_found("SCHEMA"))?;
        let database_id = schema
            .parent
            .ok_or_else(|| Error::internal("pipe schema without database"))?;
        let database = self
            .objects
            .get(&database_id)
            .filter(|o| o.is_active())
            .ok_or_else(|| Error::not_found("DATABASE"))?;
        let query_id = derived_operation_id(scheduled_at, run_id.0, b"pipe-query");
        Ok(PipeRun {
            run_id,
            query_id,
            pipe,
            name: pipe_obj.name.as_str().to_string(),
            database_name: database.name.as_str().to_string(),
            schema_name: schema.name.as_str().to_string(),
            database_id,
            schema_id,
            owner: pipe_obj.owner,
            warehouse: detail.warehouse,
            body: detail.body.clone(),
            scheduled_at,
            started_at,
            ended_at: None,
            state: PipeRunState::Running,
            error_code: None,
            profile: None,
            audit_emitted: false,
        })
    }

    /// 予定の来た Pipe を1回だけ起動し、次回確認時刻を進める。実行中の同じ Pipe は重ねない。
    pub fn pipe_tick(&mut self, now: Timestamp) -> Result<Vec<OperationId>> {
        self.pipe_tick_selected(now, None)
    }

    /// 指定した Pipe のうち、予定の来たものだけを起動する。旧形式の `pipe_tick` は
    /// `selected = None` で従来どおりすべての期限到来 Pipe を起動する。
    pub fn pipe_tick_selected(
        &mut self,
        now: Timestamp,
        selected: Option<&[ObjectId]>,
    ) -> Result<Vec<OperationId>> {
        self.transact(|c| {
            let interval = c.task_minute_micros.max(1);
            let candidates: Vec<(ObjectId, PipeDetail)> = c
                .objects
                .values()
                .filter(|o| o.is_active() && o.kind == ObjectKind::Pipe && c.is_live(o.id))
                .filter_map(|o| match &o.detail {
                    Detail::Pipe(d) => Some((o.id, d.clone())),
                    _ => None,
                })
                .filter(|(id, d)| {
                    selected.is_none_or(|pipes| pipes.contains(id))
                        && !d.paused
                        && d.next_check_at.is_some_and(|at| at <= now)
                        && !c.pipe_running(*id)
                })
                .collect();
            let mut launched = Vec::new();
            for (pipe, detail) in candidates {
                let due = detail.next_check_at.unwrap_or(now);
                let salt = (pipe.0 << 64) ^ (due.0 as u128) ^ 0x7069_7065_7469_636b;
                let run_id = c.pipe_unique_run_id(now, salt, b"pipe-check")?;
                let run = c.pipe_run_snapshot(pipe, &detail, run_id, due, now)?;
                let next = now.saturating_add(interval);
                if let Detail::Pipe(d) = &mut c.object_mut(pipe)?.detail {
                    d.next_check_at = Some(next);
                }
                c.pipe_runs.insert(run_id, run);
                launched.push(run_id);
            }
            Ok(launched)
        })
    }

    /// `ALTER PIPE ... SET PIPE_EXECUTION_PAUSED = TRUE|FALSE`。
    pub fn alter_pipe_paused(
        &mut self,
        p: &Principal,
        ctx: NameContext,
        name: &ObjectName,
        paused: bool,
        if_exists: bool,
        now: Timestamp,
    ) -> Result<bool> {
        self.transact(|c| {
            let display = Self::display(name);
            let parent = match c.resolve_parent(ObjectKind::Pipe, ctx, name) {
                Ok(parent) => parent,
                Err(e) if if_exists && e.code == ErrorCode::ObjectNotFound => return Ok(false),
                Err(e) => return Err(e),
            };
            let rs = c.role_set(p)?;
            let Some(id) = c
                .lookup(ObjectKind::Pipe, parent, name.name())
                .filter(|id| c.is_visible(rs.all(), *id))
            else {
                if if_exists {
                    return Ok(false);
                }
                return Err(Error::not_found(&display));
            };
            let qualified = c.qualified_name(id);
            if !c.holds(rs.all(), GrantTarget::Object(id), Privilege::Ownership)
                && !c.holds(rs.all(), GrantTarget::Object(id), Privilege::Operate)
            {
                return Err(Error::insufficient(Privilege::Operate.name(), &qualified));
            }
            let Detail::Pipe(detail) = &c.objects[&id].detail else {
                return Err(Error::internal("not a pipe"));
            };
            let changed = detail.paused != paused;
            if changed {
                if let Detail::Pipe(d) = &mut c.object_mut(id)?.detail {
                    d.paused = paused;
                    d.next_check_at = if paused { None } else { Some(now) };
                }
                c.bump_object_version(id);
            }
            Ok(changed)
        })
    }

    pub fn pipe_succeed(&mut self, run_id: OperationId, now: Timestamp) -> Result<bool> {
        self.transact(|c| {
            let Some(run) = c.pipe_runs.get_mut(&run_id) else {
                return Ok(false);
            };
            if run.state == PipeRunState::Running {
                run.state = PipeRunState::Succeeded;
                run.error_code = None;
                run.ended_at = Some(if now < run.started_at {
                    run.started_at
                } else {
                    now
                });
                Ok(true)
            } else {
                Ok(false)
            }
        })
    }

    pub fn pipe_fail(&mut self, run_id: OperationId, code: &str, now: Timestamp) -> Result<bool> {
        self.transact(|c| {
            let Some(run) = c.pipe_runs.get_mut(&run_id) else {
                return Ok(false);
            };
            if run.state == PipeRunState::Running {
                run.state = PipeRunState::Failed;
                run.error_code = Some(code.to_string());
                run.ended_at = Some(if now < run.started_at {
                    run.started_at
                } else {
                    now
                });
                Ok(true)
            } else {
                Ok(false)
            }
        })
    }

    /// 送信前に、実行のアクセスプロファイルを記録する（再送・再起動でも同じものを使う）。
    pub fn pipe_set_profile(&mut self, run_id: OperationId, profile: &str) -> Result<bool> {
        self.transact(|c| {
            let run = c
                .pipe_runs
                .get_mut(&run_id)
                .ok_or_else(|| Error::not_found("PIPE RUN"))?;
            if let Some(existing) = &run.profile {
                if existing != profile {
                    return Err(Error::new(
                        ErrorCode::CatalogVersionChanged,
                        "The pipe access profile changed.",
                    ));
                }
                return Ok(false);
            }
            run.profile = Some(profile.to_string());
            Ok(true)
        })
    }

    /// 終端の監査を記録し終えた実行に印を付ける（再起動後に重ねて記録しない）。
    pub fn pipe_audit_emitted(&mut self, run_id: OperationId) -> Result<bool> {
        self.transact(|c| {
            let Some(run) = c.pipe_runs.get_mut(&run_id) else {
                return Ok(false);
            };
            if run.audit_emitted {
                return Ok(false);
            }
            if !matches!(run.state, PipeRunState::Succeeded | PipeRunState::Failed) {
                return Ok(false);
            }
            run.audit_emitted = true;
            Ok(true)
        })
    }

    /// 監査をまだ記録していない終端の実行（成功・失敗でプロファイルのあるもの）。
    pub fn pending_pipe_audits(&self) -> Vec<OperationId> {
        self.pipe_runs
            .iter()
            .filter(|(_, run)| {
                matches!(run.state, PipeRunState::Succeeded | PipeRunState::Failed)
                    && !run.audit_emitted
                    && run.profile.is_some()
            })
            .map(|(id, _)| *id)
            .collect()
    }

    /// 実行中の Pipe 実行の run ID（古い順）。
    pub fn running_pipe_runs(&self) -> Vec<OperationId> {
        let mut runs: Vec<&PipeRun> = self
            .pipe_runs
            .values()
            .filter(|r| r.state == PipeRunState::Running)
            .collect();
        runs.sort_by_key(|r| (r.scheduled_at.0, r.run_id.0));
        runs.into_iter().map(|r| r.run_id).collect()
    }

    pub fn pipe_run_millis(run: &PipeRun) -> Option<i64> {
        operation_id_millis(run.run_id)
    }

    /// 履歴を見せてよいか（所有者・MONITOR・OPERATE、またはアカウントの MONITOR EXECUTION）。
    /// Task の履歴と同じく、削除済みで所有者でも監視者でもない Pipe の履歴は見せない。
    pub fn pipe_run_visible(&self, run: &PipeRun, roles: &RoleSet) -> bool {
        if roles.contains(run.owner)
            || self.has_account_privilege(roles, Privilege::MonitorExecution)
        {
            return true;
        }
        if !self.is_live(run.pipe) {
            return false;
        }
        self.holds(
            roles.all(),
            GrantTarget::Object(run.pipe),
            Privilege::Monitor,
        ) || self.holds(
            roles.all(),
            GrantTarget::Object(run.pipe),
            Privilege::Operate,
        )
    }
}
