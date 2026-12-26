use super::*;
use shirokuma_core::catalog::RoleSet;
use std::collections::BTreeMap;

#[derive(Default)]
struct RunSummary {
    latest_key: Option<(i64, u128)>,
    last_state: Option<&'static str>,
    last_scheduled: Option<Timestamp>,
    last_error: Option<String>,
    counts: BTreeMap<String, u64>,
}

impl RunSummary {
    /// 1回の走査で最新の実行と UTC 日別件数の両方を更新する。
    fn observe(
        &mut self,
        scheduled_at: Timestamp,
        run_id: OperationId,
        state: &'static str,
        error_code: Option<&str>,
        today: i64,
    ) {
        let day = scheduled_at.0.div_euclid(Timestamp::MICROS_PER_DAY);
        if (today.saturating_sub(27)..=today).contains(&day) {
            *self.counts.entry(utc_date(day)).or_insert(0) += 1;
        }
        let key = (scheduled_at.0, run_id.0);
        if self.latest_key.is_none_or(|current| key > current) {
            self.latest_key = Some(key);
            self.last_state = Some(state);
            self.last_scheduled = Some(scheduled_at);
            self.last_error = error_code.map(str::to_owned);
        }
    }

    fn latest(&self) -> (Value, Value, Value) {
        match (self.last_state, self.last_scheduled) {
            (Some(state), Some(scheduled)) => (
                Value::Text(state.to_string()),
                ts(scheduled),
                self.last_error.clone().into(),
            ),
            _ => (Value::Null, Value::Null, Value::Null),
        }
    }

    fn counts_json(&self) -> Value {
        let mut out = String::from("{");
        for (index, (day, count)) in self.counts.iter().enumerate() {
            if index > 0 {
                out.push(',');
            }
            out.push('"');
            out.push_str(day);
            out.push_str("\":");
            out.push_str(&count.to_string());
        }
        out.push('}');
        Value::Text(out)
    }
}

/// 1970-01-01 からの日数を UTC の `YYYY-MM-DD` にする。
fn utc_date(days: i64) -> String {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    format!("{year:04}-{month:02}-{day:02}")
}

struct Show<'a, 'b> {
    control: &'b Control<'a>,
    p: &'b Principal,
    pattern: Option<&'b str>,
    history: bool,
}

impl Control<'_> {
    pub(super) fn show(
        &self,
        p: &Principal,
        kind: ShowKind,
        pattern: Option<&str>,
        scope: &ShowIn,
        history: bool,
        page: &ShowPage,
    ) -> Result<ResultSet> {
        let show = Show {
            control: self,
            p,
            pattern,
            history,
        };
        let r = show.rows(kind, scope)?;
        // 行を絞る（STARTS WITH/LIMIT/FROM）→列を絞る（TERSE）の順。列の順は変えない。
        let mut r = paginate(r, page)?;
        if page.terse {
            let keep: Vec<_> = r
                .columns
                .iter()
                .map(|col| {
                    matches!(
                        col.name.as_str(),
                        "created_on"
                            | "name"
                            | "database_name"
                            | "schema_name"
                            | "table_name"
                            | "kind"
                            | "column_name"
                            | "dropped_on"
                    )
                })
                .collect();
            let mut it = keep.iter();
            r.columns.retain(|_| it.next() == Some(&true));
            for row in &mut r.rows {
                let mut it = keep.iter();
                row.retain(|_| it.next() == Some(&true));
            }
        }
        Ok(r)
    }
}

impl Show<'_, '_> {
    /// 見えるオブジェクト。履歴は削除済み・保持期間内も含め、名前と作成時刻で並べる。
    fn visible(&self, kind: ObjectKind, parent: Option<ObjectId>) -> Result<Vec<Object>> {
        if !self.history {
            return self.control.visible(self.p, kind, parent);
        }
        let mut objects = self
            .control
            .catalog
            .list_visible(self.p, kind, parent, true)?;
        objects.retain(|o| match o.state {
            ObjectState::Dropped { purge_after, .. } => purge_after > self.control.now,
            _ => self.control.catalog.is_live(o.id),
        });
        objects.sort_by_key(|o| (o.name.clone(), o.created_at));
        Ok(objects)
    }

    fn add_history(&self, r: &mut ResultSet) {
        if self.history {
            r.columns.push(shirokuma_contracts::result::ResultColumn {
                name: "dropped_on".into(),
                column_type: ColumnType::Timestamp,
            });
        }
    }

    fn push(&self, r: &mut ResultSet, o: &Object, mut row: Vec<Value>) {
        if self.history {
            row.push(match o.state {
                ObjectState::Dropped { at, .. } => ts(at),
                _ => Value::Null,
            });
        }
        r.push(row);
    }

    fn keep(&self, o: &Object) -> bool {
        self.pattern.is_none_or(|pat| like(pat, o.name.as_str()))
    }

