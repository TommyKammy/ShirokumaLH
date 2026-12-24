//! Only the account journal can establish ownership and retirement. Do not
//! infer orphanhood from SELECT visibility or a warehouse's namespace list.
use super::*;
use shirokuma_core::param::ParamValue;
use shirokuma_sql::control::physical_table;

impl Account {
    pub fn gc_locked(&self) -> bool {
        self.gc_at.is_some()
    }

    fn gc_ready(&self) -> bool {
        self.pending.is_empty()
            && self.pending_columns.is_empty()
            && self.pending_streams.is_empty()
            && self.wap.is_empty()
            && self.ledger.operations().all(|op| op.state.is_decided())
    }

    pub fn gc_inventory(&self, now: i64) -> Result<Json> {
        let now = self.gc_at.unwrap_or(now);
        let at = self.time(now);
        let mut catalog = self.catalog()?.clone();
        if !self.gc_ready() || catalog.pending_operations().next().is_some() {
            return Ok(json!({"busy":true}));
        }
        catalog.purge_expired(at)?;
        let owned = &self.gc_owned;
        if catalog
            .objects()
            .any(|o| o.kind == ObjectKind::Table && !owned.contains_key(&o.id))
        {
            return Err(internal("Incomplete GC ownership journal"));
        }
        let mut targets = Vec::new();
        for (&id, (ns, identity)) in owned {
            let retired = catalog.object(id).is_none();
            let days = if !retired && catalog.is_live(id) {
                let ParamValue::Int(days) =
                    catalog.object_param(id, Param::DataRetentionTimeInDays)
                else {
                    return Err(internal("Missing retention for GC"));
                };
                Some(days)
            } else {
                None
            };
            // Stream が参照する起点・中間履歴と、未決着の予約を保護する。延長の上限は
            // 通常の保持と MAX_DATA_EXTENSION_TIME_IN_DAYS の大きい方（短縮しない）。
            let mut pins = BTreeSet::new();
            let mut protect = |start: Option<i64>, append_only: bool| -> Result<()> {
                let max_days = match catalog.object_param(id, Param::MaxDataExtensionTimeInDays) {
                    ParamValue::Int(days) => days,
                    _ => return Err(internal("Missing extension retention for GC")),
                };
                let effective = days.unwrap_or(0).max(max_days);
                let cutoff = now.saturating_sub(effective * 86_400_000);
                pins.insert(format!(
                    "stream:{}:{}:{}:{}",
                    start.map_or_else(|| "empty".into(), |v| v.to_string()),
                    cutoff,
                    if append_only { 1 } else { 0 },
                    "latest"
                ));
                Ok(())
            };
            if !retired {
                for o in catalog.objects() {
                    if let shirokuma_core::catalog::Detail::Stream(detail) = &o.detail
                        && detail.source == id
                        && o.is_active()
                    {
                        protect(
                            catalog
                                .stream_reservation(o.id)
                                .and_then(|r| r.start)
                                .or(detail.consumed),
                            detail.append_only,
                        )?;
                    }
                }
            }
            for reservation in catalog.stream_reservations().filter(|r| r.source == id) {
                // 予約が残っている間は、DROP された Stream の区間も保護する。
                protect(reservation.start, reservation.append_only)?;
            }
            targets.push(json!({"namespace":ns,"identity":identity, "table":physical_table(id), "retired":retired,
                "cutoff_ms":days.map(|d| now.saturating_sub(d * 86_400_000)),
                "retain_zero":days == Some(0),
                "pins":pins}));
        }
        let prefixes: Vec<_> = self
            .ledger
            .operations()
            .filter_map(|op| op.lease.as_ref())
            .filter(|lease| lease.expires_at > at)
            .flat_map(|lease| &lease.prefixes)
            .collect();
        Ok(
            json!({"generation":self.version, "targets":targets, "roots":self.gc_roots,
            "protected_prefixes":prefixes, "locked":self.gc_at.is_some(), "now":now}),
        )
    }

    pub(super) fn gc_checkpoint(
        &mut self,
        generation: u64,
        now: i64,
        roots: &BTreeSet<String>,
        finish: bool,
        storage_bytes: Option<&str>,
    ) -> Result<Applied> {
        if self.version != generation || self.gc_at.is_some() != finish || !self.gc_ready() {
            return Err(Error::new(
                ErrorCode::CatalogVersionChanged,
                "GC requires a fresh inventory",
            ));
        }
        if finish {
            if let Some(bytes) = storage_bytes {
                self.usage.reconcile_storage(
                    bytes
                        .parse()
                        .map_err(|_| internal("Invalid GC storage size"))?,
                );
            }
            self.gc_at = None;
        } else {
            let at = self.time(now);
            let catalog = self
                .catalog
                .as_mut()
                .ok_or_else(|| internal("Missing catalog"))?;
            if catalog.pending_operations().next().is_some() {
                return Err(Error::new(
                    ErrorCode::CatalogVersionChanged,
                    "Publication pending",
                ));
            }
            catalog.purge_expired(at)?;
            self.gc_at = Some(now);
        }
        self.gc_roots.clone_from(roots);
        Ok(Applied {
            changed: true,
            reply: json!({"kind":"done"}),
        })
    }
}
