//! Copy-on-WriteのDML（ADR-0001 §8、仕様書 §8.4）。段階0の計画05a。
//!
//! `DELETE`・`UPDATE` は、対象のデータファイルを書き換えて、新しいスナップショットでコミットする。
//!
//! 1. **生の読み込み**: データファイルを、Icebergの削除ファイル（位置・等値）を適用した後、ポリシーを適用する前の
//!    行として読む（[`RawFiles`]）。各行に、ファイルの番号とファイルの中の位置の隠れた列を付ける。削除を無視して
//!    読むと、削除済みの行が書き戻されて復活する。
//! 2. **利用者の式**: 生の読み込みをポリシーで包んだもの（行アクセスで絞り、マスクを掛けた値）を、対象の名前で
//!    登録し、利用者の `WHERE` と `SET` の右辺をそれに対して評価する。見えない行は該当しない。
//! 3. **書き換え**: 該当した行を持つファイルだけを、生の読み込みから復元し、該当した行を除く（`DELETE`）か、
//!    代入する列だけを新しい値に差し替える（`UPDATE`）。変更しない列は元の値のまま書き戻す。見えない行もそのまま残る。
//! 4. **書き込み後の検査**: `UPDATE` 後の行と `INSERT` する行が、行アクセスポリシーを満たすこと（見えない範囲へ
//!    移せない）。満たさない行があれば、文全体を `POLICY_VIOLATION` にし、何もコミットしない。

mod merge_keys;
pub use merge_keys::{collect_merge, collect_stream_merge};

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;
use datafusion::arrow::array::{
    Array, ArrayRef, BooleanArray, Int64Array, RecordBatch, StringArray, UInt32Array, UInt64Array,
    new_null_array,
};
use datafusion::arrow::compute::{
    CastOptions, SortColumn, SortOptions, cast_with_options, concat_batches, filter_record_batch,
    interleave, lexsort_to_indices, take,
};
use datafusion::arrow::datatypes::{DataType, Field, Schema as ArrowSchema, SchemaRef};
use datafusion::catalog::Session;
use datafusion::datasource::{MemTable, TableProvider, TableType};
use datafusion::error::{DataFusionError, Result as DFResult};
use datafusion::execution::{SendableRecordBatchStream, TaskContext};
use datafusion::logical_expr::{Expr, TableProviderFilterPushDown};
use datafusion::parquet::file::properties::WriterProperties;
use datafusion::parquet::schema::types::ColumnPath;
use datafusion::physical_plan::ExecutionPlan;
use datafusion::physical_plan::stream::RecordBatchStreamAdapter;
use datafusion::physical_plan::streaming::{PartitionStream, StreamingTableExec};
use datafusion::prelude::SessionContext;
use futures::StreamExt;
use iceberg::Runtime;
use iceberg::arrow::ArrowReaderBuilder;
use iceberg::io::FileIO;
use iceberg::scan::FileScanTask;
use iceberg::spec::{
    DataFile, DataFileBuilder, DataFileFormat, NullOrder, Schema, SortDirection, SortOrder,
    Transform,
};
use iceberg::table::Table;
use iceberg::writer::base_writer::data_file_writer::DataFileWriterBuilder;
use iceberg::writer::file_writer::ParquetWriterBuilder;
use iceberg::writer::file_writer::location_generator::{
    DefaultFileNameGenerator, DefaultLocationGenerator,
};
use iceberg::writer::file_writer::rolling_writer::RollingFileWriterBuilder;
use iceberg::writer::{IcebergWriter, IcebergWriterBuilder};

use crate::context::SecurityContext;
use crate::engine::{base_session, register_provider};
use crate::error::{EngineError, ErrorCode, Result};
use crate::physical::Evidence;
use crate::policy::{ResolvedPolicies, ResolvedTable, guard};
use crate::snapshot::operation_tag;

pub(crate) mod staged;

pub(crate) const FIELD_ID_KEY: &str = "PARQUET:field_id";

/// 生の読み込みに付ける隠れた列の名前。表の列とポリシーの引数の名前と重ならないものを選ぶ。
#[derive(Clone, Debug)]
pub struct Hidden {
    pub file: String,
    pub row: String,
}

impl Hidden {
    pub fn choose(reserved: &BTreeSet<String>) -> Hidden {
        let pick = |base: &str| {
            let mut n = 0usize;
            loop {
                let c = if n == 0 {
                    base.to_string()
                } else {
                    format!("{base}_{n}")
                };
                if !reserved.contains(&c) {
                    return c;
                }
                n += 1;
            }
        };
        Hidden {
            file: pick("__shirokuma_file"),
            row: pick("__shirokuma_row"),
        }
    }
}

/// 名前の予約（表の列と、ポリシーの引数の名前）。
pub fn reserved_names(schema: &ArrowSchema, policies: &ResolvedPolicies) -> BTreeSet<String> {
    let mut r: BTreeSet<String> = schema.fields().iter().map(|f| f.name().clone()).collect();
    for a in policies.row_access.iter().flat_map(|p| p.args.iter()) {
        r.insert(a.name.clone());
    }
    for a in policies.masks.iter().flat_map(|m| m.args.iter()) {
        r.insert(a.name.clone());
    }
    r
}

/// 書き込みの対象のファイル（現在のスナップショットの、削除ファイル付きの読み込みの単位）。
pub async fn file_tasks(table: &Table) -> Result<Vec<FileScanTask>> {
    file_tasks_at(table, table.metadata().current_snapshot_id(), "rewritten").await
}