    fn can_operate(&self, id: ObjectId, roles: &RoleSet) -> Value {
        let c: &Catalog = &*self.control.catalog;
        Value::Bool(
            c.holds(roles.all(), GrantTarget::Object(id), Privilege::Ownership)
                || c.holds(roles.all(), GrantTarget::Object(id), Privilege::Operate),
        )
    }

    fn clone_source(&self, o: &Object, roles: &RoleSet) -> Value {
        let c: &Catalog = &*self.control.catalog;
        let Some(id) = o.cloned_from else {
            return Value::Null;
        };
        let Some(src) = c
            .object(id)
            .filter(|src| src.kind == o.kind && c.is_visible(roles.all(), id))
        else {
            return Value::Null;
        };
        Value::Text(c.qualified_name(src.id))
    }

    /// 同じオブジェクトIDの可視実行を1回だけ走査し、最新と UTC 日別件数を集める。
    fn task_run_summaries(
        &self,
        roles: &RoleSet,
        ids: &BTreeSet<ObjectId>,
    ) -> BTreeMap<ObjectId, RunSummary> {
        let c: &Catalog = &*self.control.catalog;
        let today = self.control.now.0.div_euclid(Timestamp::MICROS_PER_DAY);
        let mut summaries: BTreeMap<ObjectId, RunSummary> = BTreeMap::new();
        for run in c.task_runs() {
            if !ids.contains(&run.task) || !c.task_run_visible(run, roles) {
                continue;
            }
            summaries.entry(run.task).or_default().observe(
                run.scheduled_at,
                run.run_id,
                run.state.name(),
                run.error_code.as_deref(),
                today,
            );
        }
        summaries
    }

    fn pipe_run_summaries(
        &self,
        roles: &RoleSet,
        ids: &BTreeSet<ObjectId>,
    ) -> BTreeMap<ObjectId, RunSummary> {
        let c: &Catalog = &*self.control.catalog;
        let today = self.control.now.0.div_euclid(Timestamp::MICROS_PER_DAY);
        let mut summaries: BTreeMap<ObjectId, RunSummary> = BTreeMap::new();
        for run in c.pipe_runs() {
            if !ids.contains(&run.pipe) || !c.pipe_run_visible(run, roles) {
                continue;
            }
            summaries.entry(run.pipe).or_default().observe(
                run.scheduled_at,
                run.run_id,
                run.state.name(),
                run.error_code.as_deref(),
                today,
            );
        }
        summaries
    }

    fn rows(&self, kind: ShowKind, scope: &ShowIn) -> Result<ResultSet> {
        match kind {
            ShowKind::Users => self.users(),
            ShowKind::Roles => self.roles(),
            ShowKind::Warehouses => self.warehouses(),
            ShowKind::ResourceMonitors => self.resource_monitors(),
            ShowKind::Integrations => self.integrations(),
            ShowKind::AiModels => self.ai_models(),
            ShowKind::MlModels => self.ml_models(scope),
            ShowKind::Pipes => self.pipes(scope),
            ShowKind::Tasks => self.tasks(scope),
            ShowKind::Databases => self.databases(),
            ShowKind::Schemas => self.schemas(scope),
            ShowKind::Tables
            | ShowKind::Sequences
            | ShowKind::Functions
            | ShowKind::Stages
            | ShowKind::FileFormats
            | ShowKind::Views
            | ShowKind::MaskingPolicies
            | ShowKind::RowAccessPolicies
            | ShowKind::Tags => self.schema_objects(kind, scope),
            ShowKind::Columns => self.columns(scope),
        }
    }

    fn users(&self) -> Result<ResultSet> {
        // `OWNERSHIP` または `MONITOR` のある利用者だけ（仕様書 §9.2）。外部IDは DESCRIBE USER で見る。
        let mut r = ResultSet::new(&[
            ("name", ColumnType::Text),
            ("created_on", ColumnType::Timestamp),
            ("login_name", ColumnType::Text),
            ("display_name", ColumnType::Text),
            ("email", ColumnType::Text),
            ("comment", ColumnType::Text),
            ("disabled", ColumnType::Bool),
            ("default_warehouse", ColumnType::Text),
            ("default_namespace", ColumnType::Text),
            ("default_role", ColumnType::Text),
            ("default_secondary_roles", ColumnType::Text),
            ("owner", ColumnType::Text),
        ]);
        for o in self.control.visible(self.p, ObjectKind::User, None)? {
            let Detail::User(d) = &o.detail else {
                continue;
            };
            if !self.keep(&o) {
                continue;
            }
            r.push(vec![
                Value::Text(o.name.as_str().into()),
                ts(o.created_at),
                Value::Text(d.login_name.clone()),
                d.display_name.clone().into(),
                d.email.clone().into(),
                o.comment.clone().into(),
                Value::Bool(d.disabled),
                d.default_warehouse
                    .as_ref()
                    .map(|w| w.as_str().to_string())
                    .into(),
                d.default_namespace.as_ref().map(|n| n.to_sql()).into(),
                d.default_role
                    .as_ref()
                    .map(|n| n.as_str().to_string())
                    .into(),
                Value::Text(secondary_roles_text(&d.default_secondary_roles)),
                self.control.owner_name(&o),
            ]);
        }
        Ok(r)
    }

