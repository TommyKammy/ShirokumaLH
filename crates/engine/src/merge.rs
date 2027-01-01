//! Evaluate one guarded source/target join. Only file positions cross from the
//! matched rows to the raw rewrite; unchanged values never come from a mask.
use super::*;
use datafusion::arrow::array::{Array, BooleanArray, UInt32Array, UInt64Array};
use datafusion::arrow::compute::filter_record_batch;
use datafusion::dataframe::DataFrame;
use datafusion::physical_expr::PhysicalExpr;
use datafusion::sql::sqlparser::ast::{
    Expr, Ident, Merge, MergeAction, MergeClauseKind, MergeInsertKind, VisitMut,
};
use std::collections::BTreeSet;

pub(super) fn target_name(m: &Merge) -> Result<&ObjectName> {
    match &m.table {
        TableFactor::Table {
            name,
            alias,
            args: None,
            version: None,
            with_hints,
            partitions,
            sample: None,
            json_path: None,
            with_ordinality: false,
            index_hints,
        } if with_hints.is_empty()
            && partitions.is_empty()
            && index_hints.is_empty()
            && alias.as_ref().is_none_or(|a| a.columns.is_empty()) =>
        {
            Ok(name)
        }
        _ => Err(EngineError::unsupported(
            "MERGE requires a single target table",
        )),
    }
}

enum Action {
    Insert,
    Update,
    Delete,
}

struct Arm {
    action: Action,
    columns: Vec<usize>,
    expressions: Vec<Arc<dyn PhysicalExpr>>,
    hits: dml::Hits,
}

fn column_pos(name: &ObjectName, base: &SchemaRef, alias: Option<&str>) -> Result<usize> {
    let col = match name.0.as_slice() {
        [ObjectNamePart::Identifier(i)] => i,
        [ObjectNamePart::Identifier(t), ObjectNamePart::Identifier(i)]
            if Some(t.value.as_str()) == alias =>
        {
            i
        }
        _ => return Err(EngineError::syntax(format!("Invalid MERGE column {name}"))),
    };
    base.index_of(&col.value)
        .map_err(|_| EngineError::syntax(format!("Unknown MERGE column {name}")))
}

// Plan all branches, including ones with no matches. Evaluate only the selected
// branch on each row, so errors in unevaluated SET/VALUES expressions are inert.
fn arm(
    ctx: &SessionContext,
    df: &DataFrame,
    base: &SchemaRef,
    alias: &str,
    action: &MergeAction,
    formats: &std::collections::BTreeMap<String, String>,
) -> Result<Arm> {
    let mut columns = vec![];
    let mut values: Vec<&Expr> = vec![];
    let action = match action {
        MergeAction::Update(u)
            if u.update_predicate.is_none()
                && u.delete_predicate.is_none()
                && !u.assignments.is_empty() =>
        {
            for a in &u.assignments {
                let AssignmentTarget::ColumnName(name) = &a.target else {
                    return Err(EngineError::unsupported(
                        "MERGE requires single-column assignments",
                    ));
                };
                columns.push(column_pos(name, base, Some(alias))?);
                values.push(&a.value);
            }
            Action::Update
        }
        MergeAction::Delete { .. } => Action::Delete,
        MergeAction::Insert(i) if i.insert_predicate.is_none() => {
            let MergeInsertKind::Values(v) = &i.kind else {
                return Err(EngineError::unsupported("Expected MERGE INSERT VALUES"));
            };
            let [row] = v.rows.as_slice() else {
                return Err(EngineError::syntax("MERGE INSERT requires one VALUES row"));
            };
            values.extend(row.iter());
            if i.columns.is_empty() {
                columns.extend(0..base.fields().len())
            } else {
                for c in &i.columns {
                    columns.push(column_pos(c, base, None)?);
                }
            }
            Action::Insert
        }
        _ => {
            return Err(EngineError::unsupported(
                "Use WHEN ... AND for MERGE conditions",
            ));
        }
    };
    if columns.len() != values.len()
        || columns.iter().collect::<BTreeSet<_>>().len() != columns.len()
    {
        return Err(EngineError::syntax("Duplicate or mismatched MERGE columns"));
    }
    let state = ctx.state();
    let expressions = values
        .into_iter()
        .zip(&columns)
        .map(|(e, p)| {
            let mut value = e.clone();
            if crate::formats::stored_tz(base.field(*p).data_type()) {
                crate::functions::preserve_offset(&mut value)?;
            }
            let expr = df.parse_sql_expr(&value.to_string())?;
            let expr = crate::numeric::rewrite_expr(expr, df.schema(), formats)?;
            // Standalone physical expressions skip the SELECT optimizer.
            // DataFusion's COALESCE requires lowering to CASE. Do only this
            // rewrite, without evaluating constants in unreachable arms.
            use datafusion::common::tree_node::{Transformed, TreeNode};
            use datafusion::logical_expr::simplify::{ExprSimplifyResult, SimplifyContext};
            let expr = expr
                .transform_up(|node| {
                    if let datafusion::logical_expr::Expr::ScalarFunction(f) = &node
                        && f.func.name() == "coalesce"
                        && let ExprSimplifyResult::Simplified(case) = f
                            .func
                            .simplify(f.args.clone(), &SimplifyContext::default())?
                    {
                        return Ok(Transformed::yes(case));
                    }
                    Ok(Transformed::no(node))
                })?
                .data;
            Ok(state.create_physical_expr(expr, df.schema())?)
        })
        .collect::<Result<_>>()?;
    Ok(Arm {
        action,
        columns,
        expressions,
        hits: Default::default(),
    })
}

