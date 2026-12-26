//! Inspect physical Parquet files independently of SQL projection and recovery responses.
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;

use datafusion::arrow::array::{Array, AsArray};
use datafusion::arrow::datatypes::Int64Type;
use datafusion::parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use iceberg::TableUpdate;
use iceberg::spec::SnapshotRef;
use iceberg::table::Table;
use serde::{Deserialize, Serialize};
use shirokuma_engine::{
    Engine, EngineConfig, row_identity::FIELD_ID_PROPERTY, snapshot::CommitBody,
};

#[derive(Deserialize)]
struct Case {
    target: String,
    operation: String,
    point: String,
    seed: usize,
    pin: Pin,
    previous: Option<Pin>,
    body: Option<String>,
}
#[derive(Deserialize)]
struct Pin {
    namespace: String,
    table: String,
    table_uuid: String,
    snapshot_id: Option<String>,
}
#[derive(Serialize, Deserialize, PartialEq, Debug)]
struct Seen {
    files: BTreeSet<String>,
    rows: BTreeMap<String, i64>,
}

async fn inspect(table: &Table, snapshot: Option<&SnapshotRef>) -> Seen {
    let mut seen = Seen {
        files: BTreeSet::new(),
        rows: BTreeMap::new(),
    };
    let id: i32 = table.metadata().properties()[FIELD_ID_PROPERTY]
        .parse()
        .unwrap();
    let field = table
        .metadata()
        .current_schema()
        .as_struct()
        .fields()
        .iter()
        .find(|f| f.id == id)
        .unwrap();
    let Some(snapshot) = snapshot else {
        return seen;
    };
    for manifest in table
        .manifest_list_reader(snapshot)
        .load()
        .await
        .unwrap()
        .entries()
    {
        for entry in table
            .manifest_reader()
            .read(manifest)
            .await
            .unwrap()
            .entries()
            .iter()
            .filter(|e| e.is_alive())
        {
            let path = entry.data_file().file_path();
            assert!(seen.files.insert(path.to_string()));
            let bytes = table
                .file_io()
                .new_input(path)
                .unwrap()
                .read()
                .await
                .unwrap();
            for batch in ParquetRecordBatchReaderBuilder::try_new(bytes)
                .unwrap()
                .build()
                .unwrap()
            {
                let batch = batch.unwrap();
                assert_eq!(
                    batch
                        .schema()
                        .field_with_name(&field.name)
                        .unwrap()
                        .metadata()
                        .get("PARQUET:field_id"),
                    Some(&id.to_string())
                );
                let ids = batch
                    .column_by_name(&field.name)
                    .unwrap()
                    .as_string::<i32>();
                let values = batch
                    .column_by_name("ID")
                    .unwrap()
                    .as_primitive::<Int64Type>();
                assert_eq!(ids.null_count(), 0);
                for (text, value) in ids.iter().zip(values.iter()) {
                    let text = text.unwrap();
                    let uuid = uuid::Uuid::parse_str(text).unwrap();
                    assert_eq!(uuid.get_version_num(), 7);
                    assert_eq!(uuid.get_variant(), uuid::Variant::RFC4122);
                    assert_eq!(uuid.to_string(), text);
                    assert!(
                        seen.rows.insert(text.into(), value.unwrap()).is_none(),
                        "duplicate physical ID"
                    );
                }
            }
        }
    }
    seen
}

#[derive(Serialize, Deserialize)]
struct Before {
    live: Seen,
    prepared: Option<Seen>,
    body: Option<String>,
}

