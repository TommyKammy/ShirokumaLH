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

struct Key {
    name: TableReference,
    index: usize,
    dst: Column,
    null_safe: bool,
}

fn key(join: &Join, rollup: bool) -> Option<Key> {
    if join.join_type != JoinType::Left || !join.on.is_empty() {
        return None;
    }
    let filter = join.filter.as_ref()?;
    if !rollup
        && let Expr::BinaryExpr(eq) = filter
        && eq.op == Operator::Eq
        && let (Expr::Column(a), Expr::Column(b)) = (&*eq.left, &*eq.right)
    {
        return typed_key(join, a, b, false);
    }
    let mut stack = vec![filter];
    while let Some(expr) = stack.pop() {
        if let Expr::BinaryExpr(and) = expr
            && and.op == Operator::And
        {
            stack.push(&and.right);
            stack.push(&and.left);
        } else if let Some((a, b)) = null_pair(expr)
            && let Some(key) = typed_key(join, a, b, true)
        {
            return Some(key);
        }
    }
    None
}

fn typed_key(join: &Join, a: &Column, b: &Column, null_safe: bool) -> Option<Key> {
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
    Some(Key {
        name: name.clone(),
        index,
        dst: dst.clone(),
        null_safe,
    })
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

async fn prepare_source(
    mut tail: SendableRecordBatchStream,
    index: usize,
    null_safe: bool,
) -> Result<(SendableRecordBatchStream, Option<Vec<ScalarValue>>)> {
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
            if null_safe || !col.is_null(row) {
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
    // A completed stream need not be fused. Drop it here; never poll it again.
    let prefix = futures::stream::iter(prefix.into_iter().map(Ok));
    let stream: SendableRecordBatchStream = if complete {
        drop(tail);
        Box::pin(RecordBatchStreamAdapter::new(schema, prefix))
    } else {
        Box::pin(RecordBatchStreamAdapter::new(schema, prefix.chain(tail)))
    };
    Ok((stream, complete.then_some(keys)))
}

/// Collect the generated MERGE projection. Call only for unprotected multi-file targets.
pub async fn collect_merge(df: DataFrame) -> Result<Vec<RecordBatch>> {
    let (state, mut plan) = df.into_parts();
    if let LogicalPlan::Projection(projection) = &mut plan
        && let LogicalPlan::Join(join) = Arc::make_mut(&mut projection.input)
        && let Some(k) = key(join, false)
    {
        restrict(&state, join, k).await?;
    }
    Ok(DataFrame::new(state, plan).collect().await?)
}

// Only the key/rollup LEFT JOIN inside a stream MERGE. A conjunct of
// (k.col=o.col OR (k.col IS NULL AND o.col IS NULL)) is sufficient even
// for composite keys. Leave the original join and all residuals in place.
fn null_pair(expr: &Expr) -> Option<(&Column, &Column)> {
    let Expr::BinaryExpr(or) = expr else {
        return None;
    };
    if or.op != Operator::Or {
        return None;
    }
    let (Expr::BinaryExpr(eq), Expr::BinaryExpr(and)) = (&*or.left, &*or.right) else {
        return None;
    };
    if eq.op != Operator::Eq || and.op != Operator::And {
        return None;
    }
    let (Expr::Column(a), Expr::Column(b)) = (&*eq.left, &*eq.right) else {
        return None;
    };
    let (Expr::IsNull(x), Expr::IsNull(y)) = (&*and.left, &*and.right) else {
        return None;
    };
    (x == &eq.left && y == &eq.right).then_some((a, b))
}

// Resolve the two uncorrelated AUTO gates before Iceberg plans either
// full-key branch. A false EXISTS as a semi-join can still open every file.
// Only evaluate a fixed SELECT 1 FROM LH_FULL, once for the identical pair.
fn full_gate(node: &LogicalPlan) -> Option<Arc<LogicalPlan>> {
    let LogicalPlan::Filter(f) = node else {
        return None;
    };
    let Expr::Exists(exists) = &f.predicate else {
        return None;
    };
    if exists.negated || !exists.subquery.outer_ref_columns.is_empty() {
        return None;
    }
    let plan = &exists.subquery.subquery;
    let LogicalPlan::Projection(p) = plan.as_ref() else {
        return None;
    };
    let LogicalPlan::SubqueryAlias(a) = p.input.as_ref() else {
        return None;
    };
    if !a.alias.table().eq_ignore_ascii_case("LH_FULL")
        || !matches!(p.expr.as_slice(), [Expr::Literal(_, _)])
    {
        return None;
    }
    Some(plan.clone())
}

async fn resolve_gates(
    state: &datafusion::execution::context::SessionState,
    plan: LogicalPlan,
) -> Result<LogicalPlan> {
    use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
    let mut gates = Vec::new();
    plan.apply(|node| {
        if let Some(gate) = full_gate(node) {
            gates.push(gate);
        }
        Ok(TreeNodeRecursion::Continue)
    })?;
    if gates.len() != 2 {
        return Ok(plan);
    }
    // Share only structurally identical, non-volatile subqueries.
    if gates[0] != gates[1] {
        return Ok(plan);
    }
    let gate = &gates[0];
    let mut volatile = false;
    gate.apply_with_subqueries(|n| {
        volatile |= n.expressions().iter().any(Expr::is_volatile);
        Ok(TreeNodeRecursion::Continue)
    })?;
    if volatile {
        return Ok(plan);
    }
    let rows = DataFrame::new(state.clone(), gate.as_ref().clone())
        .limit(0, Some(1))?
        .collect()
        .await?;
    let enabled = rows.iter().any(|batch| batch.num_rows() > 0);
    Ok(plan
        .transform_down(|mut node| {
            if full_gate(&node).is_some()
                && let LogicalPlan::Filter(f) = &mut node
            {
                f.predicate = lit(enabled);
                return Ok(Transformed::yes(node));
            }
            Ok(Transformed::no(node))
        })?
        .data)
}

pub async fn collect_stream_merge(df: DataFrame, multi_file: bool) -> Result<Vec<RecordBatch>> {
    let (state, mut plan) = df.into_parts();
    if let LogicalPlan::Projection(p) = &mut plan
        && let LogicalPlan::Join(outer) = Arc::make_mut(&mut p.input)
        && let LogicalPlan::SubqueryAlias(src) = Arc::make_mut(&mut outer.left)
        && let LogicalPlan::Projection(p) = Arc::make_mut(&mut src.input)
        && let LogicalPlan::Join(join) = Arc::make_mut(&mut p.input)
        && join.join_type == JoinType::Left
    {
        join.left = Arc::new(resolve_gates(&state, join.left.as_ref().clone()).await?);
        if let LogicalPlan::SubqueryAlias(o) = join.right.as_ref()
            && let LogicalPlan::Projection(proj) = o.input.as_ref()
            && matches!(proj.input.as_ref(), LogicalPlan::Aggregate(_))
            && let Some(k) = key(join, true)
        {
            restrict(&state, join, k).await?;
        }
    }
    let df = DataFrame::new(state, plan);
    if multi_file {
        collect_merge(df).await
    } else {
        Ok(df.collect().await?)
    }
}

async fn restrict(
    state: &datafusion::execution::context::SessionState,
    join: &mut Join,
    k: Key,
) -> Result<()> {
    let Key {
        name: alias,
        index,
        dst,
        null_safe,
    } = k;
    let left = DataFrame::new(state.clone(), join.left.as_ref().clone());
    let (stream, keys) = prepare_source(left.execute_stream().await?, index, null_safe).await?;
    let schema = stream.schema();
    let part = Source {
        schema: schema.clone(),
        stream: Mutex::new(Some(stream)),
    };
    let table = StreamingTable::try_new(schema, vec![Arc::new(part)])?;
    join.left = Arc::new(
        LogicalPlanBuilder::scan(alias, provider_as_source(Arc::new(table)), None)?.build()?,
    );
    if let Some(mut keys) = keys {
        let null = keys.iter().any(ScalarValue::is_null);
        keys.retain(|k| !k.is_null());
        let col = Expr::Column(dst);
        let mut pred = if keys.is_empty() {
            lit(false)
        } else {
            col.clone()
                .in_list(keys.into_iter().map(lit).collect(), false)
        };
        if null {
            pred = pred.or(col.is_null());
        }
        join.right = Arc::new(
            LogicalPlanBuilder::from(join.right.as_ref().clone())
                .filter(pred)?
                .build()?,
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use datafusion::arrow::array::Int32Array;
    use std::task::Poll;

    #[tokio::test]
    async fn complete_input_is_dropped_before_replay_and_never_polled_again() {
        let batch =
            RecordBatch::try_from_iter([("K", Arc::new(Int32Array::from(vec![1, 1])) as ArrayRef)])
                .unwrap();
        let schema = batch.schema();
        let marker = Arc::new(());
        let alive = Arc::downgrade(&marker);
        let mut next = Some(Ok(batch));
        let mut done = false;
        let source = futures::stream::poll_fn(move |_| {
            let _keep_alive = &marker;
            assert!(!done, "source polled after EOF");
            done = next.is_none();
            Poll::Ready(next.take())
        });
        let source = Box::pin(RecordBatchStreamAdapter::new(schema, source));
        let (mut replay, keys) = prepare_source(source, 0, false).await.unwrap();
        assert!(alive.upgrade().is_none());
        assert_eq!(keys, Some(vec![ScalarValue::Int32(Some(1))]));
        assert_eq!(replay.next().await.unwrap().unwrap().num_rows(), 2);
        assert!(replay.next().await.is_none());
    }

    #[tokio::test]
    async fn wide_prefix_keeps_the_tail_without_filtering() {
        use datafusion::arrow::array::StringArray;
        let make = |id: i32, text: &str| {
            RecordBatch::try_from_iter([
                ("K", Arc::new(Int32Array::from(vec![id])) as ArrayRef),
                ("V", Arc::new(StringArray::from(vec![text])) as ArrayRef),
            ])
            .unwrap()
        };
        let first = make(1, &"x".repeat(MAX_BYTES + 1));
        let source = Box::pin(RecordBatchStreamAdapter::new(
            first.schema(),
            futures::stream::iter([Ok(first), Ok(make(2, "last"))]),
        ));
        let (mut replay, keys) = prepare_source(source, 0, false).await.unwrap();
        assert!(keys.is_none());
        for id in [1, 2] {
            let batch = replay.next().await.unwrap().unwrap();
            assert_eq!(
                ScalarValue::try_from_array(batch.column(0), 0).unwrap(),
                ScalarValue::Int32(Some(id))
            );
        }
        assert!(replay.next().await.is_none());
    }

    #[test]
    fn require_exact_null_safe_equality() {
        let a = Expr::Column(Column::from_name("a"));
        let b = Expr::Column(Column::from_name("b"));
        let eq = a.clone().eq(b.clone());
        assert!(null_pair(&eq.clone().or(a.clone().is_null().and(b.clone().is_null()))).is_some());
        assert!(null_pair(&eq.clone().or(a.clone().is_null().and(a.is_null()))).is_none());
        assert!(null_pair(&eq.or(b.is_null())).is_none());
    }

    #[tokio::test]
    async fn preserve_null_keys_and_abandon_incomplete_filters() {
        for n in [1, MAX_KEYS, MAX_KEYS + 1] {
            let values = std::iter::once(None)
                .chain((1..n).map(|i| Some(i as i32)))
                .collect::<Vec<_>>();
            let batch =
                RecordBatch::try_from_iter([("k", Arc::new(Int32Array::from(values)) as ArrayRef)])
                    .unwrap();
            let input = Box::pin(RecordBatchStreamAdapter::new(
                batch.schema(),
                futures::stream::iter([Ok(batch.clone())]),
            ));
            let (mut replay, keys) = prepare_source(input, 0, true).await.unwrap();
            if n <= MAX_KEYS {
                let keys = keys.unwrap();
                assert_eq!(keys.len(), n);
                assert!(keys[0].is_null());
            } else {
                assert!(keys.is_none());
            }
            assert_eq!(replay.next().await.unwrap().unwrap(), batch);
            assert!(replay.next().await.is_none());
        }
    }

    #[tokio::test]
    async fn equal_auto_gates_resolve_for_both_branches() {
        let ctx = datafusion::prelude::SessionContext::new();
        let sql = "WITH lh_full AS (SELECT 1 AS x WHERE false)
            SELECT 1 AS k WHERE EXISTS(SELECT 1 FROM lh_full)
            UNION ALL SELECT 2 AS k WHERE EXISTS(SELECT 1 FROM lh_full)";
        for (cond, n) in [("true", 2), ("false", 0)] {
            let df = ctx.sql(&sql.replace("false", cond)).await.unwrap();
            let (state, plan) = df.into_parts();
            let resolved = resolve_gates(&state, plan).await.unwrap();
            assert!(
                !resolved
                    .display_indent()
                    .to_string()
                    .to_uppercase()
                    .contains("EXISTS")
            );
            let batches = DataFrame::new(state, resolved).collect().await.unwrap();
            assert_eq!(batches.iter().map(RecordBatch::num_rows).sum::<usize>(), n);
        }
    }

    #[tokio::test]
    async fn prefer_a_supported_key_inside_a_composite_null_safe_join() {
        let ctx = datafusion::prelude::SessionContext::new();
        let sql = "SELECT a.k FROM (SELECT 'books' AS s, 42 AS k) a LEFT JOIN
            (SELECT 'books' AS s, 42 AS k) b ON
            (a.s=b.s OR (a.s IS NULL AND b.s IS NULL)) AND
            (b.k=a.k OR (b.k IS NULL AND a.k IS NULL))";
        let (_, plan) = ctx.sql(sql).await.unwrap().into_parts();
        let LogicalPlan::Projection(p) = plan else {
            panic!()
        };
        let LogicalPlan::Join(j) = p.input.as_ref() else {
            panic!()
        };
        for rollup in [false, true] {
            let k = key(j, rollup).unwrap();
            assert!(k.null_safe);
            assert_eq!(k.index, 1);
            assert_eq!(k.dst.name, "k");
            assert_eq!(k.dst.relation.unwrap().table(), "b");
        }
    }

    #[tokio::test]
    async fn distinct_exists_subqueries_keep_their_own_results() {
        let ctx = datafusion::prelude::SessionContext::new();
        let sql = "SELECT 1 AS k WHERE EXISTS(SELECT 1 FROM (SELECT 1 WHERE false) lh_full)
          UNION ALL SELECT 2 AS k WHERE EXISTS(SELECT 1 FROM (SELECT 1 WHERE true) lh_full)";
        let (state, plan) = ctx.sql(sql).await.unwrap().into_parts();
        let resolved = resolve_gates(&state, plan.clone()).await.unwrap();
        assert_eq!(resolved, plan);
    }
}
