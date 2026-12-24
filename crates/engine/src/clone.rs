//! テーブルのCLONEの3つの方式と、共有するファイルの回収（仕様書 §7.2、段階0の計画06a）。
//!
//! 1. [`CloneMethod::Register`]（registerTable）: 複製元のメタデータを写し、新しいテーブルUUIDと場所と証跡を入れた
//!    メタデータファイルを書いて、Iceberg RESTの `registerTable` で登録する。データファイル・削除ファイル・
//!    マニフェストは複製元のものを指したまま（ゼロコピー）。
//! 2. [`CloneMethod::AddFiles`]（ファイルの追加）: 空のテーブルを作り、複製元と同じスキーマ（列ID）とパーティション仕様（仕様ID）を
//!    積み直してから、指定時点の生きているデータファイルと**削除ファイル**を1回のコミットで追加する（ゼロコピー）。
//!    各ファイルのデータの順序番号は複製元のまま残す。順序番号を揃えると、等値削除が後から入れた行を消したり、
//!    消すべき行を消さなかったりする。
//! 3. [`CloneMethod::Copy`]（コピー）: 指定時点の行（Icebergの削除を適用した後の全行）を新しいファイルに書く
//!    （ゼロコピーにならない）。段階0の書き込みはパーティションを持たないので、複製先は分割しない。
//!
//! 複製元を回収するときは、カタログからテーブルを外すだけでファイルを消させない
//! （`purgeRequested=false`）。複製元だけが参照するファイルを、生きているテーブルの参照と突き合わせて消す
//! （[`Engine::collect_table`]）。

use std::collections::{BTreeMap, BTreeSet};

use iceberg::spec::{
    DataContentType, ManifestContentType, ManifestListWriter, ManifestWriterBuilder, Operation,
    Snapshot, SnapshotReference, SnapshotRetention, Summary,
};
use iceberg::table::Table;
use iceberg::{TableRequirement, TableUpdate};
use serde_json::{Map, Value, json};

use crate::engine::{Binding, Engine, commit_outcome};
use crate::error::{EngineError, ErrorCode, Result};
use crate::physical::Evidence;
use crate::pinned::PinnedVersion;
use shirokuma_contracts::clone::{ClonePlan, CloneStep, CloneTable};

/// CLONEの方式（仕様書 §7.2の1〜3）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloneMethod {
    Register,
    AddFiles,
    Copy,
}

/// テーブルのCLONEの要求。
#[derive(Clone, Debug)]
pub struct CloneRequest {
    pub source_namespace: String,
    pub source_table: String,
    /// 複製する時点。`None` は複製元の現在のスナップショット。
    pub snapshot_id: Option<i64>,
    pub target_namespace: String,
    pub target_table: String,
    pub method: CloneMethod,
    /// 子要求の証跡（仕様書 §3.6.3）。複製先のテーブルのプロパティに書く。
    pub evidence: Evidence,
}

/// 回収の結果。
#[derive(Clone, Debug, Default)]
pub struct CollectReport {
    /// 複製元だけが参照していたので消したファイルの数。
    pub deleted: usize,
    /// 生きているテーブルも参照しているので残したファイルの数。
    pub shared: usize,
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn new_snapshot_id() -> i64 {
    let low = uuid::Uuid::now_v7().as_u128() as u64;
    let id = (low & 0x7fff_ffff_ffff_ffff) as i64;
    if id == 0 { 1 } else { id }
}

/// `shirokuma.` で始まるプロパティを除き、今回の子要求の証跡だけを入れる（複製元の印と取り違えないため）。
/// 証跡の値: 複製を終えた（registerTableなら登録するメタデータに最初から入れる）。
pub const CLONE_DONE: &str = "clone";
/// 証跡の値: テーブルを作ったが、スキーマの積み直しやファイルの追加をまだ終えていない。
pub const CLONE_PENDING: &str = "clone-pending";

/// 証跡の値を `clone` にする更新（ファイルの追加・コピーの最後のコミットに入れる）。
fn mark_done(evidence: &Evidence) -> Value {
    json!({ "action": "set-properties", "updates": { evidence.key(): CLONE_DONE } })
}

fn clone_properties(
    source: Option<&Value>,
    evidence: &Evidence,
    extra: &[(&str, &str)],
    value: &str,
) -> Value {
    let mut props = Map::new();
    if let Some(Value::Object(src)) = source {
        for (k, v) in src {
            if !k.starts_with("shirokuma.") {
                props.insert(k.clone(), v.clone());
            }
        }
    }
    for (k, v) in extra {
        props.insert((*k).to_string(), Value::String((*v).to_string()));
    }
    props.insert(evidence.key(), Value::String(value.into()));
    Value::Object(props)
}

fn catalog_error(what: &str, status: u16, body: &Value) -> EngineError {
    if status == 409 {
        return EngineError::new(
            ErrorCode::ObjectAlreadyExists,
            format!("{what}: the target table already exists: {body}"),
        );
    }
    EngineError::internal(format!("{what} failed ({status}): {body}"))
}

pub(crate) fn parent_dir(location: &str) -> &str {
    let trimmed = location.trim_end_matches('/');
    trimmed.rsplit_once('/').map(|(p, _)| p).unwrap_or(trimmed)
}

impl Engine {
    /// テーブルをCLONEする（仕様書 §7.2）。複製先の現在の版を返す。
    pub async fn clone_table(&self, req: &CloneRequest) -> Result<PinnedVersion> {
        let _source_lease = self.gc_fence.read().await;
        self.ensure_namespace(&req.target_namespace).await?;
        match req.method {
            CloneMethod::Register => self.clone_by_register(req).await?,
            CloneMethod::AddFiles => self.clone_by_add_files(req).await?,
            CloneMethod::Copy => self.clone_by_copy(req).await?,
        }
        self.current_version(&req.target_namespace, &req.target_table)
            .await
    }

