//! Resolve only against the metadata loaded for this read. Never substitute the
//! current snapshot for an empty historical version or a missing parent.
use crate::engine::{Binding, Engine, StatementScope, ViewBinding};
use crate::error::{EngineError, ErrorCode, Result};
use crate::pinned::{PinnedTable, PinnedVersion};
use crate::policy::ResolvedPolicies;
use iceberg::table::Table;
use shirokuma_contracts::scope::{HistoricalRead, HistoryPoint};
use std::collections::{BTreeMap, BTreeSet};

fn unavailable() -> EngineError {
    EngineError::new(
        ErrorCode::TimeTravelDataNotAvailable,
        "Time Travel data is not available for this table at the requested point.",
    )
}

fn as_of(read: &HistoricalRead) -> Result<i64> {
    let micros = match &read.point {
        HistoryPoint::Timestamp {
            text,
            timezone,
            format,
        } => crate::formats::parse_timestamp(text, format, timezone, false).map_err(|_| {
            EngineError::new(
                ErrorCode::InvalidParameterValue,
                "Invalid Time Travel timestamp.",
            )
        })?,
        HistoryPoint::Offset { seconds } => seconds
            .checked_mul(1000)
            .and_then(|delta| read.started_ms.checked_add(delta))
            .and_then(|ms| ms.checked_mul(1000))
            .ok_or_else(unavailable)?,
        HistoryPoint::Statement { .. } => return Err(unavailable()),
    };
    let at = micros
        .checked_sub(i64::from(read.before))
        .ok_or_else(unavailable)?
        .div_euclid(1000);
    if at < read.earliest_ms.max(read.created_ms) || micros > read.started_ms.saturating_mul(1000) {
        return Err(unavailable());
    }
    Ok(at)
}

pub(crate) fn pin(table: Table, read: &HistoricalRead) -> Result<PinnedTable> {
    let metadata = table.metadata();
    let table_uuid = metadata.uuid().to_string();
    let (snapshot_id, published_schema) = match &read.point {
        HistoryPoint::Statement {
            table_uuid: expected,
            snapshot_id,
            parent_snapshot_id,
            timestamp_ms,
        } => {
            if expected != &table_uuid
                || !(read.earliest_ms..=read.started_ms).contains(timestamp_ms)
            {
                return Err(unavailable());
            }
            let id = snapshot_id.parse().map_err(|_| unavailable())?;
            let snap = metadata.snapshot_by_id(id).ok_or_else(unavailable)?;
            if snap.timestamp_ms() != *timestamp_ms
                || snap.parent_snapshot_id().map(|p| p.to_string()) != *parent_snapshot_id
            {
                return Err(unavailable());
            }
            // DML does not change the schema. Its parent can precede an ALTER.
            (
                if read.before {
                    snap.parent_snapshot_id()
                } else {
                    Some(id)
                },
                snap.schema_id(),
            )
        }
        _ => {
            let at = as_of(read)?;
            // Follow main, including fence snapshots, in commit order. For
            // identical millisecond timestamps the last commit wins.
            let mut id = metadata.current_snapshot_id();
            while let Some(current) = id {
                let snap = metadata.snapshot_by_id(current).ok_or_else(unavailable)?;
                if snap.timestamp_ms() <= at {
                    break;
                }
                id = snap.parent_snapshot_id();
            }
            let schema = read
                .schema_timeline
                .iter()
                .rev()
                .find(|(ms, _)| *ms <= at)
                .map(|(_, schema)| *schema);
            (id, schema)
        }
    };
    let schema_id = match (published_schema, snapshot_id) {
        (Some(schema), _) => schema,
        (None, Some(id)) => metadata
            .snapshot_by_id(id)
            .and_then(|s| s.schema_id())
            .ok_or_else(unavailable)?,
        (None, None) => 0,
    };
    metadata.schema_by_id(schema_id).ok_or_else(unavailable)?;
    PinnedTable::reopen(
        table,
        &PinnedVersion {
            table_uuid,
            snapshot_id,
            schema_id,
        },
    )
}

/// The catalog binds policy parameters to today's column names. Follow the
/// Iceberg field ID back to the selected schema, including after a rename.
/// Never authorize a different field just because its name was reused.
pub(crate) fn bind_policies(
    pinned: &PinnedTable,
    binding: &Binding,
    policies: &mut ResolvedPolicies,
) -> Result<()> {
    let current = binding
        .schema_id
        .and_then(|s| pinned.table().metadata().schema_by_id(s))
        .ok_or_else(unavailable)?;
    let old_name = |name: &str| {
        current
            .field_by_name(name)
            .and_then(|f| pinned.iceberg_schema().field_by_id(f.id))
            .map(|f| f.name.clone())
            .ok_or_else(|| {
                EngineError::new(
                    ErrorCode::PolicyViolation,
                    "The current policy cannot be applied to this historical schema.",
                )
            })
    };
    for arg in policies
        .row_access
        .iter_mut()
        .flat_map(|p| &mut p.args)
        .chain(policies.masks.iter_mut().flat_map(|p| &mut p.args))
    {
        arg.column = old_name(&arg.column)?;
    }
    for mask in &mut policies.masks {
        mask.column = old_name(&mask.column)?;
    }
    Ok(())
}

