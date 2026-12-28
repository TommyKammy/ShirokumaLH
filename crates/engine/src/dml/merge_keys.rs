//! Bound the target scan of a small MERGE using the actual source rows.
//! Preserve the source, the outer join, and the original match condition.
use super::*;
use datafusion::catalog::streaming::StreamingTable;
use datafusion::common::{Column, ScalarValue, TableReference};
use datafusion::dataframe::DataFrame;
use datafusion::datasource::provider_as_source;
use datafusion::logical_expr::{Join, JoinType, LogicalPlan, LogicalPlanBuilder, Operator};
use datafusion::prelude::lit;
use std::sync::Mutex;

const MAX_KEYS: usize = 32;
const MAX_ROWS: usize = 4096;
const MAX_BYTES: usize = 4 * 1024 * 1024;

fn key(join: &Join) -> Option<(TableReference, usize, Column)> {
    if join.join_type != JoinType::Left || !join.on.is_empty() {
        return None;
    }
    let Expr::BinaryExpr(eq) = join.filter.as_ref()? else {
        return None;
    };
    if eq.op != Operator::Eq {
        return None;
    }
    let (Expr::Column(a), Expr::Column(b)) = (&*eq.left, &*eq.right) else {
        return None;
    };
    let left = join.left.schema();
    let right = join.right.schema();
    let (src, dst) = if left.has_column(a) { (a, b) } else { (b, a) };
    let index = left.index_of_column(src).ok()?;
    let name = left.qualified_field(index).0?;
    if left.iter().any(|(q, _)| q != Some(name)) || left.has_column(dst) || right.has_column(src) {
        return None;
    }
    let ty = left.field(index).data_type();
    if !matches!(ty, DataType::Int32 | DataType::Int64 | DataType::Date32)
        || right.field(right.index_of_column(dst).ok()?).data_type() != ty
    {
        return None;
    }
    Some((name.clone(), index, dst.clone()))
}

// The rest of an oversized source must not be collected or re-executed.
// Only the single MERGE join below may consume this partition.
struct Source {
    schema: SchemaRef,
    stream: Mutex<Option<SendableRecordBatchStream>>,
}

impl std::fmt::Debug for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MergeSource").finish_non_exhaustive()
    }
}

impl PartitionStream for Source {
    fn schema(&self) -> &SchemaRef {
        &self.schema
    }

    fn execute(&self, _: Arc<TaskContext>) -> SendableRecordBatchStream {
        if let Ok(mut guard) = self.stream.lock()
            && let Some(stream) = guard.take()
        {
            return stream;
        }
        let err = DataFusionError::Execution("MERGE source already consumed".into());
        Box::pin(RecordBatchStreamAdapter::new(
            self.schema.clone(),
            futures::stream::once(async { Err(err) }),
        ))
    }
}

/// Collect the generated MERGE projection. Call only for unprotected multi-file targets.
pub async fn collect_merge(df: DataFrame) -> Result<Vec<RecordBatch>> {
    let (state, mut plan) = df.into_parts();
    if let LogicalPlan::Projection(projection) = &mut plan
        && let LogicalPlan::Join(join) = Arc::make_mut(&mut projection.input)
        && let Some((name, index, dst)) = key(join)
    {
        let source = DataFrame::new(state.clone(), join.left.as_ref().clone());
        let mut tail = source.execute_stream().await?;
        let schema = tail.schema();
        let mut prefix = Vec::new();
        let mut keys = Vec::new();
        let (mut rows, mut bytes) = (0, 0);
        let complete = loop {
            let Some(batch) = tail.next().await else {
                break true;
            };
            let batch = batch?;
            if batch.num_rows() == 0 {
                continue;
            }
            rows += batch.num_rows();
            bytes += batch.get_array_memory_size();
            prefix.push(batch);
            if rows > MAX_ROWS || bytes > MAX_BYTES {
                break false;
            }
            let col = prefix.last().unwrap().column(index);
            for row in 0..col.len() {
                if !col.is_null(row) {
                    let value = ScalarValue::try_from_array(col, row)?;
                    if !keys.contains(&value) {
                        keys.push(value);
                    }
                    if keys.len() > MAX_KEYS {
                        break;
                    }
                }
            }
            if keys.len() > MAX_KEYS {
                break false;
            }
        };
        let stream = futures::stream::iter(prefix.into_iter().map(Ok)).chain(tail);
        let part = Source {
            schema: schema.clone(),
            stream: Mutex::new(Some(Box::pin(RecordBatchStreamAdapter::new(
                schema.clone(),
                stream,
            )))),
        };
        let table = StreamingTable::try_new(schema, vec![Arc::new(part)])?;
        join.left = Arc::new(
            LogicalPlanBuilder::scan(name, provider_as_source(Arc::new(table)), None)?.build()?,
        );
        if complete {
            // SQL equality never matches NULL, including NULL = NULL.
            let filter = if keys.is_empty() {
                lit(false)
            } else {
                Expr::Column(dst).in_list(keys.into_iter().map(lit).collect(), false)
            };
            join.right = Arc::new(
                LogicalPlanBuilder::from(join.right.as_ref().clone())
                    .filter(filter)?
                    .build()?,
            );
        }
    }
    Ok(DataFrame::new(state, plan).collect().await?)
}