pub(crate) async fn file_tasks_at(
    table: &Table,
    snapshot: Option<i64>,
    operation: &str,
) -> Result<Vec<FileScanTask>> {
    let Some(snapshot) = snapshot else {
        return Ok(Vec::new());
    };
    let scan = table.scan().snapshot_id(snapshot).select_all().build()?;
    let mut stream = scan.plan_files().await?;
    let mut tasks = Vec::new();
    let mut seen = BTreeSet::new();
    while let Some(t) = stream.next().await {
        let t = t?;
        if !seen.insert(t.data_file_path().to_string()) {
            // 1つのファイルを複数の読み込みに分けた場合は、位置を数え直せないので書き換えない。
            return Err(EngineError::unsupported(format!(
                "a data file split into several scan tasks cannot be {operation} yet"
            )));
        }
        tasks.push(t);
    }
    Ok(tasks)
}

/// 指定したスナップショットの生の行（削除ファイルを適用し、指定の物理スキーマにfield IDで揃える）。
pub(crate) async fn read_snapshot(
    table: &Table,
    snapshot: Option<i64>,
    schema: &SchemaRef,
) -> Result<Vec<RecordBatch>> {
    let tasks = file_tasks_at(table, snapshot, "read as a stream").await?;
    let mut out = Vec::new();
    for task in &tasks {
        out.extend(read_file(task, table.file_io(), schema).await?);
    }
    Ok(out)
}

/// 読んだバッチを、書き込みの対象のスキーマにfield IDで合わせる（後から追加した列はNULL、型の拡大は変換）。
pub(crate) fn align(batch: &RecordBatch, target: &SchemaRef) -> Result<RecordBatch> {
    let source = batch.schema();
    let mut cols: Vec<ArrayRef> = Vec::with_capacity(target.fields().len());
    for field in target.fields() {
        let id = field.metadata().get(FIELD_ID_KEY);
        let pos = source
            .fields()
            .iter()
            .position(|f| id.is_some() && f.metadata().get(FIELD_ID_KEY) == id);
        let col = match pos {
            Some(p) if batch.column(p).data_type() == field.data_type() => {
                Arc::clone(batch.column(p))
            }
            Some(p) if matches!(field.data_type(), DataType::FixedSizeList(_, _)) => {
                crate::vector_storage::align_read_column(batch.column(p), field)?
            }
            Some(p)
                if matches!(field.data_type(), DataType::List(child) if child.data_type() == &DataType::Float32 && !child.is_nullable())
                    && matches!(batch.column(p).data_type(), DataType::FixedSizeList(_, _)) =>
            {
                crate::vector_storage::to_storage_list(batch.column(p), field, None)?
            }
            Some(p) => cast_with_options(
                batch.column(p),
                field.data_type(),
                &CastOptions {
                    safe: false,
                    ..Default::default()
                },
            )?,
            None => new_null_array(field.data_type(), batch.num_rows()),
        };
        cols.push(col);
    }
    Ok(RecordBatch::try_new(Arc::clone(target), cols)?)
}

/// 1つのファイルを、削除ファイルを適用して読む（ポリシーは掛けない）。
pub(crate) fn read_task(
    task: FileScanTask,
    file_io: FileIO,
) -> Result<iceberg::scan::ArrowRecordBatchStream> {
    let reader = ArrowReaderBuilder::new(file_io, Runtime::current())
        .with_data_file_concurrency_limit(1)
        .build();
    let stream = reader.read(Box::pin(futures::stream::iter(vec![Ok(task)])))?;
    Ok(stream.stream())
}

/// 1つのファイルの生の行（対象のスキーマに合わせたもの）。
pub async fn read_file(
    task: &FileScanTask,
    file_io: &FileIO,
    target: &SchemaRef,
) -> Result<Vec<RecordBatch>> {
    let mut stream = read_task(task.clone(), file_io.clone())?;
    let mut out = Vec::new();
    while let Some(b) = stream.next().await {
        out.push(align(&b?, target)?);
    }
    Ok(out)
}

// Per statement, publish only an entire raw file at EOF. No projected,
// masked or partially consumed batch may become the basis for a rewrite.
#[derive(Default)]
struct CompleteFile(std::sync::OnceLock<Vec<RecordBatch>>);

// A statement only captures the first eligible scan. Keep raw file IDs stable
// even if pruning skips partitions or streams finish out of order.
type CompleteFiles = std::sync::OnceLock<BTreeMap<u32, Arc<CompleteFile>>>;
const REUSE_FILES: usize = 4;

impl std::fmt::Debug for CompleteFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompleteFile").finish_non_exhaustive()
    }
}

const REUSE_BYTES: usize = 8 * 1024 * 1024;

/// 生の読み込み（削除ファイルを適用した後、ポリシーを適用する前）を、隠れた列付きで返すテーブルプロバイダ。
#[derive(Debug)]
pub struct RawFiles {
    schema: SchemaRef,
    partitions: Vec<Arc<FilePart>>,
    candidates: Option<crate::pinned::PinnedTable>,
    complete: Option<Arc<CompleteFiles>>,
    pub(crate) preview: bool,
    pub(crate) recent: Option<staged::Admission>,
}

