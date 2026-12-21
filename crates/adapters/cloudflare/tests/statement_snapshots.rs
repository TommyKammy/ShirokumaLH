//! Cross-check HTTP receipts against the authoritative log before and after restart.
use serde::Deserialize;
use shirokuma_adapters_cloudflare::account::{Account, Entry, U128};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, BufRead};

#[derive(Deserialize)]
struct Receipt {
    query: U128,
    operation: U128,
}

#[test]
#[ignore = "scripts/contracts-row-ids.py provides the local account journal on stdin"]
fn statement_snapshots_at_recovery_boundaries() {
    let mut lines = io::stdin().lock().lines();
    type Chain = BTreeMap<String, (String, i64, Option<i64>, i32, i64)>;
    let (receipts, expected, chain): (BTreeMap<String, Receipt>, BTreeMap<U128, bool>, Chain) =
        serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
    let mut account = Account::new();
    let mut admissions = BTreeMap::new();
    for line in lines {
        let entry = serde_json::from_str(&line.unwrap()).unwrap();
        match &entry {
            Entry::AdmitInsert {
                operation,
                query_id,
                ..
            }
            | Entry::AdmitCtas {
                operation,
                query_id,
                ..
            }
            | Entry::AdmitUpload {
                operation,
                query_id,
                ..
            } => {
                admissions.entry(*operation).or_insert(query_id.unwrap());
            }
            _ => {}
        }
        assert!(account.apply(&entry).unwrap().changed);
    }

    // These operations stopped at different points around send and publication.
    for (operation, committed) in expected {
        let record = account.statement_snapshot(admissions[&operation]);
        assert_eq!(record.map(|r| r.operation), committed.then_some(operation));
    }
    let get = |name: &str| {
        let receipt = &receipts[name];
        assert_eq!(admissions[&receipt.operation], receipt.query, "{name}");
        let record = account.statement_snapshot(receipt.query).expect(name);
        assert_eq!(record.operation, receipt.operation);
        assert_eq!(record.schema_id, 0);
        assert!(record.timestamp_ms > 0);
        record
    };
    let first = get("first");
    let mut parent = None;
    let mut snapshots = BTreeSet::new();
    for name in ["first", "second", "update", "delete", "truncate"] {
        let current = get(name);
        assert_eq!(
            (
                current.table_uuid.clone(),
                current.snapshot_id,
                current.parent_snapshot_id,
                current.schema_id,
                current.timestamp_ms
            ),
            chain[name],
            "{name}"
        );
        assert_eq!(current.table, first.table);
        assert_eq!(current.table_uuid, first.table_uuid);
        assert_eq!(current.parent_snapshot_id, parent, "{name}");
        assert!(snapshots.insert(current.snapshot_id));
        parent = Some(current.snapshot_id);
    }
    for name in ["copy", "upload"] {
        let record = get(name);
        assert_ne!(record.table_uuid, first.table_uuid);
        assert_eq!(record.parent_snapshot_id, None);
    }
    assert_eq!(receipts["second"].operation, receipts["retry"].operation);
    assert_ne!(receipts["second"].query, receipts["retry"].query);
    for name in ["retry", "empty", "skip"] {
        assert!(
            account.statement_snapshot(receipts[name].query).is_none(),
            "{name}"
        );
    }
}
