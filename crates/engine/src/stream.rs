//! Stream の差分（仕様書 §9.13.1）。
//!
//! 元表の2つのスナップショット（消費済みの起点と、読み取りごとに固定した終点）を、行の内部IDで
//! 突き合わせる。両時点の利用者列には、現在の行アクセス・マスキングと現在のマッピング表を適用する。
//! `APPEND_ONLY` は区間の中間スナップショットをたどり、新しく現れた行を最初に現れた時点の値で一度だけ返す。

use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;
use std::sync::Arc;

use datafusion::arrow::array::{Array, ArrayRef, BooleanArray, RecordBatch, StringArray};
use datafusion::arrow::compute::{CastOptions, cast_with_options};
use datafusion::arrow::datatypes::{DataType, Field, Schema as ArrowSchema, SchemaRef};
use datafusion::common::ScalarValue;
use datafusion::datasource::{MemTable, TableProvider};
use datafusion::sql::parser::Statement as DFStatement;
use datafusion::sql::sqlparser::ast::VisitMut;
use datafusion::sql::sqlparser::ast::{
    self, Expr, FunctionArg, FunctionArgExpr, FunctionArguments,
};
use iceberg::scan::FileScanTask;
use iceberg::spec::Type;
use iceberg::table::Table;

use crate::context::SecurityContext;
use crate::dml;
use crate::engine::{Binding, StreamBinding, base_session, register_provider};
use crate::error::{EngineError, ErrorCode, Result};

fn span_selection(
    rows: impl Iterator<Item = usize>,
    spans: &[(usize, usize)],
) -> (
    Vec<usize>,
    datafusion::parquet::arrow::arrow_reader::RowSelection,
) {
    let mut start = 0;
    use datafusion::parquet::arrow::arrow_reader::RowSelection;
    // RowSelection offsets are relative to the retained row groups.
    let mut retained = 0;
    let mut selected = Vec::new();
    let mut groups = vec![];
    for (i, count) in rows.enumerate() {
        let end = start + count;
        let before = selected.len();
        for &(lo, hi) in spans {
            if lo >= end {
                break;
            }
            if lo.max(start) < hi.min(end) {
                selected
                    .push((retained + (lo.max(start) - start))..(retained + (hi.min(end) - start)));
            }
        }
        if selected.len() != before {
            groups.push(i);
            retained += end - start;
        }
        start = end;
    }
    let selection = RowSelection::from_consecutive_ranges(selected.into_iter(), retained);
    (groups, selection)
}

fn span_slices(
    batch: &RecordBatch,
    start: usize,
    spans: &[(usize, usize)],
    schema: &SchemaRef,
    result: &mut Vec<RecordBatch>,
) -> Result<()> {
    let end = start + batch.num_rows();
    for &(lo, hi) in spans {
        let from = start.max(lo);
        let to = end.min(hi);
        if from < to {
            result.push(dml::align(&batch.slice(from - start, to - from), schema)?);
        }
    }
    Ok(())
}

fn skipped_tail(total: usize, compared: usize, append_only: bool) -> usize {
    if append_only && compared > 0 {
        0
    } else {
        total - compared
    }
}

const FIELD_ID_KEY: &str = "PARQUET:field_id";
const ACTION: &str = "METADATA$ACTION";
const ISUPDATE: &str = "METADATA$ISUPDATE";
const ROW_ID: &str = "METADATA$ROW_ID";

/// 出力コミットの summary に書く、消費した Stream の区間。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamEvidence {
    pub stream_id: String,
    pub start: Option<i64>,
    pub end: Option<i64>,
}

pub(crate) struct StreamOutput {
    pub schema: SchemaRef,
    pub batches: Vec<RecordBatch>,
    pub end_snapshot: Option<i64>,
    pub user_columns: usize,
}

fn unavailable() -> EngineError {
    EngineError::new(
        ErrorCode::TimeTravelDataNotAvailable,
        "The stream history is no longer available.",
    )
}

fn is_hidden(field: &Field, hidden_id: i32, hidden_name: &str) -> bool {
    field
        .metadata()
        .get(FIELD_ID_KEY)
        .and_then(|v| v.parse::<i32>().ok())
        == Some(hidden_id)
        || field.name() == hidden_name
}

fn display_type(
    data_type: &DataType,
    field_id: Option<u32>,
    zones: &BTreeMap<u32, String>,
) -> DataType {
    match (data_type, field_id.and_then(|id| zones.get(&id))) {
        (DataType::Timestamp(unit, _), Some(zone)) => {
            DataType::Timestamp(*unit, Some(zone.as_str().into()))
        }
        _ => data_type.clone(),
    }
}

fn user_schema(
    physical: &SchemaRef,
    hidden_id: i32,
    hidden_name: &str,
    zones: &[(u32, String)],
) -> Result<SchemaRef> {
    let zones: BTreeMap<u32, String> = zones.iter().cloned().collect();
    let mut fields = Vec::new();
    for field in physical.fields() {
        if is_hidden(field, hidden_id, hidden_name) {
            continue;
        }
        if matches!(field.name().as_str(), ACTION | ISUPDATE | ROW_ID) {
            return Err(EngineError::unsupported(
                "A source column conflicts with a stream metadata column.",
            ));
        }
        let id = field
            .metadata()
            .get(FIELD_ID_KEY)
            .and_then(|v| v.parse::<u32>().ok());
        let ty = display_type(field.data_type(), id, &zones);
        fields.push(Arc::new(
            Field::new(field.name(), ty, field.is_nullable())
                .with_metadata(field.metadata().clone()),
        ));
    }
    Ok(Arc::new(ArrowSchema::new(fields)))
}