impl RawFiles {
    pub fn new(
        tasks: &[FileScanTask],
        file_io: &FileIO,
        base: &SchemaRef,
        hidden: &Hidden,
    ) -> RawFiles {
        let mut fields: Vec<Arc<Field>> = base.fields().iter().cloned().collect();
        fields.push(Arc::new(Field::new(&hidden.file, DataType::UInt32, false)));
        fields.push(Arc::new(Field::new(&hidden.row, DataType::UInt64, false)));
        let schema = Arc::new(ArrowSchema::new(fields));
        let partitions = tasks
            .iter()
            .enumerate()
            .map(|(i, t)| {
                Arc::new(FilePart {
                    index: i as u32,
                    capture: None,
                    task: t.clone(),
                    file_io: file_io.clone(),
                    base: Arc::clone(base),
                    schema: Arc::clone(&schema),
                })
            })
            .collect();
        RawFiles {
            schema,
            partitions,
            candidates: None,
            complete: None,
            preview: false,
            recent: None,
        }
    }

    /// Keep task numbering tied to the same snapshot used for the second read.
    pub async fn for_rewrite(
        pinned: &crate::pinned::PinnedTable,
        policies: &ResolvedPolicies,
        hidden: &Hidden,
    ) -> Result<(Vec<FileScanTask>, Self)> {
        let table = pinned.table();
        let tasks = file_tasks_at(table, pinned.version().snapshot_id, "rewritten").await?;
        let mut raw = Self::new(&tasks, table.file_io(), &pinned.schema(), hidden);
        if tasks.len() > 1 && policies.is_empty() {
            raw.candidates = Some(pinned.clone());
        }
        if policies.is_empty() {
            raw.complete = Some(Arc::default());
        }
        Ok((tasks, raw))
    }

    /// As in read_file, align from the original physical input. The logical
    /// predicate projection omits internal fields such as the row UUID.
    pub async fn rewrite_batches(
        &self,
        index: u32,
        schema: &SchemaRef,
    ) -> Result<Vec<RecordBatch>> {
        let part = self
            .partitions
            .get(index as usize)
            .ok_or_else(|| EngineError::internal("Unknown rewrite file"))?;
        if let Some(batches) = self
            .complete
            .as_ref()
            .and_then(|slots| slots.get())
            .and_then(|files| files.get(&index))
            .and_then(|slot| slot.0.get())
        {
            return batches.iter().map(|batch| align(batch, schema)).collect();
        }
        read_file(&part.task, &part.file_io, schema).await
    }

    async fn candidate_paths(&self, filters: &[Expr]) -> Result<Option<BTreeSet<String>>> {
        let Some(pinned) = &self.candidates else {
            return Ok(None);
        };
        let Some(id) = pinned.version().snapshot_id else {
            return Ok(None);
        };
        let mapped: Vec<_> = filters
            .iter()
            .filter_map(|e| pinned.rewrite_filter(e))
            .collect();
        let Some(predicate) =
            iceberg_datafusion::physical_plan::convert_filters_to_predicate(&mapped)
        else {
            return Ok(None);
        };
        // The filtered plan supplies paths only. Reading its row groups would
        // change the hidden row offsets and could overwrite unrelated rows.
        let scan = pinned
            .table()
            .scan()
            .snapshot_id(id)
            .select_all()
            .with_filter(predicate)
            .build()?;
        let mut stream = scan.plan_files().await?;
        let mut paths = BTreeSet::new();
        while let Some(task) = stream.next().await {
            paths.insert(task?.data_file_path().to_owned());
        }
        Ok(Some(paths))
    }
}

#[async_trait]
impl TableProvider for RawFiles {
    fn schema(&self) -> SchemaRef {
        Arc::clone(&self.schema)
    }

    fn table_type(&self) -> TableType {
        TableType::Base
    }

    fn supports_filters_pushdown(
        &self,
        filters: &[&Expr],
    ) -> DFResult<Vec<TableProviderFilterPushDown>> {
        Ok(filters
            .iter()
            .map(|filter| {
                if self
                    .candidates
                    .as_ref()
                    .and_then(|p| p.rewrite_filter(filter))
                    .is_some()
                {
                    TableProviderFilterPushDown::Inexact
                } else {
                    TableProviderFilterPushDown::Unsupported
                }
            })
            .collect())
    }

