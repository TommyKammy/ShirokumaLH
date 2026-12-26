//! Task の定義・状態・実行履歴（仕様書 §9.13.2）。
//!
//! Task の実行は、制御プレーンの記録に残る不変の台帳（Account）が行う。ここでは定義の検証、
//! 予定時刻の計算、実行（run）の記録と可視性の判定だけを持つ。時刻とIDは外から渡す。

use super::*;
use crate::operation::{derived_operation_id, operation_id_millis};
use crate::session::{SecondaryRoles, Session};
use alloc::string::ToString;

/// Task の有効・停止。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TaskState {
    Suspended,
    Resumed,
}

/// Task の実行の状態（`TASK_HISTORY` の STATE）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TaskRunState {
    Running,
    Succeeded,
    Failed,
    Skipped,
}

impl TaskRunState {
    pub fn name(self) -> &'static str {
        match self {
            TaskRunState::Running => "RUNNING",
            TaskRunState::Succeeded => "SUCCEEDED",
            TaskRunState::Failed => "FAILED",
            TaskRunState::Skipped => "SKIPPED",
        }
    }
}

/// 実行のきっかけ。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TaskTrigger {
    Scheduled,
    Manual,
    Child,
}

/// Task の定義。実行時に使うスナップショットは実行の記録（[`TaskRun`]）に写すので、
/// 定義を DROP しても未決着の実行と履歴は残る。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct TaskDetail {
    pub warehouse: ObjectId,
    /// 分単位の間隔。`None` は予定による起動をしない（手動の根か子）。
    pub schedule_minutes: Option<u32>,
    /// 先行 Task（同じスキーマ・同じ所有ロール）。根は `None`。
    pub parent: Option<ObjectId>,
    /// `WHEN SYSTEM$STREAM_HAS_DATA(...)` の Stream。
    pub when_stream: Option<ObjectId>,
    /// Task の本文（単一の INSERT ... SELECT / VALUES）。
    pub body: String,
    pub state: TaskState,
    /// RESUME 後の次回の予定時刻（未設定なら予定なし）。
    pub next_run_at: Option<Timestamp>,
}

/// 1回の実行の記録。定義のスナップショットを持つ（DROP 後も履歴と未決着の実行を守る）。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct TaskRun {
    pub run_id: OperationId,
    /// 監査と実行に使う問い合わせID。実行IDとは別に、記録の再生でも同じ値にする。
    pub query_id: OperationId,
    pub task: ObjectId,
    /// 依存系列の根（Task定義がDROPされた後も同じ系列の重複を防ぐ）。
    pub root: ObjectId,
    pub name: String,
    pub database_name: String,
    pub schema_name: String,
    pub database_id: ObjectId,
    pub schema_id: ObjectId,
    pub owner: ObjectId,
    pub owner_name: String,
    pub warehouse: ObjectId,
    pub warehouse_name: String,
    /// 本文の未修飾の表を解決するデータベース・スキーマ。
    pub body: String,
    pub when_stream: Option<ObjectId>,
    pub scheduled_at: Timestamp,
    pub started_at: Timestamp,
    pub state: TaskRunState,
    pub error_code: Option<String>,
    pub parent_run: Option<OperationId>,
    pub trigger: TaskTrigger,
    /// 送信前に永続化するアクセスプロファイル。成功・失敗の監査に使う。
    pub profile: Option<String>,
    /// 終端の監査を記録したか。
    pub audit_emitted: bool,
}

impl Catalog {
    pub fn task_detail(&self, id: ObjectId) -> Option<&TaskDetail> {
        match &self.objects.get(&id)?.detail {
            Detail::Task(detail) => Some(detail),
            _ => None,
        }
    }

    pub fn task_runs(&self) -> impl Iterator<Item = &TaskRun> {
        self.task_runs.values()
    }

    pub fn task_run(&self, id: OperationId) -> Option<&TaskRun> {
        self.task_runs.get(&id)
    }

    /// 同じ Task の実行が進行中（結果不明を含む）か。
    pub fn task_running(&self, task: ObjectId) -> bool {
        self.task_runs
            .values()
            .any(|r| r.task == task && r.state == TaskRunState::Running)
    }

