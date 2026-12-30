//! Reduce the fact side of grouped inner and left equijoins. Re-aggregate after the
//! join: matching dimension rows need not be unique (or even exist).
use std::sync::Arc;

use datafusion::arrow::datatypes::DataType;
use datafusion::common::tree_node::{Transformed, TreeNode};
use datafusion::common::{Column, Result};
use datafusion::functions_aggregate::{
    average::avg_udaf,
    count::count_udaf,
    min_max::{max, max_udaf, min, min_udaf},
    sum::{sum, sum_udaf},
};
use datafusion::logical_expr::{
    Aggregate, Expr, ExprSchemable, Join, JoinType, LogicalPlan, Projection, expr_fn::cast,
};
use datafusion::prelude::{lit, when};

pub(crate) fn optimize(plan: LogicalPlan) -> Result<LogicalPlan> {
    Ok(plan
        .transform_up(|node| {
            if let LogicalPlan::Aggregate(a) = &node
                && let Some(replacement) = split(a).or_else(|| compact_group(a))
            {
                return Ok(Transformed::yes(replacement));
            }
            Ok(Transformed::no(node))
        })?
        .data)
}

// A signed remainder has magnitude strictly smaller than its divisor.
// Narrow only the hash key, then restore the original group field before
// parent expressions see it. Keep aggregate arguments untouched.
fn compact_group(a: &Aggregate) -> Option<LogicalPlan> {
    use datafusion::common::ScalarValue;
    use datafusion::logical_expr::Operator;
    let [e] = a.group_expr.as_slice() else {
        return None;
    };
    let Expr::BinaryExpr(b) = e else {
        return None;
    };
    if b.op != Operator::Modulo || a.schema.field(0).data_type() != &DataType::Int64 {
        return None;
    }
    let Expr::Literal(ScalarValue::Int64(Some(divisor)), _) = b.right.as_ref() else {
        return None;
    };
    if !(1..=i32::MAX as u64 + 1).contains(&divisor.unsigned_abs()) {
        return None;
    }
    // Narrow keys can change hash partitioning and the spill schedule.
    // Keep the original plan when two signed domains at an estimated
    // 128 bytes per group would exceed the configured pool.
    if divisor.unsigned_abs() > (crate::runtime::group_budget() / 256) as u64 {
        return None;
    }
    let key = cast(e.clone(), DataType::Int32).alias("__lh_compact_key");
    let inner = Aggregate::try_new(a.input.clone(), vec![key], a.aggr_expr.clone()).ok()?;
    if inner.schema.fields().len() != a.schema.fields().len() {
        return None;
    }
    let mut fields = inner
        .schema
        .columns()
        .into_iter()
        .map(Expr::Column)
        .collect::<Vec<_>>();
    fields[0] = cast(fields[0].clone(), DataType::Int64).alias(a.schema.field(0).name());
    Some(LogicalPlan::Projection(
        Projection::try_new_with_schema(
            fields,
            Arc::new(LogicalPlan::Aggregate(inner)),
            a.schema.clone(),
        )
        .ok()?,
    ))
}