#[tokio::test]
#[ignore = "called by scripts/contracts.sh against stopped edges"]
async fn physical_row_ids_at_recovery_boundaries() {
    let root = PathBuf::from(std::env::var("ROW_ID_CONTRACT_DIR").unwrap());
    let phase = std::env::var("ROW_ID_CONTRACT_PHASE").unwrap();
    let cases: Vec<Case> =
        serde_json::from_slice(&fs::read(root.join(format!("row-id-{phase}.json"))).unwrap())
            .unwrap();
    let engine = Engine::connect(&EngineConfig::from_env().unwrap())
        .await
        .unwrap();
    for case in cases {
        let table = engine
            .load(&case.pin.namespace, &case.pin.table)
            .await
            .unwrap();
        assert_eq!(table.metadata().uuid().to_string(), case.pin.table_uuid);
        let live = inspect(&table, table.metadata().current_snapshot()).await;
        let prepared = if let Some(body) = &case.body {
            let commit = CommitBody::from_json(body).unwrap();
            let TableUpdate::AddSnapshot { snapshot } =
                serde_json::from_value(commit.updates[0].clone()).unwrap()
            else {
                panic!("missing add-snapshot");
            };
            Some(inspect(&table, Some(&std::sync::Arc::new(snapshot))).await)
        } else {
            None
        };
        let path = root.join(format!("row-id-before-{}.json", case.operation));
        if let Some(point) = case.point.strip_prefix("RID_COL_") {
            assert_eq!(live.rows.values().copied().collect::<Vec<_>>(), vec![1]);
            assert_eq!(table.metadata().snapshots().count(), 1);
            if phase == "stop" {
                fs::write(path, serde_json::to_vec(&live).unwrap()).unwrap();
            } else {
                let before: Seen = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
                assert_eq!(live, before);
                println!(
                    "OK {} columns {point}: same Parquet file, UUIDv7 and value",
                    case.target
                );
            }
            continue;
        }
        if let Some(point) = case.point.strip_prefix("RID_SELECT_") {
            let published = if phase == "stop" {
                matches!(point, "SENT" | "REPLY" | "ADMIN")
            } else {
                !matches!(
                    point,
                    "CHILD" | "CLAIMED" | "EMPTY" | "POLICY" | "VERSION" | "INVALID" | "NULLS"
                )
            };
            let key = format!("shirokuma.op.{}.0", case.operation.replace('-', ""));
            assert_eq!(
                table
                    .metadata()
                    .snapshots()
                    .filter(|s| s
                        .summary()
                        .additional_properties
                        .get(&key)
                        .is_some_and(|v| v == "insert"))
                    .count(),
                usize::from(published)
            );
            if published {
                let staged = prepared.as_ref().unwrap();
                assert_eq!(staged.rows.len(), if point == "SELF" { 200 } else { 2 });
                for (id, value) in &staged.rows {
                    assert_eq!(live.rows.get(id), Some(value));
                }
            }
            if phase == "stop" {
                assert_eq!(
                    prepared.is_some(),
                    matches!(
                        point,
                        "CHILD"
                            | "CHILD_RESEND"
                            | "CLAIMED"
                            | "SENT"
                            | "REPLY"
                            | "POLICY"
                            | "ADMIN"
                    )
                );
                fs::write(
                    path,
                    serde_json::to_vec(&Before {
                        live,
                        prepared,
                        body: case.body,
                    })
                    .unwrap(),
                )
                .unwrap();
            } else {
                let before: Before = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
                if before.prepared.is_some() {
                    assert_eq!(before.body, case.body);
                    assert_eq!(before.prepared, prepared);
                }
                if !published || matches!(point, "SENT" | "REPLY" | "ADMIN") {
                    assert_eq!(before.live, live);
                }
                for (id, value) in before.live.rows {
                    assert_eq!(live.rows.get(&id), Some(&value));
                }
                eprintln!(
                    "OK {} INSERT SELECT {}: {} physical UUIDv7 IDs",
                    case.target,
                    point,
                    live.rows.len()
                );
            }
            continue;
        }
        if let Some(point) = case.point.strip_prefix("RID_UPD_") {
            let metadata = table.metadata();
            let original = case.pin.snapshot_id.as_ref().unwrap().parse().unwrap();
            let base = inspect(&table, Some(metadata.snapshot_by_id(original).unwrap())).await;
            assert_eq!(base.rows.len(), 100);
            let already_sent = matches!(point, "ADMIN" | "SENT" | "REPLY");
            let published = if phase == "stop" {
                already_sent
            } else {
                !matches!(
                    point,
                    "CHILD"
                        | "CLAIMED"
                        | "ZERO"
                        | "VERSION"
                        | "POLICY"
                        | "VIOLATION"
                        | "NULLS"
                        | "CAST"
                )
            };
            let key = format!("shirokuma.op.{}.0", case.operation.replace('-', ""));
            let commits: Vec<_> = metadata
                .snapshots()
                .filter(|s| {
                    s.summary()
                        .additional_properties
                        .get(&key)
                        .is_some_and(|v| v == "update")
                })
                .collect();
            assert_eq!(commits.len(), usize::from(published));
            let expected = |delta: i64| {
                base.rows
                    .iter()
                    .map(|(uuid, old)| {
                        (
                            uuid.clone(),
                            if point == "ALL" || *old < 1030 {
                                old + delta
                            } else {
                                *old
                            },
                        )
                    })
                    .collect::<BTreeMap<_, _>>()
            };
            if let Some(saved) = &prepared {
                assert_eq!(saved.rows, expected(100));
            }
            if published {
                assert_eq!(
                    prepared.as_ref().unwrap(),
                    &inspect(&table, Some(commits[0])).await
                );
            }
            let delta = if matches!(point, "REPLY" | "VERSION") {
                50
            } else {
                0
            } + if published { 100 } else { 0 };
            assert_eq!(live.rows, expected(delta));
            if point == "ZERO" {
                assert_eq!(metadata.current_snapshot_id(), Some(original));
            }
            if phase == "stop" {
                fs::write(
                    path,
                    serde_json::to_vec(&Before {
                        live,
                        prepared,
                        body: case.body,
                    })
                    .unwrap(),
                )
                .unwrap();
            } else {
                let before: Before = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
                if before.prepared.is_some() {
                    assert_eq!(case.body, before.body);
                    assert_eq!(prepared, before.prepared);
                }
                if !published || already_sent {
                    assert_eq!(live, before.live);
                }
                eprintln!(
                    "OK {} UPDATE {}: {} stable UUIDv7 IDs, {} commits",
                    case.target,
                    point,
                    live.rows.len(),
                    commits.len()
                );
            }
            continue;
        }
        if let Some(point) = case.point.strip_prefix("RID_DEL_") {
            let metadata = table.metadata();
            let original = case.pin.snapshot_id.as_ref().unwrap().parse().unwrap();
            let base = inspect(&table, Some(metadata.snapshot_by_id(original).unwrap())).await;
            assert_eq!(base.rows.len(), 100);
            let published = if phase == "stop" {
                matches!(point, "SENT" | "ADMIN" | "ADMIN_ALL" | "REPLY")
            } else {
                !matches!(
                    point,
                    "CHILD" | "CLAIMED" | "ZERO" | "VERSION" | "POLICY" | "POLICY_ZERO"
                )
            };
            let key = format!("shirokuma.op.{}.0", case.operation.replace('-', ""));
            let commits: Vec<_> = metadata
                .snapshots()
                .filter(|s| {
                    s.summary()
                        .additional_properties
                        .get(&key)
                        .is_some_and(|v| v == "delete")
                })
                .collect();
            assert_eq!(commits.len(), usize::from(published));
            let mut survivors = base.rows.clone();
            survivors.retain(|_, id| !point.ends_with("ALL") && *id >= 30);
            if let Some(saved) = &prepared {
                assert_eq!(saved.rows, survivors);
            }
            if published {
                assert_eq!(
                    prepared.as_ref().unwrap(),
                    &inspect(&table, Some(commits[0])).await
                );
            }
            if point == "ZERO" {
                assert_eq!(metadata.current_snapshot_id(), Some(original));
            }
            let expected = if published { &survivors } else { &base.rows };
            for (id, v) in expected {
                assert_eq!(live.rows.get(id), Some(v));
            }
            assert_eq!(
                live.rows.len(),
                expected.len() + usize::from(matches!(point, "VERSION" | "REPLY"))
            );
            if phase == "stop" {
                fs::write(
                    path,
                    serde_json::to_vec(&Before {
                        live,
                        prepared,
                        body: case.body,
                    })
                    .unwrap(),
                )
                .unwrap();
            } else {
                let before: Before = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
                if before.prepared.is_some() {
                    assert_eq!(before.body, case.body);
                    assert_eq!(before.prepared, prepared);
                }
                if !published || matches!(point, "ADMIN" | "ADMIN_ALL" | "SENT" | "REPLY") {
                    assert_eq!(before.live, live);
                }
                eprintln!(
                    "OK {} DELETE {}: {} stable IDs, {} commits",
                    case.target,
                    point,
                    expected.len(),
                    commits.len()
                );
            }
            continue;
        }
        if case.point.starts_with("CTAS_") {
            if let Some(old) = case.previous {
                let before = engine.load(&old.namespace, &old.table).await.unwrap();
                assert_ne!(old.table_uuid, case.pin.table_uuid);
                assert_eq!(before.metadata().uuid().to_string(), old.table_uuid);
                if case.point == "CTAS_SWAP_SELF" {
                    let original = inspect(&before, before.metadata().current_snapshot()).await;
                    assert_eq!(original.rows.len(), 2);
                    assert!(original.rows.keys().all(|id| !live.rows.contains_key(id)));
                }
            }
            let sent = phase != "stop"
                || !matches!(
                    case.point.as_str(),
                    "CTAS_ZERO" | "CTAS_CREATED" | "CTAS_SWAP_CREATED" | "CTAS_IF_CREATED"
                );
            let expected = if sent && case.point != "CTAS_ZERO" {
                vec![42, 42]
            } else {
                vec![]
            };
            assert_eq!(live.rows.values().copied().collect::<Vec<_>>(), expected);
            let version = (
                table.metadata().uuid().to_string(),
                table.metadata().current_snapshot_id(),
                live,
            );
            assert_eq!(version.1.is_some(), sent);
            if phase == "stop" {
                fs::write(path, serde_json::to_vec(&version).unwrap()).unwrap();
            } else {
                let before: (String, Option<i64>, Seen) =
                    serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
                assert_eq!(before.0, version.0);
                if before.1.is_some() {
                    assert_eq!(before, version);
                }
            }
            println!(
                "OK {} {}: {} physical UUIDv7 row IDs",
                case.target,
                case.point,
                version.2.rows.len()
            );
            continue;
        }
        if case.point == "truncate_reply" {
            let key = format!(
                "shirokuma.op.{}.0",
                case.operation.replace('-', "").to_lowercase()
            );
            let commits = table
                .metadata()
                .snapshots()
                .filter(|s| {
                    s.summary()
                        .additional_properties
                        .get(&key)
                        .is_some_and(|v| v == "truncate")
                })
                .count();
            assert_eq!(commits, 1);
            assert!(prepared.as_ref().unwrap().rows.is_empty());
            assert_eq!(live.rows.values().copied().collect::<Vec<_>>(), vec![2]);
            let snapshot = table.metadata().current_snapshot_id().unwrap();
            if phase == "stop" {
                fs::write(path, serde_json::to_vec(&(snapshot, &live)).unwrap()).unwrap();
            } else {
                let before: (i64, Seen) = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
                assert_eq!(before, (snapshot, live));
                eprintln!(
                    "OK {} TRUNCATE replay: one commit, later row ID, files and snapshot preserved",
                    case.target
                );
            }
            continue;
        }
        let inserted = if phase == "stop" {
            matches!(case.point.as_str(), "sent" | "reply")
        } else {
            !matches!(case.point.as_str(), "claimed" | "empty" | "version")
        };
        let values = |seen: &Seen, value: i64| seen.rows.values().filter(|v| **v == value).count();
        assert_eq!(values(&live, 42), if inserted { 2 } else { 0 });
        assert_eq!(values(&live, 7), case.seed);
        assert_eq!(
            live.rows.len(),
            case.seed + 2 * usize::from(inserted) + usize::from(case.point == "version")
        );
        if phase == "stop" {
            assert_eq!(
                prepared.is_some(),
                matches!(case.point.as_str(), "child" | "claimed" | "sent" | "reply")
            );
            if let Some(ref saved) = prepared {
                assert_eq!(values(saved, 42), 2);
            }
            fs::write(
                path,
                serde_json::to_vec(&Before {
                    live,
                    prepared,
                    body: case.body,
                })
                .unwrap(),
            )
            .unwrap();
        } else {
            let before: Before = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
            for (id, value) in before.live.rows {
                assert_eq!(live.rows.get(&id), Some(&value));
            }
            if let Some(saved) = before.prepared {
                assert_eq!(case.body, before.body);
                assert_eq!(Some(&saved), prepared.as_ref());
                if case.point == "claimed" {
                    for (id, v) in saved.rows {
                        if v == 42 {
                            assert!(!live.rows.contains_key(&id));
                        }
                    }
                } else {
                    assert_eq!(live, saved);
                }
            }
            if inserted {
                assert_eq!(Some(&live), prepared.as_ref());
            }
            eprintln!(
                "OK {} {}: {} published INSERT IDs, {} live files",
                case.target,
                case.point,
                values(&live, 42),
                live.files.len()
            );
        }
    }
}

