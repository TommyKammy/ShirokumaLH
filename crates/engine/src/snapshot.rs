//! スナップショットのコミットを自前で組み立てる（計画05a）。
//!
//! iceberg-rust 0.11 のトランザクションには、データファイルを取り除く操作（overwrite、row delta）がなく、
//! コミットに `Idempotency-Key` を付けることもできない。そこで、マニフェストとマニフェストリストを
//! iceberg-rust の公開の書き手で書き、Iceberg RESTのコミットの本文（requirements と updates）を
//! このモジュールで作る。本文は送る前に台帳へ永続化でき、同じ本文を同じ冪等キーで送り直せる（仕様書 §3.6.2）。
//!
//! - 追加したデータファイル・削除ファイルは、新しいマニフェストに書く。
//! - 取り除くデータファイルを含むマニフェストは、残すファイルを existing、取り除くファイルを deleted として
//!   書き直す。それ以外のマニフェストは、そのまま引き継ぐ（削除ファイルのマニフェストを含む）。
//! - コミットの要件は、テーブルUUIDと `main` の現在のスナップショット。間に別のコミットがあれば、
//!   カタログが要求を拒む（`409`。同時の書き込みのどちらかがエラーになり、データは壊れない）。
//! - 書くファイルの名前は、操作IDで始める（書き込みの借用のプレフィックス。仕様書 §7.4）。

use std::collections::{BTreeSet, HashMap};

use futures::{StreamExt, TryStreamExt, stream};
use iceberg::spec::{
    DataContentType, DataFile, FormatVersion, ManifestContentType, ManifestFile,
    ManifestListWriter, ManifestWriterBuilder, Operation, Snapshot, SnapshotReference,
    SnapshotRetention, Summary,
};
use iceberg::table::Table;
use iceberg::{TableRequirement, TableUpdate};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{EngineError, Result};
use crate::physical::Evidence;

/// コミットの本文（Iceberg RESTの `POST .../tables/{table}`）。台帳に保存する不変の要求本文。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CommitBody {
    pub requirements: Value,
    pub updates: Value,
}

impl CommitBody {
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    pub fn from_json(s: &str) -> Result<CommitBody> {
        Ok(serde_json::from_str(s)?)
    }