    /// 複製する時点のスナップショット（指定がなければ現在のもの）。
    fn clone_snapshot(source: &Table, snapshot_id: Option<i64>) -> Result<Option<i64>> {
        let metadata = source.metadata();
        match snapshot_id {
            Some(id) => metadata
                .snapshot_by_id(id)
                .map(|s| Some(s.snapshot_id()))
                .ok_or_else(|| {
                    EngineError::new(
                        ErrorCode::TimeTravelDataNotAvailable,
                        format!("snapshot {id} is not in the source table"),
                    )
                }),
            None => Ok(metadata.current_snapshot().map(|s| s.snapshot_id())),
        }
    }

    /// 方式1: 複製したメタデータファイルを `registerTable` で登録する。
    ///
    /// 登録の要求にはテーブルのプロパティの欄がないので、メタデータファイルの中に新しいテーブルUUIDと証跡を
    /// 入れてから登録する（仕様書 §3.6.3）。書いたファイルは変えずに登録する。
    async fn clone_by_register(&self, req: &CloneRequest) -> Result<()> {
        let (metadata_location, _) = self.write_register_metadata(req).await?;
        let resp = self
            .rest()
            .register_table(&req.target_namespace, &req.target_table, &metadata_location)
            .await?;
        if !(200..300).contains(&resp.status) {
            return Err(catalog_error("register table", resp.status, &resp.body));
        }
        Ok(())
    }

    /// 登録するメタデータファイルを書き、その場所と新しいテーブルUUIDを返す。台帳はこの2つを登録の前に記録する
    /// （応答を失ったときに、物理名・テーブルUUID・証跡で照合するため）。
    pub async fn write_register_metadata(&self, req: &CloneRequest) -> Result<(String, String)> {
        let source = self.load(&req.source_namespace, &req.source_table).await?;
        self.write_register_at(req, &source, uuid::Uuid::now_v7().to_string())
            .await
    }

    pub(crate) async fn write_register_at(
        &self,
        req: &CloneRequest,
        source: &Table,
        uuid: String,
    ) -> Result<(String, String)> {
        let chosen = Self::clone_snapshot(source, req.snapshot_id)?;
        let schema_id = req
            .snapshot_id
            .and_then(|id| source.metadata().snapshot_by_id(id))
            .and_then(|s| s.schema_id())
            .unwrap_or(source.metadata().current_schema_id());
        self.write_selected(req, source, uuid, chosen, schema_id)
            .await
    }

    async fn write_selected(
        &self,
        req: &CloneRequest,
        source: &Table,
        uuid: String,
        chosen: Option<i64>,
        schema_id: i32,
    ) -> Result<(String, String)> {
        let row_id = crate::row_identity::field_id(source.metadata())?;
        let raw = self
            .rest()
            .load_table(&req.source_namespace, &req.source_table)
            .await?;
        let mut meta = raw
            .get("metadata")
            .cloned()
            .ok_or_else(|| EngineError::internal("load table response has no metadata"))?;
        if raw.get("metadata-location").and_then(Value::as_str) != source.metadata_location() {
            return Err(EngineError::new(
                ErrorCode::CatalogVersionChanged,
                "CLONE source changed",
            ));
        }
        let location = format!("{}/{uuid}", parent_dir(source.metadata().location()));
        let obj = meta
            .as_object_mut()
            .ok_or_else(|| EngineError::internal("table metadata is not an object"))?;
        obj.insert("table-uuid".into(), Value::String(uuid.clone()));
        obj.insert("location".into(), Value::String(location.clone()));
        obj.insert("last-updated-ms".into(), json!(now_millis()));
        obj.insert("current-schema-id".into(), json!(schema_id));
        if !default_sort_order_fits(source.metadata(), schema_id) {
            obj.insert("default-sort-order-id".into(), json!(0));
        }
        let mut props = clone_properties(obj.get("properties"), &req.evidence, &[], CLONE_DONE);
        if let Some(id) = row_id {
            props[crate::row_identity::FIELD_ID_PROPERTY] = json!(id.to_string());
        }
        obj.insert("properties".into(), props);
        // 複製元のメタデータファイルの履歴と統計は引き継がない（複製元を回収すると消える）。
        obj.insert("metadata-log".into(), json!([]));
        obj.insert("statistics".into(), json!([]));
        obj.insert("partition-statistics".into(), json!([]));

        // 複製する時点とその祖先のスナップショットだけを残し、`main` をその時点に向ける。
        let keep: BTreeSet<i64> = match chosen {
            Some(id) => {
                let mut ids = BTreeSet::new();
                let mut cur = Some(id);
                while let Some(c) = cur {
                    ids.insert(c);
                    cur = source
                        .metadata()
                        .snapshot_by_id(c)
                        .and_then(|s| s.parent_snapshot_id());
                }
                ids
            }
            None => BTreeSet::new(),
        };
        let kept = |v: &Value, key: &str| {
            v.get(key)
                .and_then(|x| x.as_i64())
                .is_some_and(|id| keep.contains(&id))
        };
        if let Some(Value::Array(snaps)) = obj.get_mut("snapshots") {
            snaps.retain(|s| kept(s, "snapshot-id"));
        }
        if let Some(Value::Array(log)) = obj.get_mut("snapshot-log") {
            log.retain(|s| kept(s, "snapshot-id"));
        }
        match chosen {
            Some(id) => {
                obj.insert("current-snapshot-id".into(), json!(id));
                obj.insert(
                    "refs".into(),
                    json!({ "main": { "snapshot-id": id, "type": "branch" } }),
                );
            }
            None => {
                obj.insert("current-snapshot-id".into(), json!(-1));
                obj.insert("refs".into(), json!({}));
            }
        }

        let path = format!("{location}/metadata/00000-{uuid}.metadata.json");
        let bytes = serde_json::to_vec(&meta)?;
        source
            .file_io()
            .new_output(&path)?
            .write(bytes::Bytes::from(bytes))
            .await?;
        Ok((path, uuid))
    }