#[tokio::test]
async fn leased_delete_preserves_physical_ids_and_protected_values() {
    use super::{Prepared, evidence, fixture_with_identity, pairs};
    use shirokuma_engine::{StatementScope, snapshot::write_prefixes};
    let Some(f) = fixture_with_identity(
        &[
            ("ID", "BIGINT"),
            ("REGION", "VARCHAR"),
            ("EMAIL", "VARCHAR"),
        ],
        true,
    )
    .await
    else {
        return;
    };
    f.owner(
        "INSERT INTO DB.S.T VALUES (1,'JAPAN','a'),(1,'JAPAN','a'),(2,'APAC','b'),(3,'JAPAN','c')",
    )
    .await;
    let table = f.engine.load(&f.ns, &f.table).await.unwrap();
    let before = inspect(&table, table.metadata().current_snapshot()).await;
    assert_eq!(before.rows.len(), 4);
    let plain = StatementScope {
        bindings: vec![f.binding()],
        ..Default::default()
    };
    for (sql, scope, count) in [
        ("DELETE FROM DB.S.T WHERE EMAIL = 'a'", f.restricted(), 0),
        (
            "DELETE FROM DB.S.T WHERE ID <= 2 AND EMAIL = '***'",
            f.restricted(),
            2,
        ),
        ("DELETE FROM DB.S.T", plain, 2),
    ] {
        let ev = evidence();
        let table = f.engine.load(&f.ns, &f.table).await.unwrap();
        let pin = f.engine.current_version(&f.ns, &f.table).await.unwrap();
        let plan = f
            .engine
            .plan_frozen_dml(sql.into(), scope.clone(), &pin)
            .await
            .unwrap();
        assert!(plan.matches_dml_scope(&scope));
        assert_eq!(plan.scope.bindings[0].frozen.as_ref(), Some(&pin));
        let prefixes = write_prefixes(&table, &ev);
        let Prepared::Write(w) = f
            .engine
            .prepare_with_lease(sql, &plan.scope, Some(ev), Some((&pin, &prefixes)))
            .await
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(w.rows, Some(count));
        assert_eq!(w.body.is_none(), count == 0);
        f.engine.commit_prepared(&w, None).await.unwrap();
        if count == 0 {
            assert_eq!(pin.snapshot_id, f.snapshot().await);
        } else if sql.contains("WHERE") {
            let table = f.engine.load(&f.ns, &f.table).await.unwrap();
            let after = inspect(&table, table.metadata().current_snapshot()).await;
            assert_eq!(
                after.rows,
                before
                    .rows
                    .clone()
                    .into_iter()
                    .filter(|(_, v)| *v > 1)
                    .collect()
            );
            assert_eq!(
                pairs(&f.owner("SELECT ID, EMAIL FROM DB.S.T").await.batches),
                vec![(2, "b".into()), (3, "c".into())]
            );
            let stale = f
                .engine
                .prepare_with_lease(sql, &plan.scope, Some(ev), Some((&pin, &prefixes)))
                .await;
            assert!(matches!(stale,Err(e) if e.code == super::ErrorCode::CatalogVersionChanged));
        }
    }
    let table = f.engine.load(&f.ns, &f.table).await.unwrap();
    assert!(
        inspect(&table, table.metadata().current_snapshot())
            .await
            .rows
            .is_empty()
    );
}