fn rows_from_batches(
    batches: &[RecordBatch],
    hidden_id: i32,
    hidden_name: &str,
    user: &SchemaRef,
) -> Result<BTreeMap<String, Vec<ScalarValue>>> {
    let mut rows = BTreeMap::new();
    for batch in batches {
        let schema = batch.schema();
        let hidden = schema
            .fields()
            .iter()
            .find(|f| is_hidden(f, hidden_id, hidden_name))
            .and_then(|f| schema.index_of(f.name()).ok())
            .ok_or_else(|| EngineError::internal("Missing stream row identity column"))?;
        let ids = batch
            .column(hidden)
            .as_any()
            .downcast_ref::<StringArray>()
            .ok_or_else(|| EngineError::internal("Invalid stream row identity column"))?;
        let mut columns = Vec::with_capacity(user.fields().len());
        for field in user.fields() {
            let pos = schema.index_of(field.name()).map_err(|_| {
                EngineError::internal("Stream policy output is missing a source column")
            })?;
            let column: ArrayRef = if batch.column(pos).data_type() == field.data_type() {
                Arc::clone(batch.column(pos))
            } else {
                cast_with_options(
                    batch.column(pos),
                    field.data_type(),
                    &CastOptions {
                        safe: false,
                        ..Default::default()
                    },
                )?
            };
            columns.push(column);
        }
        for i in 0..batch.num_rows() {
            if ids.is_null(i) {
                return Err(EngineError::internal("Missing stream row identity value"));
            }
            let id = ids.value(i).to_string();
            let values = columns
                .iter()
                .map(|c| ScalarValue::try_from_array(c, i))
                .collect::<std::result::Result<Vec<_>, _>>()?;
            if rows.insert(id, values).is_some() {
                return Err(EngineError::internal(
                    "Duplicate row identity in stream source",
                ));
            }
        }
    }
    Ok(rows)
}

struct SnapshotRows {
    raw: BTreeMap<String, Vec<ScalarValue>>,
    visible: BTreeMap<String, Vec<ScalarValue>>,
}

struct SnapshotRead<'a> {
    table: &'a Table,
    physical_schema: &'a SchemaRef,
    hidden_id: i32,
    hidden_name: &'a str,
    user: &'a SchemaRef,
    policies: &'a crate::policy::ResolvedPolicies,
    security: &'a SecurityContext,
    zones: &'a [(u32, String)],
}

// file_tasks_at guarantees one task per path. Immutable data shared by both
// endpoints cannot generate changes unless an endpoint carries delete files.
fn prune_shared(old: &mut Vec<FileScanTask>, new: &mut Vec<FileScanTask>) {
    let by_path: BTreeMap<_, _> = old.iter().map(|t| (t.data_file_path(), t)).collect();
    let mut skip = BTreeSet::new();
    new.retain(|t| {
        if t.deletes().is_empty()
            && t.key_metadata().is_none()
            && let Some(prev) = by_path.get(t.data_file_path())
            && prev.deletes().is_empty()
            && prev.key_metadata().is_none()
            && crate::decoded::same_projection(prev, t)
        {
            skip.insert(t.data_file_path().to_string());
            return false;
        }
        true
    });
    old.retain(|t| !skip.contains(t.data_file_path()));
}