    fn task_is_ancestor_or_self(&self, ancestor: ObjectId, task: ObjectId) -> bool {
        let mut cur = Some(task);
        let mut seen = alloc::collections::BTreeSet::new();
        while let Some(id) = cur {
            if id == ancestor {
                return true;
            }
            if !seen.insert(id) {
                break;
            }
            cur = self.objects.get(&id).and_then(|o| match &o.detail {
                Detail::Task(d) => d.parent,
                _ => None,
            });
        }
        false
    }

    fn task_root_of(&self, task: ObjectId) -> ObjectId {
        let mut cur = task;
        let mut seen = alloc::collections::BTreeSet::new();
        while seen.insert(cur) {
            match self.objects.get(&cur).and_then(|o| match &o.detail {
                Detail::Task(d) => d.parent,
                _ => None,
            }) {
                Some(parent) => cur = parent,
                None => break,
            }
        }
        cur
    }

    /// 同じ依存系列（祖先・子孫、または根なら根を共有する系列全体）に実行中のものがあるか。
    /// 子・孫の実行中や結果不明の間に親の手動・定期実行を重ねない。
    pub fn task_series_running(&self, task: ObjectId) -> bool {
        let target_root = self.task_root_of(task);
        let target_is_root = target_root == task;
        self.task_runs.values().any(|r| {
            r.state == TaskRunState::Running
                && ((target_is_root && r.root == target_root)
                    || self.task_is_ancestor_or_self(r.task, task)
                    || self.task_is_ancestor_or_self(task, r.task))
        })
    }

    fn unique_run_id(&self, now: Timestamp, salt: u128, label: &[u8]) -> Result<OperationId> {
        for n in 0..1024u128 {
            let id = derived_operation_id(
                now,
                salt.wrapping_add(n.wrapping_mul(0x9e37_79b9_7f4a_7c15)),
                label,
            );
            if !self.task_runs.contains_key(&id) {
                return Ok(id);
            }
        }
        Err(Error::internal("task run ID collision"))
    }