    async fn scan(
        &self,
        _state: &dyn Session,
        projection: Option<&Vec<usize>>,
        filters: &[Expr],
        limit: Option<usize>,
    ) -> DFResult<Arc<dyn ExecutionPlan>> {
        let paths = self
            .candidate_paths(filters)
            .await
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let selected: Vec<_> = self
            .partitions
            .iter()
            .filter(|p| {
                paths
                    .as_ref()
                    .is_none_or(|paths| paths.contains(p.task.data_file_path()))
            })
            .collect();
        if self.preview && !staged::small_scan(&selected) {
            return Err(DataFusionError::Plan("Skip speculative rewrite".into()));
        }
        if let Some(recent) = &self.recent
            && !recent.admit(
                &selected
                    .iter()
                    .take(33)
                    .map(|p| p.task.data_file_path())
                    .collect::<Vec<_>>(),
                self.preview,
            )
        {
            return Err(DataFusionError::Plan(
                "Skip overlapping file preview".into(),
            ));
        }
        // The predicate pass needs physical positions but not the complete
        // raw file. Replan against the same snapshot WITHOUT any filter: even
        // row group pruning would renumber the offsets used by rewrite_file.
        if selected.len() > REUSE_FILES
            && let (Some(pinned), Some(indices)) = (&self.candidates, projection)
            && let Some(id) = pinned.version().snapshot_id
            && selected.iter().all(|p| p.task.deletes().is_empty())
        {
            let width = self.schema.fields().len() - 2;
            let mut cols: Vec<_> = indices.iter().copied().filter(|i| *i < width).collect();
            cols.sort_unstable();
            cols.dedup();
            let base = Arc::new(self.schema.project(&cols)?);
            if !cols.is_empty()
                && cols.len() < width
                && !base.fields().iter().any(|f| f.data_type().is_nested())
            {
                let names = base.fields().iter().map(|f| f.name());
                let scan = pinned.table().scan().snapshot_id(id).select(names).build();
                if let Ok(scan) = scan {
                    let mut stream = scan
                        .plan_files()
                        .await
                        .map_err(|e| DataFusionError::External(Box::new(e)))?;
                    let wanted: BTreeSet<_> =
                        selected.iter().map(|p| p.task.data_file_path()).collect();
                    let mut tasks = BTreeMap::new();
                    let mut valid = true;
                    while let Some(task) = stream.next().await {
                        let task = task.map_err(|e| DataFusionError::External(Box::new(e)))?;
                        if !wanted.contains(task.data_file_path()) {
                            continue;
                        }
                        if task.predicate().is_some()
                            || !task.deletes().is_empty()
                            || !base.fields().iter().all(|f| {
                                f.metadata()
                                    .get(FIELD_ID_KEY)
                                    .and_then(|v| v.parse::<i32>().ok())
                                    .is_some_and(|n| task.project_field_ids().contains(&n))
                            })
                            || tasks
                                .insert(task.data_file_path().to_owned(), task)
                                .is_some()
                        {
                            valid = false;
                            break;
                        }
                    }
                    if valid
                        && selected.iter().all(|p| {
                            tasks.get(p.task.data_file_path()).is_some_and(|t| {
                                t.start() == p.task.start()
                                    && t.length() == p.task.length()
                                    && t.record_count() == p.task.record_count()
                            })
                        })
                    {
                        cols.extend([width, width + 1]);
                        let schema = Arc::new(self.schema.project(&cols)?);
                        let mapped = indices
                            .iter()
                            .map(|i| {
                                cols.binary_search(i).map_err(|_| {
                                    DataFusionError::Plan(format!(
                                        "Invalid DML projection index {i}"
                                    ))
                                })
                            })
                            .collect::<DFResult<Vec<_>>>()?;
                        let parts = selected
                            .iter()
                            .map(|p| -> Arc<dyn PartitionStream> {
                                Arc::new(FilePart {
                                    task: tasks[p.task.data_file_path()].clone(),
                                    base: base.clone(),
                                    schema: schema.clone(),
                                    capture: None,
                                    ..(***p).clone()
                                })
                            })
                            .collect();
                        return Ok(Arc::new(StreamingTableExec::try_new(
                            schema,
                            parts,
                            Some(&mapped),
                            Vec::new(),
                            false,
                            limit,
                        )?));
                    }
                }
            }
        }
        let capture = self
            .complete
            .as_ref()
            .filter(|_| limit.is_none() && (1..=REUSE_FILES).contains(&selected.len()))
            .and_then(|slots| {
                // Only the scan that installed the slots can fill them. If
                // it is abandoned, prefer a reread over a second capture.
                slots
                    .set(selected.iter().map(|p| (p.index, Arc::default())).collect())
                    .ok()?;
                slots.get()
            });
        let partitions: Vec<Arc<dyn PartitionStream>> = selected
            .into_iter()
            .map(|p| -> Arc<dyn PartitionStream> {
                if let Some(slot) = capture.and_then(|files| files.get(&p.index)) {
                    Arc::new(FilePart {
                        capture: Some(slot.clone()),
                        ..(**p).clone()
                    })
                } else {
                    p.clone()
                }
            })
            .collect();
        if partitions.is_empty() {
            let schema = match projection {
                Some(p) => Arc::new(self.schema.project(p)?),
                None => Arc::clone(&self.schema),
            };
            return Ok(Arc::new(datafusion::physical_plan::empty::EmptyExec::new(
                schema,
            )));
        }
        Ok(Arc::new(StreamingTableExec::try_new(
            Arc::clone(&self.schema),
            partitions,
            projection,
            Vec::new(),
            false,
            limit,
        )?))
    }
}

#[derive(Clone, Debug)]
struct FilePart {
    capture: Option<Arc<CompleteFile>>,
    index: u32,
    task: FileScanTask,
    file_io: FileIO,
    base: SchemaRef,
    schema: SchemaRef,
}

impl PartitionStream for FilePart {
    fn schema(&self) -> &SchemaRef {
        &self.schema
    }