    /// 方式2: 空のテーブルに、同じスキーマと仕様を積み直してから、ファイルを追加する。
    async fn clone_by_add_files(&self, req: &CloneRequest) -> Result<()> {
        let source = self.load(&req.source_namespace, &req.source_table).await?;
        crate::row_identity::require_legacy_write(source.metadata())?;
        let raw = self
            .rest()
            .load_table(&req.source_namespace, &req.source_table)
            .await?;
        let meta = raw
            .get("metadata")
            .ok_or_else(|| EngineError::internal("load table response has no metadata"))?;
        let chosen = Self::clone_snapshot(&source, req.snapshot_id)?;
        let src = source.metadata();
        // 複製先の現在のスキーマ。過去の時点を複製するときは、その時点のスキーマ（registerTable・コピーと同じ）。
        let current_schema_id = match chosen {
            Some(id) if req.snapshot_id.is_some() => src
                .snapshot_by_id(id)
                .and_then(|s| s.schema_id())
                .unwrap_or_else(|| src.current_schema_id()),
            _ => src.current_schema_id(),
        };

        let mut schemas: Vec<Value> = meta
            .get("schemas")
            .and_then(|s| s.as_array())
            .cloned()
            .unwrap_or_default();
        schemas.sort_by_key(|s| s.get("schema-id").and_then(|i| i.as_i64()).unwrap_or(0));
        let mut specs: Vec<Value> = meta
            .get("partition-specs")
            .and_then(|s| s.as_array())
            .cloned()
            .unwrap_or_default();
        specs.sort_by_key(|s| s.get("spec-id").and_then(|i| i.as_i64()).unwrap_or(0));
        let (Some(first_schema), Some(first_spec)) = (schemas.first(), specs.first()) else {
            return Err(EngineError::internal("source table has no schema or spec"));
        };

        // 作成: 最初のスキーマと最初の仕様で作る。カタログは列IDと仕様IDを振り直してよいが、複製元も
        // 同じカタログで作ったので、最初のスキーマの列IDは一致するはず（違えば下の照合で止める）。
        let created = self
            .rest()
            .create_table(
                &req.target_namespace,
                &json!({
                    "name": req.target_table,
                    "schema": first_schema,
                    "partition-spec": first_spec,
                    "properties": clone_properties(meta.get("properties"), &req.evidence,
                        &[("format-version", "2")], CLONE_PENDING),
                }),
            )
            .await?;
        if !(200..300).contains(&created.status) {
            return Err(catalog_error("create table", created.status, &created.body));
        }

        // 2つ目以降のスキーマと仕様を、複製元のIDのまま積み直す。
        let target = self.load(&req.target_namespace, &req.target_table).await?;
        let mut updates: Vec<Value> = Vec::new();
        let mut last_column_id = 0i64;
        for s in &schemas {
            last_column_id = last_column_id.max(max_field_id(s));
        }
        for s in schemas.iter().skip(1) {
            updates.push(
                json!({ "action": "add-schema", "schema": s, "last-column-id": last_column_id }),
            );
        }
        // 仕様は、その元の列をすべて含むスキーマを現在にしてから加える（カタログは、現在のスキーマで仕様を検査する。
        // 古い仕様の元の列が、その後のスキーマで消えていることがある）。
        for spec in specs.iter().skip(1) {
            let sources: Vec<i64> = spec
                .get("fields")
                .and_then(|f| f.as_array())
                .map(|f| {
                    f.iter()
                        .filter_map(|x| x.get("source-id")?.as_i64())
                        .collect()
                })
                .unwrap_or_default();
            let holder = schemas
                .iter()
                .rev()
                .find(|s| sources.iter().all(|id| has_field(s, *id)))
                .and_then(|s| s.get("schema-id").and_then(|i| i.as_i64()))
                .ok_or_else(|| {
                    EngineError::unsupported("no schema has the source columns of a partition spec")
                })?;
            updates.push(json!({ "action": "set-current-schema", "schema-id": holder }));
            updates.push(json!({ "action": "add-spec", "spec": spec }));
        }
        let mut sort_orders: Vec<_> = src
            .sort_orders_iter()
            .filter(|order| !order.fields.is_empty())
            .map(|order| order.as_ref().clone())
            .collect();
        sort_orders.sort_by_key(|order| order.order_id);
        for order in sort_orders {
            let sources: Vec<i64> = order
                .fields
                .iter()
                .map(|field| i64::from(field.source_id))
                .collect();
            let holder = schemas
                .iter()
                .rev()
                .find(|schema| sources.iter().all(|id| has_field(schema, *id)))
                .and_then(|schema| schema.get("schema-id").and_then(Value::as_i64))
                .ok_or_else(|| {
                    EngineError::unsupported("no schema has the source columns of a sort order")
                })?;
            updates.push(json!({ "action": "set-current-schema", "schema-id": holder }));
            updates.push(json!({
                "action": "add-sort-order",
                "sort-order": serde_json::to_value(&order)?,
            }));
        }
        updates.push(json!({ "action": "set-current-schema", "schema-id": current_schema_id }));
        updates.push(
            json!({ "action": "set-default-spec", "spec-id": src.default_partition_spec_id() }),
        );
        if default_sort_order_fits(src, current_schema_id) && src.default_sort_order_id() != 0 {
            updates.push(json!({
                "action": "set-default-sort-order",
                "sort-order-id": src.default_sort_order_id(),
            }));
        }
        // 追加するファイルがなければ、この積み直しのコミットで終える。
        if chosen.is_none() {
            updates.push(mark_done(&req.evidence));
        }
        let resp = self
            .rest()
            .commit(
                &req.target_namespace,
                &req.target_table,
                json!([{ "type": "assert-table-uuid", "uuid": target.metadata().uuid() }]),
                Value::Array(updates),
                None,
            )
            .await?;
        if !(200..300).contains(&resp.status) {
            return Err(catalog_error(
                "replay schemas and partition specs",
                resp.status,
                &resp.body,
            ));
        }
        let target = self.load(&req.target_namespace, &req.target_table).await?;
        same_ids(src, target.metadata(), current_schema_id)?;

        let Some(snapshot_id) = chosen else {
            return Ok(());
        };
        let snapshot = src
            .snapshot_by_id(snapshot_id)
            .ok_or_else(|| EngineError::internal("snapshot vanished"))?
            .clone();

        // 生きているファイルを、内容（データ・削除）・仕様ID・マニフェストを書いた時のスキーマIDごとにまとめる。
        // 古い仕様の元の列が現在のスキーマから消えていることがあるので、マニフェストは書いた時のスキーマで
        // 書き直す（IDを保って積み直したので、同じIDのスキーマが複製先にある）。順序番号は複製元のまま。
        type Group = (bool, i32, i32);
        let mut groups: BTreeMap<Group, Vec<(iceberg::spec::DataFile, i64)>> = BTreeMap::new();
        let list = source.manifest_list_reader(&snapshot).load().await?;
        let (mut data_files, mut delete_files, mut records) = (0usize, 0usize, 0u64);
        for mf in list.entries() {
            let is_delete = mf.content == ManifestContentType::Deletes;
            let manifest = source.manifest_reader().read(mf).await?;
            let schema_id = manifest.metadata().schema_id();
            for e in manifest.entries() {
                if !e.is_alive() {
                    continue;
                }
                let seq = e.sequence_number().unwrap_or(mf.sequence_number);
                let df = e.data_file().clone();
                if is_delete {
                    delete_files += 1;
                } else {
                    data_files += 1;
                    records += df.record_count();
                }
                groups
                    .entry((is_delete, mf.partition_spec_id, schema_id))
                    .or_default()
                    .push((df, seq));
            }
        }

        let tm = target.metadata();
        let location = tm.location().trim_end_matches('/').to_string();
        let tag = crate::snapshot::operation_tag(&req.evidence);
        let new_id = new_snapshot_id();
        let file_io = target.file_io();
        let mut manifests = Vec::new();
        for (n, ((is_delete, spec_id, schema_id), files)) in groups.into_iter().enumerate() {
            let schema = tm
                .schema_by_id(schema_id)
                .ok_or_else(|| {
                    EngineError::internal(format!("schema {schema_id} is not in the clone"))
                })?
                .clone();
            let spec = tm
                .partition_spec_by_id(spec_id)
                .ok_or_else(|| {
                    EngineError::internal(format!("partition spec {spec_id} is not in the clone"))
                })?
                .as_ref()
                .clone();
            let out =
                file_io.new_output(format!("{location}/metadata/{tag}-{new_id}-m{n}.avro"))?;
            let builder = ManifestWriterBuilder::new(out, Some(new_id), schema, spec);
            let mut writer = if is_delete {
                builder.build_v2_deletes()
            } else {
                builder.build_v2_data()
            };
            for (df, seq) in files {
                if is_delete == (df.content_type() == DataContentType::Data) {
                    return Err(EngineError::internal(
                        "manifest content does not match a file",
                    ));
                }
                writer.add_file(df, seq)?;
            }
            manifests.push(writer.write_manifest_file().await?);
        }
        // スナップショットの順序番号は複製元の時点のもの（どのファイルの順序番号よりも大きいか等しい）。
        let sequence = snapshot.sequence_number();
        let list_path = format!("{location}/metadata/{tag}-snap-{new_id}.avro");
        let mut list_writer = ManifestListWriter::v2(
            file_io.new_output(&list_path)?.writer().await?,
            new_id,
            None,
            sequence,
        );
        list_writer.add_manifests(manifests.into_iter())?;
        list_writer.close().await?;

        let new_snapshot = Snapshot::builder()
            .with_snapshot_id(new_id)
            .with_parent_snapshot_id(None)
            .with_sequence_number(sequence)
            .with_timestamp_ms(now_millis())
            .with_manifest_list(list_path)
            .with_summary(Summary {
                operation: Operation::Append,
                additional_properties: [
                    (req.evidence.key(), "clone".to_string()),
                    ("added-data-files".to_string(), data_files.to_string()),
                    ("added-delete-files".to_string(), delete_files.to_string()),
                    ("added-records".to_string(), records.to_string()),
                ]
                .into_iter()
                .collect(),
            })
            .with_schema_id(current_schema_id)
            .build();
        let requirements = vec![
            TableRequirement::UuidMatch { uuid: tm.uuid() },
            TableRequirement::RefSnapshotIdMatch {
                r#ref: "main".to_string(),
                snapshot_id: None,
            },
        ];
        let updates = vec![
            TableUpdate::AddSnapshot {
                snapshot: new_snapshot,
            },
            TableUpdate::SetSnapshotRef {
                ref_name: "main".to_string(),
                reference: SnapshotReference {
                    snapshot_id: new_id,
                    retention: SnapshotRetention::branch(None, None, None),
                },
            },
        ];
        let resp = self
            .rest()
            .commit(
                &req.target_namespace,
                &req.target_table,
                serde_json::to_value(requirements)?,
                {
                    // ファイルの追加と同じコミットで、証跡の値を `clone` にする。
                    let mut u = serde_json::to_value(updates)?;
                    if let Value::Array(a) = &mut u {
                        a.push(mark_done(&req.evidence));
                    }
                    u
                },
                None,
            )
            .await?;
        if commit_outcome(&resp) != crate::engine::CommitOutcome::Committed {
            return Err(catalog_error("add files", resp.status, &resp.body));
        }
        Ok(())
    }

