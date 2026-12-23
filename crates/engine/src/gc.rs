//! §7.4. A plan is inert. The account persists the roots before allowing
//! any catalog mutation, then holds the publication fence through sweep.
use crate::error::{EngineError, ErrorCode, Result};
use crate::{Engine, EngineConfig};
use iceberg::{TableRequirement, TableUpdate, table::Table};
use opendal::{Operator, services::S3};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// A physical name belongs to this account by construction (account log).
/// Keep all snapshots of a retained DROP. An orphan must be explicitly retired.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Target {
    pub namespace: String,
    pub table: String,
    /// Confirmed UUID, or the unique creation receipt for pre-publication failures.
    pub identity: String,
    pub retired: bool,
    pub cutoff_ms: Option<i64>,
    #[serde(default)]
    pub retain_zero: bool,
    /// Read/clone pins are strings on the wire to avoid JS rounding.
    #[serde(default)]
    pub pins: BTreeSet<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Inventory {
    pub generation: u64,
    pub targets: Vec<Target>,
    /// Roots saved before unregistering a table, including shared files.
    pub roots: BTreeSet<String>,
    #[serde(default)]
    pub protected_prefixes: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    pub inventory: Inventory,
    versions: BTreeMap<String, String>,
    pub roots: BTreeSet<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Report {
    pub storage_bytes: String,
    pub expired: usize,
    pub unregistered: usize,
    pub deleted: usize,
    pub deferred: usize,
    pub roots: BTreeSet<String>,
}

fn changed() -> EngineError {
    EngineError::new(
        ErrorCode::CatalogVersionChanged,
        "GC inventory changed; rescan required",
    )
}

fn io_error(error: opendal::Error) -> EngineError {
    EngineError::internal(format!("GC storage operation failed ({:?})", error.kind()))
}

fn physical(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix)
        .is_some_and(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn stream_pin(pin: &str) -> Option<(Option<i64>, i64, bool)> {
    let rest = pin.strip_prefix("stream:")?;
    let mut parts = rest.split(':');
    let start = match parts.next()? {
        "empty" => None,
        v => Some(v.parse::<i64>().ok()?),
    };
    let cutoff = parts.next()?.parse::<i64>().ok()?;
    let append_only = match parts.next()? {
        "1" => true,
        "0" => false,
        _ => return None,
    };
    // The trailing token is reserved for a fixed end; currently always "latest".
    let _ = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    Some((start, cutoff, append_only))
}

fn stream_protected(t: &Table, pins: &BTreeSet<String>) -> Result<BTreeSet<i64>> {
    let m = t.metadata();
    let mut protected = BTreeSet::new();
    let mut chain: Vec<(i64, i64)> = Vec::new();
    let mut cursor = m.current_snapshot_id();
    let mut seen = BTreeSet::new();
    while let Some(id) = cursor {
        if !seen.insert(id) {
            return Err(changed());
        }
        let Some(s) = m.snapshot_by_id(id) else { break };
        chain.push((id, s.timestamp_ms()));
        cursor = s.parent_snapshot_id();
    }
    for pin in pins {
        let Some((start, cutoff, _append_only)) = stream_pin(pin) else {
            return Err(changed());
        };
        // Stream の読み取りは起点から現在までの親チェーンをたどる。通常版も
        // 中間の版が消えるとチェーンが切れるため、有効期限内の連続区間を保護する。
        if let Some(start) = start {
            if let Some(pos) = chain.iter().position(|(id, _)| *id == start) {
                for &(id, ts) in &chain[..=pos] {
                    if ts >= cutoff {
                        protected.insert(id);
                    }
                }
            } else if let Some(s) = m.snapshot_by_id(start)
                && s.timestamp_ms() >= cutoff
            {
                protected.insert(start);
            }
        } else {
            for &(id, ts) in &chain {
                if ts >= cutoff {
                    protected.insert(id);
                }
            }
        }
    }
    Ok(protected)
}

/// Keep the last commit before the window: it is visible at the left
/// boundary and is the parent of the first in-window STATEMENT.
fn expirable(t: &Table, target: &Target) -> Result<Vec<i64>> {
    let Some(cutoff) = target.cutoff_ms else {
        return Ok(vec![]);
    };
    // registerTable copies the entire ancestry, not just the chosen manifest.
    // Numeric snapshot pins keep the historical "no expiration" behavior.
    if !target.pins.is_empty() && !target.pins.iter().all(|p| p.starts_with("stream:")) {
        return Ok(vec![]);
    }
    let protected = stream_protected(t, &target.pins)?;
    let m = t.metadata();
    let mut cursor = m.current_snapshot_id();
    let mut visited = BTreeSet::new();
    let mut expired = Vec::new();
    let mut boundary = false;
    while let Some(id) = cursor {
        if !visited.insert(id) {
            return Err(changed());
        }
        let Some(s) = m.snapshot_by_id(id) else { break };
        if target.retain_zero || s.timestamp_ms() < cutoff {
            if boundary && !protected.contains(&id) {
                expired.push(id);
            }
            boundary = true;
        }
        cursor = s.parent_snapshot_id();
    }
    // Never prune a named branch or tag, or an incomplete history.
    let raw = serde_json::to_value(m)?;
    if raw["refs"]
        .as_object()
        .is_some_and(|refs| refs.keys().any(|k| k != "main"))
    {
        return Ok(vec![]);
    }
    Ok(expired)
}

impl Engine {
    /// Metadata only. No catalog purge or physical deletion here.
    async fn expire(&self, target: &Target, table: &Table) -> Result<usize> {
        let ids = expirable(table, target)?;
        let count = ids.len();
        if count == 0 {
            return Ok(0);
        }
        let m = table.metadata();
        let requirements = [
            TableRequirement::UuidMatch { uuid: m.uuid() },
            TableRequirement::RefSnapshotIdMatch {
                r#ref: "main".into(),
                snapshot_id: m.current_snapshot_id(),
            },
            TableRequirement::CurrentSchemaIdMatch {
                current_schema_id: m.current_schema_id(),
            },
        ];
        let updates = [TableUpdate::RemoveSnapshots { snapshot_ids: ids }];
        let res = self
            .rest()
            .commit(
                &target.namespace,
                &target.table,
                serde_json::to_value(requirements)?,
                serde_json::to_value(updates)?,
                None,
            )
            .await?;
        if !(200..300).contains(&res.status) {
            return Err(changed());
        }
        Ok(count)
    }
}

/// A dedicated bucket and explicit credentials are required. Never infer
/// delete authority from a catalog token or a missing table.
pub struct Collector<'a> {
    engine: &'a Engine,
    store: Operator,
    prefix: String,
}

impl<'a> Collector<'a> {
    pub fn new(engine: &'a Engine, cfg: &EngineConfig, bucket: &str) -> Result<Self> {
        let Some((access, secret)) = cfg
            .s3_access_key_id
            .as_deref()
            .zip(cfg.s3_secret_access_key.as_deref())
        else {
            return Err(EngineError::internal(
                "GC requires dedicated object storage access",
            ));
        };
        if bucket.is_empty() || bucket.contains('/') || access.is_empty() || secret.is_empty() {
            return Err(EngineError::internal("Invalid GC storage configuration"));
        }
        let mut builder = S3::default()
            .bucket(bucket)
            .region(&cfg.s3_region)
            .access_key_id(access)
            .secret_access_key(secret);
        if let Some(endpoint) = &cfg.s3_endpoint {
            builder = builder.endpoint(endpoint);
        }
        if !cfg.s3_path_style {
            builder = builder.enable_virtual_host_style();
        }
        let store = Operator::new(builder)
            .map_err(io_error)?
            .layer(opendal::layers::RetryLayer::default().with_max_times(3));
        Ok(Self {
            engine,
            store,
            prefix: format!("s3://{bucket}/"),
        })
    }

    fn key<'b>(&self, location: &'b str) -> Result<&'b str> {
        let key = location.strip_prefix(&self.prefix).ok_or_else(changed)?;
        if key
            .split('/')
            .any(|p| p.is_empty() || p == "." || p == "..")
            || key.contains(['\\', '%', '?', '#'])
            || key.trim() != key
        {
            return Err(changed());
        }
        Ok(key)
    }

    async fn load(&self, target: &Target) -> Result<Option<Table>> {
        if !physical(&target.namespace, "d_") || !physical(&target.table, "t_") {
            return Err(changed());
        }
        match self.engine.load(&target.namespace, &target.table).await {
            Ok(t)
                if target.identity == t.metadata().uuid().to_string()
                    || (target.identity.starts_with("shirokuma.op.")
                        && t.metadata().properties().contains_key(&target.identity)) =>
            {
                Ok(Some(t))
            }
            Ok(_) => Err(changed()),
            Err(e) if e.code == ErrorCode::ObjectNotFound && target.retired => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub async fn plan(&self, inventory: Inventory) -> Result<Plan> {
        let mut versions = BTreeMap::new();
        let mut roots = inventory.roots.clone();
        let mut names = BTreeSet::new();
        for target in &inventory.targets {
            if !names.insert(&target.table) {
                return Err(changed());
            }
            let Some(table) = self.load(target).await? else {
                continue;
            };
            let root = table.metadata().location().trim_end_matches('/');
            self.key(root)?;
            let location = table.metadata_location().ok_or_else(changed)?;
            if !location.starts_with(&format!("{root}/metadata/")) {
                return Err(changed());
            }
            versions.insert(target.table.clone(), location.to_owned());
            roots.insert(root.to_owned());
        }
        for root in &roots {
            self.key(root)?;
        }
        Ok(Plan {
            inventory,
            versions,
            roots,
        })
    }

    /// Run only under the account's exclusive publication fence. The second
    /// pass never trusts an old candidate list, even after an interrupted drop.
    pub async fn collect(&self, plan: &Plan, current: Inventory) -> Result<Report> {
        let _exclusive = self.engine.gc_fence.try_write().map_err(|_| changed())?;
        if plan.inventory != current || self.plan(current.clone()).await? != *plan {
            return Err(changed());
        }
        let mut report = Report::default();
        for target in &current.targets {
            let Some(table) = self.load(target).await? else {
                continue;
            };
            if table.metadata_location() != plan.versions.get(&target.table).map(String::as_str) {
                return Err(changed());
            }
            if target.retired && target.pins.is_empty() {
                self.engine
                    .rest()
                    .drop_table_keep_files(&target.namespace, &target.table)
                    .await?;
                report.unregistered += 1;
            } else {
                report.expired += self.engine.expire(target, &table).await?;
            }
        }
        let mut inventory = current;
        inventory.roots.clone_from(&plan.roots);
        let after = self.plan(inventory.clone()).await?;
        let mut candidates = BTreeSet::new();
        for root in &after.roots {
            let path = format!("{}/", self.key(root)?);
            for entry in self
                .store
                .list_with(&path)
                .recursive(true)
                .await
                .map_err(io_error)?
            {
                if !entry.metadata().is_file() {
                    continue;
                }
                let key = entry.path();
                let relative = key.strip_prefix(&path).ok_or_else(changed)?;
                let object = format!("{}{key}", self.prefix);
                self.key(&object)?;
                let known = (relative.starts_with("data/") && relative.ends_with(".parquet"))
                    || (relative.starts_with("metadata/")
                        && (relative.ends_with(".avro") || relative.ends_with(".metadata.json")));
                if !known
                    || inventory
                        .protected_prefixes
                        .iter()
                        .any(|p| object.starts_with(p))
                {
                    report.deferred += 1;
                    report.roots.insert(root.clone());
                } else {
                    candidates.insert((root.clone(), object));
                }
            }
        }
        // Candidates exist before this final scan. A missing live table,
        // manifest or uncertain version aborts the whole sweep.
        let mut live = BTreeSet::new();
        let mut sizes = BTreeMap::new();
        for target in &inventory.targets {
            if let Some(t) = self.load(target).await? {
                if t.metadata_location() != after.versions.get(&target.table).map(String::as_str) {
                    return Err(changed());
                }
                live.extend(Engine::files_of(&t, &mut sizes).await?);
            }
        }
        // Never infer that paths with ambiguous encoding are distinct objects.
        for location in &live {
            self.key(location)?;
        }
        report.storage_bytes = sizes
            .values()
            .copied()
            .fold(0_u64, u64::saturating_add)
            .to_string();
        if self.plan(inventory).await? != after {
            return Err(changed());
        }
        for (root, object) in candidates {
            if live.contains(&object) {
                report.roots.insert(root);
            } else {
                self.store
                    .delete(self.key(&object)?)
                    .await
                    .map_err(io_error)?;
                report.deleted += 1;
            }
        }
        Ok(report)
    }
}
