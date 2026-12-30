//! Icebergの読み取り量削減（計画3C-05）。
//!
//! 複数ファイルの非保護表で、選択条件に対応しないファイル・行グループを読まないこと、
//! 結果が条件の書き方によって変わらないこと、実読込量が減ることを確かめる。
//! ポリシーで保護した表では最適化を無効にし、マスク列の生の統計を使わないことも確かめる。

use std::collections::{BTreeMap, HashMap};
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use bytes::Bytes;
use datafusion::arrow::array::{Array, Int64Array, RecordBatch, StringArray};
use datafusion::arrow::datatypes::SchemaRef as ArrowSchemaRef;
use datafusion::catalog::TableProvider;
use datafusion::parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use datafusion::parquet::basic::Compression;
use datafusion::parquet::file::properties::{EnabledStatistics, WriterProperties};
use datafusion::prelude::SessionContext;
use futures::stream::BoxStream;
use iceberg::arrow::schema_to_arrow_schema;
use iceberg::io::{
    FileIO, FileIOBuilder, FileMetadata, FileRead, FileWrite, InputFile, OutputFile, Storage,
    StorageConfig, StorageFactory,
};
use iceberg::spec::{
    DataFile, DataFileFormat, FormatVersion, NestedField, PrimitiveType, Schema, SortOrder,
    TableMetadata, TableMetadataBuilder, Type, UnboundPartitionSpec,
};
use iceberg::table::Table;
use iceberg::writer::base_writer::data_file_writer::DataFileWriterBuilder;
use iceberg::writer::file_writer::ParquetWriterBuilder;
use iceberg::writer::file_writer::location_generator::{
    DefaultFileNameGenerator, DefaultLocationGenerator,
};
use iceberg::writer::file_writer::rolling_writer::RollingFileWriterBuilder;
use iceberg::writer::{IcebergWriter, IcebergWriterBuilder};
use iceberg::{NamespaceIdent, Runtime, TableIdent, TableUpdate};
use serde::{Deserialize, Serialize};
use shirokuma_core::id::OperationId;
use shirokuma_engine::SecurityContext;
use shirokuma_engine::access::AccessProvider;
use shirokuma_engine::dml;
use shirokuma_engine::physical::Evidence;
use shirokuma_engine::pinned::PinnedTable;
use shirokuma_engine::policy::{
    MaskSpec, Origin, PolicyArg, ResolvedPolicies, ResolvedTable, RowAccessSpec, Scope,
    build_session, guard,
};
use shirokuma_engine::snapshot::{SnapshotChange, build_commit};

// ---- 実読込量を数えるストレージ（試験用。ネットワーク・本番は使わない） ----

#[derive(Clone, Debug, Default)]
struct ReadCounters {
    total: Arc<AtomicU64>,
    by_path: Arc<Mutex<BTreeMap<String, u64>>>,
}

impl ReadCounters {
    fn add(&self, path: &str, bytes: u64) {
        self.total.fetch_add(bytes, Ordering::Relaxed);
        *self
            .by_path
            .lock()
            .unwrap()
            .entry(path.to_string())
            .or_insert(0) += bytes;
    }

    fn reset(&self) {
        self.total.store(0, Ordering::Relaxed);
        self.by_path.lock().unwrap().clear();
    }

    fn total(&self) -> u64 {
        self.total.load(Ordering::Relaxed)
    }