    /// 新しいスナップショットが書いたファイルのバイト数（要約の `added-files-size` の合計。保存量の上限で数える。
    /// 仕様書 §6.4）。
    pub fn added_files_size(&self) -> u64 {
        self.updates
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|u| u.get("snapshot")?.get("summary")?.get("added-files-size"))
            .filter_map(|v| {
                v.as_str()
                    .and_then(|s| s.parse::<u64>().ok())
                    .or_else(|| v.as_u64())
            })
            .sum()
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct UpdateSpans {
    pub src: String,
    pub dst: String,
    pub rows: u64,
    pub spans: Vec<(u64, u64)>,
}

impl UpdateSpans {
    // Bound metadata for scattered points. Merge nearby hits to avoid
    // decoding the same Parquet group for each updated row.
    pub fn collect(
        src: String,
        dst: String,
        rows: u64,
        positions: impl Iterator<Item = u64>,
    ) -> Self {
        let mut spans: Vec<(u64, u64)> = Vec::new();
        for pos in positions {
            let full = spans.len() >= 256;
            if let Some(last) = spans.last_mut()
                && (pos.saturating_sub(last.1) < 8192 || full)
            {
                last.1 = pos + 1;
            } else {
                spans.push((pos, pos + 1));
            }
        }
        Self {
            src,
            dst,
            rows,
            spans,
        }
    }
}

/// スナップショットで行う変更。
#[derive(Debug, Default)]
pub struct SnapshotChange {
    pub file_ranges: Vec<UpdateSpans>,
    pub update_range: Option<(u64, u64)>,
    pub added_data: Vec<DataFile>,
    pub added_deletes: Vec<DataFile>,
    /// 取り除くデータファイルのパス。
    pub removed: BTreeSet<String>,
    /// すべてのデータファイルと削除ファイルを取り除く（`TRUNCATE`、`INSERT OVERWRITE`）。
    pub remove_all: bool,
    /// 消費した Stream の区間（出力コミットの summary に記録する）。
    pub streams: Vec<crate::stream::StreamEvidence>,
}

/// 組み立てたコミット。
#[derive(Clone, Debug)]
pub struct BuiltCommit {
    pub body: CommitBody,
    pub snapshot_id: i64,
    pub parent_snapshot_id: Option<i64>,
}

/// 操作IDの16進（書くファイルの名前の先頭。借用のプレフィックスに使う）。
pub fn operation_tag(evidence: &Evidence) -> String {
    format!("{:032x}", evidence.operation.0)
}

/// 操作が書くファイルのプレフィックス（データとメタデータ）。
pub fn write_prefixes(table: &Table, evidence: &Evidence) -> Vec<String> {
    let location = table
        .metadata()
        .location()
        .trim_end_matches('/')
        .to_string();
    let tag = operation_tag(evidence);
    let data = table
        .metadata()
        .properties()
        .get("write.data.path")
        .map(|p| p.trim_end_matches('/').to_string())
        .unwrap_or_else(|| format!("{location}/data"));
    vec![
        format!("{data}/{tag}"),
        format!("{location}/metadata/{tag}"),
    ]
}

pub(crate) fn new_snapshot_id() -> i64 {
    // UUIDv7の下位64ビットは乱数（版とバリアントのビットを含む）。正の値にする。
    let low = uuid::Uuid::now_v7().as_u128() as u64;
    let id = (low & 0x7fff_ffff_ffff_ffff) as i64;
    if id == 0 { 1 } else { id }
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 変更からスナップショットのコミットを組み立てる。マニフェストとマニフェストリストはここで書く
/// （借用のプレフィックスの下）。`table` は文の開始時に読んだメタデータで、その `main` を親にする。
pub async fn build_commit(
    table: &Table,
    change: SnapshotChange,
    evidence: &Evidence,
    statement: &str,
) -> Result<BuiltCommit> {
    build_commit_inner(table, change, evidence, statement, None, None, None).await
}

/// The caller supplies all unsplit tasks from the same pinned snapshot. A
/// missing sequence disables pruning for the entire statement. File paths
/// remain authoritative and build_commit_inner still verifies removal count.
pub(crate) async fn build_rewrite_commit(
    table: &Table,
    change: SnapshotChange,
    evidence: &Evidence,
    statement: &str,
    tasks: &[iceberg::scan::FileScanTask],
) -> Result<BuiltCommit> {
    let mut found = 0;
    let sequences: Option<BTreeSet<i64>> = tasks
        .iter()
        .filter(|t| change.removed.contains(t.data_file_path()))
        .map(|task| {
            found += 1;
            task.data_sequence_number().filter(|n| *n >= 0)
        })
        .collect();
    let sequences = sequences.filter(|_| !change.remove_all && found == change.removed.len());
    build_commit_inner(table, change, evidence, statement, None, None, sequences).await
}

// V2 data files can retain an older sequence across rewrites. A manifest's
// own sequence is an upper bound, not an equality key.
fn may_contain_sequence(min: i64, max: i64, sequences: Option<&BTreeSet<i64>>) -> bool {
    min < 0 || max < min || sequences.is_none_or(|s| s.range(min..=max).next().is_some())
}

/// WAP の監査用ブランチへスナップショットを積む。main は更新しない。
pub async fn build_branch_commit(
    table: &Table,
    change: SnapshotChange,
    evidence: &Evidence,
    statement: &str,
    branch: &str,
) -> Result<BuiltCommit> {
    if branch.is_empty() || branch == "main" {
        return Err(EngineError::internal("Invalid WAP branch name"));
    }
    build_commit_inner(table, change, evidence, statement, Some(branch), None, None).await
}

/// 保守（CLUSTER BY / DROP CLUSTERING KEY / COMPACT）の `replace` スナップショットを組み立てる。
/// 要件は通常の書き込みと同じ3つで、追加のソート順の更新をスナップショットの更新の後ろに置く。
pub(crate) async fn build_replace_commit(
    table: &Table,
    change: SnapshotChange,
    evidence: &Evidence,
    statement: &str,
    extra_updates: Vec<TableUpdate>,
) -> Result<BuiltCommit> {
    build_commit_inner(
        table,
        change,
        evidence,
        statement,
        None,
        Some(extra_updates),
        None,
    )
    .await
}

// Amortize discovery over successive small INSERTs. Only the final 15 singleton
// manifests are eligible. Never move files between specs/schemas or snapshots
// in history; retained entries carry their original data and file sequences.
async fn pack_append_tail(
    table: &Table,
    manifests: &mut Vec<ManifestFile>,
) -> Result<Vec<iceberg::spec::ManifestEntryRef>> {
    // build_commit_inner has already rejected partitioned and non-V2 tables.
    // A V2 table can still reference manifests written before an upgrade.
    const TAIL: usize = 15;
    let Some(start) = manifests.len().checked_sub(TAIL) else {
        return Ok(vec![]);
    };
    let tail = &manifests[start..];
    let metadata = table.metadata();
    if !tail.iter().all(|m| {
        m.content == ManifestContentType::Data
            && m.partition_spec_id == metadata.default_partition_spec().spec_id()
            && m.added_files_count == Some(1)
            && m.existing_files_count == Some(0)
            && m.deleted_files_count == Some(0)
            && m.key_metadata.is_none()
            && (1..=65536).contains(&m.manifest_length)
    }) {
        return Ok(vec![]);
    }
    let sources: Vec<_> = stream::iter(tail.to_vec())
        .map(|m| async move { table.manifest_reader().read(&m).await })
        .buffered(8)
        .try_collect()
        .await?;
    let mut entries = Vec::with_capacity(TAIL);
    for source in sources {
        let [entry] = source.entries() else {
            return Ok(vec![]);
        };
        if source.metadata().format_version() != &FormatVersion::V2
            || source.metadata().schema_id() != metadata.current_schema_id()
            || entry.status() != iceberg::spec::ManifestStatus::Added
            || entry.snapshot_id().is_none()
            || !matches!(entry.sequence_number(), Some(0..))
            || !matches!(entry.file_sequence_number, Some(0..))
        {
            return Ok(vec![]);
        }
        entries.push(entry.clone());
    }
    manifests.truncate(start);
    Ok(entries)
}

async fn build_commit_inner(
    table: &Table,
    change: SnapshotChange,
    evidence: &Evidence,
    statement: &str,
    branch: Option<&str>,
    replace_updates: Option<Vec<TableUpdate>>,
    sequences: Option<BTreeSet<i64>>,
) -> Result<BuiltCommit> {
    let operation_override = replace_updates.as_ref().map(|_| Operation::Replace);
    let extra_updates = replace_updates.unwrap_or_default();
    let metadata = table.metadata();
    if metadata.format_version() != FormatVersion::V2 {
        return Err(EngineError::unsupported(
            "only Iceberg format version 2 tables can be written",
        ));
    }
    let file_io = table.file_io();
    let parent = metadata.current_snapshot().cloned();
    let parent_id = parent.as_ref().map(|s| s.snapshot_id());
    let snapshot_id = new_snapshot_id();
    let sequence = metadata.last_sequence_number() + 1;
    let schema = metadata.current_schema().clone();
    let spec = metadata.default_partition_spec().as_ref().clone();
    // 書くデータファイルはパーティションを持たない（段階0の表は分割しない）。分割した表は書き換えない。
    if !spec.is_unpartitioned() {
        return Err(EngineError::unsupported(
            "writing to a partitioned table is not supported yet",
        ));
    }
    let location = metadata.location().trim_end_matches('/').to_string();
    let tag = operation_tag(evidence);
    let mut manifest_count = 0usize;
    let mut manifest_path = || {
        manifest_count += 1;
        format!("{location}/metadata/{tag}-{snapshot_id}-m{manifest_count}.avro")
    };

    let mut manifests: Vec<ManifestFile> = Vec::new();
    // Replaced manifests retain their list indices until the whole window
    // has finished writing. The list itself is published only after all joins.
    let mut replacements = Vec::new();
    let mut deleted_files = 0u64;
    let mut deleted_records = 0u64;
    let mut removed_deletes = 0u64;
    if let Some(parent) = &parent {
        let list = table.manifest_list_reader(parent).load().await?;
        // Ordinary appends reuse the list. For overwrites read a bounded
        // window of manifests, preserving list order.
        let inspect = change.remove_all || !change.removed.is_empty();
        let sequences = sequences.as_ref();
        let mut entries = stream::iter(list.entries().iter().cloned())
            .map(|mf| async move {
                let manifest = if inspect
                    && mf.content == ManifestContentType::Data
                    && (mf.has_added_files() || mf.has_existing_files())
                    && may_contain_sequence(mf.min_sequence_number, mf.sequence_number, sequences)
                {
                    Some(table.manifest_reader().read(&mf).await?)
                } else {
                    None
                };
                Ok::<_, EngineError>((mf, manifest))
            })
            .buffered(8);
        while let Some(entry) = entries.next().await {
            let (mf, manifest) = entry?;
            // Older delete-only data manifests describe no live files.
            // Keep them in their original snapshot, never unlink them here.
            if obsolete_data_manifest(mf.content, mf.added_files_count, mf.existing_files_count) {
                continue;
            }
            let Some(manifest) = manifest else {
                if change.remove_all {
                    removed_deletes += u64::from(mf.content == ManifestContentType::Deletes);
                } else {
                    manifests.push(mf);
                }
                continue;
            };
            let touches = change.remove_all
                || manifest
                    .entries()
                    .iter()
                    .any(|e| e.is_alive() && change.removed.contains(e.data_file().file_path()));
            if !touches {
                manifests.push(mf);
                continue;
            }
            // 書き直すマニフェストは、元のマニフェストのパーティションの指定のまま書く（指定を変えた表で、
            // 既存のファイルのパーティションの値を別の指定の下に置かない）。
            let source_spec = metadata
                .partition_spec_by_id(mf.partition_spec_id)
                .ok_or_else(|| {
                    EngineError::internal(format!(
                        "partition spec {} of a manifest is not in the table metadata",
                        mf.partition_spec_id
                    ))
                })?
                .as_ref()
                .clone();
            let output = file_io.new_output(manifest_path())?;
            let mut writer =
                ManifestWriterBuilder::new(output, Some(snapshot_id), schema.clone(), source_spec)
                    .build_v2_data();
            for e in manifest.entries() {
                if !e.is_alive() {
                    continue;
                }
                let seq = e.sequence_number().unwrap_or(mf.sequence_number);
                let file_seq = e.file_sequence_number.or(Some(mf.sequence_number));
                let df = e.data_file().clone();
                if change.remove_all || change.removed.contains(df.file_path()) {
                    deleted_files += 1;
                    deleted_records += df.record_count();
                    writer.add_delete_file(df, seq, file_seq)?;
                } else {
                    let added_by = e.snapshot_id().unwrap_or(mf.added_snapshot_id);
                    writer.add_existing_file(df, added_by, seq, file_seq)?;
                }
            }
            let index = manifests.len();
            manifests.push(mf);
            replacements.push(async move { (index, writer.write_manifest_file().await) });
            if replacements.len() == 4 {
                for (i, result) in futures::future::join_all(replacements.drain(..)).await {
                    manifests[i] = result?;
                }
            }
        }
    }
    if !change.remove_all && deleted_files as usize != change.removed.len() {
        return Err(EngineError::new(
            shirokuma_core::ErrorCode::CatalogVersionChanged,
            "a data file to rewrite is no longer in the table",
        ));
    }

    let added_records: u64 = change.added_data.iter().map(|f| f.record_count()).sum();
    if !change.added_data.is_empty() {
        let output = file_io.new_output(manifest_path())?;
        let mut writer =
            ManifestWriterBuilder::new(output, Some(snapshot_id), schema.clone(), spec.clone())
                .build_v2_data();
        if statement == "insert"
            && branch.is_none()
            && operation_override.is_none()
            && !change.remove_all
            && change.removed.is_empty()
            && change.added_deletes.is_empty()
            && change.added_data.len() == 1
        {
            for e in pack_append_tail(table, &mut manifests).await? {
                writer.add_existing_file(
                    e.data_file().clone(),
                    e.snapshot_id().expect("checked snapshot"),
                    e.sequence_number().expect("checked sequence"),
                    e.file_sequence_number,
                )?;
            }
        }
        for df in &change.added_data {
            if df.content_type() != DataContentType::Data {
                return Err(EngineError::internal("expected a data file"));
            }
            writer.add_file(df.clone(), sequence)?;
        }
        let (replaced, added) = futures::join!(
            futures::future::join_all(replacements),
            writer.write_manifest_file()
        );
        for (i, result) in replaced {
            manifests[i] = result?;
        }
        manifests.push(added?);
    } else {
        for (i, result) in futures::future::join_all(replacements).await {
            manifests[i] = result?;
        }
    }
    if !change.added_deletes.is_empty() {
        let output = file_io.new_output(manifest_path())?;
        let mut writer =
            ManifestWriterBuilder::new(output, Some(snapshot_id), schema.clone(), spec.clone())
                .build_v2_deletes();
        for df in &change.added_deletes {
            writer.add_file(df.clone(), sequence)?;
        }
        manifests.push(writer.write_manifest_file().await?);
    }

    let list_path = format!("{location}/metadata/{tag}-snap-{snapshot_id}.avro");
    let list_out = file_io.new_output(&list_path)?;
    let mut list_writer =
        ManifestListWriter::v2(list_out.writer().await?, snapshot_id, parent_id, sequence);
    list_writer.add_manifests(manifests.into_iter())?;
    list_writer.close().await?;

    let operation = match operation_override {
        Some(operation) => operation,
        None if change.added_data.is_empty() && change.added_deletes.is_empty() => {
            if deleted_files == 0 && removed_deletes == 0 {
                Operation::Append
            } else {
                Operation::Delete
            }
        }
        None if deleted_files == 0 && change.added_deletes.is_empty() && !change.remove_all => {
            Operation::Append
        }
        None => Operation::Overwrite,
    };
    let mut props = HashMap::from([
        (evidence.key(), statement.to_string()),
        (
            "added-data-files".to_string(),
            change.added_data.len().to_string(),
        ),
        ("added-records".to_string(), added_records.to_string()),
        // 書いたファイルの大きさ（Icebergの標準の項目）。台帳の要求本文に残るので、結果不明の操作が回収を
        // 止めているバイト数を数えられる（仕様書 §3.6.6）。
        (
            "added-files-size".to_string(),
            change
                .added_data
                .iter()
                .chain(&change.added_deletes)
                .map(|f| f.file_size_in_bytes())
                .sum::<u64>()
                .to_string(),
        ),
        ("deleted-data-files".to_string(), deleted_files.to_string()),
        ("deleted-records".to_string(), deleted_records.to_string()),
    ]);
    if let Some((lo, hi)) = change.update_range
        && statement == "update"
        && deleted_files == 1
        && change.added_data.len() == 1
        && change.added_deletes.is_empty()
        && deleted_records == added_records
        && lo < hi
        && hi <= added_records
    {
        props.insert(
            "shirokuma.update-range.v2".into(),
            format!("{lo}:{hi}:{added_records}"),
        );
    }
    if statement == "update"
        && (1..=128).contains(&change.file_ranges.len())
        && deleted_files as usize == change.file_ranges.len()
        && change.added_data.len() == change.file_ranges.len()
        && change.added_deletes.is_empty()
        && deleted_records == added_records
        && let Ok(json) = serde_json::to_string(&change.file_ranges)
        && json.len() <= 65536
    {
        props.insert("shirokuma.file-ranges.check".into(), range_checksum(&json));
        props.insert("shirokuma.file-ranges.v2".into(), json);
    }
    if !change.added_deletes.is_empty() {
        props.insert(
            "added-delete-files".to_string(),
            change.added_deletes.len().to_string(),
        );
    }
    let boundary =
        |value: Option<i64>| value.map_or_else(|| "empty".to_string(), |id| id.to_string());
    for stream in &change.streams {
        props.insert(
            format!("shirokuma.stream.{}.operation", stream.stream_id),
            format!("{:032x}", evidence.operation.0),
        );
        props.insert(
            format!("shirokuma.stream.{}.start", stream.stream_id),
            boundary(stream.start),
        );
        props.insert(
            format!("shirokuma.stream.{}.end", stream.stream_id),
            boundary(stream.end),
        );
    }
    let snapshot = Snapshot::builder()
        .with_snapshot_id(snapshot_id)
        .with_parent_snapshot_id(parent_id)
        .with_sequence_number(sequence)
        .with_timestamp_ms(now_millis())
        .with_manifest_list(list_path)
        .with_summary(Summary {
            operation,
            additional_properties: props,
        })
        .with_schema_id(schema.schema_id())
        .build();
    let mut requirements = vec![
        TableRequirement::UuidMatch {
            uuid: metadata.uuid(),
        },
        TableRequirement::RefSnapshotIdMatch {
            r#ref: "main".to_string(),
            snapshot_id: parent_id,
        },
        // 列の変更はスナップショットを変えないので、schemaも要件にする（準備の後に列の変更が確定したら拒否させる）。
        TableRequirement::CurrentSchemaIdMatch {
            current_schema_id: schema.schema_id(),
        },
    ];
    let mut updates = if let Some(branch) = branch {
        if !extra_updates.is_empty() {
            return Err(EngineError::internal(
                "WAP branch commits cannot carry table maintenance updates",
            ));
        }
        requirements.push(TableRequirement::RefSnapshotIdMatch {
            r#ref: branch.to_string(),
            snapshot_id: None,
        });
        vec![
            TableUpdate::AddSnapshot { snapshot },
            TableUpdate::SetSnapshotRef {
                ref_name: branch.to_string(),
                reference: SnapshotReference {
                    snapshot_id,
                    retention: SnapshotRetention::branch(None, None, None),
                },
            },
        ]
    } else {
        vec![
            TableUpdate::AddSnapshot { snapshot },
            TableUpdate::SetSnapshotRef {
                ref_name: "main".to_string(),
                reference: SnapshotReference {
                    snapshot_id,
                    retention: SnapshotRetention::branch(None, None, None),
                },
            },
        ]
    };
    updates.extend(extra_updates);
    Ok(BuiltCommit {
        body: CommitBody {
            requirements: serde_json::to_value(requirements)?,
            updates: serde_json::to_value(updates)?,
        },
        snapshot_id,
        parent_snapshot_id: parent_id,
    })
}

/// Append a snapshot with unchanged data. The manifest for an empty table lives
/// outside the failed writer's lease so reclaiming that lease cannot delete it.
pub(crate) async fn fence_body(table: &Table, evidence: &Evidence) -> Result<CommitBody> {
    let metadata = table.metadata();
    let id = new_snapshot_id();
    let parent = metadata.current_snapshot();
    let parent_id = parent.map(|s| s.snapshot_id());
    let sequence = metadata.last_sequence_number() + 1;
    let list = if let Some(parent) = parent {
        parent.manifest_list().to_owned()
    } else {
        let path = format!(
            "{}/metadata/fence-{id}.avro",
            metadata.location().trim_end_matches('/')
        );
        let out = table.file_io().new_output(&path)?;
        ManifestListWriter::v2(out.writer().await?, id, None, sequence)
            .close()
            .await?;
        path
    };
    let marker = format!(
        "shirokuma.fence.{:032x}.{}",
        evidence.operation.0, evidence.child
    );
    let snapshot = Snapshot::builder()
        .with_snapshot_id(id)
        .with_parent_snapshot_id(parent_id)
        .with_sequence_number(sequence)
        .with_timestamp_ms(now_millis())
        .with_manifest_list(list)
        .with_schema_id(metadata.current_schema_id())
        .with_summary(Summary {
            operation: Operation::Append,
            additional_properties: HashMap::from([(marker, "true".into())]),
        })
        .build();
    Ok(CommitBody {
        requirements: serde_json::to_value([
            TableRequirement::UuidMatch {
                uuid: metadata.uuid(),
            },
            TableRequirement::RefSnapshotIdMatch {
                r#ref: "main".into(),
                snapshot_id: parent_id,
            },
        ])?,
        updates: serde_json::to_value([
            TableUpdate::AddSnapshot { snapshot },
            TableUpdate::SetSnapshotRef {
                ref_name: "main".into(),
                reference: SnapshotReference {
                    snapshot_id: id,
                    retention: SnapshotRetention::branch(None, None, None),
                },
            },
        ])?,
    })
}

/// 現在のスナップショットの生きているデータファイル（パス → 行数）。
pub async fn live_data_files(table: &Table) -> Result<Vec<DataFile>> {
    let Some(snapshot) = table.metadata().current_snapshot().cloned() else {
        return Ok(Vec::new());
    };
    let list = table.manifest_list_reader(&snapshot).load().await?;
    let mut out = Vec::new();
    for mf in list.entries() {
        if mf.content != ManifestContentType::Data {
            continue;
        }
        let manifest = table.manifest_reader().read(mf).await?;
        for e in manifest.entries() {
            if e.is_alive() {
                out.push(e.data_file().clone());
            }
        }
    }
    Ok(out)
}

// FNV-1a detects accidental summary corruption. Like single-file hints,
// these ranges require a trusted managed writer.
pub(crate) fn range_checksum(json: &str) -> String {
    let hash = json.bytes().fold(0xcbf29ce484222325u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x100000001b3)
    });
    format!("{hash:016x}")
}

