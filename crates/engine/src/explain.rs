//! `EXPLAIN`・`EXPLAIN ANALYZE` の表示（ADR-0001 §8、仕様書 §8.5）。
//!
//! 境界（ポリシー、Secure View）の内側の情報（演算子、条件、スキャンした行数）を見てよいのは、その境界の
//! 所有者だけ。所有者でなければ、境界の行に「policy applied」とだけ書き、内側の行を出さない。入れ子の境界では、
//! 外側から順に見てよい間だけ内側へ進む。

use std::sync::Arc;

use datafusion::arrow::array::{RecordBatch, StringArray};
use datafusion::arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use datafusion::logical_expr::LogicalPlan;
use datafusion::physical_plan::{ExecutionPlan, displayable, execute_stream};
use datafusion::prelude::SessionContext;

use futures::TryStreamExt;

use crate::barrier::{Barrier, BarrierExec};
use crate::error::Result;

/// 論理プランを1行ずつ描く。見てよくない境界の内側は出さない。
pub fn render_logical(plan: &LogicalPlan) -> Vec<String> {
    let mut out = Vec::new();
    walk_logical(plan, 0, &mut out);
    out
}

fn walk_logical(plan: &LogicalPlan, depth: usize, out: &mut Vec<String>) {
    let indent = "  ".repeat(depth);
    if let Some(b) = Barrier::of(plan) {
        out.push(format!("{indent}{}", b.describe()));
        if !b.visible {
            return;
        }
        walk_logical(&b.input, depth + 1, out);
        return;
    }
    out.push(format!("{indent}{}", plan.display()));
    for input in plan.inputs() {
        walk_logical(input, depth + 1, out);
    }
}

/// 物理プランを、実行した後の行数と一緒に描く。見てよくない境界の内側は出さない。
pub fn render_physical(plan: &Arc<dyn ExecutionPlan>) -> Vec<String> {
    let mut out = Vec::new();
    walk_physical(plan, 0, &mut out);
    out
}

fn walk_physical(plan: &Arc<dyn ExecutionPlan>, depth: usize, out: &mut Vec<String>) {
    // 中断の包み（crate::cancel）は表示しない。
    let plan = crate::cancel::unwrap(plan);
    let indent = "  ".repeat(depth);
    if let Some(b) = plan.downcast_ref::<BarrierExec>() {
        out.push(format!("{indent}{}", b.describe()));
        if !b.visible {
            return;
        }
    } else {
        let line = displayable(plan.as_ref()).one_line().to_string();
        let mut detail = line.trim_end().to_owned();
        if let Some(metrics) = plan.metrics() {
            for (name, value) in [
                ("output_rows", metrics.output_rows()),
                ("elapsed_compute_ns", metrics.elapsed_compute()),
                ("spill_count", metrics.spill_count()),
                ("spilled_bytes", metrics.spilled_bytes()),
                ("spilled_rows", metrics.spilled_rows()),
            ] {
                if let Some(n) = value {
                    detail.push_str(&format!(", {name}={n}"));
                }
            }
        }
        out.push(format!("{indent}{detail}"));
    }
    for child in plan.children() {
        walk_physical(child, depth + 1, out);
    }
}

/// `EXPLAIN [ANALYZE] <文>`。結果は `plan` の1列（1行に1つのノード）。
pub async fn explain(
    ctx: &SessionContext,
    inner_sql: &str,
    analyze: bool,
    format: Option<&str>,
) -> Result<(SchemaRef, Vec<RecordBatch>)> {
    explain_prepared(
        ctx,
        &crate::engine::rewrite_sql(inner_sql)?,
        analyze,
        format,
    )
    .await
}

/// EXPLAIN for an inner statement that was already rewritten with the bound
/// logical type catalog. Re-rewriting it with an empty catalog would lose
/// VARIANT/OBJECT/ARRAY knowledge and change IS_NULL_VALUE/CAST behavior.
pub(crate) async fn explain_prepared(
    ctx: &SessionContext,
    inner_sql: &str,
    analyze: bool,
    format: Option<&str>,
) -> Result<(SchemaRef, Vec<RecordBatch>)> {
    let df = ctx.sql(inner_sql).await?;
    let lines = if analyze {
        let plan = df.create_physical_plan().await?;
        // Drain without retaining the complete query result for profiling.
        let mut stream = execute_stream(Arc::clone(&plan), ctx.task_ctx())?;
        while stream.try_next().await?.is_some() {}
        render_physical(&plan)
    } else {
        let optimized = ctx.state().optimize(df.logical_plan())?;
        render_logical(&optimized)
    };
    let lines = match format.map(str::to_ascii_uppercase).as_deref() {
        None | Some("TEXT") => lines,
        Some("JSON") => vec![serde_json::json!({ "plan": lines }).to_string()],
        _ => {
            return Err(crate::error::EngineError::unsupported(
                "unsupported EXPLAIN format",
            ));
        }
    };
    let schema = Arc::new(Schema::new(vec![Field::new("plan", DataType::Utf8, false)]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![Arc::new(StringArray::from(lines))],
    )?;
    Ok((schema, vec![batch]))
}