    fn execute(&self, _ctx: Arc<TaskContext>) -> SendableRecordBatchStream {
        let schema = Arc::clone(&self.schema);
        let base = Arc::clone(&self.base);
        let index = self.index;
        let inner = match read_task(self.task.clone(), self.file_io.clone()) {
            Ok(s) => s,
            Err(e) => {
                let err = DataFusionError::External(Box::new(e));
                return Box::pin(RecordBatchStreamAdapter::new(
                    schema,
                    futures::stream::once(async move { Err(err) }),
                ));
            }
        };
        let out_schema = Arc::clone(&schema);
        let capture = self.capture.clone().map(|slot| (slot, 0usize, Vec::new()));
        let stream = futures::stream::try_unfold(
            (inner, 0u64, capture),
            move |(mut inner, offset, mut capture)| {
                let base = base.clone();
                let out_schema = out_schema.clone();
                async move {
                    let Some(batch) = inner.next().await else {
                        if let Some((slot, _, batches)) = capture {
                            let _ = slot.0.set(batches);
                        }
                        return Ok(None);
                    };
                    let raw = batch
                        .map_err(EngineError::from)
                        .map_err(|e| DataFusionError::External(Box::new(e)))?;
                    let batch =
                        align(&raw, &base).map_err(|e| DataFusionError::External(Box::new(e)))?;
                    let n = batch.num_rows();
                    let mut cols: Vec<ArrayRef> = batch.columns().to_vec();
                    if let Some((_, size, batches)) = &mut capture {
                        *size = size.saturating_add(raw.get_array_memory_size());
                        if *size <= REUSE_BYTES && batches.len() < 1024 {
                            batches.push(raw);
                        } else {
                            capture = None;
                        }
                    }
                    cols.push(Arc::new(UInt32Array::from(vec![index; n])));
                    cols.push(Arc::new(UInt64Array::from_iter_values(
                        offset..offset + n as u64,
                    )));
                    let out = RecordBatch::try_new(out_schema, cols)?;
                    Ok(Some((out, (inner, offset + n as u64, capture))))
                }
            },
        );
        Box::pin(RecordBatchStreamAdapter::new(schema, stream))
    }
}

/// 該当した行（ファイルの番号 → 位置 → 新しい値のある場所）。`DELETE` では値の場所を使わない。
#[derive(Default, Debug)]
pub struct Hits {
    pub rows: BTreeMap<u32, BTreeMap<u64, (usize, usize)>>,
    /// `UPDATE` の新しい値（代入する列の順。対象の型に変換済み）。
    pub values: Vec<Vec<ArrayRef>>,
}

impl Hits {
    pub fn count(&self) -> usize {
        self.rows.values().map(|m| m.len()).sum()
    }
}

/// 利用者の問い合わせ（隠れた列を先頭に、`SET` の右辺を後ろに並べたもの）を実行し、該当した行を集める。
/// `targets` は、`SET` の右辺を変換する列の型。
pub async fn collect_hits(ctx: &SessionContext, sql: &str, targets: &[Arc<Field>]) -> Result<Hits> {
    let batches = ctx.sql(sql).await?.collect().await?;
    let mut hits = Hits::default();
    for (bi, b) in batches.iter().enumerate() {
        let files = b
            .column(0)
            .as_any()
            .downcast_ref::<UInt32Array>()
            .ok_or_else(|| EngineError::internal("unexpected file column"))?;
        let rows = b
            .column(1)
            .as_any()
            .downcast_ref::<UInt64Array>()
            .ok_or_else(|| EngineError::internal("unexpected row column"))?;
        let mut values = Vec::with_capacity(targets.len());
        for (k, field) in targets.iter().enumerate() {
            // 代入できない値をNULLにしない（安全でない変換はエラー）。
            let value = if crate::formats::stored_tz(field.data_type()) {
                crate::formats::store_tz(ctx, b.column(2 + k), field.data_type())?
            } else if matches!(field.data_type(), DataType::FixedSizeList(_, _)) {
                crate::vector_storage::coerce_vector_array(b.column(2 + k), field)?
            } else {
                cast_with_options(
                    b.column(2 + k),
                    field.data_type(),
                    &CastOptions {
                        safe: false,
                        ..Default::default()
                    },
                )?
            };
            values.push(value);
        }
        hits.values.push(values);
        for i in 0..b.num_rows() {
            let previous = hits
                .rows
                .entry(files.value(i))
                .or_default()
                .insert(rows.value(i), (bi, i));
            if previous.is_some() {
                return Err(EngineError::internal(
                    "a row matched more than once in a single statement",
                ));
            }
        }
    }
    Ok(hits)
}

/// 1つのファイルを書き換えた結果。
pub struct Rewritten {
    pub kept: Vec<RecordBatch>,
    /// `UPDATE` で変更した行（書き込み後の検査に使う）。
    pub updated: Vec<RecordBatch>,
}

/// 1つのファイルの生の行から、該当した行を除くか、代入する列を差し替える。
/// `assign` は、代入する列の位置（対象のスキーマの中）。`None` なら `DELETE`。
pub fn rewrite_file(
    batches: Vec<RecordBatch>,
    file_hits: &BTreeMap<u64, (usize, usize)>,
    values: &[Vec<ArrayRef>],
    assign: Option<&[usize]>,
) -> Result<Rewritten> {
    let mut kept = Vec::with_capacity(batches.len());
    let mut updated = Vec::new();
    let mut offset = 0u64;
    for b in batches {
        let n = b.num_rows();
        let end = offset + n as u64;
        let hits = file_hits.range(offset..end);
        if hits.clone().next().is_none() {
            kept.push(b);
            offset = end;
            continue;
        }
        let mut mask = vec![false; n];
        for (&pos, _) in hits.clone() {
            mask[(pos - offset) as usize] = true;
        }
        let hit = BooleanArray::from(mask);
        match assign {
            None => {
                let keep = datafusion::arrow::compute::not(&hit)?;
                kept.push(filter_record_batch(&b, &keep)?);
            }
            Some(assign) => {
                let mut indices: Vec<_> = (0..n).map(|i| (0usize, i)).collect();
                for (&pos, &(bi, ri)) in hits {
                    indices[(pos - offset) as usize] = (bi + 1, ri);
                }
                let mut cols = b.columns().to_vec();
                for (k, pos) in assign.iter().enumerate() {
                    let mut sources: Vec<&dyn Array> = vec![b.column(*pos).as_ref()];
                    for v in values {
                        sources.push(v[k].as_ref());
                    }
                    cols[*pos] = interleave(&sources, &indices)?;
                }
                check_required_fields(&b.schema(), &cols)?;
                let nb = RecordBatch::try_new(b.schema(), cols)?;
                updated.push(filter_record_batch(&nb, &hit)?);
                kept.push(nb);
            }
        }
        offset += n as u64;
    }
    Ok(Rewritten { kept, updated })
}