    fn roles(&self) -> Result<ResultSet> {
        // 使えるロールと、権限のあるロール。`MANAGE GRANTS` を持てば、すべてのロール（付与の対象として
        // 名前を特定できる範囲と同じ。仕様書 §4.1）。SYSADMINの下に付いていないロールは
        // `in_sysadmin_hierarchy` が `N`（システムロールは空）。
        let rs = self.control.catalog.role_set(self.p)?;
        let roles: Vec<Object> = if self
            .control
            .catalog
            .has_account_privilege(&rs, Privilege::ManageGrants)
        {
            let mut v: Vec<Object> = self
                .control
                .catalog
                .objects()
                .filter(|o| o.kind == ObjectKind::Role && self.control.catalog.is_live(o.id))
                .cloned()
                .collect();
            v.sort_by(|a, b| a.name.cmp(&b.name));
            v
        } else {
            // 今のセッションで有効でなくても、付与されていて USE ROLE できるロールは出す。
            let mut ids: BTreeSet<ObjectId> = self
                .control
                .visible(self.p, ObjectKind::Role, None)?
                .into_iter()
                .map(|o| o.id)
                .collect();
            ids.extend(
                self.control
                    .catalog
                    .available_roles(self.control.session.user),
            );
            let mut v: Vec<Object> = ids
                .into_iter()
                .filter(|id| self.control.catalog.is_live(*id))
                .filter_map(|id| self.control.catalog.object(id).cloned())
                .collect();
            v.sort_by(|a, b| a.name.cmp(&b.name));
            v
        };
        let system = *self.control.catalog.system_roles();
        let under = self.control.catalog.role_closure([system.sysadmin]);
        let edges: Vec<_> = self.control.catalog.role_grants().collect();
        let default_role = self
            .control
            .catalog
            .user_detail(self.control.session.user)
            .and_then(|d| d.default_role.clone());
        let mut r = ResultSet::new(&[
            ("created_on", ColumnType::Timestamp),
            ("name", ColumnType::Text),
            ("is_default", ColumnType::Text),
            ("is_current", ColumnType::Text),
            ("is_inherited", ColumnType::Text),
            ("assigned_to_users", ColumnType::Int),
            ("granted_to_roles", ColumnType::Int),
            ("granted_roles", ColumnType::Int),
            ("owner", ColumnType::Text),
            ("comment", ColumnType::Text),
            ("in_sysadmin_hierarchy", ColumnType::Text),
        ]);
        for o in roles {
            if !self.keep(&o) {
                continue;
            }
            let count = |f: &dyn Fn(&(Grantee, ObjectId, ObjectId)) -> bool| {
                edges.iter().filter(|e| f(e)).count() as i64
            };
            let users = count(&|(g, role, _)| *role == o.id && matches!(g, Grantee::User(_)));
            let to_roles = count(&|(g, role, _)| *role == o.id && matches!(g, Grantee::Role(_)));
            let granted = count(&|(g, _, _)| *g == Grantee::Role(o.id));
            r.push(vec![
                ts(o.created_at),
                Value::Text(o.name.as_str().into()),
                yn(default_role.as_ref() == Some(&o.name)),
                yn(self.control.session.primary_role == o.id),
                yn(rs.contains(o.id) && self.control.session.primary_role != o.id),
                Value::Int(users),
                Value::Int(to_roles),
                Value::Int(granted),
                self.control.owner_name(&o),
                o.comment.clone().into(),
                if system.all().contains(&o.id) {
                    Value::Null
                } else {
                    yn(under.contains(&o.id))
                },
            ]);
        }
        Ok(r)
    }