    /// Task 実行の役割だけのセッション。起動者の追加ロールは引き継がない。
    pub fn task_session(&self, run: &TaskRun) -> Session {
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

    fn task_run_snapshot(
        &self,
        task: ObjectId,
        detail: &TaskDetail,
        run_id: OperationId,
        (scheduled_at, started_at): (Timestamp, Timestamp),
        parent_run: Option<OperationId>,
        trigger: TaskTrigger,
    ) -> Result<TaskRun> {
        let task_obj = self
            .objects
            .get(&task)
            .filter(|o| o.is_active() && o.kind == ObjectKind::Task)
            .ok_or_else(|| Error::not_found("TASK"))?;
        let schema_id = task_obj
            .parent
            .ok_or_else(|| Error::internal("task without schema"))?;
        let schema = self
            .objects
            .get(&schema_id)
            .filter(|o| o.is_active())
            .ok_or_else(|| Error::not_found("SCHEMA"))?;
        let database_id = schema
            .parent
            .ok_or_else(|| Error::internal("task schema without database"))?;
        let database = self
            .objects
            .get(&database_id)
            .filter(|o| o.is_active())
            .ok_or_else(|| Error::not_found("DATABASE"))?;
        let owner_name = self
            .objects
            .get(&task_obj.owner)
            .map(|o| o.name.as_str().to_string())
            .unwrap_or_default();
        let warehouse_name = self
            .objects
            .get(&detail.warehouse)
            .map(|o| o.name.as_str().to_string())
            .unwrap_or_default();
        let query_id = derived_operation_id(started_at, run_id.0, b"task-query");
        Ok(TaskRun {
            run_id,
            query_id,
            task,
            root: self.task_root_of(task),
            name: task_obj.name.as_str().to_string(),
            database_name: database.name.as_str().to_string(),
            schema_name: schema.name.as_str().to_string(),
            database_id,
            schema_id,
            owner: task_obj.owner,
            owner_name,
            warehouse: detail.warehouse,
            warehouse_name,
            body: detail.body.clone(),
            when_stream: detail.when_stream,
            scheduled_at,
            started_at,
            state: TaskRunState::Running,
            error_code: None,
            parent_run,
            trigger,
            profile: None,
            audit_emitted: false,
        })
    }

    /// 予定された Task を見て、期限の来た根を1回だけ起動し、次回を未来の予定時刻に進める。
    /// 遅延して複数回分が過ぎていても1回にまとめる。実行中の同じ Task は重ねない。
    pub fn task_tick(&mut self, now: Timestamp) -> Result<Vec<OperationId>> {
        self.transact(|c| {
            let candidates: Vec<(ObjectId, TaskDetail)> = c
                .objects
                .values()
                .filter(|o| o.kind == ObjectKind::Task && c.is_live(o.id))
                .filter_map(|o| match &o.detail {
                    Detail::Task(d) => Some((o.id, d.clone())),
                    _ => None,
                })
                .filter(|(id, d)| {
                    d.state == TaskState::Resumed
                        && d.schedule_minutes.is_some()
                        && d.next_run_at.is_some_and(|at| at <= now)
                        && !c.task_series_running(*id)
                })
                .collect();
            let mut launched = Vec::new();
            for (task, detail) in candidates {
                let Some(minutes) = detail.schedule_minutes else {
                    continue;
                };
                let interval = i64::from(minutes.max(1))
                    .saturating_mul(c.task_minute_micros)
                    .max(1);
                let due = detail.next_run_at.unwrap_or(now);
                let salt = (task.0 << 64) ^ (due.0 as u128) ^ 0x7461_736b_7469_636b;
                let run_id = c.unique_run_id(now, salt, b"task-schedule")?;
                let run = c.task_run_snapshot(
                    task,
                    &detail,
                    run_id,
                    (due, now),
                    None,
                    TaskTrigger::Scheduled,
                )?;
                let next = match due.0.checked_add(interval) {
                    Some(first) if first > now.0 => Timestamp(first),
                    Some(_) => {
                        let steps = now.0.saturating_sub(due.0) / interval;
                        let steps = steps.saturating_add(1);
                        due.saturating_add(interval.saturating_mul(steps))
                    }
                    None => Timestamp(i64::MAX),
                };
                if let Detail::Task(d) = &mut c.object_mut(task)?.detail {
                    d.next_run_at = Some(next);
                }
                c.task_runs.insert(run_id, run);
                launched.push(run_id);
            }
            Ok(launched)
        })
    }

    fn task_access(
        &self,
        p: &Principal,
        ctx: NameContext,
        kind: ObjectKind,
        name: &ObjectName,
    ) -> Result<Option<(ObjectId, RoleSet)>> {
        let rs = self.role_set(p)?;
        let parent = match self.resolve_parent(kind, ctx, name) {
            Ok(parent) => parent,
            Err(e) if e.code == ErrorCode::ObjectNotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let Some(id) = self
            .lookup(kind, parent, name.name())
            .filter(|id| self.is_visible(rs.all(), *id))
        else {
            return Ok(None);
        };
        if let Some(schema) = parent {
            self.check_privilege_with(&rs, schema, Privilege::Usage)?;
        }
        Ok(Some((id, rs)))
    }

    /// `ALTER TASK name RESUME|SUSPEND`。OWNERSHIP か OPERATE（親スキーマの USAGE）が要る。
    pub fn alter_task_state(
        &mut self,
        p: &Principal,
        ctx: NameContext,
        name: &ObjectName,
        resume: bool,
        if_exists: bool,
        now: Timestamp,
    ) -> Result<bool> {
        self.transact(|c| {
            let display = Self::display(name);
            let Some((id, rs)) = c.task_access(p, ctx, ObjectKind::Task, name)? else {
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
            let Detail::Task(detail) = &c.objects[&id].detail else {
                return Err(Error::internal("not a task"));
            };
            let detail = detail.clone();
            let mut changed = false;
            if resume {
                if detail.state != TaskState::Resumed {
                    let next = detail.schedule_minutes.map(|m| {
                        now.saturating_add(i64::from(m).saturating_mul(c.task_minute_micros))
                    });
                    if let Detail::Task(d) = &mut c.object_mut(id)?.detail {
                        d.state = TaskState::Resumed;
                        d.next_run_at = next;
                    }
                    c.bump_object_version(id);
                    changed = true;
                } else if detail.schedule_minutes.is_some() && detail.next_run_at.is_none() {
                    let minutes = detail.schedule_minutes.unwrap_or(1);
                    let next =
                        now.saturating_add(i64::from(minutes).saturating_mul(c.task_minute_micros));
                    if let Detail::Task(d) = &mut c.object_mut(id)?.detail {
                        d.next_run_at = Some(next);
                    }
                    changed = true;
                }
            } else if detail.state != TaskState::Suspended || detail.next_run_at.is_some() {
                if let Detail::Task(d) = &mut c.object_mut(id)?.detail {
                    d.state = TaskState::Suspended;
                    d.next_run_at = None;
                }
                c.bump_object_version(id);
                changed = true;
            }
            Ok(changed)
        })
    }

    /// `EXECUTE TASK name`。根だけを1回起動する。停止中でも予定は有効にしない。
    pub fn start_manual_task(
        &mut self,
        p: &Principal,
        ctx: NameContext,
        name: &ObjectName,
        run_id: OperationId,
        now: Timestamp,
    ) -> Result<OperationId> {
        self.transact(|c| {
            let display = Self::display(name);
            let Some((id, rs)) = c.task_access(p, ctx, ObjectKind::Task, name)? else {
                return Err(Error::not_found(&display));
            };
            let qualified = c.qualified_name(id);
            if !c.holds(rs.all(), GrantTarget::Object(id), Privilege::Ownership)
                && !c.holds(rs.all(), GrantTarget::Object(id), Privilege::Operate)
            {
                return Err(Error::insufficient(Privilege::Operate.name(), &qualified));
            }
            let Detail::Task(detail) = &c.objects[&id].detail else {
                return Err(Error::internal("not a task"));
            };
            if detail.parent.is_some() {
                return Err(Error::new(
                    ErrorCode::InvalidParameterValue,
                    "A child task cannot be executed directly. Execute its root task.",
                ));
            }
            if c.task_series_running(id) {
                return Err(Error::new(
                    ErrorCode::CommitConflict,
                    "The task series is already running.",
                ));
            }
            if c.task_runs.contains_key(&run_id) {
                return Err(Error::new(
                    ErrorCode::OperationIdConflict,
                    "Task run ID is already in use.",
                ));
            }
            let detail = detail.clone();
            let run =
                c.task_run_snapshot(id, &detail, run_id, (now, now), None, TaskTrigger::Manual)?;
            c.task_runs.insert(run_id, run);
            Ok(run_id)
        })
    }

    /// 実行の記録を返す。なければ `None`。
    pub fn task_run_running(&self, run_id: OperationId) -> Result<&TaskRun> {
        self.task_runs
            .get(&run_id)
            .filter(|r| r.state == TaskRunState::Running)
            .ok_or_else(|| Error::not_found("TASK RUN"))
    }

    pub fn task_skip(&mut self, run_id: OperationId) -> Result<bool> {
        self.transact(|c| {
            let run = c
                .task_runs
                .get_mut(&run_id)
                .ok_or_else(|| Error::not_found("TASK RUN"))?;
            if run.state == TaskRunState::Running {
                run.state = TaskRunState::Skipped;
                run.error_code = None;
                run.audit_emitted = true;
                Ok(true)
            } else {
                Ok(false)
            }
        })
    }

    pub fn task_fail(&mut self, run_id: OperationId, code: &str) -> Result<bool> {
        self.transact(|c| {
            let run = c
                .task_runs
                .get_mut(&run_id)
                .ok_or_else(|| Error::not_found("TASK RUN"))?;
            if run.state == TaskRunState::Running {
                run.state = TaskRunState::Failed;
                run.error_code = Some(code.to_string());
                Ok(true)
            } else {
                Ok(false)
            }
        })
    }

    /// 送信前に、実行のアクセスプロファイルを記録する（再送・再起動でも同じものを使う）。
    /// 失敗の記録はプロファイルがない場合に経路だけの印を付ける。スキップには監査を出さない。
    pub fn task_set_profile(&mut self, run_id: OperationId, profile: &str) -> Result<bool> {
        self.transact(|c| {
            let run = c
                .task_runs
                .get_mut(&run_id)
                .ok_or_else(|| Error::not_found("TASK RUN"))?;
            if let Some(existing) = &run.profile {
                if existing != profile {
                    return Err(Error::new(
                        ErrorCode::CatalogVersionChanged,
                        "The task access profile changed.",
                    ));
                }
                return Ok(false);
            }
            if run.state == TaskRunState::Skipped {
                return Ok(false);
            }
            run.profile = Some(profile.to_string());
            Ok(true)
        })
    }

    /// 終端の監査を記録し終えた実行に印を付ける（再起動後に重ねて記録しない）。
    pub fn task_audit_emitted(&mut self, run_id: OperationId) -> Result<bool> {
        self.transact(|c| {
            let Some(run) = c.task_runs.get_mut(&run_id) else {
                return Ok(false);
            };
            if run.audit_emitted {
                return Ok(false);
            }
            if !matches!(run.state, TaskRunState::Succeeded | TaskRunState::Failed) {
                return Ok(false);
            }
            run.audit_emitted = true;
            Ok(true)
        })
    }

    /// 監査をまだ記録していない終端の実行（成功・失敗でプロファイルのあるもの）。
    pub fn pending_task_audits(&self) -> Vec<OperationId> {
        self.task_runs
            .iter()
            .filter(|(_, run)| {
                matches!(run.state, TaskRunState::Succeeded | TaskRunState::Failed)
                    && !run.audit_emitted
                    && run.profile.is_some()
            })
            .map(|(id, _)| *id)
            .collect()
    }

    /// 出力のコミットが確定した Task 実行を成功にし、有効な子 Task の実行を同じ変更で作る。
    pub fn task_succeed(
        &mut self,
        run_id: OperationId,
        now: Timestamp,
    ) -> Result<Vec<OperationId>> {
        self.transact(|c| {
            let Some(run) = c.task_runs.get(&run_id).cloned() else {
                return Ok(Vec::new());
            };
            if run.state != TaskRunState::Running {
                return Ok(Vec::new());
            }
            if let Some(entry) = c.task_runs.get_mut(&run_id) {
                entry.state = TaskRunState::Succeeded;
                entry.error_code = None;
            }
            let children: Vec<(ObjectId, TaskDetail)> = c
                .objects
                .values()
                .filter(|o| o.kind == ObjectKind::Task && c.is_live(o.id))
                .filter_map(|o| match &o.detail {
                    Detail::Task(d)
                        if d.parent == Some(run.task) && d.state == TaskState::Resumed =>
                    {
                        Some((o.id, d.clone()))
                    }
                    _ => None,
                })
                .collect();
            let mut launched = Vec::new();
            for (child, detail) in children {
                if c.task_runs
                    .values()
                    .any(|r| r.parent_run == Some(run_id) && r.task == child)
                {
                    continue;
                }
                if c.task_series_running(child) {
                    continue;
                }
                let salt = run_id.0 ^ (child.0.rotate_left(37)) ^ 0x6368_696c_6472_756e;
                let child_run = c.unique_run_id(now, salt, b"task-child")?;
                let record = c.task_run_snapshot(
                    child,
                    &detail,
                    child_run,
                    (now, now),
                    Some(run_id),
                    TaskTrigger::Child,
                )?;
                c.task_runs.insert(child_run, record);
                launched.push(child_run);
            }
            Ok(launched)
        })
    }

    /// 実行中の Task の run ID（古い順）。
    pub fn running_task_runs(&self) -> Vec<OperationId> {
        let mut runs: Vec<&TaskRun> = self
            .task_runs
            .values()
            .filter(|r| r.state == TaskRunState::Running)
            .collect();
        runs.sort_by_key(|r| (r.scheduled_at.0, r.run_id.0));
        runs.into_iter().map(|r| r.run_id).collect()
    }

    /// 履歴を見せてよいか（所有者・MONITOR・OPERATE、またはアカウントの MONITOR EXECUTION）。
    pub fn task_run_visible(&self, run: &TaskRun, roles: &RoleSet) -> bool {
        if roles.contains(run.owner)
            || self.has_account_privilege(roles, Privilege::MonitorExecution)
        {
            return true;
        }
        if !self.is_live(run.task) {
            return false;
        }
        self.holds(
            roles.all(),
            GrantTarget::Object(run.task),
            Privilege::Monitor,
        ) || self.holds(
            roles.all(),
            GrantTarget::Object(run.task),
            Privilege::Operate,
        )
    }

    /// Task の既存の実行 ID（この文脈で一意であることを確かめるため）。
    pub fn task_run_millis(run: &TaskRun) -> Option<i64> {
        operation_id_millis(run.run_id)
    }
}