impl SnapshotRead<'_> {
    async fn read(&self, snapshot: Option<i64>) -> Result<SnapshotRows> {
        let batches = dml::read_snapshot(self.table, snapshot, self.physical_schema).await?;
        self.decode(batches).await
    }

    // As in rewrite_file, positions are relative to the physical file,
    // not the batch. Stop polling once the changed span has been read.
    // A managed, order-preserving UPDATE supplies physical row positions.
    // Never decode evolved types or missing fields outside the Iceberg reader.
    async fn projected_span(
        &self,
        task: &FileScanTask,
        spans: &[(usize, usize)],
    ) -> Result<Option<Vec<RecordBatch>>> {
        use datafusion::parquet::arrow::{ParquetRecordBatchStreamBuilder, ProjectionMask};
        use futures::TryStreamExt;
        use iceberg::{arrow::ArrowFileReader, io::FileMetadata};
        if task.start() != 0 || task.length() != task.file_size_in_bytes() {
            return Ok(None);
        }
        let input = self.table.file_io().new_input(task.data_file_path())?;
        let reader = ArrowFileReader::new(
            FileMetadata {
                size: task.file_size_in_bytes(),
            },
            input.reader().await?,
        );
        let err = |_| EngineError::internal("Cannot read Stream Parquet span");
        let builder = ParquetRecordBatchStreamBuilder::new(reader)
            .await
            .map_err(err)?;
        if Some(builder.metadata().file_metadata().num_rows() as u64) != task.record_count() {
            return Ok(None);
        }
        let mut roots = Vec::new();
        for field in self.physical_schema.fields() {
            let Some(id) = field.metadata().get(FIELD_ID_KEY) else {
                return Ok(None);
            };
            let Some(pos) = builder.schema().fields().iter().position(|f| {
                f.metadata().get(FIELD_ID_KEY) == Some(id)
                    && f.data_type() == field.data_type()
                    && !f.data_type().is_nested()
            }) else {
                return Ok(None);
            };
            roots.push(pos);
        }
        let mask = ProjectionMask::roots(builder.parquet_schema(), roots);
        let (groups, selection) = span_selection(
            builder
                .metadata()
                .row_groups()
                .iter()
                .map(|g| g.num_rows() as usize),
            spans,
        );
        if std::env::var_os("LH_DELTA_COST").is_some() {
            eprintln!(
                "stream span groups={}/{} columns={}/{}",
                groups.len(),
                builder.metadata().num_row_groups(),
                self.physical_schema.fields().len(),
                builder.schema().fields().len()
            );
        }
        let mut batches = builder
            .with_projection(mask)
            .with_row_groups(groups)
            .with_row_selection(selection)
            .build()
            .map_err(err)?;
        let mut out = vec![];
        while let Some(batch) = batches.try_next().await.map_err(err)? {
            out.push(dml::align(&batch, self.physical_schema)?);
        }
        if out.iter().map(RecordBatch::num_rows).sum::<usize>()
            != spans.iter().map(|(lo, hi)| hi - lo).sum::<usize>()
        {
            return Err(EngineError::internal("Incomplete projected Stream span"));
        }
        Ok(Some(out))
    }

    async fn read_interval(
        &self,
        task: FileScanTask,
        spans: &[(usize, usize)],
    ) -> Result<Vec<RecordBatch>> {
        use futures::StreamExt;
        if let Some(rows) = self.projected_span(&task, spans).await? {
            return Ok(rows);
        }
        let mut stream = dml::read_task(task, self.table.file_io().clone())?;
        let mut start = 0;
        let mut result = vec![];
        while let Some(batch) = stream.next().await {
            let batch = batch?;
            let end = start + batch.num_rows();
            span_slices(&batch, start, spans, self.physical_schema, &mut result)?;
            if end >= spans.last().unwrap().1 {
                return Ok(result);
            }
            start = end;
        }
        Err(EngineError::internal("Incomplete Stream UPDATE span"))
    }

    async fn read_tasks(&self, tasks: Vec<FileScanTask>) -> Result<Vec<RecordBatch>> {
        let mut batches = Vec::new();
        for task in tasks {
            batches
                .extend(dml::read_file(&task, self.table.file_io(), self.physical_schema).await?);
        }
        Ok(batches)
    }

    // Borrow row IDs and retain only their physical batch and row positions.
    // Never assume that rewrites preserve file order or row positions.
    fn positions<'b>(&self, batches: &'b [RecordBatch]) -> Result<Vec<(&'b str, usize, usize)>> {
        let mut idx = Vec::with_capacity(batches.iter().map(RecordBatch::num_rows).sum());
        for (b, batch) in batches.iter().enumerate() {
            let column = batch
                .schema()
                .fields()
                .iter()
                .position(|f| is_hidden(f, self.hidden_id, self.hidden_name))
                .ok_or_else(|| EngineError::internal("Missing stream row identity column"))?;
            let ids = batch
                .column(column)
                .as_any()
                .downcast_ref::<StringArray>()
                .ok_or_else(|| EngineError::internal("Invalid stream row identity column"))?;
            if ids.null_count() != 0 {
                return Err(EngineError::internal("Missing stream row identity value"));
            }
            idx.extend((0..ids.len()).map(|i| (ids.value(i), b, i)));
        }
        idx.sort_unstable_by_key(|v| v.0);
        if idx.windows(2).any(|w| w[0].0 == w[1].0) {
            return Err(EngineError::internal(
                "Duplicate row identity in stream source",
            ));
        }
        Ok(idx)
    }

    fn indexed_diff(
        &self,
        old: &[RecordBatch],
        new: &[RecordBatch],
        out: &mut Vec<OutputRow>,
    ) -> Result<()> {
        use datafusion::arrow::array::Int64Array;
        use std::cmp::Ordering;
        let project = |batches: &[RecordBatch]| -> Result<Vec<Vec<ArrayRef>>> {
            batches
                .iter()
                .map(|batch| {
                    self.user
                        .fields()
                        .iter()
                        .map(|field| {
                            let c = batch.column(batch.schema().index_of(field.name())?);
                            if c.data_type() == field.data_type() {
                                Ok(c.clone())
                            } else {
                                Ok(cast_with_options(
                                    c,
                                    field.data_type(),
                                    &CastOptions {
                                        safe: false,
                                        ..Default::default()
                                    },
                                )?)
                            }
                        })
                        .collect()
                })
                .collect()
        };
        let left = project(old)?;
        let right = project(new)?;
        let mut a = self.positions(old)?.into_iter().peekable();
        let mut b = self.positions(new)?.into_iter().peekable();
        loop {
            let order = match (a.peek(), b.peek()) {
                (None, None) => break,
                (Some((x, ..)), Some((y, ..))) => x.cmp(y),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
            };
            let before = if order != Ordering::Greater {
                a.next()
            } else {
                None
            };
            let after = if order != Ordering::Less {
                b.next()
            } else {
                None
            };
            if let (Some((_, p, i)), Some((_, q, j))) = (before, after) {
                let mut same = true;
                for (x, y) in left[p].iter().zip(&right[q]) {
                    let eq = if let (Some(x), Some(y)) = (
                        x.as_any().downcast_ref::<Int64Array>(),
                        y.as_any().downcast_ref::<Int64Array>(),
                    ) {
                        x.is_null(i) == y.is_null(j) && (x.is_null(i) || x.value(i) == y.value(j))
                    } else {
                        ScalarValue::try_from_array(x, i)? == ScalarValue::try_from_array(y, j)?
                    };
                    if !eq {
                        same = false;
                        break;
                    }
                }
                if same {
                    continue;
                }
            }
            for (pos, cols, action) in [(before, &left, "DELETE"), (after, &right, "INSERT")] {
                if let Some((id, p, i)) = pos {
                    let values = cols[p]
                        .iter()
                        .map(|c| ScalarValue::try_from_array(c, i))
                        .collect::<std::result::Result<Vec<_>, _>>()?;
                    out.push(OutputRow {
                        row_id: id.into(),
                        values,
                        action,
                        is_update: order == Ordering::Equal,
                    });
                }
            }
        }
        Ok(())
    }

    async fn decode(&self, batches: Vec<RecordBatch>) -> Result<SnapshotRows> {
        let raw_rows = rows_from_batches(&batches, self.hidden_id, self.hidden_name, self.user)?;
        let mem = MemTable::try_new(Arc::clone(self.physical_schema), vec![batches])?;
        let raw: Arc<dyn TableProvider> = Arc::new(mem);
        let timed = crate::formats::timestamp_view(raw, self.zones)?;
        let guarded = crate::policy::guard(
            self.security.clone(),
            crate::policy::ResolvedTable {
                name: "__shirokuma_stream_source".into(),
                provider: timed,
                policies: self.policies.clone(),
                origin: crate::policy::Origin::Internal,
            },
        )
        .await?;
        let ctx = base_session(self.security);
        register_provider(&ctx, "__shirokuma_stream_rows", guarded)?;
        let batches = ctx
            .sql("SELECT * FROM __shirokuma_stream_rows")
            .await?
            .collect()
            .await?;
        let visible = rows_from_batches(&batches, self.hidden_id, self.hidden_name, self.user)?;
        Ok(SnapshotRows {
            raw: raw_rows,
            visible,
        })
    }
}

