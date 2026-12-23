//! Resource Monitor の割り当てと停止状態（仕様書 §9.13.3）。

use alloc::collections::BTreeMap;

use super::{Catalog, Detail, GrantTarget, ObjectKind, Principal};
use crate::error::{Error, ErrorCode, Result};
use crate::id::ObjectId;
use crate::ident::{Ident, ObjectName};
use crate::resource::{ResourceMonitorBlock, ResourceMonitorDetail};
use crate::warehouse::WarehouseState;

impl Catalog {
    /// Resource Monitor の定義。
    pub fn resource_monitor_detail(&self, id: ObjectId) -> Option<&ResourceMonitorDetail> {
        match &self.objects.get(&id)?.detail {
            Detail::ResourceMonitor(detail) => Some(detail),
            _ => None,
        }
    }

    /// 公開中のウェアハウスの、Resource Monitor の割り当て（`None` は未割り当て）。
    pub fn warehouse_monitor_assignments(&self) -> BTreeMap<ObjectId, Option<ObjectId>> {
        self.objects
            .values()
            .filter(|o| o.is_active() && o.kind == ObjectKind::Warehouse)
            .filter_map(|o| match &o.detail {
                Detail::Warehouse(w) => Some((o.id, w.resource_monitor)),
                _ => None,
            })
            .collect()
    }

    /// ウェアハウスに割り当てられた Resource Monitor の ID。
    pub fn warehouse_resource_monitor(&self, warehouse: ObjectId) -> Option<ObjectId> {
        match &self.objects.get(&warehouse)?.detail {
            Detail::Warehouse(w) => w.resource_monitor,
            _ => None,
        }
    }

    /// ウェアハウスの Resource Monitor の停止状態。
    pub fn warehouse_monitor_block(&self, warehouse: ObjectId) -> Option<ResourceMonitorBlock> {
        match &self.objects.get(&warehouse)?.detail {
            Detail::Warehouse(w) => w.monitor_block,
            _ => None,
        }
    }

    /// `ALTER WAREHOUSE w SET RESOURCE_MONITOR = m` / `UNSET RESOURCE_MONITOR`。
    /// 作成と割り当て・解除は ACCOUNTADMIN に限定する。
    pub fn assign_resource_monitor(
        &mut self,
        p: &Principal,
        warehouse: &Ident,
        monitor: Option<&Ident>,
    ) -> Result<bool> {
        self.transact(|c| {
            let rs = c.role_set(p)?;
            let warehouse_name = ObjectName::simple(warehouse.clone());
            let id = c.resolve_visible(
                rs.all(),
                ObjectKind::Warehouse,
                Default::default(),
                &warehouse_name,
            )?;
            if !rs.contains(c.system.accountadmin) {
                return Err(Error::insufficient("alter", &c.qualified_name(id)));
            }
            let monitor_id = match monitor {
                Some(name) => {
                    let monitor_name = ObjectName::simple(name.clone());
                    let found = c
                        .lookup(ObjectKind::ResourceMonitor, None, name)
                        .filter(|mid| c.is_visible(rs.all(), *mid));
                    Some(found.ok_or_else(|| Error::not_found(&monitor_name.to_sql()))?)
                }
                None => None,
            };
            let w = match &mut c.object_mut(id)?.detail {
                Detail::Warehouse(w) => w,
                _ => return Err(Error::internal("not a warehouse")),
            };
            let before = (w.resource_monitor, w.monitor_block);
            if before.0 != monitor_id || (monitor_id.is_none() && before.1.is_some()) {
                w.resource_monitor = monitor_id;
                // 割り当てを変える・解除するときは、前の Monitor の停止状態を外す。
                w.monitor_block = None;
                c.bump_object_version(id);
                return Ok(true);
            }
            Ok(false)
        })
    }