// A literal arm alone does not imply skew (e.g. WHEN id<0 THEN 0 ELSE id).
// Require a bounded cold domain too. Budget for both signs of the
// remainder, NULL and the hot literal. This is a cost heuristic, not a
// reservation against other concurrent statements.
fn bounded_case(expr: Expr) -> bool {
    use datafusion::common::ScalarValue;
    use datafusion::logical_expr::Operator;
    let Expr::Case(case) = expr.unalias() else {
        return false;
    };
    let [(_, hot)] = case.when_then_expr.as_slice() else {
        return false;
    };
    if !matches!(hot.as_ref(), Expr::Literal(ScalarValue::Int64(Some(_)), _)) {
        return false;
    }
    let Some(mut cold) = case.else_expr.as_deref() else {
        return false;
    };
    if let Expr::BinaryExpr(b) = cold
        && b.op == Operator::Plus
    {
        cold = match (b.left.as_ref(), b.right.as_ref()) {
            (Expr::Literal(_, _), e) | (e, Expr::Literal(_, _)) => e,
            _ => return false,
        };
    }
    // The numeric analyzer lowers BIGINT addition to a checked UDF
    // and inserts an explicit cast around its remainder argument.
    if let Expr::ScalarFunction(f) = cold
        && f.func.name() == "shirokuma_checked_add"
    {
        cold = match f.args.as_slice() {
            [Expr::Literal(_, _), e] | [e, Expr::Literal(_, _)] => e,
            _ => return false,
        };
    }
    if let Expr::Cast(c) = cold
        && c.field.data_type() == &DataType::Int64
    {
        cold = &c.expr;
    }
    let Expr::BinaryExpr(b) = cold else {
        return false;
    };
    let Expr::Literal(ScalarValue::Int64(Some(n)), _) = b.right.as_ref() else {
        return false;
    };
    let limit = crate::runtime::group_budget().min(384 * 1024 * 1024);
    b.op == Operator::Modulo && *n != 0 && n.unsigned_abs() < (limit / 384) as u64
}

// A CASE branch mapping many inputs to one literal is a candidate for
// skew reduction. Inspect only the actual equijoin key through aliases.
fn concentrated(plan: &LogicalPlan, index: usize) -> bool {
    match plan {
        LogicalPlan::SubqueryAlias(a) => concentrated(&a.input, index),
        LogicalPlan::Filter(f) => concentrated(&f.input, index),
        LogicalPlan::Projection(p) => bounded_case(p.expr[index].clone()),
        _ => false,
    }
}