/// Count Unicode scalar values after casting to Iceberg string. Do not echo protected data.
pub(crate) fn check_string_length(name: &str, column: &ArrayRef, limit: u32) -> Result<()> {
    let values = column
        .as_any()
        .downcast_ref::<StringArray>()
        .ok_or_else(|| {
            EngineError::new(
                ErrorCode::CatalogVersionChanged,
                "Expected a string column.",
            )
        })?;
    let n = limit as usize;
    if values
        .iter()
        .flatten()
        .any(|s| s.len() > n && s.chars().count() > n)
    {
        return Err(EngineError::new(
            ErrorCode::PolicyViolation,
            format!("String exceeds the declared length of {limit} characters for column {name}"),
        ));
    }
    Ok(())
}

/// NOT NULLの列にNULLを書こうとしていないか。
pub fn check_not_null(batches: &[RecordBatch]) -> Result<()> {
    for b in batches {
        check_required_fields(&b.schema(), b.columns())?;
    }
    Ok(())
}

// Check before Arrow rejects the batch, so the SQL caller gets a constraint error.
pub(crate) fn check_required_fields(schema: &ArrowSchema, columns: &[ArrayRef]) -> Result<()> {
    for (f, column) in schema.fields().iter().zip(columns) {
        if !f.is_nullable() && column.null_count() > 0 {
            return Err(EngineError::new(
                ErrorCode::PolicyViolation,
                format!("NULL result in a non-nullable column {}", f.name()),
            ));
        }
    }
    Ok(())
}

/// 書き込み後の検査（ADR-0001 §8）: 行アクセスポリシーを満たさない行があれば `POLICY_VIOLATION`。
/// ポリシーの本体は、実行者の文脈で、新しい生の値に対して評価する（マスクは掛けない）。
pub async fn check_row_access(
    security: &SecurityContext,
    policies: &ResolvedPolicies,
    zones: &[(u32, String)],
    schema: &SchemaRef,
    rows: Vec<RecordBatch>,
) -> Result<()> {
    let Some(row_access) = &policies.row_access else {
        return Ok(());
    };
    let total: usize = rows.iter().map(|b| b.num_rows()).sum();
    if total == 0 {
        return Ok(());
    }
    let mem = MemTable::try_new(Arc::clone(schema), vec![rows])?;
    let guarded = guard(
        security.clone(),
        ResolvedTable {
            name: "__shirokuma_check".into(),
            provider: crate::formats::timestamp_view(Arc::new(mem), zones)?,
            policies: ResolvedPolicies {
                row_access: Some(row_access.clone()),
                masks: Vec::new(),
                mapping: policies.mapping.clone(),
                column_types: policies.column_types.clone(),
            },
            origin: crate::policy::Origin::Internal,
        },
    )
    .await?;
    let ctx = base_session(security);
    register_provider(&ctx, "__shirokuma_check", guarded)?;
    let batches = ctx
        .sql("SELECT count(*) FROM __shirokuma_check")
        .await?
        .collect()
        .await?;
    let visible = batches
        .first()
        .and_then(|b| b.column(0).as_any().downcast_ref::<Int64Array>())
        .map(|a| a.value(0))
        .unwrap_or(0);
    if visible as usize != total {
        return Err(EngineError::new(
            ErrorCode::PolicyViolation,
            "The new row violates the row access policy of the table.",
        ));
    }
    Ok(())
}

pub(crate) const WRITE_GROUP_TARGET_BYTES: usize = 64 * 1024 * 1024;

/// Accumulates batches up to an estimated Arrow payload budget. A single batch
/// larger than the budget is emitted on its own.
#[derive(Default)]
pub(crate) struct BatchGroup {
    batches: Vec<RecordBatch>,
    bytes: usize,
}