#[tokio::test]
async fn leased_update_preserves_ids_across_schema_changes_and_masks() {
    use super::{ColumnSpec, Prepared, evidence, fixture_with_identity, pairs};
    use shirokuma_engine::snapshot::write_prefixes;
    let Some(f) = fixture_with_identity(
        &[
            ("ID", "BIGINT"),
            ("REGION", "VARCHAR"),
            ("EMAIL", "VARCHAR"),
        ],
        true,
    )
    .await
    else {
        return;
    };
    f.owner(
        "INSERT INTO DB.S.T VALUES (1,'JAPAN','a'),(1,'JAPAN','a'),(2,'APAC','b'),(3,'JAPAN','c')",
    )
    .await;
    let table = f.engine.load(&f.ns, &f.table).await.unwrap();
    let before = inspect(&table, table.metadata().current_snapshot()).await;
    assert_eq!(before.rows.len(), 4);
    let change = f
        .engine
        .prepare_add_column(
            &f.ns,
            &f.table,
            &ColumnSpec {
                name: "EXTRA".into(),
                logical_type: "BIGINT".into(),
                nullable: true,
            },
            table.metadata().current_schema_id(),
            evidence(),
        )
        .await
        .unwrap();
    let response = f
        .engine
        .send_body(&f.ns, &f.table, &change.body, None)
        .await
        .unwrap();
    assert!((200..300).contains(&response.status));
    for (sql, count) in [
        ("UPDATE DB.S.T SET SHIROKUMA_ROW_ID = 'x'", None),
        ("UPDATE DB.S.T SET EMAIL = SHIROKUMA_ROW_ID", None),
        ("UPDATE DB.S.T SET REGION = 'APAC'", None),
        ("UPDATE DB.S.T SET EXTRA = 'bad'", None),
        ("UPDATE DB.S.T SET ID = 9 WHERE EMAIL = 'a'", Some(0)),
        (
            "UPDATE DB.S.T SET ID = ID + 10, EXTRA = ID WHERE ID <= 2 AND EMAIL = '***'",
            Some(2),
        ),
        ("UPDATE DB.S.T SET EMAIL = EMAIL WHERE ID = 3", Some(1)),
    ] {
        let ev = evidence();
        let table = f.engine.load(&f.ns, &f.table).await.unwrap();
        let pin = f.engine.current_version(&f.ns, &f.table).await.unwrap();
        let plan = f
            .engine
            .plan_frozen_dml(sql.into(), f.restricted(), &pin)
            .await
            .unwrap();
        assert!(plan.matches_dml_scope(&f.restricted()));
        let prefixes = write_prefixes(&table, &ev);
        let result = f
            .engine
            .prepare_with_lease(sql, &plan.scope, Some(ev), Some((&pin, &prefixes)))
            .await;
        if let Some(n) = count {
            let Prepared::Write(w) = result.unwrap_or_else(|e| panic!("{sql}: {e}")) else {
                panic!()
            };
            assert_eq!(w.rows, Some(n));
            assert_eq!(w.body.is_none(), n == 0);
            f.engine.commit_prepared(&w, None).await.unwrap();
        } else {
            assert!(result.is_err(), "{sql}");
        }
        if count.unwrap_or_default() == 0 {
            assert_eq!(pin.snapshot_id, f.snapshot().await);
        }
    }
    let table = f.engine.load(&f.ns, &f.table).await.unwrap();
    let after = inspect(&table, table.metadata().current_snapshot()).await;
    let mut expected = before.rows;
    for value in expected.values_mut() {
        if *value == 1 {
            *value = 11;
        }
    }
    assert_eq!(after.rows, expected);
    assert_eq!(
        pairs(&f.owner("SELECT ID, EMAIL FROM DB.S.T").await.batches),
        vec![
            (2, "b".into()),
            (3, "***".into()),
            (11, "a".into()),
            (11, "a".into())
        ]
    );
    assert_eq!(
        pairs(&f.owner("SELECT ID, EXTRA FROM DB.S.T").await.batches),
        vec![
            (2, "NULL".into()),
            (3, "NULL".into()),
            (11, "1".into()),
            (11, "1".into())
        ]
    );
}