    /// 方式3: 指定時点の行（削除を適用した後の全行）を新しいテーブルに書く。
    async fn clone_by_copy(&self, req: &CloneRequest) -> Result<()> {
        let source = self.load(&req.source_namespace, &req.source_table).await?;
        crate::row_identity::require_legacy_write(source.metadata())?;
        let chosen = Self::clone_snapshot(&source, req.snapshot_id)?;
        let src = source.metadata();
        let schema = match chosen.and_then(|id| src.snapshot_by_id(id)?.schema_id()) {
            Some(id) if req.snapshot_id.is_some() => src
                .schema_by_id(id)
                .cloned()
                .unwrap_or_else(|| src.current_schema().clone()),
            _ => src.current_schema().clone(),
        };
        let raw = self
            .rest()
            .load_table(&req.source_namespace, &req.source_table)
            .await?;
        let mut create = json!({
            "name": req.target_table,
            "schema": serde_json::to_value(schema.as_ref())?,
            "properties": clone_properties(
                raw.get("metadata").and_then(|m| m.get("properties")),
                &req.evidence,
                &[("format-version", "2")],
                CLONE_PENDING,
            ),
        });
        if default_sort_order_fits(src, schema.schema_id())
            && !src.default_sort_order().fields.is_empty()
        {
            create["write-order"] = serde_json::to_value(src.default_sort_order().as_ref())?;
        }
        let created = self
            .rest()
            .create_table(&req.target_namespace, &create)
            .await?;
        if !(200..300).contains(&created.status) {
            return Err(catalog_error("create table", created.status, &created.body));
        }
        if chosen.is_some() {
            self.copy_rows(req, chosen, schema.schema_id()).await?;
        }
        // 行を書き終えたら（0行でスナップショットができない場合も）、証跡の値を `clone` にする。
        let target = self.load(&req.target_namespace, &req.target_table).await?;
        let resp = self
            .rest()
            .commit(
                &req.target_namespace,
                &req.target_table,
                json!([{ "type": "assert-table-uuid", "uuid": target.metadata().uuid() }]),
                json!([mark_done(&req.evidence)]),
                None,
            )
            .await?;
        if !(200..300).contains(&resp.status) {
            return Err(catalog_error("mark the copy done", resp.status, &resp.body));
        }
        Ok(())
    }

