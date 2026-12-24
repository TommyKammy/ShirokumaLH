//! Resource Monitor の評価とエッジへの停止通知（仕様書 §9.13.3）。
use super::*;
use shirokuma_contracts::result::{ResultSet, Value};
use shirokuma_core::id::Timestamp;
use shirokuma_core::resource::{
    ResourceMonitorAction, ResourceMonitorBlock, ResourceMonitorDetail,
};

#[derive(Clone, Debug, Default)]
pub(super) struct MonitorEffects {
    pub changed: bool,
    pub reconcile: Vec<String>,
    pub abort: Vec<String>,
}

pub(super) fn entry_time_ms(entry: &Entry) -> Option<i64> {
    match entry {
        Entry::Execute { now, .. }
        | Entry::WarehouseEvent { now, .. }
        | Entry::InstanceStart { now, .. }
        | Entry::InstanceStop { now, .. }
        | Entry::GateInstanceStop { now, .. }
        | Entry::ResourceTick { now } => Some(*now),
        _ => None,
    }
}

fn merge_list(reply: &mut Json, key: &str, items: &[String]) {
    if items.is_empty() {
        return;
    }
    let mut list: Vec<Json> = reply
        .get(key)
        .and_then(Json::as_array)
        .cloned()
        .unwrap_or_default();
    for item in items {
        let value = json!(item);
        if !list.contains(&value) {
            list.push(value);
        }
    }
    if let Some(obj) = reply.as_object_mut() {
        obj.insert(key.to_string(), Json::Array(list));
    }
}

impl Account {
    pub(super) fn resource_tick(&mut self, _now: i64) -> Result<Applied> {
        // 実際の評価と記録は、`apply` の共通の観測処理で行う。
        Ok(Applied {
            changed: false,
            reply: json!({ "kind": "done" }),
        })
    }

    /// 割り当ての同期、Monitor の評価、ウェアハウスの停止状態の反映を1つの観測で行う。
    pub(super) fn reconcile_resource_monitors(&mut self, at: Timestamp) -> Result<MonitorEffects> {
        let assignments = {
            let catalog = self
                .catalog
                .as_ref()
                .ok_or_else(|| internal("the account is not bootstrapped"))?;
            catalog.warehouse_monitor_assignments()
        };
        let mut changed = self.usage.sync_resource_monitors(&assignments, at);
        let monitors: Vec<(ObjectId, ResourceMonitorDetail)> = {
            let catalog = self.catalog()?;
            catalog
                .objects()
                .filter(|o| {
                    o.is_active() && o.kind == shirokuma_core::kind::ObjectKind::ResourceMonitor
                })
                .filter_map(|o| match &o.detail {
                    shirokuma_core::catalog::Detail::ResourceMonitor(detail) => {
                        Some((o.id, detail.clone()))
                    }
                    _ => None,
                })
                .collect()
        };
        let mut controls: BTreeMap<ObjectId, Option<ResourceMonitorBlock>> = BTreeMap::new();
        for (id, detail) in &monitors {
            let observation = self.usage.evaluate_resource_monitor(*id, detail, at);
            changed |= observation.changed;
            controls.insert(*id, observation.control);
        }
        let mut desired: BTreeMap<ObjectId, Option<ResourceMonitorBlock>> = BTreeMap::new();
        let mut old_blocks: BTreeMap<ObjectId, Option<ResourceMonitorBlock>> = BTreeMap::new();
        {
            let catalog = self.catalog()?;
            for o in catalog.objects() {
                if !o.is_active() || o.kind != shirokuma_core::kind::ObjectKind::Warehouse {
                    continue;
                }
                let shirokuma_core::catalog::Detail::Warehouse(warehouse) = &o.detail else {
                    continue;
                };
                let block = warehouse
                    .resource_monitor
                    .and_then(|monitor| controls.get(&monitor).copied().flatten());
                desired.insert(o.id, block);
                old_blocks.insert(o.id, warehouse.monitor_block);
            }
        }
        // 差分がないときはカタログ全体のcloneを行う適用処理を呼ばない。
        let block_changes: BTreeMap<ObjectId, Option<ResourceMonitorBlock>> = desired
            .iter()
            .filter_map(|(id, next)| {
                let old = old_blocks.get(id).copied().flatten();
                (old != *next).then_some((*id, *next))
            })
            .collect();
        if !block_changes.is_empty() {
            let catalog_changed = self
                .catalog
                .as_mut()
                .ok_or_else(|| internal("the account is not bootstrapped"))?
                .apply_resource_monitor_blocks(&block_changes)?;
            changed |= catalog_changed;
        }
        let mut reconcile = Vec::new();
        let mut abort = Vec::new();
        let push_unique = |list: &mut Vec<String>, id: ObjectId| {
            let hex = format!("{:032x}", id.0);
            if !list.contains(&hex) {
                list.push(hex);
            }
        };
        for (id, next) in &block_changes {
            let old = old_blocks.get(id).copied().flatten();
            push_unique(&mut reconcile, *id);
            if *next == Some(ResourceMonitorBlock::SuspendImmediate)
                && old != Some(ResourceMonitorBlock::SuspendImmediate)
            {
                push_unique(&mut abort, *id);
            }
        }
        // 停止・中断がまだ gate に届いていない（または停止を確認できていない）間は、
        // 状態が変わっていなくても再通知の対象にする。台帳の再生後も同じ条件で復旧できる。
        {
            let catalog = self.catalog()?;
            for o in catalog.objects() {
                if !o.is_active() || o.kind != shirokuma_core::kind::ObjectKind::Warehouse {
                    continue;
                }
                let shirokuma_core::catalog::Detail::Warehouse(warehouse) = &o.detail else {
                    continue;
                };
                let Some(block) = warehouse.monitor_block else {
                    continue;
                };
                let pending = warehouse.state
                    != shirokuma_core::warehouse::WarehouseState::Suspended
                    || self.usage.has_running_warehouse(o.id);
                if !pending {
                    continue;
                }
                push_unique(&mut reconcile, o.id);
                if block == ResourceMonitorBlock::SuspendImmediate
                    && warehouse.state != shirokuma_core::warehouse::WarehouseState::Suspended
                {
                    push_unique(&mut abort, o.id);
                }
            }
        }
        Ok(MonitorEffects {
            changed,
            reconcile,
            abort,
        })
    }