#[tokio::test]
async fn direct_warehouse_writes_preserve_ids_and_assign_new_ones_only_to_new_rows() {
    let Some(f) = super::fixture_with_identity(&[("ID", "BIGINT")], true).await else {
        return;
    };
    let read = || async {
        let table = f.engine.load(&f.ns, &f.table).await.unwrap();
        inspect(&table, table.metadata().current_snapshot()).await
    };
    f.owner("INSERT INTO DB.S.T VALUES (1), (2)").await;
    let before = read().await;
    let mut expected = before.rows;
    assert_eq!(expected.len(), 2);
    f.owner("UPDATE DB.S.T SET ID = 3 WHERE ID = 1").await;
    let after = read().await;
    assert!(before.files.is_disjoint(&after.files));
    *expected.values_mut().find(|v| **v == 1).unwrap() = 3;
    assert_eq!(after.rows, expected);

    f.owner("DELETE FROM DB.S.T WHERE ID = 3").await;
    expected.retain(|_, value| *value == 2);
    assert_eq!(read().await.rows, expected);
    f.owner("INSERT INTO DB.S.T SELECT ID FROM DB.S.T").await;
    let copied = read().await;
    assert_eq!(copied.rows.len(), 2);
    assert!(copied.rows.values().all(|v| *v == 2));
    assert!(expected.keys().all(|id| copied.rows.contains_key(id)));

    f.owner("INSERT OVERWRITE INTO DB.S.T VALUES (2)").await;
    let replaced = read().await;
    assert_eq!(replaced.rows.len(), 1);
    assert!(replaced.rows.keys().all(|id| !copied.rows.contains_key(id)));
}