    async fn copy_rows(
        &self,
        req: &CloneRequest,
        chosen: Option<i64>,
        schema_id: i32,
    ) -> Result<()> {
        let src_binding = Binding {
            frozen: None,
            snapshot_id: chosen,
            schema_id: Some(schema_id),
            ..Binding::table("CLONE.S.SRC", &req.source_namespace, &req.source_table)
        };
        let dst_binding = Binding::table("CLONE.S.DST", &req.target_namespace, &req.target_table);
        self.execute(
            "INSERT INTO CLONE.S.DST SELECT * FROM CLONE.S.SRC",
            &[src_binding, dst_binding],
            Some(req.evidence),
        )
        .await?;
        Ok(())
    }

    /// データファイルを追加するコミット（どの仕様のファイルでもよい。各ファイルは書いた時の仕様IDで追加する）。
    /// 既存のマニフェストはそのまま引き継ぐ。段階0の書き込み（[`crate::snapshot::build_commit`]）が分割した表に
    /// 書けないので、分割した表の準備と複製先の更新に使う。コミットしたスナップショットIDを返す。
    pub async fn append_data_files(
        &self,
        namespace: &str,
        table: &str,
        files: Vec<(i32, iceberg::spec::DataFile)>,
        evidence: Evidence,
    ) -> Result<i64> {
        let t = self.load(namespace, table).await?;
        let tm = t.metadata();
        crate::row_identity::require_legacy_write(tm)?;
        let parent = tm.current_snapshot().cloned();
        let parent_id = parent.as_ref().map(|s| s.snapshot_id());
        let sequence = tm.last_sequence_number() + 1;
        let new_id = new_snapshot_id();
        let location = tm.location().trim_end_matches('/').to_string();
        let tag = crate::snapshot::operation_tag(&evidence);
        let schema = tm.current_schema().clone();
        let file_io = t.file_io();
        let mut manifests = Vec::new();
        if let Some(p) = &parent {
            manifests.extend(
                t.manifest_list_reader(p)
                    .load()
                    .await?
                    .entries()
                    .iter()
                    .cloned(),
            );
        }
        let mut by_spec: BTreeMap<i32, Vec<iceberg::spec::DataFile>> = BTreeMap::new();
        let mut records = 0u64;
        for (spec_id, df) in files {
            records += df.record_count();
            by_spec.entry(spec_id).or_default().push(df);
        }
        let added = by_spec.values().map(|v| v.len()).sum::<usize>();
        for (n, (spec_id, files)) in by_spec.into_iter().enumerate() {
            let spec = tm
                .partition_spec_by_id(spec_id)
                .ok_or_else(|| EngineError::internal(format!("no partition spec {spec_id}")))?
                .as_ref()
                .clone();
            let out =
                file_io.new_output(format!("{location}/metadata/{tag}-{new_id}-a{n}.avro"))?;
            let mut writer =
                ManifestWriterBuilder::new(out, Some(new_id), schema.clone(), spec).build_v2_data();
            for df in files {
                writer.add_file(df, sequence)?;
            }
            manifests.push(writer.write_manifest_file().await?);
        }
        let list_path = format!("{location}/metadata/{tag}-snap-{new_id}.avro");
        let mut list_writer = ManifestListWriter::v2(
            file_io.new_output(&list_path)?.writer().await?,
            new_id,
            parent_id,
            sequence,
        );
        list_writer.add_manifests(manifests.into_iter())?;
        list_writer.close().await?;
        let snapshot = Snapshot::builder()
            .with_snapshot_id(new_id)
            .with_parent_snapshot_id(parent_id)
            .with_sequence_number(sequence)
            .with_timestamp_ms(now_millis())
            .with_manifest_list(list_path)
            .with_summary(Summary {
                operation: Operation::Append,
                additional_properties: [
                    (evidence.key(), "append".to_string()),
                    ("added-data-files".to_string(), added.to_string()),
                    ("added-records".to_string(), records.to_string()),
                ]
                .into_iter()
                .collect(),
            })
            .with_schema_id(schema.schema_id())
            .build();
        let requirements = vec![
            TableRequirement::UuidMatch { uuid: tm.uuid() },
            TableRequirement::RefSnapshotIdMatch {
                r#ref: "main".to_string(),
                snapshot_id: parent_id,
            },
        ];
        let updates = vec![
            TableUpdate::AddSnapshot { snapshot },
            TableUpdate::SetSnapshotRef {
                ref_name: "main".to_string(),
                reference: SnapshotReference {
                    snapshot_id: new_id,
                    retention: SnapshotRetention::branch(None, None, None),
                },
            },
        ];
        let resp = self
            .rest()
            .commit(
                namespace,
                table,
                serde_json::to_value(requirements)?,
                serde_json::to_value(updates)?,
                None,
            )
            .await?;
        if commit_outcome(&resp) != crate::engine::CommitOutcome::Committed {
            return Err(catalog_error("append data files", resp.status, &resp.body));
        }
        Ok(new_id)
    }