impl Arm {
    fn evaluate(
        &self,
        ctx: &SessionContext,
        rows: &RecordBatch,
        base: &SchemaRef,
        limits: &[(usize, u32)],
        variants: &[(String, String)],
    ) -> Result<Vec<ArrayRef>> {
        let mut cols = vec![];
        for (expr, &pos) in self.expressions.iter().zip(&self.columns) {
            let value = expr.evaluate(rows)?.into_array(rows.num_rows())?;
            let field = base.field(pos);
            let mut col = if crate::formats::stored_tz(field.data_type()) {
                crate::formats::store_tz(ctx, &value, field.data_type())?
            } else if matches!(field.data_type(), DataType::FixedSizeList(_, _)) {
                crate::vector_storage::coerce_vector_array(&value, field)?
            } else {
                cast_with_options(
                    &value,
                    field.data_type(),
                    &CastOptions {
                        safe: false,
                        ..Default::default()
                    },
                )?
            };
            if let Some((_, kind)) = variants.iter().find(|(n, _)| n == field.name()) {
                col = crate::variant::canonicalize_array(kind, &col)?;
            }
            if let Some((_, limit)) = limits.iter().find(|(i, _)| *i == pos) {
                dml::check_string_length(field.name(), &col, *limit)?;
            }
            cols.push(col);
        }
        Ok(cols)
    }
}