fn snapshot_chain(
    metadata: &iceberg::spec::TableMetadata,
    start: Option<i64>,
    end: Option<i64>,
) -> Result<Vec<i64>> {
    if start == end {
        return Ok(Vec::new());
    }
    if start.is_some() && end.is_none() {
        return Err(unavailable());
    }
    if let Some(id) = start
        && metadata.snapshot_by_id(id).is_none()
    {
        return Err(unavailable());
    }
    if let Some(id) = end
        && metadata.snapshot_by_id(id).is_none()
    {
        return Err(unavailable());
    }
    let mut chain = Vec::new();
    let mut current = end;
    let mut seen = BTreeSet::new();
    while current != start {
        let id = current.ok_or_else(unavailable)?;
        if !seen.insert(id) {
            return Err(unavailable());
        }
        let snapshot = metadata.snapshot_by_id(id).ok_or_else(unavailable)?;
        chain.push(id);
        current = snapshot.parent_snapshot_id();
    }
    chain.reverse();
    Ok(chain)
}

struct OutputRow {
    values: Vec<ScalarValue>,
    action: &'static str,
    is_update: bool,
    row_id: String,
}

// Summary hints are local to one snapshot edge. A missing or malformed
// hint, a delete file or a different projection requires full comparison.
fn update_range(summary: &iceberg::spec::Summary) -> Option<(usize, usize, usize)> {
    let props = &summary.additional_properties;
    if !props
        .iter()
        .any(|(k, v)| v == "update" && crate::physical::Evidence::parse_key(k).is_some())
    {
        return None;
    }
    let mut parts = props.get("shirokuma.update-range.v2")?.split(':');
    let lo = parts.next()?.parse().ok()?;
    let hi = parts.next()?.parse().ok()?;
    let n = parts.next()?.parse().ok()?;
    (parts.next().is_none() && lo < hi && hi <= n).then_some((lo, hi, n))
}

fn compatible_pair(a: &FileScanTask, b: &FileScanTask) -> bool {
    a.deletes().is_empty()
        && b.deletes().is_empty()
        && a.key_metadata().is_none()
        && b.key_metadata().is_none()
        // Older files can still contain dropped fields. Restrict
        // positional reads to unchanged live field IDs and types.
        && b.project_field_ids().iter().all(|id| {
            a.project_field_ids().contains(id)
                && a.schema().field_by_id(*id).is_some()
                && a.schema().field_by_id(*id) == b.schema().field_by_id(*id)
        })
        && a.record_count() == b.record_count()
}

const MAX_HINT_DEPTH: usize = 4096;
const HINT_BYTES: usize = 64 * 65536;

fn within_hint_depth(depth: usize) -> bool {
    (1..=MAX_HINT_DEPTH).contains(&depth)
}

fn remaining_hint_bytes(remaining: usize, bytes: usize) -> Option<usize> {
    if bytes > 65536 {
        return None;
    }
    remaining.checked_sub(bytes)
}

// Track immutable file identities across managed order-preserving rewrites.
// Compare only the two endpoints, so reversals and repeated hits net out.
fn combined_ranges<'a>(
    summaries: impl Iterator<Item = &'a iceberg::spec::Summary>,
    old: &[FileScanTask],
    new: &[FileScanTask],
) -> Option<Vec<(usize, usize, usize, usize)>> {
    if old.len() != new.len() || !(1..=128).contains(&old.len()) {
        return None;
    }
    let mut live = BTreeMap::new();
    let mut seen = BTreeSet::new();
    let mut runs = vec![Vec::new(); old.len()];
    for (i, t) in old.iter().enumerate() {
        let path = t.data_file_path().to_string();
        if !seen.insert(path.clone()) {
            return None;
        }
        live.insert(path, i);
    }
    // Bound total hint material, allowing long chains of small updates.
    let mut remaining = HINT_BYTES;
    for summary in summaries {
        let props = &summary.additional_properties;
        let json = props.get("shirokuma.file-ranges.v2")?;
        remaining = remaining_hint_bytes(remaining, json.len())?;
        if props.get("shirokuma.file-ranges.check")? != &crate::snapshot::range_checksum(json)
            || !props
                .iter()
                .any(|(k, v)| v == "update" && crate::physical::Evidence::parse_key(k).is_some())
        {
            return None;
        }
        let edges: Vec<crate::snapshot::UpdateSpans> = serde_json::from_str(json).ok()?;
        if edges.is_empty() || edges.len() > old.len() {
            return None;
        }
        let mut touched = BTreeSet::new();
        for edge in edges {
            let i = live.remove(&edge.src)?;
            if !touched.insert(i)
                || !seen.insert(edge.dst.clone())
                || old[i].record_count() != Some(edge.rows)
                || edge.spans.is_empty()
                || edge.spans.len() > 256
            {
                return None;
            }
            for (lo, hi) in edge.spans {
                if lo >= hi || hi > edge.rows {
                    return None;
                }
                runs[i].push((usize::try_from(lo).ok()?, usize::try_from(hi).ok()?));
            }
            live.insert(edge.dst, i);
        }
    }
    let mut result = Vec::new();
    for (j, t) in new.iter().enumerate() {
        let i = live.remove(t.data_file_path())?;
        if runs[i].is_empty() || !compatible_pair(&old[i], t) {
            return None;
        }
        runs[i].sort_unstable();
        let (mut start, mut end) = runs[i][0];
        for &(lo, hi) in &runs[i][1..] {
            if lo.saturating_sub(end) < 8192 {
                end = end.max(hi)
            } else {
                result.push((i, j, start, end));
                (start, end) = (lo, hi);
            }
        }
        result.push((i, j, start, end));
    }
    if result.len() > 512 && std::env::var_os("LH_DELTA_COST").is_some() {
        eprintln!("stream limit=merged_ranges ranges={}", result.len());
    }
    // Keep the validated file pairing even when sparse reads exceed the limit.
    Some(result)
}