    /// CLONEの応答を失った場合に、複製先を照合する（仕様書 §3.6.3）。物理名のテーブルがあり、そのプロパティに
    /// 今回の子要求の証跡があり、その値が [`CLONE_DONE`]（複製を終えた）で、`expected_uuid` があればテーブルUUIDも
    /// 一致するときだけ、その版を返す。コピーで行のコミットまで済んでいれば、印を `clone` に進めてから返す。ファイルの追加・コピーは、作成の時は [`CLONE_PENDING`] にしておき、最後の
    /// コミットで `clone` にするので、作成だけ済んで止まった場合を確定にしない。
    pub async fn find_cloned(
        &self,
        namespace: &str,
        table: &str,
        evidence: Evidence,
        expected_uuid: Option<&str>,
    ) -> Result<Option<PinnedVersion>> {
        let t = match self.load(namespace, table).await {
            Ok(t) => t,
            Err(e) if e.code == ErrorCode::ObjectNotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let m = t.metadata();
        let key = evidence.key();
        if expected_uuid.is_some_and(|u| u != m.uuid().to_string()) {
            return Ok(None);
        }
        match m.properties().get(&key).map(String::as_str) {
            Some(CLONE_DONE) => {}
            // コピーは、行を書くコミット（証跡を持つスナップショット）と、印を `clone` にするコミットが分かれる。
            // 行のコミットまで済んで止まった（またはその応答を失った）なら、行は書き終えているので、印を進めて
            // 確定にする。ファイルの追加は印を同じコミットで進めるので、ここに来ない。
            Some(CLONE_PENDING)
                if m.current_snapshot()
                    .is_some_and(|s| s.summary().additional_properties.contains_key(&key)) =>
            {
                let resp = self
                    .rest()
                    .commit(
                        namespace,
                        table,
                        json!([{ "type": "assert-table-uuid", "uuid": m.uuid() }]),
                        json!([mark_done(&evidence)]),
                        None,
                    )
                    .await?;
                if !(200..300).contains(&resp.status) {
                    return Err(catalog_error("mark the copy done", resp.status, &resp.body));
                }
                let t = self.load(namespace, table).await?;
                return Ok(Some(
                    crate::pinned::PinnedTable::pin(t, None, None)?.version(),
                ));
            }
            _ => return Ok(None),
        }
        Ok(Some(
            crate::pinned::PinnedTable::pin(t, None, None)?.version(),
        ))
    }

    /// テーブルが参照するすべてのファイル（全スナップショットのマニフェストリスト・マニフェスト・
    /// データファイル・削除ファイルと、メタデータファイル）。
    pub async fn referenced_files(&self, namespace: &str, table: &str) -> Result<BTreeSet<String>> {
        let t = self.load(namespace, table).await?;
        Self::files_of(&t, &mut BTreeMap::new()).await
    }

    pub(crate) async fn files_of(
        t: &Table,
        sizes: &mut BTreeMap<String, u64>,
    ) -> Result<BTreeSet<String>> {
        let mut out = BTreeSet::new();
        for f in t.metadata().statistics_iter() {
            out.insert(f.statistics_path.clone());
        }
        for f in t.metadata().partition_statistics_iter() {
            out.insert(f.statistics_path.clone());
        }
        if let Some(loc) = t.metadata_location() {
            out.insert(loc.to_string());
        }
        for log in t.metadata().metadata_log() {
            out.insert(log.metadata_file.clone());
        }
        let mut manifests_seen = BTreeSet::new();
        for snapshot in t.metadata().snapshots() {
            out.insert(snapshot.manifest_list().to_string());
            let list = t.manifest_list_reader(snapshot).load().await?;
            for mf in list.entries() {
                if !manifests_seen.insert(mf.manifest_path.clone()) {
                    continue;
                }
                out.insert(mf.manifest_path.clone());
                let manifest = t.manifest_reader().read(mf).await?;
                for e in manifest.entries() {
                    if e.is_alive() {
                        let file = e.data_file();
                        out.insert(file.file_path().to_string());
                        if sizes
                            .insert(file.file_path().to_owned(), file.file_size_in_bytes())
                            .is_some_and(|old| old != file.file_size_in_bytes())
                        {
                            return Err(EngineError::internal(
                                "Inconsistent file sizes in manifests",
                            ));
                        }
                    }
                }
            }
        }
        Ok(out)
    }

    /// テーブルを回収する。カタログから外し（ファイルは消させない）、`live` のテーブルが参照しないファイルだけを消す。
    /// `live` には、このテーブルとファイルを共有し得る生きているテーブル（複製先など）を渡す。
    pub async fn collect_table(
        &self,
        namespace: &str,
        table: &str,
        live: &[(String, String)],
    ) -> Result<CollectReport> {
        let mine = self.referenced_files(namespace, table).await?;
        let mut shared = BTreeSet::new();
        for (ns, t) in live {
            shared.extend(self.referenced_files(ns, t).await?);
        }
        let file_io = self.load(namespace, table).await?.file_io().clone();
        self.rest().drop_table_keep_files(namespace, table).await?;
        let mut report = CollectReport::default();
        for path in &mine {
            if shared.contains(path) {
                report.shared += 1;
                continue;
            }
            file_io.delete(path).await?;
            report.deleted += 1;
        }
        Ok(report)
    }
}

/// スキーマ（JSON）の最上位の列に、そのIDがあるか。
fn has_field(schema: &Value, id: i64) -> bool {
    schema
        .get("fields")
        .and_then(|f| f.as_array())
        .is_some_and(|f| {
            f.iter()
                .any(|x| x.get("id").and_then(|i| i.as_i64()) == Some(id))
        })
}

fn max_field_id(schema: &Value) -> i64 {
    fn walk(v: &Value, max: &mut i64) {
        match v {
            Value::Object(o) => {
                for key in ["id", "element-id", "key-id", "value-id"] {
                    if let Some(i) = o.get(key).and_then(|x| x.as_i64()) {
                        *max = (*max).max(i);
                    }
                }
                for child in o.values() {
                    walk(child, max);
                }
            }
            Value::Array(a) => a.iter().for_each(|c| walk(c, max)),
            _ => {}
        }
    }
    let mut max = 0;
    walk(schema, &mut max);
    max
}

fn default_sort_order_fits(source: &iceberg::spec::TableMetadata, schema_id: i32) -> bool {
    let order = source.default_sort_order();
    order.fields.is_empty()
        || source.schema_by_id(schema_id).is_some_and(|schema| {
            order
                .fields
                .iter()
                .all(|field| schema.field_by_id(field.source_id).is_some())
        })
}

/// 複製先のスキーマと仕様が、IDごとに複製元と一致するか。一致しなければ、ファイルを追加する方式は使えない。
fn same_ids(
    source: &iceberg::spec::TableMetadata,
    target: &iceberg::spec::TableMetadata,
    current_schema_id: i32,
) -> Result<()> {
    let mismatch = |what: String| {
        Err(EngineError::unsupported(format!(
            "the catalog did not keep the source {what}; adding files is not possible"
        )))
    };
    for s in source.schemas_iter() {
        match target.schema_by_id(s.schema_id()) {
            Some(t) if t.as_struct() == s.as_struct() => {}
            _ => return mismatch(format!("schema {}", s.schema_id())),
        }
    }
    for s in source.partition_specs_iter() {
        match target.partition_spec_by_id(s.spec_id()) {
            Some(t) if t.fields() == s.fields() => {}
            _ => return mismatch(format!("partition spec {}", s.spec_id())),
        }
    }
    for order in source.sort_orders_iter() {
        match target.sort_order_by_id(order.order_id) {
            Some(target) if target.fields == order.fields => {}
            _ => return mismatch(format!("sort order {}", order.order_id)),
        }
    }
    let expected_default = if default_sort_order_fits(source, current_schema_id) {
        source.default_sort_order_id()
    } else {
        0
    };
    if target.current_schema_id() != current_schema_id
        || target.default_partition_spec_id() != source.default_partition_spec_id()
        || target.default_sort_order_id() != expected_default
    {
        return mismatch("current schema or default spec or sort order".into());
    }
    Ok(())
}

fn stale_clone() -> EngineError {
    EngineError::new(
        ErrorCode::CatalogVersionChanged,
        "CLONE source or target changed.",
    )
}

impl Engine {
    async fn plan_registration(
        &self,
        table: &CloneTable,
        uuid: String,
    ) -> Result<(Table, ClonePlan)> {
        let source = self.load(&table.namespace, &table.table).await?;
        let m = source.metadata();
        if table
            .schema_id
            .is_some_and(|id| id != m.current_schema_id())
        {
            return Err(stale_clone());
        }
        let version = match &table.history {
            Some(read) => crate::time_travel::pin(source.clone(), read)?.version(),
            None => crate::PinnedTable::pin(source.clone(), None, None)?.version(),
        };
        let plan = ClonePlan {
            source_uuid: version.table_uuid,
            metadata: source
                .metadata_location()
                .ok_or_else(stale_clone)?
                .to_owned(),
            snapshot: version.snapshot_id.map(|v| v.to_string()),
            schema_id: version.schema_id,
            root: format!("{}/{uuid}", parent_dir(m.location())),
            uuid,
        };
        Ok((source, plan))
    }

