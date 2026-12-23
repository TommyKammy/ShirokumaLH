//! Rebuild the same bounded history from the durable account journal on replay.
//! Instance intervals come from the cost ledger, including forced stops and pool transfers.
use super::{Account, Entry, ResultSet};
use shirokuma_contracts::result::{
    ColumnType::{Int, Text, Timestamp},
    Value,
};
use shirokuma_core::catalog::Detail;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

const LIMIT: usize = 10_000;
#[derive(Default)]
pub(super) struct Metering {
    // DROP can be journaled before the Gate reports the physical stop.
    // Keep the last published identity only while that ID still has runs.
    retired: BTreeMap<String, Warehouse>,
    events: VecDeque<Vec<Value>>,
    completed: VecDeque<Vec<Value>>,
}
#[derive(Clone)]
struct Warehouse {
    name: String,
    size: &'static str,
    state: &'static str,
}
pub(super) struct Snapshot {
    at: i64,
    warehouses: BTreeMap<String, Warehouse>,
    running: BTreeMap<String, (i64, String)>,
}
impl Snapshot {
    pub(super) fn before(a: &Account, e: &Entry) -> Option<Self> {
        let now = match e {
            Entry::InstanceStart { now, .. }
            | Entry::InstanceStop { now, .. }
            | Entry::GateInstanceStop { now, .. }
            | Entry::WarehouseEvent { now, .. }
            | Entry::ResourceTick { now }
            | Entry::Execute { now, .. } => now,
            _ => return None,
        };
        Some(Self::read(a, now.saturating_mul(1000)))
    }

    fn read(a: &Account, at: i64) -> Self {
        let mut warehouses = BTreeMap::new();
        if let Some(c) = &a.catalog {
            for o in c.objects() {
                if let Detail::Warehouse(w) = &o.detail {
                    warehouses.insert(
                        format!("{:032x}", o.id.0),
                        Warehouse {
                            name: o.name.as_str().into(),
                            size: w.target_size.unwrap_or(w.size).name(),
                            state: w.state.name(),
                        },
                    );
                }
            }
        }
        let running = a
            .usage
            .running()
            .map(|(id, r)| (id.into(), (r.since.0, r.size.clone())))
            .collect();
        Self {
            at,
            warehouses,
            running,
        }
    }

    fn interval(
        &self,
        metering: &Metering,
        key: &str,
        start: i64,
        size: &str,
        finished: bool,
    ) -> Option<Vec<Value>> {
        let id = key.split('@').next()?;
        let w = self
            .warehouses
            .get(id)
            .or_else(|| metering.retired.get(id))?;
        let end = self.at.max(start);
        Some(vec![
            id.into(),
            w.name.clone().into(),
            size.into(),
            start.into(),
            if finished { end.into() } else { Value::Null },
            (end.saturating_sub(start) / 1000).into(),
        ])
    }

    pub(super) fn record(self, a: &mut Account) {
        let after = Self::read(a, self.at);
        let m = &mut a.metering;
        for (key, (start, size)) in &self.running {
            if self.running.get(key) != after.running.get(key)
                && let Some(row) = self.interval(m, key, *start, size, true)
            {
                m.completed.push_back(row);
            }
        }
        let mut event = |id: &str, w: &Warehouse, name: &str, size: &str| {
            m.events.push_back(vec![
                self.at.into(),
                id.into(),
                w.name.clone().into(),
                name.into(),
                w.state.into(),
                size.into(),
            ]);
        };
        for (id, w) in &after.warehouses {
            match self.warehouses.get(id) {
                None => event(id, w, "CREATE", w.size),
                Some(old) if old.size != w.size => event(id, w, "RESIZE", w.size),
                Some(old) if old.state != w.state => event(id, w, "STATE_CHANGE", w.size),
                _ => (),
            }
        }
        for (id, w) in &self.warehouses {
            if !after.warehouses.contains_key(id) {
                event(id, w, "DROP", w.size);
                m.retired.insert(id.clone(), w.clone());
            }
        }
        for (from, to, label) in [(&self, &after, "STOP"), (&after, &self, "START")] {
            for (key, run) in &from.running {
                if to.running.get(key) != Some(run)
                    && let Some(id) = key.split('@').next()
                    && let Some(w) = from.warehouses.get(id).or_else(|| m.retired.get(id))
                {
                    event(id, w, label, &run.1);
                }
            }
        }
        if !m.retired.is_empty() {
            let running: BTreeSet<_> = after
                .running
                .keys()
                .filter_map(|key| key.split('@').next())
                .collect();
            m.retired.retain(|id, _| running.contains(id.as_str()));
        }
        while m.events.len() > LIMIT {
            m.events.pop_front();
        }
        while m.completed.len() > LIMIT {
            m.completed.pop_front();
        }
    }
}

impl Account {
    pub(super) fn measurements(&self, name: &str, ms: Option<i64>) -> Option<ResultSet> {
        match name {
            "SHIROKUMA.ACCOUNT_USAGE.WAREHOUSE_EVENTS_HISTORY" => {
                let mut rows = ResultSet::new(&[
                    ("TIMESTAMP", Timestamp),
                    ("WAREHOUSE_ID", Text),
                    ("WAREHOUSE_NAME", Text),
                    ("EVENT_NAME", Text),
                    ("EVENT_STATE", Text),
                    ("WAREHOUSE_SIZE", Text),
                ]);
                rows.rows.extend(self.metering.events.iter().cloned());
                Some(rows)
            }
            "SHIROKUMA.ACCOUNT_USAGE.WAREHOUSE_METERING_HISTORY" => {
                let mut rows = ResultSet::new(&[
                    ("WAREHOUSE_ID", Text),
                    ("WAREHOUSE_NAME", Text),
                    ("WAREHOUSE_SIZE", Text),
                    ("START_TIME", Timestamp),
                    ("END_TIME", Timestamp),
                    ("RUN_TIME_MS", Int),
                ]);
                rows.rows.extend(self.metering.completed.iter().cloned());
                if let Some(ms) = ms {
                    let snapshot = Snapshot::read(self, ms.saturating_mul(1000));
                    for (key, (since, size)) in &snapshot.running {
                        if let Some(row) =
                            snapshot.interval(&self.metering, key, *since, size, false)
                        {
                            rows.push(row);
                        }
                    }
                }
                Some(rows)
            }
            _ => None,
        }
    }
}