impl BatchGroup {
    pub(crate) fn new() -> Self {
        Self {
            batches: Vec::new(),
            bytes: 0,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.batches.is_empty()
    }

    pub(crate) fn would_exceed(&self, batch: &RecordBatch, budget: usize) -> bool {
        !self.batches.is_empty()
            && self.bytes.saturating_add(batch.get_array_memory_size()) > budget
    }

    pub(crate) fn push(&mut self, batch: RecordBatch) {
        self.bytes = self.bytes.saturating_add(batch.get_array_memory_size());
        self.batches.push(batch);
    }

    pub(crate) fn oversized_single(&self, budget: usize) -> bool {
        self.batches.len() == 1 && self.bytes > budget
    }

    pub(crate) fn take(&mut self) -> Vec<RecordBatch> {
        self.bytes = 0;
        std::mem::take(&mut self.batches)
    }
}

fn field_id_of(field: &Field) -> Option<i32> {
    field
        .metadata()
        .get(FIELD_ID_KEY)
        .and_then(|v| v.parse::<i32>().ok())
}

/// 行をParquetのデータファイルに書く。ファイルの名前は操作IDで始める（借用のプレフィックス）。
/// 既定のソート順があれば、新しいファイルの行をその順に物理的に並べ、ファイルのソート順IDを記録する。
pub async fn write_data_files(
    table: &Table,
    batches: Vec<RecordBatch>,
    evidence: &Evidence,
) -> Result<Vec<DataFile>> {
    write_data_files_ordered(table, batches, evidence, None, None).await
}

/// 明示したソート順（`CLUSTER BY` の新しい順序など）または表の既定のソート順で並べ替えて書く。
/// `write_schema` は、古い行の欠けた内部行IDを保つときだけ物理ファイルのスキーマに使う。
pub(crate) async fn write_data_files_ordered(
    table: &Table,
    batches: Vec<RecordBatch>,
    evidence: &Evidence,
    order_override: Option<&SortOrder>,
    write_schema: Option<&Schema>,
) -> Result<Vec<DataFile>> {
    write_data_files_ordered_with_budget(
        table,
        batches,
        evidence,
        order_override,
        write_schema,
        WRITE_GROUP_TARGET_BYTES,
    )
    .await
}

pub(crate) async fn write_data_files_ordered_with_budget(
    table: &Table,
    batches: Vec<RecordBatch>,
    evidence: &Evidence,
    order_override: Option<&SortOrder>,
    write_schema: Option<&Schema>,
    budget: usize,
) -> Result<Vec<DataFile>> {
    let batches: Vec<RecordBatch> = batches.into_iter().filter(|b| b.num_rows() > 0).collect();
    if batches.is_empty() {
        return Ok(Vec::new());
    }
    let schema = Arc::new(
        write_schema
            .cloned()
            .unwrap_or_else(|| table.metadata().current_schema().as_ref().clone()),
    );
    // VECTORの値をIcebergのlist<float>に変換し、有限性・要素のNULLを書き込み前に検査する。
    let batches = crate::vector_storage::normalize_write_batches(&schema, batches)?;
    let order = match order_override {
        Some(order) if !order.fields.is_empty() => Some(order.clone()),
        Some(_) => None,
        None => {
            let default = table.metadata().default_sort_order();
            (!default.fields.is_empty()).then(|| default.as_ref().clone())
        }
    };
    let Some(order) = order else {
        return write_parquet_files(table, batches, evidence, schema).await;
    };
    let mut files = Vec::new();
    let mut group = BatchGroup::new();
    for batch in batches {
        if group.would_exceed(&batch, budget) {
            flush_sorted_group(table, evidence, &order, &schema, &mut group, &mut files).await?;
        }
        group.push(batch);
        if group.oversized_single(budget) {
            flush_sorted_group(table, evidence, &order, &schema, &mut group, &mut files).await?;
        }
    }
    if !group.is_empty() {
        flush_sorted_group(table, evidence, &order, &schema, &mut group, &mut files).await?;
    }
    Ok(files)
}

// UUIDs assigned to managed rows do not repeat. A dictionary would retain
// every value and still have to encode an index per row. Resolve the exact
// physical field by ID in the write schema, including after schema evolution.
fn parquet_properties(schema: &Schema, identity: Option<i32>) -> WriterProperties {
    let Some(field) =
        identity.and_then(|id| schema.as_struct().fields().iter().find(|f| f.id == id))
    else {
        return WriterProperties::default();
    };
    WriterProperties::builder()
        .set_max_row_group_row_count(Some(131_072))
        .set_column_dictionary_enabled(ColumnPath::new(vec![field.name.clone()]), false)
        .build()
}

#[cfg(test)]
mod encoding;

async fn write_parquet_files(
    table: &Table,
    batches: Vec<RecordBatch>,
    evidence: &Evidence,
    schema: Arc<Schema>,
) -> Result<Vec<DataFile>> {
    encode_parquet(table, batches, evidence, schema, table.file_io().clone()).await
}

// A dictionary for near-unique i64 columns holds both values and indices.
fn sampled_properties(props: WriterProperties, batches: &[RecordBatch]) -> WriterProperties {
    let Some(b) = batches.iter().find(|b| b.num_rows() >= 1024) else {
        return props;
    };
    let mut builder = props.into_builder();
    for (field, col) in b.schema().fields().iter().zip(b.columns()) {
        let Some(ids) = col.as_any().downcast_ref::<Int64Array>() else {
            continue;
        };
        if ids
            .iter()
            .take(1024)
            .flatten()
            .collect::<std::collections::HashSet<_>>()
            .len()
            >= 1000
        {
            let path = ColumnPath::new(vec![field.name().clone()]);
            builder = builder.set_column_dictionary_enabled(path.clone(), false);
            // Narrow deltas on clustered integer keys avoid transferring
            // eight bytes per row. Leave sparse/random keys on PLAIN.
            if ids.values()[..1024]
                .windows(2)
                .all(|v| v[0].abs_diff(v[1]) < (1 << 20))
                && ids.slice(0, 1024).null_count() == 0
            {
                builder = builder.set_column_encoding(
                    path,
                    datafusion::parquet::basic::Encoding::DELTA_BINARY_PACKED,
                );
            }
        }
    }
    builder.build()
}

async fn encode_parquet(
    table: &Table,
    batches: Vec<RecordBatch>,
    evidence: &Evidence,
    schema: Arc<Schema>,
    io: FileIO,
) -> Result<Vec<DataFile>> {
    let props = parquet_properties(&schema, crate::row_identity::field_id(table.metadata())?);
    let parquet = ParquetWriterBuilder::new(sampled_properties(props, &batches), schema);
    let location = DefaultLocationGenerator::new(table.metadata())?;
    let file_name = DefaultFileNameGenerator::new(
        format!("{}-{}", operation_tag(evidence), uuid::Uuid::now_v7()),
        None,
        DataFileFormat::Parquet,
    );
    let rolling =
        RollingFileWriterBuilder::new_with_default_file_size(parquet, io, location, file_name);
    let mut writer = DataFileWriterBuilder::new(rolling).build(None).await?;
    for batch in batches {
        if batch.num_rows() > 0 {
            writer.write(batch).await?;
        }
    }
    Ok(writer.close().await?)
}

async fn flush_sorted_group(
    table: &Table,
    evidence: &Evidence,
    order: &SortOrder,
    schema: &Arc<Schema>,
    group: &mut BatchGroup,
    files: &mut Vec<DataFile>,
) -> Result<()> {
    let batches = group.take();
    if batches.is_empty() {
        return Ok(());
    }
    let sorted = sort_batches(batches, order)?;
    let sort_order_id = i32::try_from(order.order_id).ok();
    for file in write_parquet_files(table, sorted, evidence, Arc::clone(schema)).await? {
        files.push(file_with_metadata(table, file, sort_order_id)?);
    }
    Ok(())
}

fn sort_batches(batches: Vec<RecordBatch>, order: &SortOrder) -> Result<Vec<RecordBatch>> {
    for field in &order.fields {
        if !matches!(field.transform, Transform::Identity) {
            return Err(EngineError::unsupported(
                "only identity sort orders can be used to write data files",
            ));
        }
    }
    let schema = batches[0].schema();
    if batches.iter().any(|b| b.schema() != schema) {
        return Err(EngineError::internal(
            "data file batches have different schemas",
        ));
    }
    let all = if batches.len() == 1 {
        batches
            .into_iter()
            .next()
            .unwrap_or_else(|| RecordBatch::new_empty(schema.clone()))
    } else {
        concat_batches(&schema, &batches)?
    };
    if all.num_rows() == 0 {
        return Ok(vec![all]);
    }
    let columns: Vec<SortColumn> = order
        .fields
        .iter()
        .map(|field| {
            let values = schema
                .fields()
                .iter()
                .enumerate()
                .find_map(|(pos, f)| {
                    if field_id_of(f) == Some(field.source_id) {
                        return Some(Arc::clone(all.column(pos)));
                    }
                    if let DataType::Struct(children) = f.data_type()
                        && crate::formats::stored_tz(f.data_type())
                        && field_id_of(&children[0]) == Some(field.source_id)
                    {
                        let pair = all
                            .column(pos)
                            .as_any()
                            .downcast_ref::<datafusion::arrow::array::StructArray>()?;
                        return Some(pair.flatten().1[0].clone());
                    }
                    None
                })
                .ok_or_else(|| {
                    EngineError::unsupported("a sort key column is not in the table schema")
                })?;
            Ok(SortColumn {
                values,
                options: Some(SortOptions {
                    descending: matches!(field.direction, SortDirection::Descending),
                    nulls_first: matches!(field.null_order, NullOrder::First),
                }),
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let indices = lexsort_to_indices(&columns, None)?;
    let sorted: Vec<ArrayRef> = all
        .columns()
        .iter()
        .map(|column| take(column.as_ref(), &indices, None))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(vec![RecordBatch::try_new(schema, sorted)?])
}

fn file_with_metadata(
    table: &Table,
    file: DataFile,
    sort_order_id: Option<i32>,
) -> Result<DataFile> {
    let mut builder = DataFileBuilder::default();
    builder
        .content(file.content_type())
        .file_path(file.file_path().to_string())
        .file_format(file.file_format())
        .partition(file.partition().clone())
        .record_count(file.record_count())
        .file_size_in_bytes(file.file_size_in_bytes())
        .column_sizes(file.column_sizes().clone())
        .value_counts(file.value_counts().clone())
        .null_value_counts(file.null_value_counts().clone())
        .nan_value_counts(file.nan_value_counts().clone())
        .lower_bounds(file.lower_bounds().clone())
        .upper_bounds(file.upper_bounds().clone())
        .key_metadata(file.key_metadata().map(|v| v.to_vec()))
        .split_offsets(file.split_offsets().map(|v| v.to_vec()))
        .equality_ids(file.equality_ids())
        .first_row_id(file.first_row_id())
        .partition_spec_id(table.metadata().default_partition_spec().spec_id())
        .referenced_data_file(file.referenced_data_file())
        .content_offset(file.content_offset())
        .content_size_in_bytes(file.content_size_in_bytes());
    if let Some(id) = sort_order_id {
        builder.sort_order_id(id);
    }
    builder
        .build()
        .map_err(|e| EngineError::internal(format!("Invalid data file metadata: {e}")))
}