    fn warehouses(&self) -> Result<ResultSet> {
        let mut r = ResultSet::new(&[
            ("name", ColumnType::Text),
            ("state", ColumnType::Text),
            ("type", ColumnType::Text),
            ("size", ColumnType::Text),
            ("is_current", ColumnType::Text),
            ("auto_suspend", ColumnType::Int),
            ("auto_resume", ColumnType::Bool),
            ("created_on", ColumnType::Timestamp),
            ("owner", ColumnType::Text),
            ("comment", ColumnType::Text),
            // Snowflakeでは SHOW PARAMETERS IN WAREHOUSE の値。ここでは末尾に足す（独自の列）。
            ("max_concurrency_level", ColumnType::Int),
            // サイズの変更で2つのインスタンスが同時に動いている間の、動き始めた時刻と、最後のサイズの変更で
            // 同時に動いた時間（ミリ秒）。費用を利用者に示す（仕様書 §6.2。独自の列）。
            ("resize_overlap_since", ColumnType::Timestamp),
            ("last_resize_overlap_ms", ColumnType::Int),
            // 割り当てた Resource Monitor（仕様書 §6.1）。未割り当ては NULL。
            ("resource_monitor", ColumnType::Text),
        ]);
        for o in self.control.visible(self.p, ObjectKind::Warehouse, None)? {
            let Detail::Warehouse(w) = &o.detail else {
                continue;
            };
            if !self.keep(&o) {
                continue;
            }
            let monitor = w
                .resource_monitor
                .and_then(|id| self.control.catalog.object(id))
                .map(|m| Value::Text(m.name.as_str().into()))
                .unwrap_or(Value::Null);
            r.push(vec![
                Value::Text(o.name.as_str().into()),
                Value::Text(warehouse_state(w).into()),
                Value::Text("STANDARD".into()),
                Value::Text(warehouse_size_name(w.size).into()),
                yn(self.control.session.warehouse == Some(o.id)),
                w.auto_suspend
                    .map_or(Value::Null, |s| Value::Int(i64::from(s))),
                Value::Bool(w.auto_resume),
                ts(o.created_at),
                self.control.owner_name(&o),
                o.comment.clone().into(),
                Value::Int(i64::from(w.max_concurrency_level)),
                w.overlap_since.map_or(Value::Null, ts),
                w.last_overlap_micros
                    .map_or(Value::Null, |us| Value::Int(us / 1000)),
                monitor,
            ]);
        }
        Ok(r)
    }

    fn resource_monitors(&self) -> Result<ResultSet> {
        let rs = self.control.catalog.role_set(self.p)?;
        let mut monitors: Vec<&Object> = self
            .control
            .catalog
            .objects()
            .filter(|o| o.is_active() && o.kind == ObjectKind::ResourceMonitor)
            .filter(|o| {
                self.control
                    .catalog
                    .can_see_resource_monitor(rs.all(), o.id)
                    && self.keep(o)
            })
            .collect();
        monitors.sort_by(|a, b| a.name.cmp(&b.name));
        let mut r = ResultSet::new(&[
            ("name", ColumnType::Text),
            ("credit_quota", ColumnType::Int),
            ("used_credits", ColumnType::Int),
            ("remaining_credits", ColumnType::Int),
            ("used_micros", ColumnType::Int),
            ("comment", ColumnType::Text),
            ("owner", ColumnType::Text),
            ("created_on", ColumnType::Timestamp),
            ("triggers", ColumnType::Text),
            ("fired_triggers", ColumnType::Text),
            ("notify_fired", ColumnType::Bool),
            ("notified", ColumnType::Bool),
            ("suspend_fired", ColumnType::Bool),
            ("suspend_immediate_fired", ColumnType::Bool),
            ("notification_count", ColumnType::Int),
            ("last_notified_on", ColumnType::Timestamp),
            ("notifications", ColumnType::Text),
        ]);
        for o in monitors {
            let Detail::ResourceMonitor(detail) = &o.detail else {
                continue;
            };
            let triggers = detail
                .triggers
                .iter()
                .map(|t| {
                    format!(
                        "{}@{}",
                        match t.action {
                            CoreMonitorAction::Notify => "NOTIFY",
                            CoreMonitorAction::Suspend => "SUSPEND",
                            CoreMonitorAction::SuspendImmediate => "SUSPEND_IMMEDIATE",
                        },
                        t.percent
                    )
                })
                .collect::<Vec<_>>()
                .join(",");
            let quota = i64::try_from(detail.credit_quota).unwrap_or(i64::MAX);
            r.push(vec![
                Value::Text(o.name.as_str().into()),
                Value::Int(quota),
                Value::Int(0),
                Value::Int(quota),
                Value::Int(0),
                o.comment.clone().into(),
                self.control.owner_name(o),
                ts(o.created_at),
                Value::Text(triggers),
                Value::Text(String::new()),
                Value::Bool(false),
                Value::Bool(false),
                Value::Bool(false),
                Value::Bool(false),
                Value::Int(0),
                Value::Null,
                Value::Text(String::new()),
            ]);
        }
        Ok(r)
    }

    fn integrations(&self) -> Result<ResultSet> {
        let mut r = ResultSet::new(&[
            ("created_on", ColumnType::Timestamp),
            ("name", ColumnType::Text),
            ("type", ColumnType::Text),
            ("storage_provider", ColumnType::Text),
            ("enabled", ColumnType::Bool),
            ("comment", ColumnType::Text),
            ("owner", ColumnType::Text),
        ]);
        self.add_history(&mut r);
        for o in self
            .control
            .visible(self.p, ObjectKind::StorageIntegration, None)?
        {
            if !self.keep(&o) {
                continue;
            }
            let Detail::StorageIntegration(detail) = &o.detail else {
                continue;
            };
            self.push(
                &mut r,
                &o,
                vec![
                    ts(o.created_at),
                    Value::Text(o.name.as_str().into()),
                    Value::Text("EXTERNAL_STAGE".into()),
                    Value::Text(detail.provider.clone()),
                    Value::Bool(detail.enabled),
                    o.comment.clone().into(),
                    self.control.owner_name(&o),
                ],
            );
        }
        Ok(r)
    }