    pub(super) fn merge_monitor_effects(reply: &mut Json, effects: &MonitorEffects) {
        merge_list(reply, "reconcile", &effects.reconcile);
        // 手動の ALTER WAREHOUSE ... ABORT ALL QUERIES と区別し、Resource Monitor 由来の中断理由を渡す。
        merge_list(reply, "monitor_abort", &effects.abort);
    }

    /// 次に Resource Monitor を確かめる時刻（ミリ秒）。いま評価すべきなら現在時刻。
    pub fn resource_deadline(&self, now: i64) -> Json {
        let Some(catalog) = self.catalog.as_ref() else {
            return json!({ "next_at": Json::Null });
        };
        let at = Timestamp(now.saturating_mul(1000));
        let Some(next) = self.usage.resource_deadline(catalog, at) else {
            return json!({ "next_at": Json::Null });
        };
        let ms = if next.0 <= at.0 {
            now
        } else {
            next.0.saturating_add(999).div_euclid(1000)
        };
        json!({ "next_at": ms })
    }

    /// `SHOW RESOURCE MONITORS` の静的な行に、当日の使用量と発火・通知の記録を入れる。
    pub(super) fn fill_resource_monitor_rows(
        catalog: &Catalog,
        usage: &Usage,
        rows: &mut ResultSet,
        now: Timestamp,
    ) -> Result<()> {
        let index = |name: &str| rows.columns.iter().position(|c| c.name == name);
        let Some(name_i) = index("name") else {
            return Ok(());
        };
        let monitors: Vec<(String, ObjectId, ResourceMonitorDetail)> = catalog
            .objects()
            .filter(|o| {
                o.is_active() && o.kind == shirokuma_core::kind::ObjectKind::ResourceMonitor
            })
            .filter_map(|o| match &o.detail {
                shirokuma_core::catalog::Detail::ResourceMonitor(detail) => {
                    Some((o.name.as_str().to_string(), o.id, detail.clone()))
                }
                _ => None,
            })
            .collect();
        for row in &mut rows.rows {
            let Some(Value::Text(name)) = row.get(name_i) else {
                continue;
            };
            let Some((_, id, detail)) = monitors.iter().find(|(n, _, _)| n == name) else {
                continue;
            };
            let usage_micros = usage.monitor_usage_micros(*id, now);
            let fired = usage.monitor_fired(*id, now);
            let notifications = usage.monitor_notifications(*id);
            let set = |row: &mut Vec<Value>, column: &str, value: Value| {
                if let Some(i) = index(column)
                    && let Some(cell) = row.get_mut(i)
                {
                    *cell = value;
                }
            };
            let used = shirokuma_core::usage::Usage::monitor_used_credits(usage_micros);
            let quota = i64::try_from(detail.credit_quota).unwrap_or(i64::MAX);
            set(row, "used_credits", Value::Int(used));
            set(
                row,
                "remaining_credits",
                Value::Int(quota.saturating_sub(used)),
            );
            set(
                row,
                "used_micros",
                Value::Int(i64::try_from(usage_micros).unwrap_or(i64::MAX)),
            );
            let fired_text = fired
                .iter()
                .map(|t| t.display())
                .collect::<Vec<_>>()
                .join(",");
            set(row, "fired_triggers", Value::Text(fired_text));
            let has = |action: ResourceMonitorAction| fired.iter().any(|t| t.action == action);
            let notify_fired = has(ResourceMonitorAction::Notify);
            let suspend_fired = has(ResourceMonitorAction::Suspend);
            let immediate_fired = has(ResourceMonitorAction::SuspendImmediate);
            set(row, "notify_fired", Value::Bool(notify_fired));
            set(row, "notified", Value::Bool(notify_fired));
            set(row, "suspend_fired", Value::Bool(suspend_fired));
            set(row, "suspend_immediate_fired", Value::Bool(immediate_fired));
            set(
                row,
                "notification_count",
                Value::Int(i64::try_from(notifications.len()).unwrap_or(i64::MAX)),
            );
            let last = notifications.iter().map(|n| n.at).max();
            set(
                row,
                "last_notified_on",
                last.map_or(Value::Null, |t| Value::Int(t.0)),
            );
            let record = notifications
                .iter()
                .map(|n| format!("{}%@{}us/{}us", n.percent, n.at.0, n.usage_micros))
                .collect::<Vec<_>>()
                .join(",");
            set(row, "notifications", Value::Text(record));
        }
        Ok(())
    }
}