// Require a bijection over the complete physical diff. Never apply a
// partial mapping, even if only one of the two file lists has changed.
fn file_ranges(
    summary: &iceberg::spec::Summary,
    old: &[FileScanTask],
    new: &[FileScanTask],
) -> Option<Vec<(usize, usize, usize, usize)>> {
    let props = &summary.additional_properties;
    if !(2..=128).contains(&old.len())
        || old.len() != new.len()
        || !props
            .iter()
            .any(|(k, v)| v == "update" && crate::physical::Evidence::parse_key(k).is_some())
    {
        return None;
    }
    let json = props.get("shirokuma.file-ranges.v1")?;
    if json.len() > 65536
        || props.get("shirokuma.file-ranges.check")? != &crate::snapshot::range_checksum(json)
    {
        return None;
    }
    let spans: Vec<(String, String, usize, usize, u64)> = serde_json::from_str(json).ok()?;
    if spans.len() != old.len() {
        return None;
    }
    let mut before = BTreeSet::new();
    let mut after = BTreeSet::new();
    spans
        .into_iter()
        .map(|(src, dst, lo, hi, n)| {
            let i = old.iter().position(|a| a.data_file_path() == src)?;
            let j = new.iter().position(|b| b.data_file_path() == dst)?;
            (before.insert(i)
                && after.insert(j)
                && lo < hi
                && hi as u64 <= n
                && old[i].record_count() == Some(n)
                && compatible_pair(&old[i], &new[j]))
            .then_some((i, j, lo, hi))
        })
        .collect()
}

// Only a managed, row-preserving COMPACT can bypass the physical diff.
// Unknown writers, mixed histories and delete-count mismatches fall back.
fn managed_compaction(summary: &iceberg::spec::Summary) -> bool {
    let props = &summary.additional_properties;
    let count = |key: &str| props.get(key).and_then(|v| v.parse::<u64>().ok());
    summary.operation == iceberg::spec::Operation::Replace
        && count("added-records").is_some_and(|n| Some(n) == count("deleted-records"))
        && !props.contains_key("added-delete-files")
        && props
            .iter()
            .any(|(k, v)| v == "compact" && crate::physical::Evidence::parse_key(k).is_some())
}