fn obsolete_data_manifest(
    content: ManifestContentType,
    added: Option<u32>,
    existing: Option<u32>,
) -> bool {
    content == ManifestContentType::Data && added == Some(0) && existing == Some(0)
}

#[cfg(test)]
mod sequence_tests {
    use super::*;

    #[test]
    fn omit_only_proven_empty_parent_data_manifests() {
        use ManifestContentType::{Data, Deletes};
        assert!(obsolete_data_manifest(Data, Some(0), Some(0)));
        assert!(!obsolete_data_manifest(Deletes, Some(0), Some(0)));
        for n in [None, Some(1)] {
            assert!(!obsolete_data_manifest(Data, n, Some(0)));
            assert!(!obsolete_data_manifest(Data, Some(0), n));
        }
    }

    #[test]
    fn missing_or_invalid_bounds_keep_manifests_and_gaps_are_skipped() {
        let removed = BTreeSet::from([3, 9]);
        for (min, max) in [(3, 3), (1, 3), (3, 6), (6, 9), (0, 10), (-1, 2), (5, 4)] {
            assert!(may_contain_sequence(min, max, Some(&removed)));
        }
        for (min, max) in [(0, 2), (4, 8), (10, 10)] {
            assert!(!may_contain_sequence(min, max, Some(&removed)));
            assert!(may_contain_sequence(min, max, None));
        }
    }
}