    fn ai_models(&self) -> Result<ResultSet> {
        let mut r = ResultSet::new(&[
            ("created_on", ColumnType::Timestamp),
            ("name", ColumnType::Text),
            ("model_name", ColumnType::Text),
            ("purposes", ColumnType::Text),
            ("dimension", ColumnType::Int),
            ("owner", ColumnType::Text),
        ]);
        for o in self.control.visible(self.p, ObjectKind::AiModel, None)? {
            if !self.keep(&o) {
                continue;
            }
            let Detail::AiModel(detail) = &o.detail else {
                continue;
            };
            let purposes = detail
                .purposes
                .iter()
                .map(|purpose| purpose.name())
                .collect::<Vec<_>>()
                .join(", ");
            r.push(vec![
                ts(o.created_at),
                Value::Text(o.name.as_str().into()),
                Value::Text(detail.model_name.clone()),
                Value::Text(purposes),
                detail
                    .dimension
                    .map_or(Value::Null, |n| Value::Int(i64::from(n))),
                self.control.owner_name(&o),
            ]);
        }
        Ok(r)
    }

    fn ml_models(&self, scope: &ShowIn) -> Result<ResultSet> {
        let mut r = ResultSet::new(&[
            ("created_on", ColumnType::Timestamp),
            ("name", ColumnType::Text),
            ("database_name", ColumnType::Text),
            ("schema_name", ColumnType::Text),
            ("kind", ColumnType::Text),
            ("season_length", ColumnType::Int),
            ("owner", ColumnType::Text),
            ("comment", ColumnType::Text),
        ]);
        for s in self.control.schemas_in(self.p, scope)? {
            let db = self.control.catalog.object(s).and_then(|o| o.parent);
            for o in self.control.visible(self.p, ObjectKind::MlModel, Some(s))? {
                if !self.keep(&o) {
                    continue;
                }
                let Detail::MlModel(detail) = &o.detail else {
                    continue;
                };
                let season = self
                    .control
                    .catalog
                    .ml_model_state(o.id)
                    .map(|state| state.season_length)
                    .unwrap_or(7);
                self.push(
                    &mut r,
                    &o,
                    vec![
                        ts(o.created_at),
                        Value::Text(o.name.as_str().into()),
                        Value::Text(db.map(|d| self.control.name_of(d)).unwrap_or_default()),
                        Value::Text(self.control.name_of(s)),
                        Value::Text(detail.kind.name().into()),
                        Value::Int(i64::from(season)),
                        self.control.owner_name(&o),
                        o.comment.clone().into(),
                    ],
                );
            }
        }
        Ok(r)
    }

    fn pipes(&self, scope: &ShowIn) -> Result<ResultSet> {
        let mut r = ResultSet::new(&[
            ("created_on", ColumnType::Timestamp),
            ("name", ColumnType::Text),
            ("database_name", ColumnType::Text),
            ("schema_name", ColumnType::Text),
            ("definition", ColumnType::Text),
            ("owner", ColumnType::Text),
            ("comment", ColumnType::Text),
            ("pipe_execution_paused", ColumnType::Bool),
            ("state", ColumnType::Text),
            ("next_scheduled_time", ColumnType::Timestamp),
            ("last_state", ColumnType::Text),
            ("last_scheduled_time", ColumnType::Timestamp),
            ("last_error_code", ColumnType::Text),
            ("can_operate", ColumnType::Bool),
            ("clone_source", ColumnType::Text),
            ("run_counts_utc", ColumnType::Text),
        ]);
        self.add_history(&mut r);
        let roles = self.control.catalog.role_set(self.p)?;
        let mut entries = Vec::new();
        for s in self.control.schemas_in(self.p, scope)? {
            let db = self.control.catalog.object(s).and_then(|o| o.parent);
            let db_name = db.map(|d| self.control.name_of(d)).unwrap_or_default();
            let schema_name = self.control.name_of(s);
            for o in self.control.visible(self.p, ObjectKind::Pipe, Some(s))? {
                if !self.keep(&o) || !matches!(&o.detail, Detail::Pipe(_)) {
                    continue;
                }
                entries.push((db_name.clone(), schema_name.clone(), o));
            }
        }
        let ids: BTreeSet<ObjectId> = entries.iter().map(|(_, _, o)| o.id).collect();
        let summaries = self.pipe_run_summaries(&roles, &ids);
        let empty = RunSummary::default();
        for (db_name, schema_name, o) in entries {
            let Detail::Pipe(detail) = &o.detail else {
                continue;
            };
            let paused = detail.paused;
            let next = if paused {
                Value::Null
            } else {
                detail.next_check_at.map_or(Value::Null, ts)
            };
            let summary = summaries.get(&o.id).unwrap_or(&empty);
            let (last_state, last_scheduled, last_error) = summary.latest();
            self.push(
                &mut r,
                &o,
                vec![
                    ts(o.created_at),
                    Value::Text(o.name.as_str().into()),
                    Value::Text(db_name),
                    Value::Text(schema_name),
                    Value::Text(detail.body.clone()),
                    self.control.owner_name(&o),
                    o.comment.clone().into(),
                    Value::Bool(paused),
                    Value::Text(if paused { "SUSPENDED" } else { "STARTED" }.into()),
                    next,
                    last_state,
                    last_scheduled,
                    last_error,
                    self.can_operate(o.id, &roles),
                    self.clone_source(&o, &roles),
                    summary.counts_json(),
                ],
            );
        }
        Ok(r)
    }