pub(crate) async fn evaluate(
    table: Table,
    source: &Binding,
    stream: &StreamBinding,
    policies: &crate::policy::ResolvedPolicies,
    security: &SecurityContext,
) -> Result<StreamOutput> {
    let timer = std::time::Instant::now();
    let metadata = table.metadata();
    if metadata.uuid().to_string() != stream.source_table_uuid {
        return Err(EngineError::new(
            ErrorCode::CatalogVersionChanged,
            "The stream source table was replaced.",
        ));
    }
    let hidden_id = crate::row_identity::field_id(metadata)?.ok_or_else(|| {
        EngineError::unsupported(
            "Streams require a managed table with row identity (the 1A-05 row identifier).",
        )
    })?;
    let schema_id = source
        .schema_id
        .unwrap_or_else(|| metadata.current_schema_id());
    let iceberg_schema = metadata
        .schema_by_id(schema_id)
        .ok_or_else(|| {
            EngineError::new(
                ErrorCode::CatalogVersionChanged,
                "The published schema for the stream source is unavailable.",
            )
        })?
        .clone();
    let hidden_field = iceberg_schema
        .as_struct()
        .fields()
        .iter()
        .find(|f| {
            f.id == hidden_id
                && *f.field_type == Type::Primitive(iceberg::spec::PrimitiveType::String)
        })
        .ok_or_else(|| EngineError::internal("Missing stream row identity field"))?;
    let hidden_name = hidden_field.name.clone();
    let vectors = crate::vector_storage::vectors_from_schema_and_types(
        &iceberg_schema,
        &source.column_types,
    )?;
    let physical_schema =
        crate::vector_storage::arrow_schema_with_vectors(&iceberg_schema, &vectors)?;
    let user = user_schema(
        &physical_schema,
        hidden_id,
        &hidden_name,
        &source.timestamp_zones,
    )?;

    let start = stream.start_snapshot;
    let end = if stream.end_fixed {
        stream.end_snapshot
    } else {
        metadata.current_snapshot_id()
    };
    let chain = snapshot_chain(metadata, start, end)?;

    let reader = SnapshotRead {
        table: &table,
        physical_schema: &physical_schema,
        hidden_id,
        hidden_name: &hidden_name,
        user: &user,
        policies,
        security,
        zones: &source.timestamp_zones,
    };

    let mut out = Vec::new();
    // A managed replace preserves logical rows. Compare through the last
    // logical change, but always publish the actual pinned end below.
    let compared = if policies.is_empty() {
        chain
            .iter()
            .rposition(|id| {
                !metadata
                    .snapshot_by_id(*id)
                    .is_some_and(|s| managed_compaction(s.summary()))
            })
            .map_or(0, |index| index + 1)
    } else {
        chain.len()
    };
    if std::env::var_os("LH_DELTA_COST").is_some() {
        eprintln!(
            "stream snapshots={} compact_tail={}",
            chain.len(),
            skipped_tail(chain.len(), compared, stream.append_only)
        );
    }
    if compared == 0 {
        // No logical changes.
    } else if stream.append_only {
        let initial = reader.read(start).await?;
        let initial_ids: BTreeSet<String> = initial.raw.keys().cloned().collect();
        let mut emitted = BTreeSet::new();
        for id in chain {
            let snapshot = reader.read(Some(id)).await?;
            for (row_id, _) in snapshot.raw {
                if !initial_ids.contains(&row_id)
                    && emitted.insert(row_id.clone())
                    && let Some(values) = snapshot.visible.get(&row_id)
                {
                    out.push(OutputRow {
                        values: values.clone(),
                        action: "INSERT",
                        is_update: false,
                        row_id,
                    });
                }
            }
        }
    } else {
        let chain = &chain[..compared];
        let compare_end = chain.last().copied();
        let mut old = dml::file_tasks_at(&table, start, "read as a stream").await?;
        let mut new = dml::file_tasks_at(&table, compare_end, "read as a stream").await?;
        if policies.is_empty() {
            prune_shared(&mut old, &mut new);
        }
        // Recovery may publish a fence before retrying COMPACT. The fence
        // reuses its parent manifest list. Keep the actual comparison tasks
        // and pinned end, but omit these no-op edges from UPDATE hints.
        let mut chain = chain;
        while let [rest @ .., last] = chain
            && let Some(fence) = metadata.snapshot_by_id(*last)
            && fence.summary().operation == iceberg::spec::Operation::Append
            && fence
                .summary()
                .additional_properties
                .iter()
                .any(|(k, v)| k.starts_with("shirokuma.fence.") && v == "true")
            && let Some(parent) = fence
                .parent_snapshot_id()
                .and_then(|id| metadata.snapshot_by_id(id))
            && parent.manifest_list() == fence.manifest_list()
            && parent.schema_id() == fence.schema_id()
        {
            chain = rest;
        }
        let ranges = if policies.is_empty()
            && source.timestamp_zones.is_empty()
            && within_hint_depth(chain.len())
        {
            let snapshots = chain
                .iter()
                .map(|id| metadata.snapshot_by_id(*id))
                .collect::<Option<Vec<_>>>();
            snapshots
                .and_then(|snaps| combined_ranges(snaps.iter().map(|s| s.summary()), &old, &new))
                .or_else(|| match chain {
                    [id] => metadata
                        .snapshot_by_id(*id)
                        .and_then(|s| file_ranges(s.summary(), &old, &new)),
                    _ => None,
                })
        } else {
            None
        };
        let hint = match (chain, old.as_slice(), new.as_slice()) {
            ([id], [a], [b])
                if policies.is_empty()
                    && source.timestamp_zones.is_empty()
                    && compatible_pair(a, b) =>
            {
                metadata
                    .snapshot_by_id(*id)
                    .and_then(|s| update_range(s.summary()))
            }
            _ => None,
        };
        let (initial, end_rows) = if let Some((lo, hi, n)) = hint
            && old[0].record_count() == Some(n as u64)
            && hi - lo < n
        {
            if std::env::var_os("LH_DELTA_COST").is_some() {
                eprintln!(
                    "stream rows=indexed positions={} end={hi} total={n}",
                    hi - lo
                );
            }
            let span = [(lo, hi)];
            futures::try_join!(
                reader.read_interval(old.remove(0), &span),
                reader.read_interval(new.remove(0), &span)
            )?
        } else if let Some(groups) = ranges.as_ref().filter(|v| v.len() > 512) {
            // Only a verified chain of managed order-preserving UPDATEs can
            // establish these pairs. Cross-file moves still use global diff.
            if std::env::var_os("LH_DELTA_COST").is_some() {
                eprintln!(
                    "stream full snapshots={} old_files={} new_files={} paired=true",
                    chain.len(),
                    old.len(),
                    new.len()
                );
            }
            for group in groups.chunk_by(|a, b| a.0 == b.0 && a.1 == b.1) {
                let (i, j, _, _) = group[0];
                let before = reader.read_tasks(vec![old[i].clone()]).await?;
                let after = reader.read_tasks(vec![new[j].clone()]).await?;
                reader.indexed_diff(&before, &after, &mut out)?;
            }
            (Vec::new(), Vec::new())
        } else if let Some(ranges) = ranges {
            if std::env::var_os("LH_DELTA_COST").is_some() {
                eprintln!(
                    "stream indexed files={} positions={} snapshots={} ranges={}",
                    old.len(),
                    ranges.iter().map(|(_, _, lo, hi)| hi - lo).sum::<usize>(),
                    chain.len(),
                    ranges.len()
                );
            }
            let (mut before, mut after) = (Vec::new(), Vec::new());
            for group in ranges.chunk_by(|a, b| a.0 == b.0 && a.1 == b.1) {
                let (i, j, _, _) = group[0];
                let spans: Vec<_> = group.iter().map(|&(_, _, lo, hi)| (lo, hi)).collect();
                let (a, b) = futures::try_join!(
                    reader.read_interval(old[i].clone(), &spans),
                    reader.read_interval(new[j].clone(), &spans)
                )?;
                before.extend(a);
                after.extend(b);
            }
            (before, after)
        } else {
            if std::env::var_os("LH_DELTA_COST").is_some() {
                eprintln!(
                    "stream full snapshots={} old_files={} new_files={} depth_exceeded={}",
                    chain.len(),
                    old.len(),
                    new.len(),
                    chain.len() > MAX_HINT_DEPTH
                );
            }
            (reader.read_tasks(old).await?, reader.read_tasks(new).await?)
        };
        if policies.is_empty() && source.timestamp_zones.is_empty() {
            reader.indexed_diff(&initial, &end_rows, &mut out)?;
        } else {
            let initial = reader.decode(initial).await?;
            let end_rows = reader.decode(end_rows).await?;
            let mut ids: BTreeSet<String> = initial.raw.keys().cloned().collect();
            ids.extend(end_rows.raw.keys().cloned());
            for row_id in ids {
                match (
                    initial.raw.get(&row_id),
                    end_rows.raw.get(&row_id),
                    initial.visible.get(&row_id),
                    end_rows.visible.get(&row_id),
                ) {
                    (None, Some(_), _, Some(new)) => out.push(OutputRow {
                        values: new.clone(),
                        action: "INSERT",
                        is_update: false,
                        row_id,
                    }),
                    (Some(_), None, Some(old), _) => out.push(OutputRow {
                        values: old.clone(),
                        action: "DELETE",
                        is_update: false,
                        row_id,
                    }),
                    (Some(old_raw), Some(new_raw), Some(old), Some(new)) if old_raw != new_raw => {
                        out.push(OutputRow {
                            values: old.clone(),
                            action: "DELETE",
                            is_update: true,
                            row_id: row_id.clone(),
                        });
                        out.push(OutputRow {
                            values: new.clone(),
                            action: "INSERT",
                            is_update: true,
                            row_id,
                        });
                    }
                    // Only one side is visible: do not reveal the invisible side's existence.
                    (Some(_), Some(_), Some(old), None) => out.push(OutputRow {
                        values: old.clone(),
                        action: "DELETE",
                        is_update: false,
                        row_id,
                    }),
                    (Some(_), Some(_), None, Some(new)) => out.push(OutputRow {
                        values: new.clone(),
                        action: "INSERT",
                        is_update: false,
                        row_id,
                    }),
                    _ => {}
                }
            }
        }
    }

    let mut fields: Vec<Arc<Field>> = user.fields().iter().cloned().collect();
    let user_columns = fields.len();
    fields.push(Arc::new(Field::new(ACTION, DataType::Utf8, false)));
    fields.push(Arc::new(Field::new(ISUPDATE, DataType::Boolean, false)));
    fields.push(Arc::new(Field::new(ROW_ID, DataType::Utf8, false)));
    let schema = Arc::new(ArrowSchema::new(fields));
    let batch = if out.is_empty() {
        RecordBatch::new_empty(Arc::clone(&schema))
    } else {
        let mut columns: Vec<ArrayRef> = Vec::with_capacity(user.fields().len() + 3);
        for (i, field) in user.fields().iter().enumerate() {
            let array = ScalarValue::iter_to_array(out.iter().map(|r| r.values[i].clone()))?;
            let array = if array.data_type() == field.data_type() {
                array
            } else {
                cast_with_options(
                    &array,
                    field.data_type(),
                    &CastOptions {
                        safe: false,
                        ..Default::default()
                    },
                )?
            };
            columns.push(array);
        }
        columns.push(Arc::new(StringArray::from(
            out.iter().map(|r| r.action).collect::<Vec<_>>(),
        )));
        columns.push(Arc::new(BooleanArray::from(
            out.iter().map(|r| r.is_update).collect::<Vec<_>>(),
        )));
        columns.push(Arc::new(StringArray::from(
            out.iter().map(|r| r.row_id.clone()).collect::<Vec<_>>(),
        )));
        RecordBatch::try_new(Arc::clone(&schema), columns)?
    };
    if std::env::var_os("LH_DELTA_COST").is_some() {
        eprintln!(
            "stream rows={} us={}",
            batch.num_rows(),
            timer.elapsed().as_micros()
        );
    }
    Ok(StreamOutput {
        schema,
        batches: vec![batch],
        end_snapshot: end,
        user_columns,
    })
}