    // The account journals the exact source and destination before register.
    // Only the original sender may write. A retry is inspection only.
    pub async fn clone_step(&self, step: CloneStep) -> Result<Value> {
        let _lease = self.gc_fence.read().await;
        match step {
            CloneStep::Plan { table } => {
                let (_, plan) = self
                    .plan_registration(&table, uuid::Uuid::now_v7().to_string())
                    .await?;
                Ok(json!({"plan":plan}))
            }
            CloneStep::Register { table, plan } => {
                let (source, observed) = self.plan_registration(&table, plan.uuid.clone()).await?;
                if observed != plan || uuid::Uuid::parse_str(&plan.uuid).is_err() {
                    return Err(stale_clone());
                }
                let req = CloneRequest {
                    evidence: Evidence::parse_key(&table.evidence).ok_or_else(stale_clone)?,
                    source_namespace: table.namespace,
                    source_table: table.table,
                    target_namespace: table.target_namespace,
                    target_table: table.target,
                    snapshot_id: plan
                        .snapshot
                        .as_deref()
                        .map(str::parse)
                        .transpose()
                        .map_err(|_| stale_clone())?,
                    method: CloneMethod::Register,
                };
                self.ensure_namespace(&req.target_namespace).await?;
                let (path, _) = self
                    .write_selected(&req, &source, plan.uuid, req.snapshot_id, plan.schema_id)
                    .await?;
                // A transport failure is ambiguous once registration starts.
                let response = self
                    .rest()
                    .register_table(&req.target_namespace, &req.target_table, &path)
                    .await;
                Ok(
                    json!({"rejected":response.is_ok_and(|r| matches!(r.status,400|401|403|404|409|422))}),
                )
            }
            CloneStep::Inspect { table, plan } => {
                let t = self.load(&table.target_namespace, &table.target).await?;
                let m = t.metadata();
                Ok(json!({"confirmed":m.uuid().to_string()==plan.uuid
                    && m.properties().get(&table.evidence).map(String::as_str)==Some(CLONE_DONE)
                    && m.location()==plan.root && m.current_schema_id()==plan.schema_id
                    && m.current_snapshot_id().map(|id|id.to_string())==plan.snapshot}))
            }
        }
    }

    pub async fn clone_reply(&self, step: CloneStep) -> Value {
        self.clone_step(step)
            .await
            .unwrap_or_else(|err| json!({"failure":err.code.as_str()}))
    }
}