fn split(a: &Aggregate) -> Option<LogicalPlan> {
    // DataFusion commonly removes the unused dimension key with a projection.
    // Only peel a plain selection of qualified columns, never computed values.
    let input = match a.input.as_ref() {
        LogicalPlan::Projection(p)
            if p.expr
                .iter()
                .all(|e| matches!(e, Expr::Column(c) if c.relation.is_some())) =>
        {
            p.input.as_ref()
        }
        other => other,
    };
    let LogicalPlan::Join(j) = input else {
        return None;
    };
    if j.on.is_empty()
        || !matches!(j.join_type, JoinType::Inner | JoinType::Left)
        || j.filter.is_some()
        || a.aggr_expr.is_empty()
    {
        return None;
    }
    // If grouping only by dimension attributes, retain the hidden join
    // key in the partial count and drop it in the final SUM. AVG cannot
    // use this path because different partial counts need weights.
    let mut reversed;
    let mut hidden = false;
    let mut j = j;
    let count_only = matches!(a.aggr_expr.as_slice(), [e] if matches!(
        e.clone().unalias(), Expr::AggregateFunction(f) if Arc::ptr_eq(&f.func, &count_udaf())
        && matches!(f.params.args.as_slice(), [Expr::Literal(v, _)] if !v.is_null())
    ));
    let groups_on = |side: &LogicalPlan| {
        a.group_expr
            .iter()
            .all(|e| matches!(e, Expr::Column(c) if side.schema().index_of_column(c).is_ok()))
    };
    if let [(Expr::Column(l), Expr::Column(r))] = j.on.as_slice()
        && j.join_type == JoinType::Inner
        && !a.group_expr.is_empty()
        && count_only
    {
        if groups_on(&j.left) && concentrated(&j.right, j.right.schema().index_of_column(r).ok()?) {
            reversed = j.clone();
            std::mem::swap(&mut reversed.left, &mut reversed.right);
            reversed.on = vec![(Expr::Column(r.clone()), Expr::Column(l.clone()))];
            j = &reversed;
            hidden = true;
        } else {
            hidden = groups_on(&j.right)
                && concentrated(&j.left, j.left.schema().index_of_column(l).ok()?);
        }
    }
    let mut keys = vec![];
    for (left, right) in &j.on {
        let (Expr::Column(l), Expr::Column(r)) = (left, right) else {
            return None;
        };
        l.relation.as_ref()?;
        r.relation.as_ref()?;
        j.left.schema().index_of_column(l).ok()?;
        j.right.schema().index_of_column(r).ok()?;
        if !a.group_expr.contains(left) {
            if !hidden {
                return None;
            }
            keys.push(left.clone());
        }
    }

    for e in &a.group_expr {
        let Expr::Column(c) = e else {
            return None;
        };
        c.relation.as_ref()?;
        if j.left.schema().index_of_column(c).is_ok() {
            keys.push(e.clone());
        } else {
            j.right.schema().index_of_column(c).ok()?;
        }
    }
    // Right-hand grouping is optional. For a LEFT join an unmatched
    // key contributes its complete partial group once, with NULL right keys.
    if keys.is_empty() {
        return None;
    }
    let mut partial = vec![];
    let mut totals = vec![];
    for (i, expr) in a.aggr_expr.iter().enumerate() {
        let Expr::AggregateFunction(f) = expr.clone().unalias() else {
            return None;
        };
        let p = &f.params;
        if p.distinct || p.filter.is_some() || !p.order_by.is_empty() || p.null_treatment.is_some()
        {
            return None;
        }
        let [arg] = p.args.as_slice() else {
            return None;
        };
        let name = format!("__lh_partial_{i}");
        if j.schema.has_column_with_unqualified_name(&name) {
            return None;
        }
        let mut checked_scale = None;
        let mut combine: fn(Expr) -> Expr = sum;
        let part = if Arc::ptr_eq(&f.func, &count_udaf()) {
            match arg {
                Expr::Literal(_, _) => (),
                Expr::Column(c) if c.relation.is_some() => {
                    j.left.schema().index_of_column(c).ok()?;
                }
                _ => return None,
            }
            Expr::AggregateFunction(f)
        } else if (Arc::ptr_eq(&f.func, &sum_udaf()) || f.func.name() == "lh_decimal_sum")
            && matches!(arg, Expr::Column(c) if c.relation.is_some())
        {
            let DataType::Decimal128(1..=18, scale) = arg.get_type(j.left.schema()).ok()? else {
                return None;
            };
            // A partial group may be discarded by the join. Widen before
            // summing so even u64::MAX rows of 18 digits fit the accumulator.
            if f.func.name() == "lh_decimal_sum" {
                checked_scale = Some(scale);
            }
            sum(cast(arg.clone(), DataType::Decimal128(28, scale)))
        } else if matches!(arg, Expr::Column(c) if c.relation.is_some()) {
            let ty = arg.get_type(j.left.schema()).ok()?;
            if Arc::ptr_eq(&f.func, &avg_udaf()) || f.func.name() == "lh_decimal_avg" {
                // Each output group has exactly one left group: every left
                // join key and every other left grouping column is retained.
                // Duplicate right matches replicate that whole group equally.
                // MAX selects the identical partial AVG, including all-NULL.
                // Allow 20 digits for row count and 4 for AVG scale expansion.
                if !matches!(ty, DataType::Decimal128(1..=14, 0..=14)) {
                    return None;
                }
                combine = max;
            } else if ty.is_integer() || matches!(ty, DataType::Date32 | DataType::Decimal128(..)) {
                combine = if Arc::ptr_eq(&f.func, &min_udaf()) {
                    min
                } else if Arc::ptr_eq(&f.func, &max_udaf()) {
                    max
                } else {
                    return None;
                };
            } else {
                return None;
            }
            Expr::AggregateFunction(f)
        } else {
            return None;
        };
        partial.push(part.alias(name.clone()));
        let col = Expr::Column(Column::new_unqualified(name));
        totals.push(if let Some(scale) = checked_scale {
            crate::numeric::decimal_aggregate(DataType::Decimal128(38, scale), scale, false)
                .call(vec![col])
        } else {
            combine(col)
        });
    }
    let first = Aggregate::try_new(j.left.clone(), keys, partial).ok()?;
    // A mixed batch can retain every fact row. Keep the dimension on
    // DataFusion's build side for the weighted inner join.
    let fact = Arc::new(crate::hot_count::weighted(first, hidden));
    let (left, right, on) = if hidden && matches!(fact.as_ref(), LogicalPlan::Extension(_)) {
        (
            j.right.clone(),
            fact,
            j.on.iter().map(|(l, r)| (r.clone(), l.clone())).collect(),
        )
    } else {
        (fact, j.right.clone(), j.on.clone())
    };
    let joined = Join::try_new(
        left,
        right,
        on,
        None,
        j.join_type,
        j.join_constraint,
        j.null_equality,
        j.null_aware,
    )
    .ok()?;
    let last = Aggregate::try_new(
        Arc::new(LogicalPlan::Join(joined)),
        a.group_expr.clone(),
        totals,
    )
    .ok()?;
    let mut projection = vec![];
    for (i, c) in last.schema.columns().into_iter().enumerate() {
        let col = Expr::Column(c);
        let field = a.schema.field(i);
        projection.push(if i < a.group_expr.len() {
            col
        } else if !field.is_nullable() && field.data_type() == &DataType::Int64 {
            // Preserve the physical NOT NULL field of COUNT as well as its value.
            when(col.clone().is_not_null(), col)
                .otherwise(lit(0i64))
                .ok()?
                .alias(field.name())
        } else {
            cast(col, field.data_type().clone()).alias(field.name())
        });
    }
    Some(LogicalPlan::Projection(
        Projection::try_new_with_schema(
            projection,
            Arc::new(LogicalPlan::Aggregate(last)),
            a.schema.clone(),
        )
        .ok()?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use datafusion::arrow::util::display::array_value_to_string;
    #[tokio::test]
    async fn bounded_remainder_group_preserves_signed_values() {
        let ctx = crate::engine::session(&[]).unwrap();
        for (divisor, compact) in [
            (
                2147483648_i64,
                crate::runtime::group_budget() / 256 >= 2147483648,
            ),
            (2147483649, false),
        ] {
            let df=ctx.sql(&format!("SELECT v%{divisor} AS k,COUNT(*) FROM (VALUES (-2147483647),(2147483647),(NULL),(-2147483647)) t(v) GROUP BY v%{divisor} ORDER BY k NULLS LAST")).await.unwrap();
            let plan = df.clone().into_optimized_plan().unwrap();
            let optimized = optimize(plan.clone()).unwrap();
            assert_eq!(
                optimized
                    .display_indent()
                    .to_string()
                    .contains("__lh_compact_key"),
                compact,
                "{}",
                plan.display_indent()
            );
            let batches = df.collect().await.unwrap();
            assert_eq!(batches[0].schema().fields(), plan.schema().fields());
            let values: Vec<_> = batches
                .iter()
                .flat_map(|b| {
                    (0..b.num_rows()).map(|i| array_value_to_string(b.column(0), i).unwrap())
                })
                .collect();
            assert_eq!(values, ["-2147483647", "2147483647", ""]);
        }
    }
    #[tokio::test]
    async fn skew_count() {
        let ctx = crate::engine::session(&[]).unwrap();
        for sql in [
            "CREATE TABLE sales (id BIGINT, units BIGINT)",
            "INSERT INTO sales VALUES (0,1),(0,1),(1,2),(2,3),(NULL,4)",
        ] {
            ctx.sql(sql).await.unwrap().collect().await.unwrap();
        }
        let sql = "SELECT d.wt, COUNT(*) FROM (SELECT id AS k, units AS wt FROM sales WHERE id<=1) d JOIN (SELECT CASE WHEN id<2 THEN 0 ELSE 1+(id-2)%100 END AS k FROM sales) f ON d.k=f.k GROUP BY d.wt ORDER BY d.wt";
        for cold in ["id", "id%2000000000"] {
            let unbounded = ctx
                .sql(&sql.replace("1+(id-2)%100", cold))
                .await
                .unwrap()
                .into_optimized_plan()
                .unwrap();
            assert!(
                !optimize(unbounded)
                    .unwrap()
                    .display_indent()
                    .to_string()
                    .contains("HotCount")
            );
        }
        let df = ctx.sql(sql).await.unwrap();
        let plan = df.clone().into_optimized_plan().unwrap();
        let optimized = optimize(plan.clone()).unwrap();
        assert!(
            optimized.display_indent().to_string().contains("HotCount"),
            "{}",
            plan.display_indent()
        );
        // The fact input can still contain millions of cold rows. Building
        // on that side exhausted the 384 MiB pool in the 100M-row run.
        let mut checked = false;
        optimized.apply(|node| {
            if let LogicalPlan::Join(join) = node {
                assert!(matches!(join.right.as_ref(), LogicalPlan::Extension(e) if e.node.name()=="HotCount"));
                checked = true;
            }
            Ok(datafusion::common::tree_node::TreeNodeRecursion::Continue)
        }).unwrap();
        assert!(checked);
        let nulls = ctx
            .sql(&sql.replace("COUNT(*)", "COUNT(NULL)"))
            .await
            .unwrap()
            .collect()
            .await
            .unwrap();
        assert_eq!(nulls.iter().map(|b| b.num_rows()).sum::<usize>(), 2);
        for batch in nulls {
            for i in 0..batch.num_rows() {
                assert_eq!(array_value_to_string(batch.column(1), i).unwrap(), "0");
            }
        }
        let batches = df.collect().await.unwrap();
        assert_eq!(batches[0].schema().fields(), plan.schema().fields());
        let values: Vec<_> = batches
            .iter()
            .flat_map(|b| (0..b.num_rows()).map(|i| array_value_to_string(b.column(1), i).unwrap()))
            .collect();
        assert_eq!(values, ["6", "1"]);
    }

    #[tokio::test]
    async fn split_inner_join_preserves_duplicate_keys_nulls_and_schema() {
        let ctx = crate::engine::session(&[]).unwrap();
        for sql in [
            "CREATE TABLE sales (k BIGINT, month_id BIGINT, amount DECIMAL(12,2))",
            "CREATE TABLE departments (k BIGINT, dept VARCHAR)",
            "INSERT INTO sales VALUES (1,3,1.10),(1,3,2.20),(1,3,NULL),(2,3,NULL),(3,4,4.50),(NULL,3,5.60)",
            "INSERT INTO departments VALUES (1,'A'),(1,'A'),(1,'B'),(2,'A'),(NULL,'C')",
        ] {
            ctx.sql(sql).await.unwrap().collect().await.unwrap();
        }
        let sql="SELECT f.k,f.month_id,d.dept,COUNT(*) AS n,COUNT(f.amount) AS nn,SUM(f.amount) AS amt
            FROM sales f JOIN departments d ON f.k=d.k GROUP BY f.k,f.month_id,d.dept ORDER BY f.k,d.dept";
        let df = ctx.sql(sql).await.unwrap();
        let plan = df.clone().into_optimized_plan().unwrap();
        let split = optimize(plan.clone()).unwrap();
        assert!(
            split.display_indent().to_string().contains("__lh_partial_"),
            "{}",
            plan.display_indent_schema()
        );
        assert_eq!(plan.schema(), split.schema());
        // A projection may hide a same-named column on the other input.
        // Never guess the origin of a bare argument, even if the left matches.
        let mut checked = false;
        plan.apply(|node| {
            if let LogicalPlan::Aggregate(a) = node {
                let mut bare = a.clone();
                bare.aggr_expr = vec![sum(Expr::Column(Column::new_unqualified("amount")))];
                assert!(super::split(&bare).is_none());
                checked = true;
            }
            Ok(datafusion::common::tree_node::TreeNodeRecursion::Continue)
        })
        .unwrap();
        assert!(checked);
        let batches = df.collect().await.unwrap();
        assert_eq!(batches[0].schema().fields(), plan.schema().fields());
        let mut all = vec![];
        for b in batches {
            for i in 0..b.num_rows() {
                all.push(
                    b.columns()
                        .iter()
                        .map(|c| array_value_to_string(c, i).unwrap())
                        .collect::<Vec<_>>(),
                );
            }
        }
        assert_eq!(
            all,
            [
                ["1", "3", "A", "6", "4", "6.60"],
                ["1", "3", "B", "3", "2", "3.30"],
                ["2", "3", "A", "1", "0", ""],
            ]
        );
        for other in [
            sql.replace("JOIN", "RIGHT JOIN"),
            sql.replace("JOIN", "FULL JOIN"),
            sql.replace("COUNT(*)", "COUNT(DISTINCT f.amount)"),
            sql.replace("SUM(f.amount)", "AVG(CAST(f.amount AS DOUBLE))"),
            sql.replace("SUM(f.amount)", "MIN(d.k)"),
            sql.replace("COUNT(*)", "COUNT(d.dept)"),
            sql.replace("SUM(f.amount)", "SUM(CAST(f.amount AS DOUBLE))"),
            sql.replace("f.k=d.k", "f.k=d.k AND f.month_id>d.k"),
        ] {
            let before = ctx
                .sql(&other)
                .await
                .unwrap()
                .into_optimized_plan()
                .unwrap();
            let after = optimize(before.clone()).unwrap();
            assert_eq!(before, after, "{other}");
        }
    }
    #[tokio::test]
    async fn unmatched_left_groups_and_fact_only_grouping() {
        let ctx = crate::engine::session(&[]).unwrap();
        for sql in [
            "CREATE TABLE f (k BIGINT, v DECIMAL(10,2))",
            "CREATE TABLE d (k BIGINT, label VARCHAR)",
            "INSERT INTO f VALUES (1,1.00),(1,3.00),(1,NULL),(2,NULL),(NULL,7.00),(NULL,8.00)",
            "INSERT INTO d VALUES (1,'A'),(1,'A'),(1,'B'),(NULL,'X')",
        ] {
            ctx.sql(sql).await.unwrap().collect().await.unwrap();
        }
        for (join, group, expected) in [
            (
                "LEFT JOIN",
                ",d.label",
                vec![
                    "1,A,6,4,8.00,2.000000",
                    "1,B,3,2,4.00,2.000000",
                    "2,,1,0,,",
                    ",,2,2,15.00,7.500000",
                ],
            ),
            (
                "LEFT JOIN",
                "",
                vec!["1,9,6,12.00,2.000000", "2,1,0,,", ",2,2,15.00,7.500000"],
            ),
            ("JOIN", "", vec!["1,9,6,12.00,2.000000"]),
        ] {
            let sql = format!(
                "SELECT f.k{group},COUNT(*),COUNT(f.v),SUM(f.v),AVG(f.v)
                FROM f {join} d ON f.k=d.k GROUP BY f.k{group} ORDER BY f.k NULLS LAST{group}"
            );
            let df = ctx.sql(&sql).await.unwrap();
            let plan = df.clone().into_optimized_plan().unwrap();
            let after = optimize(plan.clone()).unwrap();
            assert!(
                after.display_indent().to_string().contains("__lh_partial_"),
                "{plan:?}"
            );
            assert_eq!(plan.schema(), after.schema());
            let mut actual = vec![];
            for batch in df.collect().await.unwrap() {
                assert_eq!(batch.schema().fields(), plan.schema().fields());
                for i in 0..batch.num_rows() {
                    actual.push(
                        batch
                            .columns()
                            .iter()
                            .map(|c| array_value_to_string(c, i).unwrap())
                            .collect::<Vec<_>>()
                            .join(","),
                    );
                }
            }
            assert_eq!(actual, expected, "{sql}");
        }
    }

    #[tokio::test]
    async fn composite_keys_replicate_whole_decimal_groups() {
        let ctx = crate::engine::session(&[]).unwrap();
        for sql in [
            "CREATE TABLE fact (k BIGINT, m BIGINT, v DECIMAL(12,2), n BIGINT)",
            "CREATE TABLE dim (k BIGINT, m BIGINT, dept VARCHAR)",
            "INSERT INTO fact VALUES (1,1,-1.00,2),(1,1,0.00,NULL),(1,1,0.00,6),(1,1,NULL,3),(1,2,NULL,NULL),(2,2,1.00,3)",
            "INSERT INTO dim VALUES (1,1,'A'),(1,1,'A'),(1,1,'B'),(1,2,'A'),(2,1,'C')",
        ] {
            ctx.sql(sql).await.unwrap().collect().await.unwrap();
        }
        let sql = "SELECT f.k,f.m,d.dept,COUNT(*),AVG(f.v),MIN(f.n),MAX(f.n),MAX(f.v)
            FROM fact f JOIN dim d ON f.k=d.k AND f.m=d.m
            GROUP BY f.k,f.m,d.dept ORDER BY f.m,d.dept";
        let df = ctx.sql(sql).await.unwrap();
        let plan = df.clone().into_optimized_plan().unwrap();
        let split = optimize(plan.clone()).unwrap();
        assert!(
            split.display_indent().to_string().contains("__lh_partial_"),
            "{plan:?}"
        );
        let mut rows = vec![];
        for b in df.collect().await.unwrap() {
            assert_eq!(b.schema().fields(), plan.schema().fields());
            for i in 0..b.num_rows() {
                rows.push(
                    b.columns()
                        .iter()
                        .map(|c| array_value_to_string(c, i).unwrap())
                        .collect::<Vec<_>>(),
                );
            }
        }
        assert_eq!(
            rows,
            [
                ["1", "1", "A", "8", "-0.333333", "2", "6", "0.00"],
                ["1", "1", "B", "4", "-0.333333", "2", "6", "0.00"],
                ["1", "2", "A", "1", "", "", "", ""],
            ]
        );
        let missing = sql
            .replace("f.k,f.m,d.dept", "f.k,d.dept")
            .replace("ORDER BY f.m,d.dept", "ORDER BY d.dept");
        let original = ctx
            .sql(&missing)
            .await
            .unwrap()
            .into_optimized_plan()
            .unwrap();
        assert_eq!(original, optimize(original.clone()).unwrap());
    }
    #[tokio::test]
    async fn decimal_average_precision_boundary_and_date_extrema() {
        let ctx = crate::engine::session(&[]).unwrap();
        for sql in [
            "CREATE TABLE vals (k INT, a DECIMAL(14,2), b DECIMAL(15,2), d DATE)",
            "CREATE TABLE dim (k INT, g INT)",
            "INSERT INTO vals VALUES (1,999999999999.99,1.00,DATE '1969-12-31'),(1,999999999999.98,2.00,DATE '2024-02-29')",
            "INSERT INTO dim VALUES (1,2),(1,2)",
        ] {
            ctx.sql(sql).await.unwrap().collect().await.unwrap();
        }
        let sql = "SELECT v.k,d.g,AVG(v.a),MIN(v.a),MIN(v.d),MAX(v.d)
                   FROM vals v JOIN dim d ON v.k=d.k GROUP BY v.k,d.g";
        for (col, eligible) in [("v.a", true), ("v.b", false)] {
            let df = ctx
                .sql(&sql.replace("AVG(v.a)", &format!("AVG({col})")))
                .await
                .unwrap();
            let orig = df.clone().into_optimized_plan().unwrap();
            let split = optimize(orig.clone()).unwrap();
            assert_eq!(orig != split, eligible);
            let batches = df.collect().await.unwrap();
            let b = &batches[0];
            assert_eq!(b.schema().fields(), orig.schema().fields());
            let metrics = [2, 3, 4, 5].map(|i| array_value_to_string(b.column(i), 0).unwrap());
            let avg = if eligible {
                "999999999999.985000"
            } else {
                "1.500000"
            };
            assert_eq!(
                metrics,
                [avg, "999999999999.98", "1969-12-31", "2024-02-29"]
            );
        }
        ctx.sql("DELETE FROM dim")
            .await
            .unwrap()
            .collect()
            .await
            .unwrap();
        let empty = ctx.sql(sql).await.unwrap().collect().await.unwrap();
        assert!(empty.iter().all(|b| b.num_rows() == 0));
    }
}