struct RewriteHasData<'a> {
    values: &'a BTreeMap<String, bool>,
}

fn has_data_literal(args: &FunctionArguments) -> Option<String> {
    let FunctionArguments::List(list) = args else {
        return None;
    };
    if list.args.len() != 1 {
        return None;
    }
    let FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::Value(v))) = &list.args[0] else {
        return None;
    };
    match &v.value {
        ast::Value::SingleQuotedString(s) => Some(s.clone()),
        _ => None,
    }
}

impl datafusion::sql::sqlparser::ast::VisitorMut for RewriteHasData<'_> {
    type Break = EngineError;

    fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<Self::Break> {
        if let Expr::Function(f) = expr {
            let name = match f.name.0.as_slice() {
                [ast::ObjectNamePart::Identifier(i)] => i.value.as_str(),
                _ => return ControlFlow::Continue(()),
            };
            if name.eq_ignore_ascii_case("SYSTEM$STREAM_HAS_DATA") {
                let Some(arg) = has_data_literal(&f.args) else {
                    return ControlFlow::Break(EngineError::syntax(
                        "SYSTEM$STREAM_HAS_DATA expects a stream name string",
                    ));
                };
                let Some(value) = self.values.get(&arg) else {
                    return ControlFlow::Break(EngineError::internal(
                        "Unbound stream in SYSTEM$STREAM_HAS_DATA",
                    ));
                };
                *expr = Expr::value(ast::Value::Boolean(*value));
            }
        }
        ControlFlow::Continue(())
    }
}