pub(super) fn prepare<'a>(
    resolved: &'a Resolved,
    target: &'a WriteTarget,
    mut m: Merge,
    evidence: Evidence,
    pinned: Vec<(String, PinnedVersion)>,
) -> BoxFuture<'a, Result<PreparedWrite>> {
    Box::pin(async move {
        check_current(target)?;
        if !m.into
            || m.output.is_some()
            || m.clauses.is_empty()
            || !matches!(
                m.source,
                TableFactor::Table { args: None, .. } | TableFactor::Derived { lateral: false, .. }
            )
        {
            return Err(EngineError::unsupported(
                "Expected MERGE INTO table USING table or subquery with WHEN clauses",
            ));
        }
        let name = target_name(&m)?;
        let alias = if let TableFactor::Table { alias: Some(a), .. } = &m.table {
            a.name.value.clone()
        } else {
            let mut parts = Vec::new();
            for p in &name.0 {
                if let ObjectNamePart::Identifier(i) = p {
                    parts.push(i.value.clone());
                }
            }
            let alias = parts
                .last()
                .cloned()
                .ok_or_else(|| EngineError::syntax("Invalid MERGE target"))?;
            let mut v = Requalify {
                target: parts,
                alias: Ident::with_quote('"', alias.clone()),
                depth: 0,
            };
            let _ = m.on.visit(&mut v);
            let _ = m.clauses.visit(&mut v);
            alias
        };
        let table = target.pinned.table();
        let base = datafusion::catalog::TableProvider::schema(&target.pinned);
        let limits = target.bounded_strings()?;
        let tag = uuid::Uuid::now_v7().simple().to_string();
        let hidden = dml::Hidden {
            file: format!("file_{tag}"),
            row: format!("row_{tag}"),
        };
        let scan = format!("target_{tag}");
        let (tasks, raw) =
            dml::RawFiles::for_rewrite(&target.pinned, &target.policies, &hidden).await?;
        let raw = Arc::new(raw);
        let provider = crate::formats::timestamp_view(raw.clone(), &target.timestamp_zones)?;
        let provider = crate::access::AccessProvider::with_skip(
            provider,
            "TABLE",
            target.name.clone(),
            true,
            true,
            vec![hidden.file.clone(), hidden.row.clone()],
        );
        let ctx = resolved
            .session_with_target(&target.name, &scan, provider)
            .await?;
        let mut cases = String::new();
        let mut unconditional = [false; 2];
        for (idx, c) in m.clauses.iter().enumerate() {
            let matched = match (&c.clause_kind, &c.action) {
                (MergeClauseKind::Matched, MergeAction::Update(_) | MergeAction::Delete { .. }) => {
                    true
                }
                (
                    MergeClauseKind::NotMatched | MergeClauseKind::NotMatchedByTarget,
                    MergeAction::Insert(_),
                ) => false,
                _ => return Err(EngineError::unsupported("Unsupported MERGE clause")),
            };
            if unconditional[matched as usize] {
                return Err(EngineError::syntax("Unreachable MERGE clause"));
            }
            unconditional[matched as usize] = c.predicate.is_none();
            let pred = c
                .predicate
                .as_ref()
                .map(|p| format!(" AND ({p})"))
                .unwrap_or_default();
            cases.push_str(&format!(
                " WHEN {}.{} IS {}NULL{pred} THEN {idx}",
                quote_ident(&alias),
                quote_ident(&hidden.file),
                if matched { "NOT " } else { "" }
            ));
        }
        let sql = format!(
            "SELECT *, CAST(CASE {cases} ELSE -1 END AS BIGINT) AS {} FROM {} LEFT JOIN {} AS {} ON ({})",
            quote_ident(&format!("action_{tag}")),
            m.source,
            quote_ident(&scan),
            quote_ident(&alias),
            m.on
        );
        let timer = std::time::Instant::now();
        let df = ctx.sql(&sql).await?;
        // Numeric analysis widens SUM(BIGINT) to DECIMAL(38,0). Bind
        // assignment expressions against that schema, not the parser's
        // provisional Int64. Keep the original plan for file pruning.
        let analyzed = DataFrame::new(ctx.state(), df.clone().into_optimized_plan()?);
        let mut arms = m
            .clauses
            .iter()
            .map(|c| {
                arm(
                    &ctx,
                    &analyzed,
                    &base,
                    &alias,
                    &c.action,
                    &resolved.security.formats,
                )
            })
            .collect::<Result<Vec<_>>>()?;
        let mut modified = std::collections::BTreeSet::new();
        for arm in &arms {
            for pos in &arm.columns {
                if let Some(field) = base.fields().get(*pos) {
                    modified.insert(field.name().clone());
                }
            }
        }
        crate::access::record_modified(&target.name, modified);
        let index = |key: &str| {
            df.schema()
                .index_of_column_by_name(None, key)
                .ok_or_else(|| EngineError::internal("Missing MERGE position"))
        };
        let (file, row) = (index(&hidden.file)?, index(&hidden.row)?);
        let mut seen = BTreeSet::new();
        let mut affected = BTreeSet::new();
        let mut inserted = vec![];
        let mut counts = [0i64; 3];
        let batches = if !resolved.streams.is_empty() && target.policies.is_empty() {
            dml::collect_stream_merge(df, tasks.len() > 1).await?
        } else if tasks.len() > 1 && target.policies.is_empty() {
            dml::collect_merge(df).await?
        } else {
            df.collect().await?
        };
        if !resolved.streams.is_empty() && std::env::var_os("LH_DELTA_COST").is_some() {
            eprintln!("merge_join us={}", timer.elapsed().as_micros());
        }
        for batch in batches {
            let actions = batch
                .column(batch.num_columns() - 1)
                .as_any()
                .downcast_ref::<Int64Array>()
                .ok_or_else(|| EngineError::internal("Invalid MERGE action"))?;
            for (idx, arm) in arms.iter_mut().enumerate() {
                let mask =
                    BooleanArray::from_iter(actions.iter().map(|v| v.map(|n| n == idx as i64)));
                if mask.true_count() == 0 {
                    continue;
                }
                let rows = filter_record_batch(&batch, &mask)?;
                let n = rows.num_rows();
                let values = arm.evaluate(&ctx, &rows, &base, &limits, &target.variants)?;
                if matches!(arm.action, Action::Insert) {
                    let cols = base
                        .fields()
                        .iter()
                        .enumerate()
                        .map(|(i, f)| {
                            arm.columns.iter().position(|&p| p == i).map_or_else(
                                || new_null_array(f.data_type(), n),
                                |k| values[k].clone(),
                            )
                        })
                        .collect::<Vec<_>>();
                    dml::check_required_fields(&base, &cols)?;
                    inserted.push(RecordBatch::try_new(base.clone(), cols)?);
                    counts[0] += n as i64;
                    continue;
                }
                let files = rows
                    .column(file)
                    .as_any()
                    .downcast_ref::<UInt32Array>()
                    .ok_or_else(|| EngineError::internal("Invalid MERGE file"))?;
                let offsets = rows
                    .column(row)
                    .as_any()
                    .downcast_ref::<UInt64Array>()
                    .ok_or_else(|| EngineError::internal("Invalid MERGE offset"))?;
                for i in 0..n {
                    if files.is_null(i) || offsets.is_null(i) {
                        return Err(EngineError::internal("Missing matched MERGE row"));
                    }
                    let key = (files.value(i), offsets.value(i));
                    if !seen.insert(key) {
                        return Err(EngineError::new(
                            ErrorCode::InvalidParameterValue,
                            "More than one source row changes the same MERGE target row",
                        ));
                    }
                    affected.insert(key.0);
                    arm.hits
                        .rows
                        .entry(key.0)
                        .or_default()
                        .insert(key.1, (arm.hits.values.len(), i));
                }
                arm.hits.values.push(values);
                counts[if matches!(arm.action, Action::Update) {
                    1
                } else {
                    2
                }] += n as i64;
            }
        }
        let total = counts.iter().sum();
        let mut change = SnapshotChange {
            streams: resolved.streams.clone(),
            ..Default::default()
        };
        let physical = Arc::new(crate::vector_storage::arrow_schema_with_vectors(
            table.metadata().current_schema().as_ref(),
            target.pinned.vectors(),
        )?);
        let projection = physical_projection(target)?;
        let mut changed = inserted.clone();
        // Bound concurrent rewrites by the largest input. On unknown size or
        // large row counts, avoid overlapping full decoded files.
        let width = affected
            .iter()
            .filter_map(|&i| tasks.get(i as usize))
            .map(|t| match (t.file_size_in_bytes(), t.record_count()) {
                (1..=4_194_304, Some(1..=60_000)) => 4,
                (1..=8_388_608, Some(1..=120_000)) => 2,
                _ => 1,
            })
            .min()
            .unwrap_or(1);
        // Preserve file order and wait for every started write even on failure.
        // join_all alone polls CPU-heavy Parquet encoders on one thread.
        // Keep the existing decoded-file budget and skip task overhead for one file.
        let parallel = width > 1
            && affected.len() > 1
            && tokio::runtime::Handle::try_current().is_ok_and(|runtime| {
                runtime.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread
            });
        let mut work = affected.into_iter().map(|file| {
            let (tasks, raw, physical, arms, projection, evidence) =
                (&tasks, &raw, &physical, &arms, &projection, &evidence);
            async move {
                let mut changed = Vec::new();
                let task = tasks
                    .get(file as usize)
                    .ok_or_else(|| EngineError::internal("Unknown MERGE file"))?;
                let mut batches = raw.rewrite_batches(file, physical).await?;
                let mut deleted = std::collections::BTreeMap::new();
                // Keep offsets stable across arms: apply disjoint updates first, then
                // remove all deleted rows together. Row IDs stay in the physical batch.
                for arm in arms {
                    let Some(hits) = arm.hits.rows.get(&file) else {
                        continue;
                    };
                    if matches!(arm.action, Action::Delete) {
                        deleted.extend(hits);
                        continue;
                    }
                    let cols = arm
                        .columns
                        .iter()
                        .map(|&i| projection[i])
                        .collect::<Vec<_>>();
                    let rewritten =
                        dml::rewrite_file(batches, hits, &arm.hits.values, Some(&cols))?;
                    for b in rewritten.updated {
                        changed.push(b.project(projection)?);
                    }
                    batches = rewritten.kept;
                }
                if !deleted.is_empty() {
                    batches = dml::rewrite_file(batches, &deleted, &[], None)?.kept;
                }
                let added = if parallel {
                    // Dropping the statement also aborts pending writes.
                    let mut tasks = tokio::task::JoinSet::new();
                    let table = table.clone();
                    let evidence = *evidence;
                    tasks.spawn(
                        async move { dml::write_data_files(&table, batches, &evidence).await },
                    );
                    tasks
                        .join_next()
                        .await
                        .expect("one file writer")
                        .map_err(|_| EngineError::internal("MERGE file writer stopped"))??
                } else {
                    dml::write_data_files(table, batches, evidence).await?
                };
                Ok::<_, EngineError>((task.data_file_path().to_string(), added, changed))
            }
        });
        while work.len() > 0 {
            for result in futures::future::join_all(work.by_ref().take(width)).await {
                let (path, added, updated) = result?;
                change.added_data.extend(added);
                change.removed.insert(path);
                changed.extend(updated);
            }
        }
        drop(work);
        dml::check_row_access(
            &resolved.security,
            &target.policies,
            &target.timestamp_zones,
            &base,
            changed,
        )
        .await?;
        if !inserted.is_empty() {
            if let Some(id) = crate::row_identity::field_id(table.metadata())? {
                inserted =
                    crate::row_identity::assign(table.metadata().current_schema(), id, inserted)?;
            }
            change
                .added_data
                .extend(dml::write_data_files(table, inserted, &evidence).await?);
        }
        // Empty changes also need durable evidence for offset recovery.
        let built = if total == 0 && change.streams.is_empty() {
            None
        } else {
            Some(
                crate::snapshot::build_rewrite_commit(table, change, &evidence, "merge", &tasks)
                    .await?,
            )
        };
        let mut w = write_result(
            target,
            evidence,
            built,
            "number of rows affected",
            Some(total),
            pinned,
        );
        w.merge_counts = Some(counts);
        Ok(w)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use datafusion::arrow::array::Int64Array;
    use datafusion::arrow::datatypes::{DataType, Field, Schema};
    use datafusion::datasource::MemTable;

    #[tokio::test]
    async fn merge_assignment_expression_uses_checked_integer_rules() {
        let ctx = crate::engine::base_session(&crate::context::SecurityContext::default());
        let schema = Arc::new(Schema::new(vec![Field::new("N", DataType::Int64, false)]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(Int64Array::from(vec![i64::MAX]))],
        )
        .unwrap();
        ctx.register_table(
            datafusion::sql::TableReference::bare("T"),
            Arc::new(MemTable::try_new(Arc::clone(&schema), vec![vec![batch.clone()]]).unwrap()),
        )
        .unwrap();
        let df = ctx.sql("SELECT N FROM T").await.unwrap();
        let expr = df.parse_sql_expr("N + 1").unwrap();
        let expr = crate::numeric::rewrite_expr(expr, df.schema(), &Default::default()).unwrap();
        let text = expr.to_string();
        assert!(text.contains("shirokuma_checked_add"), "{text}");
        let physical = ctx.state().create_physical_expr(expr, df.schema()).unwrap();
        let err = physical.evaluate(&batch).unwrap_err();
        let err = crate::error::EngineError::from(err);
        assert_eq!(
            err.code,
            crate::error::ErrorCode::NumericValueOutOfRange,
            "{err}"
        );
    }
}
