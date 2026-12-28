//! Reduce the fact side of grouped inner equijoins. Re-aggregate after the
//! join: matching dimension rows need not be unique (or even exist).
use std::sync::Arc;

use datafusion::arrow::datatypes::DataType;
use datafusion::common::tree_node::{Transformed, TreeNode};
use datafusion::common::{Column, Result};
use datafusion::functions_aggregate::{
    count::count_udaf,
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
                && let Some(replacement) = split(a)
            {
                return Ok(Transformed::yes(replacement));
            }
            Ok(Transformed::no(node))
        })?
        .data)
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
    let [(left @ Expr::Column(l), Expr::Column(r))] = j.on.as_slice() else {
        return None;
    };
    if l.relation.is_none()
        || r.relation.is_none()
        || j.join_type != JoinType::Inner
        || j.filter.is_some()
        || !a.group_expr.contains(left)
        || a.aggr_expr.is_empty()
    {
        return None;
    }
    let mut keys = vec![];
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
    if keys.is_empty() || keys.len() == a.group_expr.len() {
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
        let part = if Arc::ptr_eq(&f.func, &count_udaf()) {
            match arg {
                Expr::Literal(_, _) => (),
                Expr::Column(c) if c.relation.is_some() => {
                    j.left.schema().index_of_column(c).ok()?;
                }
                _ => return None,
            }
            Expr::AggregateFunction(f)
        } else if Arc::ptr_eq(&f.func, &sum_udaf())
            && matches!(arg, Expr::Column(c) if c.relation.is_some())
        {
            let DataType::Decimal128(1..=18, scale) = arg.get_type(j.left.schema()).ok()? else {
                return None;
            };
            // A partial group may be discarded by the join. Widen before
            // summing so even u64::MAX rows of 18 digits fit the accumulator.
            sum(cast(arg.clone(), DataType::Decimal128(28, scale)))
        } else {
            return None;
        };
        partial.push(part.alias(name.clone()));
        totals.push(sum(Expr::Column(Column::new_unqualified(name))));
    }
    let first = Aggregate::try_new(j.left.clone(), keys, partial).ok()?;
    let joined = Join::try_new(
        Arc::new(LogicalPlan::Aggregate(first)),
        j.right.clone(),
        j.on.clone(),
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
        } else if field.data_type() == &DataType::Int64 {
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
            sql.replace("JOIN", "LEFT JOIN"),
            sql.replace("COUNT(*)", "COUNT(DISTINCT f.amount)"),
            sql.replace("SUM(f.amount)", "AVG(f.amount)"),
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
}