pub(crate) fn rewrite_has_data(
    stmt: &mut DFStatement,
    values: &BTreeMap<String, bool>,
) -> Result<()> {
    if let DFStatement::Statement(s) = stmt {
        let mut v = RewriteHasData { values };
        match s.visit(&mut v) {
            ControlFlow::Continue(()) => {}
            ControlFlow::Break(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use iceberg::spec::{DataFileFormat, Schema};

    #[test]
    fn long_history_budget_is_inclusive_and_never_wraps() {
        assert!(!within_hint_depth(0));
        assert!(within_hint_depth(65));
        assert!(within_hint_depth(4096));
        assert!(!within_hint_depth(4097));
        assert_eq!(remaining_hint_bytes(HINT_BYTES, 65537), None);
        let remaining = (0..128).try_fold(HINT_BYTES, |n, _| remaining_hint_bytes(n, 32768));
        assert_eq!(remaining, Some(0));
        assert_eq!(remaining_hint_bytes(remaining.unwrap(), 1), None);
    }

    #[test]
    fn ignore_empty_groups_and_spans() {
        let (groups, _) = span_selection([5, 0, 5, 5].into_iter(), &[(4, 7), (11, 11)]);
        assert_eq!(groups, [0, 2]);
    }

    #[test]
    fn mixed_append_history_reads_the_tail() {
        assert_eq!(skipped_tail(62, 61, true), 0);
        assert_eq!(skipped_tail(62, 61, false), 1);
        assert_eq!(skipped_tail(2, 0, true), 2);
    }

    #[test]
    fn projected_and_fallback_spans_match_across_skipped_groups() {
        use datafusion::arrow::array::Int32Array;
        use datafusion::parquet::{
            arrow::{ArrowWriter, arrow_reader::ParquetRecordBatchReaderBuilder},
            file::properties::WriterProperties,
        };
        let field = Field::new("id", DataType::Int32, false)
            .with_metadata([(FIELD_ID_KEY.into(), "1".into())].into());
        let data = RecordBatch::try_new(
            Arc::new(ArrowSchema::new(vec![field])),
            vec![Arc::new(Int32Array::from_iter_values(0..40000))],
        )
        .unwrap();
        let props = WriterProperties::builder()
            .set_max_row_group_row_count(Some(10000))
            .build();
        let mut w = ArrowWriter::try_new(Vec::new(), data.schema(), Some(props)).unwrap();
        w.write(&data).unwrap();
        let builder =
            ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(w.into_inner().unwrap()))
                .unwrap();
        let spans = [(0, 1), (29999, 30002), (39999, 40000)];
        let (groups, selection) = span_selection(
            builder
                .metadata()
                .row_groups()
                .iter()
                .map(|g| g.num_rows() as usize),
            &spans,
        );
        assert_eq!(groups, [0, 2, 3]);
        let projected = builder
            .with_row_groups(groups)
            .with_row_selection(selection)
            .build()
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap();
        let mut fallback = vec![];
        for offset in (0..40000).step_by(5000) {
            span_slices(
                &data.slice(offset, 5000),
                offset,
                &spans,
                &data.schema(),
                &mut fallback,
            )
            .unwrap();
        }
        for batches in [projected, fallback] {
            let actual =
                datafusion::arrow::compute::concat_batches(&data.schema(), &batches).unwrap();
            assert_eq!(
                actual
                    .column(0)
                    .as_any()
                    .downcast_ref::<Int32Array>()
                    .unwrap()
                    .values()
                    .as_ref(),
                &[0, 29999, 30000, 30001, 39999]
            );
        }
    }

    #[test]
    fn compact_requires_managed_replace_and_matching_counts() {
        use iceberg::spec::{Operation, Summary};
        let mut s = Summary {
            operation: Operation::Replace,
            additional_properties: [
                ("added-records".to_string(), "15".to_string()),
                ("deleted-records".to_string(), "15".to_string()),
            ]
            .into(),
        };
        assert!(!managed_compaction(&s));
        let key = format!("shirokuma.op.{:032x}.0", 4);
        s.additional_properties.insert(key, "compact".into());
        assert!(managed_compaction(&s));
        s.operation = Operation::Overwrite;
        assert!(!managed_compaction(&s));
        s.operation = Operation::Replace;
        s.additional_properties
            .insert("added-delete-files".into(), "1".into());
        assert!(!managed_compaction(&s));
        s.additional_properties.remove("added-delete-files");
        s.additional_properties
            .insert("deleted-records".into(), "16".into());
        assert!(!managed_compaction(&s));
        s.additional_properties.clear();
        assert!(!managed_compaction(&s));
    }

    #[test]
    fn modified_file_ranges_fall_back() {
        use iceberg::spec::{Operation, Summary};
        let task = |path: &str| {
            FileScanTask::builder()
                .with_file_size_in_bytes(42)
                .with_start(0)
                .with_length(42)
                .with_record_count(Some(10))
                .with_data_file_path(path.to_string())
                .with_data_file_format(DataFileFormat::Parquet)
                .with_schema(Arc::new(Schema::builder().build().unwrap()))
                .with_project_field_ids(vec![])
                .with_case_sensitive(true)
                .build()
                .unwrap()
        };
        let old = [task("a"), task("b")];
        let new = [task("d"), task("c")];
        let edge = |src: &str, dst: &str, lo| {
            let json = serde_json::to_string(&[crate::snapshot::UpdateSpans::collect(
                src.into(),
                dst.into(),
                10,
                std::iter::once(lo),
            )])
            .unwrap();
            Summary {
                operation: Operation::Overwrite,
                additional_properties: [
                    (format!("shirokuma.op.{:032x}.0", 4), "update".into()),
                    (
                        "shirokuma.file-ranges.check".into(),
                        crate::snapshot::range_checksum(&json),
                    ),
                    ("shirokuma.file-ranges.v2".into(), json),
                ]
                .into(),
            }
        };
        // Valid linked summaries at exactly 4 MiB, then one more byte.
        // Recompute the checksum so only the cumulative budget rejects it.
        let padded = |n: usize, size: usize| {
            let mut s = edge(&n.to_string(), &(n + 1).to_string(), 1);
            let props = &mut s.additional_properties;
            let json = props.get_mut("shirokuma.file-ranges.v2").unwrap();
            json.push_str(&" ".repeat(size - json.len()));
            let check = crate::snapshot::range_checksum(json);
            props.insert("shirokuma.file-ranges.check".into(), check);
            s
        };
        let mut linked: Vec<_> = (0..128).map(|i| padded(i, 32768)).collect();
        let check = |chain: &[Summary]| combined_ranges(chain.iter(), &[task("0")], &[task("128")]);
        assert_eq!(check(&linked), Some(vec![(0, 0, 1, 2)]));
        linked[127] = padded(127, 32769);
        assert_eq!(check(&linked), None);
        let mut history = [edge("a", "e", 1), edge("b", "d", 3), edge("e", "c", 1)];
        assert_eq!(
            combined_ranges(history.iter(), &old, &new),
            Some(vec![(1, 0, 3, 4), (0, 1, 1, 2)])
        );
        assert!(combined_ranges(history.iter().skip(1), &old, &new).is_none());
        history[1]
            .additional_properties
            .remove("shirokuma.file-ranges.check");
        assert!(combined_ranges(history.iter(), &old, &new).is_none());
        let json = r#"[["a","c",1,2,10],["b","d",3,4,10]]"#;
        let mut s = Summary {
            operation: Operation::Overwrite,
            additional_properties: [
                (format!("shirokuma.op.{:032x}.0", 4), "update".into()),
                ("shirokuma.file-ranges.v1".into(), json.into()),
                (
                    "shirokuma.file-ranges.check".into(),
                    crate::snapshot::range_checksum(json),
                ),
            ]
            .into(),
        };
        assert_eq!(
            file_ranges(&s, &old, &new),
            Some(vec![(0, 1, 1, 2), (1, 0, 3, 4)])
        );
        s.additional_properties.insert(
            "shirokuma.file-ranges.v1".into(),
            json.replace("1,2", "2,3"),
        );
        assert!(file_ranges(&s, &old, &new).is_none());
    }

    #[test]
    fn common_files_require_matching_projections() {
        let task = |id: usize, col| {
            FileScanTask::builder()
                .with_file_size_in_bytes(42)
                .with_start(0)
                .with_length(42)
                .with_record_count(Some(2))
                .with_data_file_path(format!("data/{id}.parquet"))
                .with_data_file_format(DataFileFormat::Parquet)
                .with_schema(Arc::new(Schema::builder().build().unwrap()))
                .with_project_field_ids(vec![col])
                .with_case_sensitive(true)
                .build()
                .unwrap()
        };
        let mut old: Vec<_> = (0..200).map(|i| task(i, 1)).collect();
        let mut new: Vec<_> = (1..201).map(|i| task(i, 1)).collect();
        new[0] = task(1, 2);
        prune_shared(&mut old, &mut new);
        assert_eq!(old.len(), 2);
        assert_eq!(new.len(), 2);
        assert_eq!(old[0].data_file_path(), "data/0.parquet");
        assert_eq!(new[0].data_file_path(), "data/1.parquet");
        assert_eq!(new[1].data_file_path(), "data/200.parquet");
    }
}