    /// 評価で決まった Resource Monitor の停止状態を、ウェアハウスに反映する。
    /// 新たに停止動作が発火したら `SUSPENDING` へ移す（実行中の文は監視側が終了を待つ）。
    pub fn apply_resource_monitor_blocks(
        &mut self,
        desired: &BTreeMap<ObjectId, Option<ResourceMonitorBlock>>,
    ) -> Result<bool> {
        let has_change = desired.iter().any(|(&id, &next)| {
            let Some(obj) = self.objects.get(&id) else {
                return false;
            };
            obj.is_active()
                && obj.kind == ObjectKind::Warehouse
                && matches!(&obj.detail, Detail::Warehouse(w) if w.monitor_block != next)
        });
        if !has_change {
            return Ok(false);
        }
        self.transact(|c| {
            let mut changed = false;
            for (&id, &next) in desired {
                let Some(obj) = c.objects.get(&id) else {
                    continue;
                };
                if !obj.is_active() || obj.kind != ObjectKind::Warehouse {
                    continue;
                }
                let (old, state) = match &obj.detail {
                    Detail::Warehouse(w) => (w.monitor_block, w.state),
                    _ => continue,
                };
                if old == next {
                    continue;
                }
                let w = match &mut c.objects.get_mut(&id).expect("checked").detail {
                    Detail::Warehouse(w) => w,
                    _ => continue,
                };
                if let Some(block) = next {
                    if (old.is_none() || old == Some(ResourceMonitorBlock::Suspend))
                        && matches!(
                            state,
                            WarehouseState::Started
                                | WarehouseState::Resuming
                                | WarehouseState::Resizing
                        )
                    {
                        w.apply(crate::warehouse::WarehouseEvent::Suspend)?;
                    }
                    w.monitor_block = Some(block);
                } else {
                    w.monitor_block = None;
                }
                c.bump_object_version(id);
                changed = true;
            }
            Ok(changed)
        })
    }

    /// 互換用: Resource Monitor の割り当てを直接 ID で変える（`alter_warehouse` の内部変更から使う）。
    pub(crate) fn set_warehouse_resource_monitor_id(
        &mut self,
        rs: &super::RoleSet,
        id: ObjectId,
        monitor: Option<ObjectId>,
    ) -> Result<bool> {
        if !rs.contains(self.system.accountadmin) {
            return Err(Error::insufficient("alter", &self.qualified_name(id)));
        }
        if let Some(monitor) = monitor {
            let ok = self.objects.get(&monitor).is_some_and(|o| {
                o.is_active()
                    && o.kind == ObjectKind::ResourceMonitor
                    && self.is_visible(rs.all(), monitor)
            });
            if !ok {
                return Err(Error::new(
                    ErrorCode::ObjectNotFound,
                    "Resource monitor does not exist or not authorized.",
                ));
            }
        }
        let w = match &mut self.object_mut(id)?.detail {
            Detail::Warehouse(w) => w,
            _ => return Err(Error::internal("not a warehouse")),
        };
        if w.resource_monitor == monitor && (monitor.is_some() || w.monitor_block.is_none()) {
            return Ok(false);
        }
        w.resource_monitor = monitor;
        w.monitor_block = None;
        self.bump_object_version(id);
        Ok(true)
    }

    /// Resource Monitor が割り当て済みか（DROP の拒否に使う）。
    pub(crate) fn resource_monitor_assigned(&self, id: ObjectId) -> bool {
        self.objects.values().any(|o| {
            o.is_active()
                && o.kind == ObjectKind::Warehouse
                && matches!(&o.detail, Detail::Warehouse(w) if w.resource_monitor == Some(id))
        })
    }

    /// Resource Monitor の一覧表示に使う、可視性の確認（OWNERSHIP・MONITOR・MODIFY のいずれか）。
    pub fn can_see_resource_monitor(
        &self,
        roles: &alloc::collections::BTreeSet<ObjectId>,
        id: ObjectId,
    ) -> bool {
        self.is_visible(roles, id)
            && (self.holds(
                roles,
                GrantTarget::Object(id),
                crate::privilege::Privilege::Ownership,
            ) || self.holds(
                roles,
                GrantTarget::Object(id),
                crate::privilege::Privilege::Monitor,
            ) || self.holds(
                roles,
                GrantTarget::Object(id),
                crate::privilege::Privilege::Modify,
            ))
    }
}