type Key = (String, String);
pub(crate) struct Tables(BTreeMap<Key, Table>);

fn key(b: &Binding) -> Key {
    (b.namespace.clone(), b.table.clone())
}

impl Tables {
    pub(crate) fn pin(&self, b: &Binding) -> Result<PinnedTable> {
        let table = self
            .0
            .get(&key(b))
            .ok_or_else(|| EngineError::internal("Missing statement dependency"))?;
        Engine::pin_loaded(table.clone(), b)
    }
}

/// Capture metadata once per physical object, not one snapshot per name.
/// The same table can be read at a past point by SQL and at the current
/// snapshot by a policy. Neither selector is allowed to affect the other.
pub(crate) async fn capture(engine: &Engine, scope: &StatementScope) -> Result<Option<Tables>> {
    if !scope.bindings.iter().any(|b| b.history.is_some()) {
        return Ok(None);
    }
    fn collect(b: &Binding, keys: &mut BTreeSet<Key>, mapping: bool) -> Result<()> {
        if mapping && (b.history.is_some() || b.snapshot_id.is_some() || b.frozen.is_some()) {
            return Err(EngineError::new(
                ErrorCode::PolicyViolation,
                "A policy mapping must use its statement-start version.",
            ));
        }
        keys.insert(key(b));
        if let Some(p) = &b.policies {
            for m in &p.mapping {
                collect(m, keys, true)?;
            }
        }
        Ok(())
    }
    fn view(v: &ViewBinding, keys: &mut BTreeSet<Key>) -> Result<()> {
        for b in &v.bindings {
            collect(b, keys, false)?;
        }
        for m in &v.row_access_mapping {
            collect(m, keys, true)?;
        }
        for nested in &v.views {
            view(nested, keys)?;
        }
        Ok(())
    }
    let mut keys = BTreeSet::new();
    for b in &scope.bindings {
        collect(b, &mut keys, false)?;
    }
    for v in &scope.views {
        view(v, &mut keys)?;
    }

    let tables = stable_set(
        &keys,
        |(ns, name)| engine.load(ns, name),
        |a, b| {
            a.metadata_location() == b.metadata_location()
                && a.metadata().uuid() == b.metadata().uuid()
                && a.metadata().current_snapshot_id() == b.metadata().current_snapshot_id()
                && a.metadata().current_schema_id() == b.metadata().current_schema_id()
        },
    )
    .await?;
    Ok(Some(Tables(tables)))
}

// §4.3.13: verification starts after the last dependency was acquired.
// Retry the whole set on change, never mix two attempts.
async fn stable_set<'a, T, F: Future<Output = Result<T>>>(
    keys: &'a BTreeSet<Key>,
    mut load: impl FnMut(&'a Key) -> F,
    same_version: impl Fn(&T, &T) -> bool,
) -> Result<BTreeMap<Key, T>> {
    'retry: for _ in 0..3 {
        let mut tables = BTreeMap::new();
        for key in keys {
            tables.insert(key.clone(), load(key).await?);
        }
        if tables.len() > 1 {
            for key in keys {
                if !same_version(&tables[key], &load(key).await?) {
                    continue 'retry;
                }
            }
        }
        return Ok(tables);
    }
    Err(EngineError::new(
        ErrorCode::CatalogVersionChanged,
        "Time Travel dependencies changed during statement preparation.",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn mapping_change_discards_the_entire_first_attempt() {
        let fact = ("ns".into(), "fact".into());
        let map = ("ns".into(), "map".into());
        let keys = BTreeSet::from([fact.clone(), map.clone()]);
        // Map changes during acquisition, fact changes after its verification.
        let mut versions = [1, 2, 1, 3, 4, 3, 4, 3].into_iter();
        let pinned = stable_set(
            &keys,
            |_| std::future::ready(Ok(versions.next().unwrap())),
            PartialEq::eq,
        )
        .await
        .unwrap();
        assert_eq!(pinned[&fact], 4);
        assert_eq!(pinned[&map], 3);
        assert_eq!(versions.next(), None);
    }

    #[tokio::test]
    async fn continuous_changes_never_return_a_partial_set() {
        let keys = BTreeSet::from([("ns".into(), "fact".into()), ("ns".into(), "map".into())]);
        let mut revision = 0;
        let error = stable_set(
            &keys,
            |_| {
                revision += 1;
                std::future::ready(Ok(revision))
            },
            PartialEq::eq,
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, ErrorCode::CatalogVersionChanged);
        assert_eq!(revision, 9);
    }
}