    fn tasks(&self, scope: &ShowIn) -> Result<ResultSet> {
        let mut r = ResultSet::new(&[
            ("name", ColumnType::Text),
            ("database_name", ColumnType::Text),
            ("schema_name", ColumnType::Text),
            ("owner", ColumnType::Text),
            ("state", ColumnType::Text),
            ("next_scheduled_time", ColumnType::Timestamp),
            ("last_state", ColumnType::Text),
            ("last_scheduled_time", ColumnType::Timestamp),
            ("last_error_code", ColumnType::Text),
            ("can_operate", ColumnType::Bool),
            ("clone_source", ColumnType::Text),
            ("run_counts_utc", ColumnType::Text),
            ("task_id", ColumnType::Text),
        ]);
        self.add_history(&mut r);
        let roles = self.control.catalog.role_set(self.p)?;
        let mut entries = Vec::new();
        for s in self.control.schemas_in(self.p, scope)? {
            let db = self.control.catalog.object(s).and_then(|o| o.parent);
            let db_name = db.map(|d| self.control.name_of(d)).unwrap_or_default();
            let schema_name = self.control.name_of(s);
            for o in self.control.visible(self.p, ObjectKind::Task, Some(s))? {
                if !self.keep(&o) || !matches!(&o.detail, Detail::Task(_)) {
                    continue;
                }
                entries.push((db_name.clone(), schema_name.clone(), o));
            }
        }
        let ids: BTreeSet<ObjectId> = entries.iter().map(|(_, _, o)| o.id).collect();
        let summaries = self.task_run_summaries(&roles, &ids);
        let empty = RunSummary::default();
        for (db_name, schema_name, o) in entries {
            let Detail::Task(detail) = &o.detail else {
                continue;
            };
            let started = detail.state == TaskState::Resumed;
            let next = if started {
                detail.next_run_at.map_or(Value::Null, ts)
            } else {
                Value::Null
            };
            let summary = summaries.get(&o.id).unwrap_or(&empty);
            let (last_state, last_scheduled, last_error) = summary.latest();
            self.push(
                &mut r,
                &o,
                vec![
                    Value::Text(o.name.as_str().into()),
                    Value::Text(db_name),
                    Value::Text(schema_name),
                    self.control.owner_name(&o),
                    Value::Text(if started { "STARTED" } else { "SUSPENDED" }.into()),
                    next,
                    last_state,
                    last_scheduled,
                    last_error,
                    self.can_operate(o.id, &roles),
                    self.clone_source(&o, &roles),
                    summary.counts_json(),
                    Value::Text(format!("{:032x}", o.id.0)),
                ],
            );
        }
        Ok(r)
    }

    fn databases(&self) -> Result<ResultSet> {
        let mut r = ResultSet::new(&[
            ("created_on", ColumnType::Timestamp),
            ("name", ColumnType::Text),
            ("is_default", ColumnType::Text),
            ("is_current", ColumnType::Text),
            ("owner", ColumnType::Text),
            ("comment", ColumnType::Text),
            ("options", ColumnType::Text),
            ("retention_time", ColumnType::Int),
            ("kind", ColumnType::Text),
        ]);
        let namespace = self.control.default_namespace();
        self.add_history(&mut r);
        for o in self.visible(ObjectKind::Database, None)? {
            if !self.keep(&o) {
                continue;
            }
            self.push(
                &mut r,
                &o,
                vec![
                    ts(o.created_at),
                    Value::Text(o.name.as_str().into()),
                    yn(namespace.first() == Some(&o.name)),
                    yn(self.control.session.database == Some(o.id)),
                    self.control.owner_name(&o),
                    o.comment.clone().into(),
                    Value::Text(String::new()),
                    self.control.retention(o.id),
                    Value::Text("STANDARD".into()),
                ],
            );
        }
        Ok(r)
    }