    fn path(&self, path: &str) -> u64 {
        self.by_path.lock().unwrap().get(path).copied().unwrap_or(0)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CountingStorageFactory {
    #[serde(skip, default)]
    counters: ReadCounters,
}

#[typetag::serde(name = "shirokuma-test-counting-storage-factory")]
impl StorageFactory for CountingStorageFactory {
    fn build(&self, _config: &StorageConfig) -> iceberg::Result<Arc<dyn Storage>> {
        Ok(Arc::new(CountingStorage {
            inner: iceberg::io::MemoryStorage::new(),
            counters: self.counters.clone(),
        }))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CountingStorage {
    inner: iceberg::io::MemoryStorage,
    #[serde(skip, default)]
    counters: ReadCounters,
}

struct CountingFileRead {
    inner: Box<dyn FileRead>,
    path: String,
    counters: ReadCounters,
}

#[async_trait]
impl FileRead for CountingFileRead {
    async fn read(&self, range: Range<u64>) -> iceberg::Result<Bytes> {
        let bytes = self.inner.read(range.clone()).await?;
        self.counters
            .add(&self.path, range.end.saturating_sub(range.start));
        Ok(bytes)
    }
}

#[async_trait]
#[typetag::serde(name = "shirokuma-test-counting-storage")]
impl Storage for CountingStorage {
    async fn exists(&self, path: &str) -> iceberg::Result<bool> {
        self.inner.exists(path).await
    }

    async fn metadata(&self, path: &str) -> iceberg::Result<FileMetadata> {
        self.inner.metadata(path).await
    }

    async fn read(&self, path: &str) -> iceberg::Result<Bytes> {
        let bytes = self.inner.read(path).await?;
        self.counters.add(path, bytes.len() as u64);
        Ok(bytes)
    }

    async fn reader(&self, path: &str) -> iceberg::Result<Box<dyn FileRead>> {
        Ok(Box::new(CountingFileRead {
            inner: self.inner.reader(path).await?,
            path: path.to_string(),
            counters: self.counters.clone(),
        }))
    }

    async fn write(&self, path: &str, bs: Bytes) -> iceberg::Result<()> {
        self.inner.write(path, bs).await
    }

    async fn writer(&self, path: &str) -> iceberg::Result<Box<dyn FileWrite>> {
        self.inner.writer(path).await
    }

    async fn delete(&self, path: &str) -> iceberg::Result<()> {
        self.inner.delete(path).await
    }

    async fn delete_prefix(&self, path: &str) -> iceberg::Result<()> {
        self.inner.delete_prefix(path).await
    }

    async fn delete_stream(&self, paths: BoxStream<'static, String>) -> iceberg::Result<()> {
        self.inner.delete_stream(paths).await
    }

    fn new_input(&self, path: &str) -> iceberg::Result<InputFile> {
        Ok(InputFile::new(Arc::new(self.clone()), path.to_string()))
    }

    fn new_output(&self, path: &str) -> iceberg::Result<OutputFile> {
        Ok(OutputFile::new(Arc::new(self.clone()), path.to_string()))
    }
}

// ---- 合成テーブル ----

fn metadata(location: &str) -> TableMetadata {
    metadata_with_key(location, PrimitiveType::Long)
}

fn metadata_with_key(location: &str, key: PrimitiveType) -> TableMetadata {
    let schema = Schema::builder()
        .with_schema_id(0)
        .with_fields(vec![
            Arc::new(NestedField::required(
                1,
                "ID",
                Type::Primitive(PrimitiveType::Long),
            )),
            Arc::new(NestedField::optional(2, "K", Type::Primitive(key))),
            Arc::new(NestedField::optional(
                3,
                "PAYLOAD",
                Type::Primitive(PrimitiveType::String),
            )),
        ])
        .build()
        .unwrap();
    TableMetadataBuilder::new(
        schema,
        UnboundPartitionSpec::builder().build(),
        SortOrder::unsorted_order(),
        location.to_string(),
        FormatVersion::V2,
        HashMap::new(),
    )
    .unwrap()
    .build()
    .unwrap()
    .metadata
}

fn table_on(metadata: TableMetadata, file_io: FileIO) -> Table {
    Table::builder()
        .metadata(metadata)
        .identifier(TableIdent::new(
            NamespaceIdent::new("ns".to_string()),
            "t".to_string(),
        ))
        .file_io(file_io)
        .runtime(Runtime::current())
        .build()
        .unwrap()
}

fn arrow_schema(table: &Table) -> ArrowSchemaRef {
    Arc::new(schema_to_arrow_schema(table.metadata().current_schema()).unwrap())
}

fn input_batch(
    schema: &ArrowSchemaRef,
    ids: &[i64],
    keys: &[i64],
    payloads: impl IntoIterator<Item = String>,
) -> RecordBatch {
    let payloads: Vec<String> = payloads.into_iter().collect();
    let payload = StringArray::from_iter_values(payloads.iter().map(String::as_str));
    RecordBatch::try_new(
        Arc::clone(schema),
        vec![
            Arc::new(Int64Array::from(ids.to_vec())),
            Arc::new(Int64Array::from(
                keys.iter().map(|&k| Some(k)).collect::<Vec<_>>(),
            )),
            Arc::new(payload),
        ],
    )
    .unwrap()
}

fn evidence(operation: u128) -> Evidence {
    Evidence {
        operation: OperationId(operation),
        child: 0,
    }
}

async fn commit_added(base: &Table, files: Vec<DataFile>, operation: u128) -> Table {
    let commit = build_commit(
        base,
        SnapshotChange {
            added_data: files,
            ..Default::default()
        },
        &evidence(operation),
        "insert",
    )
    .await
    .unwrap();
    apply_commit(base, commit)
}

fn apply_commit(base: &Table, commit: shirokuma_engine::snapshot::BuiltCommit) -> Table {
    let updates: Vec<TableUpdate> = serde_json::from_value(commit.body.updates).unwrap();
    let mut builder = TableMetadataBuilder::new_from_metadata(base.metadata().clone(), None);
    for update in updates {
        builder = update.apply(builder).unwrap();
    }
    let metadata = builder.build().unwrap().metadata;
    table_on(metadata, base.file_io().clone())
}

async fn unprotected_session(pinned: PinnedTable) -> SessionContext {
    let provider: Arc<dyn TableProvider> =
        AccessProvider::wrap(Arc::new(pinned), "TABLE", "DB.S.T".to_string(), true, false);
    build_session(
        SecurityContext::default(),
        Scope {
            tables: vec![ResolvedTable {
                name: "DB.S.T".to_string(),
                provider,
                policies: ResolvedPolicies::none(),
                origin: Origin::Managed,
            }],
            views: vec![],
        },
    )
    .await
    .unwrap()
}

async fn protected_session(pinned: PinnedTable, policies: ResolvedPolicies) -> SessionContext {
    let security = SecurityContext::default();
    let guarded = guard(
        security.clone(),
        ResolvedTable {
            name: "DB.S.T".to_string(),
            provider: Arc::new(pinned),
            policies,
            origin: Origin::Managed,
        },
    )
    .await
    .unwrap();
    let provider: Arc<dyn TableProvider> =
        AccessProvider::wrap(guarded, "TABLE", "DB.S.T".to_string(), true, false);
    build_session(
        security,
        Scope {
            tables: vec![ResolvedTable {
                name: "DB.S.T".to_string(),
                provider,
                policies: ResolvedPolicies::none(),
                origin: Origin::Managed,
            }],
            views: vec![],
        },
    )
    .await
    .unwrap()
}

async fn batches(ctx: &SessionContext, sql: &str) -> Vec<RecordBatch> {
    ctx.sql(sql).await.unwrap().collect().await.unwrap()
}

fn ids(batches: &[RecordBatch]) -> Vec<i64> {
    let mut out = Vec::new();
    for batch in batches {
        let column = batch
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .unwrap();
        out.extend(column.values().iter().copied());
    }
    out.sort();
    out
}

fn counting_file_io(counters: ReadCounters) -> FileIO {
    FileIOBuilder::new(Arc::new(CountingStorageFactory { counters })).build()
}

async fn three_file_table(counters: ReadCounters, location: &str) -> (Table, Vec<String>) {
    let file_io = counting_file_io(counters);
    let base = table_on(metadata(location), file_io);
    let schema = arrow_schema(&base);
    let mut files = Vec::new();
    for (op, (id_base, key_base)) in [(1u128, (0i64, 0i64)), (2, (10, 100)), (3, (20, 200))] {
        let ids: Vec<i64> = (0..10).map(|i| id_base + i).collect();
        let keys: Vec<i64> = (0..10).map(|i| key_base + i).collect();
        let batch = input_batch(&schema, &ids, &keys, (0..10).map(|_| "payload".to_string()));
        files.extend(
            dml::write_data_files(&base, vec![batch], &evidence(op))
                .await
                .unwrap(),
        );
    }
    let paths: Vec<String> = files
        .iter()
        .map(|file| file.file_path().to_string())
        .collect();
    let table = commit_added(&base, files, 10).await;
    (table, paths)
}

fn with_current_schema(table: Table, fields: Vec<Arc<NestedField>>) -> Table {
    let schema = Schema::builder()
        .with_schema_id(1)
        .with_fields(fields)
        .build()
        .unwrap();
    let mut builder = TableMetadataBuilder::new_from_metadata(table.metadata().clone(), None);
    builder = TableUpdate::AddSchema { schema }.apply(builder).unwrap();
    builder = TableUpdate::SetCurrentSchema { schema_id: -1 }
        .apply(builder)
        .unwrap();
    let metadata = builder.build().unwrap().metadata;
    table_on(metadata, table.file_io().clone())
}

fn path_bytes(counters: &ReadCounters, paths: &[String]) -> Vec<u64> {
    paths.iter().map(|path| counters.path(path)).collect()
}

// ---- 試験 ----

#[tokio::test]
async fn non_protected_table_skips_files_for_selection_and_reads_fewer_bytes() {
    let counters = ReadCounters::default();
    let file_io = counting_file_io(counters.clone());
    let base = table_on(metadata("memory://scan-files"), file_io.clone());
    let schema = arrow_schema(&base);

    let mut files = Vec::new();
    for (op, (id_base, key_base)) in [(1u128, (0i64, 0i64)), (2, (10, 100)), (3, (20, 200))] {
        let ids: Vec<i64> = (0..10).map(|i| id_base + i).collect();
        let keys: Vec<i64> = (0..10).map(|i| key_base + i).collect();
        let batch = input_batch(&schema, &ids, &keys, (0..10).map(|_| "payload".to_string()));
        let written = dml::write_data_files(&base, vec![batch], &evidence(op))
            .await
            .unwrap();
        assert_eq!(written.len(), 1);
        for file in &written {
            assert!(
                file.lower_bounds().contains_key(&2) && file.upper_bounds().contains_key(&2),
                "data file must carry column metrics"
            );
        }
        files.extend(written);
    }
    let paths: Vec<String> = files
        .iter()
        .map(|file| file.file_path().to_string())
        .collect();
    let table = commit_added(&base, files, 10).await;
    let pinned = PinnedTable::pin(table, None, None).unwrap();
    let ctx = unprotected_session(pinned).await;

    counters.reset();
    let all = ids(&batches(&ctx, "SELECT ID, K FROM DB.S.T ORDER BY ID").await);
    let unfiltered_bytes = counters.total();
    let unfiltered_per_path: Vec<u64> = paths.iter().map(|path| counters.path(path)).collect();
    assert_eq!(all, (0..30).collect::<Vec<_>>());
    assert!(
        unfiltered_per_path.iter().all(|&bytes| bytes > 0),
        "unfiltered scan must read every data file: {unfiltered_per_path:?}"
    );

    let sql = "SELECT ID FROM DB.S.T WHERE K >= 100 AND K <= 109 ORDER BY ID";
    counters.reset();
    let selected = ids(&batches(&ctx, sql).await);
    let selected_bytes = counters.total();
    let selected_per_path: Vec<u64> = paths.iter().map(|path| counters.path(path)).collect();
    assert_eq!(selected, (10..20).collect::<Vec<_>>());
    assert_eq!(selected_per_path[0], 0, "file 1 (K=0..9) must be skipped");
    assert!(selected_per_path[1] > 0, "file 2 (K=100..109) must be read");
    assert_eq!(
        selected_per_path[2], 0,
        "file 3 (K=200..209) must be skipped"
    );
    assert!(
        selected_bytes < unfiltered_bytes,
        "selected scan bytes {selected_bytes} must be less than unfiltered {unfiltered_bytes}"
    );

    // 同じ選択条件を、Icebergの述語に変換できない式（関数）で書いた場合と結果が一致する。
    let alternate_sql = "SELECT ID FROM DB.S.T WHERE ABS(K - 100) <= 9 ORDER BY ID";
    counters.reset();
    let alternate = ids(&batches(&ctx, alternate_sql).await);
    let alternate_bytes = counters.total();
    let alternate_per_path: Vec<u64> = paths.iter().map(|path| counters.path(path)).collect();
    assert_eq!(
        alternate, selected,
        "optimized and unoptimized results must match"
    );
    assert!(
        alternate_per_path.iter().all(|&bytes| bytes > 0),
        "the non-pushable expression should scan every file: {alternate_per_path:?}"
    );
    assert!(
        selected_bytes < alternate_bytes,
        "selected scan bytes {selected_bytes} must be less than unoptimized {alternate_bytes}"
    );

    eprintln!(
        "MEASURE files unfiltered_total={unfiltered_bytes} unfiltered_data={unfiltered_per_path:?} \
         filtered_total={selected_bytes} filtered_data={selected_per_path:?} \
         alternate_total={alternate_bytes} alternate_data={alternate_per_path:?}"
    );
}

#[tokio::test]
async fn cast_filter_falls_back_and_keeps_sql_results_across_all_files() {
    let counters = ReadCounters::default();
    let (table, paths) = three_file_table(counters.clone(), "memory://scan-cast").await;
    let pinned = PinnedTable::pin(table, None, None).unwrap();
    let ctx = unprotected_session(pinned).await;

    counters.reset();
    let rows = ids(&batches(
        &ctx,
        "SELECT ID FROM DB.S.T WHERE CAST(K AS VARCHAR) < '2' ORDER BY ID",
    )
    .await);
    let per_path = path_bytes(&counters, &paths);
    let mut expected = vec![0, 1];
    expected.extend(10..20);
    assert_eq!(rows, expected, "SQL semantics of CAST comparison must hold");
    assert!(
        per_path.iter().all(|&bytes| bytes > 0),
        "CAST predicate must fall back without pruning: {per_path:?}"
    );
}

#[tokio::test]
async fn rename_maps_with_snapshot_field_id_and_keeps_pruning() {
    let counters = ReadCounters::default();
    let (table, paths) = three_file_table(counters.clone(), "memory://scan-rename").await;
    let table = with_current_schema(
        table,
        vec![
            Arc::new(NestedField::required(
                1,
                "ID",
                Type::Primitive(PrimitiveType::Long),
            )),
            Arc::new(NestedField::optional(
                2,
                "K_RENAMED",
                Type::Primitive(PrimitiveType::Long),
            )),
            Arc::new(NestedField::optional(
                3,
                "PAYLOAD",
                Type::Primitive(PrimitiveType::String),
            )),
        ],
    );
    let pinned = PinnedTable::pin(table, None, None).unwrap();
    let hidden = dml::Hidden::choose(&Default::default());
    let (_, raw) = dml::RawFiles::for_rewrite(&pinned, &ResolvedPolicies::none(), &hidden)
        .await
        .unwrap();
    let ctx = unprotected_session(pinned).await;

    counters.reset();
    let rows = ids(&batches(
        &ctx,
        "SELECT ID FROM DB.S.T WHERE K_RENAMED >= 100 AND K_RENAMED <= 109 ORDER BY ID",
    )
    .await);
    let per_path = path_bytes(&counters, &paths);
    assert_eq!(rows, (10..20).collect::<Vec<_>>());
    assert_eq!(
        per_path[0], 0,
        "renamed column filter must still skip the first file: {per_path:?}"
    );
    assert!(per_path[1] > 0, "match file must be read: {per_path:?}");
    assert_eq!(
        per_path[2], 0,
        "renamed column filter must still skip the last file: {per_path:?}"
    );
    counters.reset();
    let rows = ids(&batches(&ctx, "SELECT ID FROM DB.S.T WHERE K_RENAMED IN (1,201)").await);
    assert_eq!(rows, [1, 21]);
    assert_eq!(counters.path(&paths[1]), 0);

    ctx.register_table("rewrite_target", Arc::new(raw)).unwrap();
    counters.reset();
    let rows = ids(&batches(&ctx, "SELECT ID FROM rewrite_target WHERE K_RENAMED = 107").await);
    assert_eq!(rows, [17]);
    let read = path_bytes(&counters, &paths);
    assert!(read[0] == 0 && read[1] > 0 && read[2] == 0, "{read:?}");
}

#[tokio::test]
async fn added_column_is_not_pushed_and_existing_field_still_prunes() {
    let counters = ReadCounters::default();
    let (table, paths) = three_file_table(counters.clone(), "memory://scan-add").await;
    let table = with_current_schema(
        table,
        vec![
            Arc::new(NestedField::required(
                1,
                "ID",
                Type::Primitive(PrimitiveType::Long),
            )),
            Arc::new(NestedField::optional(
                2,
                "K",
                Type::Primitive(PrimitiveType::Long),
            )),
            Arc::new(NestedField::optional(
                3,
                "PAYLOAD",
                Type::Primitive(PrimitiveType::String),
            )),
            Arc::new(NestedField::optional(
                4,
                "EXTRA",
                Type::Primitive(PrimitiveType::Long),
            )),
        ],
    );
    let pinned = PinnedTable::pin(table, None, None).unwrap();
    let ctx = unprotected_session(pinned).await;

    counters.reset();
    let extra_rows = ids(&batches(&ctx, "SELECT ID FROM DB.S.T WHERE EXTRA = 1 ORDER BY ID").await);
    let extra_paths = path_bytes(&counters, &paths);
    assert!(extra_rows.is_empty(), "added column is NULL in old files");
    assert!(
        extra_paths.iter().all(|&bytes| bytes > 0),
        "added column filter must fall back to scanning every file: {extra_paths:?}"
    );

    counters.reset();
    let rows = ids(&batches(
        &ctx,
        "SELECT ID FROM DB.S.T WHERE K >= 100 AND K <= 109 ORDER BY ID",
    )
    .await);
    let per_path = path_bytes(&counters, &paths);
    assert_eq!(rows, (10..20).collect::<Vec<_>>());
    assert_eq!(
        per_path[0], 0,
        "original field must still prune: {per_path:?}"
    );
    assert!(per_path[1] > 0, "match file must be read: {per_path:?}");
    assert_eq!(
        per_path[2], 0,
        "original field must still prune: {per_path:?}"
    );
}

#[tokio::test]
async fn reused_column_name_does_not_match_old_snapshot_field_id() {
    let counters = ReadCounters::default();
    let (table, paths) = three_file_table(counters.clone(), "memory://scan-reuse").await;
    let table = with_current_schema(
        table,
        vec![
            Arc::new(NestedField::required(
                1,
                "ID",
                Type::Primitive(PrimitiveType::Long),
            )),
            Arc::new(NestedField::optional(
                3,
                "PAYLOAD",
                Type::Primitive(PrimitiveType::String),
            )),
            Arc::new(NestedField::optional(
                4,
                "K",
                Type::Primitive(PrimitiveType::Long),
            )),
        ],
    );
    let pinned = PinnedTable::pin(table, None, None).unwrap();
    let ctx = unprotected_session(pinned).await;

    let all_batches = batches(&ctx, "SELECT ID, K FROM DB.S.T ORDER BY ID").await;
    assert_eq!(ids(&all_batches), (0..30).collect::<Vec<_>>());
    for batch in &all_batches {
        assert_eq!(
            batch.column(1).null_count(),
            batch.num_rows(),
            "the reused name with a new field id is a new NULL column in the old snapshot"
        );
    }

    counters.reset();
    let rows = ids(&batches(&ctx, "SELECT ID FROM DB.S.T WHERE K <= 109 ORDER BY ID").await);
    let per_path = path_bytes(&counters, &paths);
    assert!(
        rows.is_empty(),
        "new K must not resolve to the old K field by name"
    );
    assert!(
        per_path.iter().all(|&bytes| bytes > 0),
        "new K filter must not prune using the old field's statistics: {per_path:?}"
    );
}

#[tokio::test]
async fn range_or_prunes_but_unsupported_arms_and_null_fall_back() {
    let counters = ReadCounters::default();
    let (table, paths) = three_file_table(counters.clone(), "memory://scan-fallback").await;
    let pinned = PinnedTable::pin(table, None, None).unwrap();
    let ctx = unprotected_session(pinned).await;

    counters.reset();
    let or_rows = ids(&batches(
        &ctx,
        "SELECT ID FROM DB.S.T WHERE K < 0 OR K >= 200 ORDER BY ID",
    )
    .await);
    let or_paths = path_bytes(&counters, &paths);
    assert_eq!(or_rows, (20..30).collect::<Vec<_>>());
    assert_eq!(&or_paths[..2], &[0, 0]);
    assert!(or_paths[2] > 0);

    counters.reset();
    let fallback = ids(&batches(
        &ctx,
        "SELECT ID FROM DB.S.T WHERE K < 1 OR ABS(K) >= 200 ORDER BY ID",
    )
    .await);
    assert_eq!(fallback, [0].into_iter().chain(20..30).collect::<Vec<_>>());
    assert!(path_bytes(&counters, &paths).iter().all(|&bytes| bytes > 0));

    counters.reset();
    let null_rows = ids(&batches(&ctx, "SELECT ID FROM DB.S.T WHERE K IS NULL ORDER BY ID").await);
    let null_paths = path_bytes(&counters, &paths);
    assert!(null_rows.is_empty());
    assert!(
        null_paths.iter().all(|&bytes| bytes > 0),
        "NULL filter must fall back without pruning: {null_paths:?}"
    );
}

async fn row_group_table(counters: ReadCounters) -> (PinnedTable, String, ReadCounters) {
    let file_io = counting_file_io(counters.clone());
    let base = table_on(metadata("memory://scan-row-groups"), file_io.clone());
    let schema = arrow_schema(&base);
    let ids: Vec<i64> = (0..300).collect();
    let keys: Vec<i64> = (0..300).collect();
    let payloads: Vec<String> = (0..300)
        .map(|row| {
            (0..8192)
                .map(|i| (b'a' + ((row * 31 + i * 17) % 26) as u8) as char)
                .collect::<String>()
        })
        .collect();
    let batch = input_batch(&schema, &ids, &keys, payloads);

    let props = WriterProperties::builder()
        .set_max_row_group_row_count(Some(100))
        .set_compression(Compression::UNCOMPRESSED)
        .set_dictionary_enabled(false)
        .set_statistics_enabled(EnabledStatistics::Chunk)
        .build();
    let parquet = ParquetWriterBuilder::new(props, base.metadata().current_schema().clone());
    let location = DefaultLocationGenerator::new(base.metadata()).unwrap();
    let file_name =
        DefaultFileNameGenerator::new("row-groups".to_string(), None, DataFileFormat::Parquet);
    let rolling = RollingFileWriterBuilder::new_with_default_file_size(
        parquet,
        file_io.clone(),
        location,
        file_name,
    );
    let mut writer = DataFileWriterBuilder::new(rolling)
        .build(None)
        .await
        .unwrap();
    writer.write(batch).await.unwrap();
    let files = writer.close().await.unwrap();
    assert_eq!(files.len(), 1, "row-group test must use one data file");
    let path = files[0].file_path().to_string();
    let table = commit_added(&base, files, 20).await;

    let bytes = table
        .file_io()
        .new_input(&path)
        .unwrap()
        .read()
        .await
        .unwrap();
    let reader = ParquetRecordBatchReaderBuilder::try_new(bytes).unwrap();
    assert_eq!(reader.metadata().num_row_groups(), 3);
    assert!(
        reader.metadata().file_metadata().num_rows() == 300,
        "all rows must be present"
    );

    let pinned = PinnedTable::pin(table, None, None).unwrap();
    (pinned, path, counters)
}

fn row_keys(batches: &[RecordBatch]) -> Vec<i64> {
    let mut out = Vec::new();
    for batch in batches {
        let column = batch
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .unwrap();
        out.extend(column.values().iter().copied());
    }
    out.sort();
    out
}

#[tokio::test]
async fn non_protected_table_skips_row_groups_and_reads_fewer_bytes() {
    let counters = ReadCounters::default();
    let (pinned, path, counters) = row_group_table(counters).await;
    let ctx = unprotected_session(pinned).await;

    counters.reset();
    let all_batches = batches(&ctx, "SELECT K, PAYLOAD FROM DB.S.T").await;
    let all = row_keys(&all_batches);
    let unfiltered_data_bytes = counters.path(&path);
    assert_eq!(all, (0..300).collect::<Vec<_>>());

    counters.reset();
    let selected_batches = batches(&ctx, "SELECT K, PAYLOAD FROM DB.S.T WHERE K < 100").await;
    let selected = row_keys(&selected_batches);
    let selected_data_bytes = counters.path(&path);
    assert_eq!(selected, (0..100).collect::<Vec<_>>());
    assert!(
        selected_data_bytes < unfiltered_data_bytes,
        "filtered data-file bytes {selected_data_bytes} must be less than unfiltered {unfiltered_data_bytes}"
    );

    counters.reset();
    let alternate_batches = batches(&ctx, "SELECT K, PAYLOAD FROM DB.S.T WHERE ABS(K) < 100").await;
    let alternate = row_keys(&alternate_batches);
    let alternate_data_bytes = counters.path(&path);
    assert_eq!(
        alternate, selected,
        "row-group pruning must not change results"
    );
    assert!(
        selected_data_bytes < alternate_data_bytes,
        "filtered data-file bytes {selected_data_bytes} must be less than unoptimized {alternate_data_bytes}"
    );

    eprintln!(
        "MEASURE row_groups unfiltered_data={unfiltered_data_bytes} \
         filtered_data={selected_data_bytes} alternate_data={alternate_data_bytes}"
    );
}

#[tokio::test]
async fn protected_table_disables_pruning_and_does_not_use_masked_column_stats() {
    let counters = ReadCounters::default();
    let file_io = counting_file_io(counters.clone());
    let base = table_on(metadata("memory://scan-protected"), file_io.clone());
    let schema = arrow_schema(&base);
    let mut files = Vec::new();
    for (op, (id_base, key_base)) in [(1u128, (0i64, 0i64)), (2, (10, 100)), (3, (20, 200))] {
        let ids: Vec<i64> = (0..10).map(|i| id_base + i).collect();
        let keys: Vec<i64> = (0..10).map(|i| key_base + i).collect();
        let batch = input_batch(&schema, &ids, &keys, (0..10).map(|_| "payload".to_string()));
        files.extend(
            dml::write_data_files(&base, vec![batch], &evidence(op))
                .await
                .unwrap(),
        );
    }
    let paths: Vec<String> = files
        .iter()
        .map(|file| file.file_path().to_string())
        .collect();
    let table = commit_added(&base, files, 30).await;

    let pinned = PinnedTable::pin(table.clone(), None, None).unwrap();
    let masked = ResolvedPolicies {
        row_access: None,
        masks: vec![MaskSpec {
            policy: "MASK_K".to_string(),
            column: "K".to_string(),
            body: "CASE WHEN val < 0 THEN val ELSE NULL END".to_string(),
            args: vec![PolicyArg {
                name: "val".to_string(),
                column: "K".to_string(),
            }],
            visible: false,
        }],
        mapping: vec![],
        column_types: vec![],
    };
    let masked_ctx = protected_session(pinned, masked).await;

    counters.reset();
    let all = ids(&batches(&masked_ctx, "SELECT ID, K FROM DB.S.T").await);
    let all_paths: Vec<u64> = paths.iter().map(|path| counters.path(path)).collect();
    assert_eq!(all, (0..30).collect::<Vec<_>>());
    assert!(all_paths.iter().all(|&bytes| bytes > 0));

    counters.reset();
    let filtered = ids(&batches(&masked_ctx, "SELECT ID, K FROM DB.S.T WHERE K <= 5").await);
    let filtered_paths: Vec<u64> = paths.iter().map(|path| counters.path(path)).collect();
    assert!(filtered.is_empty(), "masked K must not expose raw K values");
    assert!(
        filtered_paths.iter().all(|&bytes| bytes > 0),
        "a masked-column filter must not prune files by raw statistics: {filtered_paths:?}"
    );
    assert_eq!(
        filtered_paths, all_paths,
        "masked-column filtering must read the same files as the unfiltered scan"
    );
    counters.reset();
    let rows = batches(&masked_ctx, "SELECT ID, K FROM DB.S.T WHERE K IN (1,201)").await;
    assert!(ids(&rows).is_empty());
    assert_eq!(path_bytes(&counters, &paths), all_paths);

    let pinned = PinnedTable::pin(table, None, None).unwrap();
    let measured = ResolvedPolicies {
        row_access: Some(RowAccessSpec {
            policy: "RAP_K".to_string(),
            body: "val >= 100".to_string(),
            args: vec![PolicyArg {
                name: "val".to_string(),
                column: "K".to_string(),
            }],
            visible: false,
        }),
        masks: vec![],
        mapping: vec![],
        column_types: vec![],
    };
    let protected_ctx = protected_session(pinned, measured).await;
    counters.reset();
    let rows = ids(&batches(&protected_ctx, "SELECT ID FROM DB.S.T").await);
    let row_access_paths: Vec<u64> = paths.iter().map(|path| counters.path(path)).collect();
    counters.reset();
    let sparse = batches(&protected_ctx, "SELECT ID FROM DB.S.T WHERE K IN (1,201)").await;
    assert_eq!(ids(&sparse), [21]);
    assert_eq!(path_bytes(&counters, &paths), row_access_paths);
    assert_eq!(rows, (10..30).collect::<Vec<_>>());
    assert!(
        row_access_paths.iter().all(|&bytes| bytes > 0),
        "policy row access must not prune data files: {row_access_paths:?}"
    );

    eprintln!(
        "MEASURE protected masked_all={all_paths:?} masked_filtered={filtered_paths:?} \
         row_access={row_access_paths:?}"
    );
}

#[tokio::test]
async fn sparse_equalities_skip_the_middle_file() {
    let counters = ReadCounters::default();
    let (table, paths) = three_file_table(counters.clone(), "memory://scan-sparse").await;
    let ctx = unprotected_session(PinnedTable::pin(table, None, None).unwrap()).await;
    for predicate in [
        "K IN (1, 201, 201)",
        "K = 1 OR 201 = K",
        "K < 2 OR K >= 201",
        "K <= 1 OR K > 200",
        "K IN (0,1,2,3,4,200,201,202,203,204)",
        "K IN (0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,200,201,202,203,204,205,206,207,208,209,210,211,212,213,214,215)",
    ] {
        let sql = format!("SELECT ID, K FROM DB.S.T WHERE {predicate} ORDER BY ID");
        counters.reset();
        let reference = ids(&batches(
            &ctx,
            &sql.replacen("WHERE K", "WHERE ABS(K)", 1)
                .replace("= K", "= ABS(K)")
                .replace("OR K ", "OR ABS(K) "),
        )
        .await);
        let full = path_bytes(&counters, &paths);
        counters.reset();
        let actual = ids(&batches(&ctx, &sql).await);
        let filtered = path_bytes(&counters, &paths);
        eprintln!("MEASURE {predicate} full={full:?} filtered={filtered:?}");
        assert_eq!(actual, reference);
        assert!(full.iter().all(|&n| n > 0));
        assert_eq!(filtered[1], 0, "{sql}");
        assert!(filtered[0] > 0 && filtered[2] > 0);
    }
}

#[tokio::test]
async fn one_percent_sparse_selection_skips_row_groups() {
    let (pinned, path, counters) = row_group_table(ReadCounters::default()).await;
    let ctx = unprotected_session(pinned).await;
    let sql = "SELECT K, PAYLOAD FROM DB.S.T WHERE K IN (7, 87, 257)";
    counters.reset();
    let reference = batches(&ctx, &sql.replace("WHERE K", "WHERE ABS(K)")).await;
    let full = counters.path(&path);
    counters.reset();
    let actual = batches(&ctx, sql).await;
    let filtered = counters.path(&path);
    counters.reset();
    let narrow = batches(&ctx, &sql.replace("K, PAYLOAD", "K")).await;
    let key_only = counters.path(&path);
    assert_eq!(row_keys(&narrow), row_keys(&actual));
    assert!(key_only > 0 && key_only < filtered);
    eprintln!("MEASURE sparse 3/300 full={full} filtered={filtered} key_only={key_only}");
    assert_eq!(row_keys(&actual), vec![7, 87, 257]);
    assert_eq!(row_keys(&actual), row_keys(&reference));
    assert!(filtered > 0 && filtered < full);
}

#[tokio::test]
async fn sparse_dates_keep_duplicate_rows_and_files_with_unknown_stats() {
    use datafusion::arrow::array::Date32Array;
    use iceberg::spec::DataFileBuilder;

    let counters = ReadCounters::default();
    let base = table_on(
        metadata_with_key("memory://scan-days", PrimitiveType::Date),
        counting_file_io(counters.clone()),
    );
    let mut files = Vec::new();
    for (index, day) in [-1, 0, 1, 2].into_iter().enumerate() {
        let id = index as i64;
        let batch = RecordBatch::try_new(
            arrow_schema(&base),
            vec![
                Arc::new(Int64Array::from(vec![id, id, id])),
                Arc::new(Date32Array::from(vec![Some(day), Some(day), None])),
                Arc::new(StringArray::from(vec!["d"; 3])),
            ],
        )
        .unwrap();
        let mut written = dml::write_data_files(&base, vec![batch], &evidence(index as u128 + 1))
            .await
            .unwrap();
        let file = written.pop().unwrap();
        if day == 2 {
            // The manifest cannot establish whether this file can be skipped.
            files.push(
                DataFileBuilder::default()
                    .content(file.content_type())
                    .file_path(file.file_path().to_owned())
                    .file_format(file.file_format())
                    .record_count(file.record_count())
                    .file_size_in_bytes(file.file_size_in_bytes())
                    .partition_spec_id(0)
                    .build()
                    .unwrap(),
            );
        } else {
            files.push(file);
        }
    }
    let paths: Vec<_> = files.iter().map(|f| f.file_path().to_owned()).collect();
    let table = commit_added(&base, files, 10).await;
    let pinned = PinnedTable::pin(table, None, None).unwrap();
    let ctx = unprotected_session(pinned.clone()).await;
    for (filter, expected) in [
        ("K = DATE '1969-12-31'", vec![0, 0]),
        (
            "K IN (DATE '1969-12-31', DATE '1970-01-02')",
            vec![0, 0, 2, 2],
        ),
        (
            "K IN (DATE '1969-12-31', DATE '1970-01-03')",
            vec![0, 0, 3, 3],
        ),
    ] {
        counters.reset();
        let sql = format!("SELECT ID FROM DB.S.T WHERE {filter}");
        assert_eq!(ids(&batches(&ctx, &sql).await), expected);
        let reads = path_bytes(&counters, &paths);
        eprintln!("MEASURE {filter} data={reads:?}");
        assert_eq!(reads[1], 0);
        assert!(
            reads[3] > 0,
            "missing file metrics must not exclude a candidate"
        );
    }
    let (_, raw) = dml::RawFiles::for_rewrite(
        &pinned,
        &ResolvedPolicies::none(),
        &dml::Hidden::choose(&Default::default()),
    )
    .await
    .unwrap();
    ctx.register_table("date_target", Arc::new(raw)).unwrap();
    counters.reset();
    let df = ctx
        .sql(
            "SELECT t.ID FROM (VALUES (DATE '1969-12-31'),(DATE '1970-01-02')) s(d)
                      LEFT JOIN date_target t ON t.K=s.d",
        )
        .await
        .unwrap();
    assert_eq!(ids(&dml::collect_merge(df).await.unwrap()), [0, 0, 2, 2]);
    let reads = path_bytes(&counters, &paths);
    assert_eq!(reads[1], 0);
    assert!(reads[3] > 0);
}

#[tokio::test]
async fn sparse_filter_rejects_unsafe_or_excessive_sets() {
    use datafusion::logical_expr::TableProviderFilterPushDown::{Inexact, Unsupported};
    use datafusion::prelude::{ident, lit};
    let (table, _) = three_file_table(ReadCounters::default(), "memory://set-limits").await;
    let table = PinnedTable::pin(table, None, None).unwrap();
    let list = |n: i64| ident("K").in_list((0..n).map(lit).collect(), false);
    for (expr, expected) in [
        (list(32), Inexact),
        (list(33), Unsupported),
        (list(0), Unsupported),
        (
            ident("K").in_list(vec![lit(1i64), lit(2i64)], true),
            Unsupported,
        ),
        (
            ident("K").in_list(
                vec![lit(1i64), lit(datafusion::scalar::ScalarValue::Int64(None))],
                false,
            ),
            Unsupported,
        ),
        (
            ident("K").in_list(vec![lit(1i32), lit(2i32)], false),
            Unsupported,
        ),
        (
            ident("K").eq(lit(1i64)).or(ident("ID").eq(lit(1i64))),
            Unsupported,
        ),
        (
            ident("PAYLOAD").in_list(vec![lit("a"), lit("b")], false),
            Unsupported,
        ),
    ] {
        assert_eq!(
            table.supports_filters_pushdown(&[&expr]).unwrap(),
            vec![expected],
            "{expr}"
        );
    }
}

#[tokio::test]
async fn rewrite_candidates_keep_original_file_and_row_numbers() {
    use datafusion::arrow::array::{UInt32Array, UInt64Array};
    let counters = ReadCounters::default();
    let (table, paths) = three_file_table(counters.clone(), "memory://cow-candidates").await;
    let pinned = PinnedTable::pin(table.clone(), None, None).unwrap();
    let hidden = dml::Hidden {
        file: "F".into(),
        row: "R".into(),
    };
    let (tasks, raw) = dml::RawFiles::for_rewrite(&pinned, &ResolvedPolicies::none(), &hidden)
        .await
        .unwrap();
    let ctx = shirokuma_engine::engine::session(&[]).unwrap();
    let baseline = dml::RawFiles::new(&tasks, table.file_io(), &pinned.schema(), &hidden);
    ctx.register_table("baseline", Arc::new(baseline)).unwrap();
    // Match the owner DML path with no timezone conversions.
    let target = AccessProvider::with_skip(
        Arc::new(raw),
        "TABLE",
        "DB.S.T".to_owned(),
        true,
        true,
        vec![hidden.file.clone(), hidden.row.clone()],
    );
    ctx.register_table("target", target).unwrap();
    let wanted = tasks
        .iter()
        .position(|t| t.data_file_path() == paths[1])
        .unwrap() as u32;

    // UPDATE and DELETE use the first shape, MERGE uses a source-preserving left join.
    for (label, sql) in [
        ("update", "SELECT F,R,K+1 FROM target WHERE K=107"),
        ("delete", "SELECT F,R FROM target WHERE K=107"),
        (
            "dynamic",
            "SELECT t.F,t.R FROM (VALUES (107),(999)) s(v) LEFT JOIN target t ON s.v=t.K",
        ),
        (
            "merge",
            "SELECT t.F,t.R FROM (VALUES (107),(999)) s(v) LEFT JOIN target t ON t.K=s.v AND t.K=107 ORDER BY s.v",
        ),
    ] {
        counters.reset();
        let full = batches(&ctx, &sql.replace("target", "baseline")).await;
        let total_before = counters.total();
        let full_bytes = path_bytes(&counters, &paths);
        counters.reset();
        let selected = if label == "dynamic" {
            dml::collect_merge(ctx.sql(sql).await.unwrap())
                .await
                .unwrap()
        } else {
            batches(&ctx, sql).await
        };
        let selected_bytes = path_bytes(&counters, &paths);
        let positions = |rows: &[RecordBatch]| {
            rows.iter()
                .flat_map(|b| {
                    let f = b.column(0).as_any().downcast_ref::<UInt32Array>().unwrap();
                    let r = b.column(1).as_any().downcast_ref::<UInt64Array>().unwrap();
                    f.iter().zip(r.iter())
                })
                .collect::<Vec<_>>()
        };
        let mut actual = positions(&selected);
        let mut expected = positions(&full);
        actual.sort_by_key(|v| v.0.is_none());
        expected.sort_by_key(|v| v.0.is_none());
        assert_eq!(actual, expected);
        assert_eq!(actual[0], (Some(wanted), Some(7)));
        if label == "merge" || label == "dynamic" {
            assert_eq!(actual[1], (None, None));
        }
        eprintln!(
            "MEASURE cow {label} full={full_bytes:?} selected={selected_bytes:?} total={total_before}->{}",
            counters.total()
        );
        assert!(full_bytes.iter().all(|n| *n > 0));
        assert_eq!(selected_bytes, [0, full_bytes[1], 0]);
    }
    counters.reset();
    assert!(
        batches(&ctx, "SELECT F,R FROM target WHERE K=900")
            .await
            .iter()
            .all(|b| b.num_rows() == 0)
    );
    assert_eq!(path_bytes(&counters, &paths), [0, 0, 0]);
    let mut policies = ResolvedPolicies::none();
    policies.row_access = Some(RowAccessSpec {
        policy: "rap".into(),
        body: "true".into(),
        args: vec![],
        visible: false,
    });
    let (_, raw) = dml::RawFiles::for_rewrite(&pinned, &policies, &hidden)
        .await
        .unwrap();
    ctx.register_table("protected", Arc::new(raw)).unwrap();
    counters.reset();
    batches(&ctx, "SELECT F,R FROM protected WHERE K=107").await;
    assert!(path_bytes(&counters, &paths).iter().all(|n| *n > 0));
}

#[tokio::test]
async fn merge_source_over_budget_replays_prefix_and_tail_once() {
    use datafusion::arrow::datatypes::{DataType, Field, Schema};
    use datafusion::datasource::MemTable;
    let ctx = shirokuma_engine::engine::session(&[]).unwrap();
    let schema = Arc::new(Schema::new(vec![Field::new("K", DataType::Int64, true)]));
    let batch = |keys: Vec<Option<i64>>| {
        RecordBatch::try_new(schema.clone(), vec![Arc::new(Int64Array::from(keys))]).unwrap()
    };
    let counters = ReadCounters::default();
    let (table, paths) = three_file_table(counters.clone(), "memory://cow-budget").await;
    let pinned = PinnedTable::pin(table, None, None).unwrap();
    let (_, raw) = dml::RawFiles::for_rewrite(
        &pinned,
        &ResolvedPolicies::none(),
        &dml::Hidden::choose(&Default::default()),
    )
    .await
    .unwrap();
    ctx.register_table("target", Arc::new(raw)).unwrap();
    for (name, input, n, hits) in [
        (
            "many",
            vec![
                batch((0..33).map(Some).collect()),
                batch(vec![Some(207), None]),
            ],
            35,
            11,
        ),
        (
            "repeated",
            vec![batch(vec![Some(1); 4097]), batch(vec![Some(107)])],
            4098,
            4098,
        ),
        ("nulls", vec![batch(vec![None, None])], 2, 0),
        ("empty_src", vec![batch(vec![])], 0, 0),
    ] {
        let src = MemTable::try_new(schema.clone(), vec![input]).unwrap();
        ctx.register_table(name, Arc::new(src)).unwrap();
        counters.reset();
        let df = ctx
            .sql(&format!(
                "SELECT t.K FROM {name} s LEFT JOIN target t ON t.K=s.K"
            ))
            .await
            .unwrap();
        let result = dml::collect_merge(df).await.unwrap();
        assert_eq!(result.iter().map(|b| b.num_rows()).sum::<usize>(), n);
        assert_eq!(
            result
                .iter()
                .map(|b| b.num_rows() - b.column(0).null_count())
                .sum::<usize>(),
            hits
        );
        if hits == 0 {
            assert_eq!(path_bytes(&counters, &paths), [0, 0, 0]);
        }
    }
}

#[tokio::test]
async fn append_reuses_parent_manifests_and_rewrite_still_checks_missing_files() {
    let counters = ReadCounters::default();
    let (table, _) = three_file_table(counters.clone(), "memory://append-list").await;
    let snapshot = table.metadata().current_snapshot().unwrap();
    let list = table.manifest_list_reader(snapshot).load().await.unwrap();
    let batch = input_batch(&arrow_schema(&table), &[30], &[301], ["extra".to_owned()]);
    let files = dml::write_data_files(&table, vec![batch], &evidence(11))
        .await
        .unwrap();
    counters.reset();
    let appended = commit_added(&table, files, 11).await;
    assert!(counters.path(snapshot.manifest_list()) > 0);
    for mf in list.entries() {
        assert_eq!(counters.path(&mf.manifest_path), 0);
    }
    assert_eq!(dml::file_tasks(&appended).await.unwrap().len(), 4);
    let mut change = SnapshotChange::default();
    change.removed.insert("missing-file".into());
    let err = build_commit(&appended, change, &evidence(12), "delete")
        .await
        .err()
        .unwrap();
    assert_eq!(
        err.code,
        shirokuma_engine::error::ErrorCode::CatalogVersionChanged
    );
}

#[tokio::test]
async fn rewrite_aligns_only_the_complete_file_from_raw_input() {
    let counters = ReadCounters::default();
    let (table, paths) = three_file_table(counters.clone(), "memory://cow-reuse").await;
    let pinned = PinnedTable::pin(table, None, None).unwrap();
    let (tasks, raw) = dml::RawFiles::for_rewrite(
        &pinned,
        &ResolvedPolicies::none(),
        &dml::Hidden::choose(&Default::default()),
    )
    .await
    .unwrap();
    let ctx = shirokuma_engine::engine::session(&[]).unwrap();
    let raw = Arc::new(raw);
    ctx.register_table("target", raw.clone()).unwrap();
    let file = |path: &str| {
        tasks
            .iter()
            .position(|t| t.data_file_path() == path)
            .unwrap() as u32
    };

    // Only the ID is projected and only one row matches, but rewrite needs all rows/columns.
    assert_eq!(
        ids(&batches(&ctx, "SELECT ID FROM target WHERE K=107").await),
        [17]
    );
    let first_read = counters.path(&paths[1]);
    assert!(first_read > 0);
    let saved = raw
        .rewrite_batches(file(&paths[1]), &pinned.schema())
        .await
        .unwrap();
    assert_eq!(ids(&saved), (10..20).collect::<Vec<_>>());
    assert_eq!(counters.path(&paths[1]), first_read);
    assert_eq!(
        saved,
        dml::read_file(
            &tasks[file(&paths[1]) as usize],
            pinned.table().file_io(),
            &pinned.schema()
        )
        .await
        .unwrap()
    );

    counters.reset();
    raw.rewrite_batches(file(&paths[0]), &pinned.schema())
        .await
        .unwrap();
    assert!(counters.path(&paths[0]) > 0);
    let narrower = Arc::new(pinned.schema().project(&[0]).unwrap());
    let projected = raw
        .rewrite_batches(file(&paths[1]), &narrower)
        .await
        .unwrap();
    assert_eq!(projected[0].num_columns(), 1);
    assert_eq!(ids(&projected), (10..20).collect::<Vec<_>>());
    assert_eq!(counters.path(&paths[1]), 0);
}

#[tokio::test]
async fn repeated_truncate_discards_dead_manifests_without_reading_them() {
    let counters = ReadCounters::default();
    let (table, _) = three_file_table(counters.clone(), "memory://truncate-list").await;
    let truncate = || SnapshotChange {
        remove_all: true,
        ..Default::default()
    };
    let first = build_commit(&table, truncate(), &evidence(21), "truncate")
        .await
        .unwrap();
    let empty = apply_commit(&table, first);
    let list = empty
        .manifest_list_reader(empty.metadata().current_snapshot().unwrap())
        .load()
        .await
        .unwrap();
    assert!(!list.entries().is_empty());
    counters.reset();
    let second = build_commit(&empty, truncate(), &evidence(22), "truncate")
        .await
        .unwrap();
    let latest = apply_commit(&empty, second);
    for mf in list.entries() {
        assert_eq!(counters.path(&mf.manifest_path), 0);
    }
    let latest_list = latest
        .manifest_list_reader(latest.metadata().current_snapshot().unwrap())
        .load()
        .await
        .unwrap();
    assert!(latest_list.entries().is_empty());
    assert_eq!(dml::file_tasks(&table).await.unwrap().len(), 3);
}

#[tokio::test]
async fn unfinished_or_oversized_scans_cannot_supply_a_rewrite() {
    use futures::StreamExt;
    for large in [false, true] {
        let counters = ReadCounters::default();
        let base = table_on(
            metadata("memory://capture"),
            counting_file_io(counters.clone()),
        );
        let text = "a".repeat(if large { 8 * 1024 * 1024 } else { 12 });
        let batch = input_batch(&arrow_schema(&base), &[1, 2], &[1, 2], [text, "end".into()]);
        let files = dml::write_data_files(&base, vec![batch], &evidence(1))
            .await
            .unwrap();
        assert_eq!(files.len(), 1);
        let table = commit_added(&base, files, 2).await;
        let pinned = PinnedTable::pin(table, None, None).unwrap();
        let (tasks, raw) = dml::RawFiles::for_rewrite(
            &pinned,
            &ResolvedPolicies::none(),
            &dml::Hidden::choose(&Default::default()),
        )
        .await
        .unwrap();
        let ctx = shirokuma_engine::engine::session(&[]).unwrap();
        let plan = raw.scan(&ctx.state(), None, &[], None).await.unwrap();
        let mut stream = plan.execute(0, ctx.task_ctx()).unwrap();
        assert!(stream.next().await.unwrap().is_ok());
        if large {
            while let Some(batch) = stream.next().await {
                batch.unwrap();
            }
        }
        drop(stream);
        if !large {
            // A second scan must not start a second capture, even if it
            // reaches EOF after the original plan was abandoned.
            let again = raw.scan(&ctx.state(), None, &[], None).await.unwrap();
            let mut other = again.execute(0, ctx.task_ctx()).unwrap();
            while let Some(batch) = other.next().await {
                batch.unwrap();
            }
        }
        counters.reset();
        let batches = raw.rewrite_batches(0, &pinned.schema()).await.unwrap();
        assert_eq!(ids(&batches), [1, 2]);
        assert!(counters.path(tasks[0].data_file_path()) > 0);
    }
}

#[tokio::test]
async fn packed_appends_preserve_snapshot_and_sequence_for_each_file() {
    let counters = ReadCounters::default();
    let mut table = table_on(
        metadata("memory://packed"),
        counting_file_io(counters.clone()),
    );
    let mut paths = vec![];
    let mut history = vec![];
    for n in 1..=16 {
        let batch = input_batch(&arrow_schema(&table), &[n], &[n], [n.to_string()]);
        let files = dml::write_data_files(&table, vec![batch], &evidence(n as u128))
            .await
            .unwrap();
        paths.push(files[0].file_path().to_owned());
        table = commit_added(&table, files, n as u128).await;
        history.push(table.clone());
    }
    let snapshot = table.metadata().current_snapshot().unwrap();
    let list = table.manifest_list_reader(snapshot).load().await.unwrap();
    assert_eq!(list.entries().len(), 1);
    let m = &list.entries()[0];
    assert_eq!(
        (m.added_files_count, m.existing_files_count),
        (Some(1), Some(15))
    );
    assert_eq!((m.min_sequence_number, m.sequence_number), (1, 16));
    let manifest = table.manifest_reader().read(m).await.unwrap();
    for entry in manifest.entries() {
        let i = paths.iter().position(|p| p == entry.file_path()).unwrap();
        assert_eq!(
            entry.snapshot_id(),
            history[i].metadata().current_snapshot_id()
        );
        assert_eq!(entry.sequence_number(), Some(i as i64 + 1));
        assert_eq!(entry.file_sequence_number, entry.sequence_number());
    }
    assert_eq!(dml::file_tasks(&history[14]).await.unwrap().len(), 15);
    counters.reset();
    let tasks = dml::file_tasks(&table).await.unwrap();
    assert_eq!(tasks.len(), 16);
    assert!(counters.path(&m.manifest_path) > 0);
    let mut change = SnapshotChange::default();
    change.removed.insert(paths[0].clone());
    let deleted = apply_commit(
        &table,
        build_commit(&table, change, &evidence(17), "delete")
            .await
            .unwrap(),
    );
    let live = dml::file_tasks(&deleted).await.unwrap();
    assert_eq!(live.len(), 15);
    assert!(live.iter().all(|t| t.data_file_path() != paths[0]));
    let next = deleted
        .manifest_list_reader(deleted.metadata().current_snapshot().unwrap())
        .load()
        .await
        .unwrap();
    let rewritten = deleted
        .manifest_reader()
        .read(&next.entries()[0])
        .await
        .unwrap();
    let retained = rewritten
        .entries()
        .iter()
        .filter(|e| e.is_alive())
        .collect::<Vec<_>>();
    assert_eq!(retained.len(), 15);
    for e in retained {
        let i = paths.iter().position(|p| p == e.file_path()).unwrap();
        assert_eq!(e.snapshot_id(), history[i].metadata().current_snapshot_id());
        assert_eq!(e.sequence_number(), Some(i as i64 + 1));
        assert_eq!(e.file_sequence_number, e.sequence_number());
    }
}

#[tokio::test]
async fn two_nonadjacent_rewrite_candidates_reuse_separate_complete_files() {
    let counters = ReadCounters::default();
    let (table, paths) = three_file_table(counters.clone(), "memory://two-complete").await;
    let pinned = PinnedTable::pin(table, None, None).unwrap();
    let (tasks, raw) = dml::RawFiles::for_rewrite(
        &pinned,
        &ResolvedPolicies::none(),
        &dml::Hidden {
            file: "F".into(),
            row: "R".into(),
        },
    )
    .await
    .unwrap();
    let ctx = shirokuma_engine::engine::session(&[]).unwrap();
    let raw = Arc::new(raw);
    ctx.register_table("target", raw.clone()).unwrap();
    counters.reset();
    let rows = batches(&ctx, "SELECT ID FROM target WHERE K IN (3,207) ORDER BY ID").await;
    assert_eq!(ids(&rows), [3, 27]);
    assert_eq!(counters.path(&paths[1]), 0);
    counters.reset();
    for i in [2, 0] {
        let idx = tasks
            .iter()
            .position(|t| t.data_file_path() == paths[i])
            .unwrap();
        let saved = raw
            .rewrite_batches(idx as u32, &pinned.schema())
            .await
            .unwrap();
        let start = (i as i64) * 10;
        assert_eq!(ids(&saved), (start..start + 10).collect::<Vec<_>>());
        assert_eq!(counters.path(&paths[i]), 0);
    }
}

#[tokio::test]
async fn groups_files_across_partitions_without_duplicating_rows_or_pushing_per_partition_limits() {
    let (table, _) = three_file_table(Default::default(), "memory://parallel-scan").await;
    let ctx = unprotected_session(PinnedTable::pin(table, None, None).unwrap()).await;
    let sql = "SELECT ID FROM DB.S.T WHERE K >= 105 ORDER BY ID";
    let physical = ctx
        .sql(sql)
        .await
        .unwrap()
        .create_physical_plan()
        .await
        .unwrap();
    let plan = datafusion::physical_plan::displayable(physical.as_ref())
        .indent(false)
        .to_string();
    if ctx.state().config().target_partitions() > 1 {
        assert!(plan.contains("ParallelIcebergScan partitions=2"), "{plan}");
    }
    assert_eq!(ids(&batches(&ctx, sql).await), (15..30).collect::<Vec<_>>());
    assert_eq!(
        ids(&batches(&ctx, "SELECT ID FROM DB.S.T LIMIT 7").await).len(),
        7
    );
    assert!(ids(&batches(&ctx, "SELECT ID FROM DB.S.T WHERE K > 999").await).is_empty());
    assert_eq!(
        ids(&batches(&ctx, "SELECT ID FROM DB.S.T WHERE K >= 200").await),
        (20..30).collect::<Vec<_>>()
    );
    let sql = "SELECT COUNT(*) AS ID FROM DB.S.T";
    assert_eq!(ids(&batches(&ctx, sql).await), [30]);
}