#[tokio::test]
async fn merge_keeps_existing_ids_and_only_assigns_new_ids_to_inserts() {
    let Some(f) = super::fixture_with_identity(&[("ID", "BIGINT")], true).await else {
        return;
    };
    let read = || async {
        let t = f.engine.load(&f.ns, &f.table).await.unwrap();
        inspect(&t, t.metadata().current_snapshot()).await
    };
    f.owner("INSERT INTO DB.S.T VALUES (1),(2),(3)").await;
    let before = read().await;
    f.owner("MERGE INTO DB.S.T T USING (SELECT 1 AS ID UNION ALL SELECT 2 UNION ALL SELECT 4) S ON T.ID=S.ID
        WHEN MATCHED AND S.ID=2 THEN DELETE WHEN MATCHED THEN UPDATE SET ID=10
        WHEN NOT MATCHED THEN INSERT VALUES(S.ID)").await;
    let after = read().await;
    assert_eq!(after.rows.len(), 3);
    for (k, id) in &before.rows {
        assert_eq!(
            after.rows.get(k).copied(),
            match id {
                1 => Some(10),
                2 => None,
                3 => Some(3),
                _ => panic!(),
            }
        );
    }
    assert!(
        after
            .rows
            .iter()
            .any(|(k, id)| *id == 4 && !before.rows.contains_key(k))
    );
}