    fn schemas(&self, scope: &ShowIn) -> Result<ResultSet> {
        let mut r = ResultSet::new(&[
            ("created_on", ColumnType::Timestamp),
            ("name", ColumnType::Text),
            ("is_default", ColumnType::Text),
            ("is_current", ColumnType::Text),
            ("database_name", ColumnType::Text),
            ("owner", ColumnType::Text),
            ("comment", ColumnType::Text),
            ("options", ColumnType::Text),
            ("retention_time", ColumnType::Int),
        ]);
        let databases = match scope {
            ShowIn::Database(n) => vec![self.control.database_in(self.p, n)?],
            ShowIn::Current => match self.control.session.database {
                Some(d) => vec![d],
                None => self
                    .control
                    .visible_ids(self.p, ObjectKind::Database, None)?,
            },
            ShowIn::Account => self
                .control
                .visible_ids(self.p, ObjectKind::Database, None)?,
            _ => return Err(Error::new(ErrorCode::SyntaxError, "invalid IN clause")),
        };
        let namespace = self.control.default_namespace();
        self.add_history(&mut r);
        for d in databases {
            let db_name = self.control.catalog.object(d).map(|o| o.name.clone());
            for o in self.visible(ObjectKind::Schema, Some(d))? {
                if !self.keep(&o) {
                    continue;
                }
                let managed = matches!(
                    o.detail,
                    Detail::Schema {
                        managed_access: true
                    }
                );
                self.push(
                    &mut r,
                    &o,
                    vec![
                        ts(o.created_at),
                        Value::Text(o.name.as_str().into()),
                        yn(namespace.len() == 2
                            && namespace.first() == db_name.as_ref()
                            && namespace.get(1) == Some(&o.name)),
                        yn(self.control.session.schema == Some(o.id)),
                        Value::Text(self.control.name_of(d)),
                        self.control.owner_name(&o),
                        o.comment.clone().into(),
                        Value::Text(if managed { "MANAGED ACCESS" } else { "" }.into()),
                        self.control.retention(o.id),
                    ],
                );
            }
        }
        Ok(r)
    }

    fn schema_objects(&self, kind: ShowKind, scope: &ShowIn) -> Result<ResultSet> {
        let (okind, label) = match kind {
            ShowKind::Sequences => (ObjectKind::Sequence, "SEQUENCE"),
            ShowKind::Functions => (ObjectKind::Function, "FUNCTION"),
            ShowKind::Stages => (ObjectKind::Stage, "STAGE"),
            ShowKind::FileFormats => (ObjectKind::FileFormat, "FILE FORMAT"),
            ShowKind::Tables => (ObjectKind::Table, "TABLE"),
            ShowKind::Views => (ObjectKind::View, "VIEW"),
            ShowKind::MaskingPolicies => (ObjectKind::MaskingPolicy, "MASKING_POLICY"),
            ShowKind::RowAccessPolicies => (ObjectKind::RowAccessPolicy, "ROW_ACCESS_POLICY"),
            ShowKind::Tags => (ObjectKind::Tag, "TAG"),
            _ => (ObjectKind::RowAccessPolicy, "ROW_ACCESS_POLICY"),
        };
        // 列の順はSnowflakeにそろえる（種類ごとに違う。sql-grammar.md の「結果の列」）。
        let cols: &[(&str, ColumnType)] = match kind {
            ShowKind::Tables => &[
                ("created_on", ColumnType::Timestamp),
                ("name", ColumnType::Text),
                ("database_name", ColumnType::Text),
                ("schema_name", ColumnType::Text),
                ("kind", ColumnType::Text),
                ("comment", ColumnType::Text),
                ("owner", ColumnType::Text),
                ("retention_time", ColumnType::Int),
            ],
            ShowKind::Sequences => &[
                ("created_on", ColumnType::Timestamp),
                ("name", ColumnType::Text),
                ("database_name", ColumnType::Text),
                ("schema_name", ColumnType::Text),
                ("next_value", ColumnType::Int),
                ("interval", ColumnType::Int),
                ("owner", ColumnType::Text),
                ("comment", ColumnType::Text),
            ],
            ShowKind::Functions => &[
                ("created_on", ColumnType::Timestamp),
                ("name", ColumnType::Text),
                ("database_name", ColumnType::Text),
                ("schema_name", ColumnType::Text),
                ("arguments", ColumnType::Text),
                ("is_secure", ColumnType::Bool),
                ("owner", ColumnType::Text),
                ("comment", ColumnType::Text),
            ],
            ShowKind::Views => &[
                ("created_on", ColumnType::Timestamp),
                ("name", ColumnType::Text),
                ("kind", ColumnType::Text),
                ("database_name", ColumnType::Text),
                ("schema_name", ColumnType::Text),
                ("owner", ColumnType::Text),
                ("comment", ColumnType::Text),
                ("text", ColumnType::Text),
                ("is_secure", ColumnType::Bool),
                ("is_materialized", ColumnType::Bool),
            ],
            _ => &[
                ("created_on", ColumnType::Timestamp),
                ("name", ColumnType::Text),
                ("database_name", ColumnType::Text),
                ("schema_name", ColumnType::Text),
                ("kind", ColumnType::Text),
                ("owner", ColumnType::Text),
                ("comment", ColumnType::Text),
                ("options", ColumnType::Text),
            ],
        };
        let mut r = ResultSet::new(cols);
        self.add_history(&mut r);
        for s in self.control.schemas_in(self.p, scope)? {
            let db = self.control.catalog.object(s).and_then(|o| o.parent);
            for o in self.visible(okind, Some(s))? {
                if !self.keep(&o) {
                    continue;
                }
                let created = ts(o.created_at);
                let name = Value::Text(o.name.as_str().into());
                let database = Value::Text(db.map(|d| self.control.name_of(d)).unwrap_or_default());
                let schema = Value::Text(self.control.name_of(s));
                let label = Value::Text(label.into());
                let owner = self.control.owner_name(&o);
                let comment: Value = o.comment.clone().into();
                let row = match (&o.detail, kind) {
                    (
                        Detail::Sequence {
                            next, increment, ..
                        },
                        ShowKind::Sequences,
                    ) => vec![
                        created,
                        name,
                        database,
                        schema,
                        next.map_or(Value::Null, Value::Int),
                        Value::Int(*increment),
                        owner,
                        comment,
                    ],
                    (
                        Detail::Function {
                            args,
                            return_type,
                            secure,
                            ..
                        },
                        ShowKind::Functions,
                    ) => vec![
                        created,
                        name,
                        database,
                        schema,
                        Value::Text(format!("{} RETURN {return_type}", routine::signature(args))),
                        Value::Bool(*secure),
                        owner,
                        comment,
                    ],
                    (_, ShowKind::Tables) => vec![
                        created,
                        name,
                        database,
                        schema,
                        label,
                        comment,
                        owner,
                        self.control.retention(o.id),
                    ],
                    (
                        Detail::View {
                            secure, definition, ..
                        },
                        ShowKind::Views,
                    ) => vec![
                        created,
                        name,
                        label,
                        database,
                        schema,
                        owner,
                        comment,
                        if definition.is_empty() {
                            Value::Null
                        } else {
                            Value::Text(definition.clone())
                        },
                        Value::Bool(*secure),
                        Value::Bool(false),
                    ],
                    (_, ShowKind::Views) => continue,
                    (_, ShowKind::Stages | ShowKind::FileFormats) => {
                        let (kind, props) = self.control.storage_description(self.p, &o)?;
                        vec![
                            created,
                            name,
                            database,
                            schema,
                            Value::Text(kind),
                            owner,
                            comment,
                            Value::Text(
                                props
                                    .into_iter()
                                    .map(|(k, v)| format!("{k}={v}"))
                                    .collect::<Vec<_>>()
                                    .join(", "),
                            ),
                        ]
                    }
                    _ => vec![
                        created,
                        name,
                        database,
                        schema,
                        label,
                        owner,
                        comment,
                        Value::Text(String::new()),
                    ],
                };
                self.push(&mut r, &o, row);
            }
        }
        Ok(r)
    }

    fn columns(&self, scope: &ShowIn) -> Result<ResultSet> {
        let mut r = ResultSet::new(&[
            ("table_name", ColumnType::Text),
            ("schema_name", ColumnType::Text),
            ("column_name", ColumnType::Text),
            ("data_type", ColumnType::Text),
            ("null?", ColumnType::Text),
            ("default", ColumnType::Text),
            ("kind", ColumnType::Text),
            ("expression", ColumnType::Text),
            ("comment", ColumnType::Text),
            ("database_name", ColumnType::Text),
        ]);
        let relations: Vec<Object> = match scope {
            ShowIn::Table(n) | ShowIn::View(n) => {
                let k = if matches!(scope, ShowIn::Table(_)) {
                    ObjectKind::Table
                } else {
                    ObjectKind::View
                };
                let id = self.control.catalog.resolve(
                    self.p,
                    k,
                    self.control.ctx(),
                    &object_name(n)?,
                )?;
                let roles = self.control.catalog.role_set(self.p)?;
                vec![Catalog::redact(
                    roles.all(),
                    self.control
                        .catalog
                        .object(id)
                        .ok_or_else(|| Error::internal("resolved object is missing"))?,
                )]
            }
            other => {
                let mut v = Vec::new();
                for s in self.control.schemas_in(self.p, other)? {
                    v.extend(self.control.visible(self.p, ObjectKind::Table, Some(s))?);
                    v.extend(self.control.visible(self.p, ObjectKind::View, Some(s))?);
                }
                v
            }
        };
        for o in relations {
            let schema = o.parent;
            let db = schema
                .and_then(|s| self.control.catalog.object(s))
                .and_then(|s| s.parent);
            for c in o.detail.columns().unwrap_or(&[]) {
                if self.pattern.is_some_and(|pat| !like(pat, c.name.as_str())) {
                    continue;
                }
                r.push(vec![
                    Value::Text(o.name.as_str().into()),
                    Value::Text(schema.map(|s| self.control.name_of(s)).unwrap_or_default()),
                    Value::Text(c.name.as_str().into()),
                    Value::Text(c.logical_type.clone()),
                    Value::Text(if c.nullable { "true" } else { "false" }.into()),
                    Value::Null,
                    Value::Text("COLUMN".into()),
                    Value::Null,
                    c.comment.clone().into(),
                    Value::Text(db.map(|d| self.control.name_of(d)).unwrap_or_default()),
                ]);
            }
        }
        Ok(r)
    }
}
