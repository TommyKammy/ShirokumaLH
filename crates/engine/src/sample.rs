//! Row-level Snowflake `SAMPLE (percent)` support.
//!
//! DataFusion's SQL planner ignores `TableFactor::sample`; leaving it in place
//! would return every row for `SAMPLE (0)` and `SAMPLE (10)`. We wrap sampled
//! relations in a row filter generated before planning. Zero and one hundred
//! percent are exact; intermediate percentages use DataFusion's volatile
//! per-row `random()`.

use std::collections::BTreeSet;
use std::ops::ControlFlow;

use datafusion::sql::sqlparser::ast::{
    self, Expr, Ident, ObjectNamePart, Query, Select, SetExpr, TableAlias, TableFactor,
    TableSampleKind, TableSampleUnit, TableWithJoins, Value, VisitMut, VisitorMut,
};
use datafusion::sql::sqlparser::dialect::SnowflakeDialect;
use datafusion::sql::sqlparser::parser::Parser;
use datafusion::sql::sqlparser::tokenizer::Token;

use crate::error::{EngineError, Result};

fn parse_query(sql: &str) -> Result<Query> {
    let mut statements = Parser::parse_sql(&SnowflakeDialect {}, sql)
        .map_err(|_| EngineError::syntax("Invalid SAMPLE wrapper query"))?;
    if statements.len() != 1 {
        return Err(EngineError::syntax("Invalid SAMPLE wrapper query"));
    }
    match statements.remove(0) {
        ast::Statement::Query(q) => Ok(*q),
        _ => Err(EngineError::syntax("Invalid SAMPLE wrapper query")),
    }
}

fn parse_expr(sql: &str) -> Result<Expr> {
    let mut parser = Parser::new(&SnowflakeDialect {})
        .try_with_sql(sql)
        .map_err(|_| EngineError::syntax("Invalid SAMPLE filter"))?;
    let expr = parser
        .parse_expr()
        .map_err(|_| EngineError::syntax("Invalid SAMPLE filter"))?;
    if parser.peek_token().token != Token::EOF {
        return Err(EngineError::syntax("Invalid SAMPLE filter"));
    }
    Ok(expr)
}

fn sample_fraction(kind: TableSampleKind) -> Result<f64> {
    let sample = match kind {
        TableSampleKind::BeforeTableAlias(s) | TableSampleKind::AfterTableAlias(s) => *s,
    };
    if sample.name.is_some()
        || sample.seed.is_some()
        || sample.bucket.is_some()
        || sample.offset.is_some()
    {
        return Err(EngineError::unsupported(
            "SAMPLE supports only a percentage quantity (for example SAMPLE (10)).",
        ));
    }
    let Some(quantity) = sample.quantity else {
        return Err(EngineError::unsupported(
            "SAMPLE requires a percentage quantity (for example SAMPLE (10)).",
        ));
    };
    if matches!(quantity.unit, Some(TableSampleUnit::Rows)) {
        return Err(EngineError::unsupported(
            "SAMPLE (n ROWS) is not supported; specify a percentage.",
        ));
    }
    let fraction = match &quantity.value {
        Expr::Value(value) => match &value.value {
            Value::Number(n, _) => n
                .parse::<f64>()
                .map_err(|_| EngineError::syntax(format!("Invalid SAMPLE percentage '{n}'.")))?,
            _ => {
                return Err(EngineError::unsupported(
                    "SAMPLE percentage must be a numeric literal.",
                ));
            }
        },
        _ => {
            return Err(EngineError::unsupported(
                "SAMPLE percentage must be a numeric literal.",
            ));
        }
    };
    if !fraction.is_finite() || !(0.0..=100.0).contains(&fraction) {
        return Err(EngineError::new(
            crate::error::ErrorCode::InvalidParameterValue,
            "SAMPLE percentage must be between 0 and 100.",
        ));
    }
    Ok(fraction)
}

fn sample_filter(fraction: f64) -> Result<Option<Expr>> {
    if fraction >= 100.0 {
        return Ok(None);
    }
    if fraction <= 0.0 {
        return Ok(Some(parse_expr("FALSE")?));
    }
    let threshold = fraction / 100.0;
    Ok(Some(parse_expr(&format!("random() < {threshold}"))?))
}

fn wrap(
    inner: TableFactor,
    selection: Option<Expr>,
    alias: Option<TableAlias>,
) -> Result<TableFactor> {
    let mut query = parse_query("SELECT * FROM \"__shirokuma_sample_source\" WHERE TRUE")?;
    let SetExpr::Select(select) = query.body.as_mut() else {
        return Err(EngineError::internal("Invalid SAMPLE wrapper template"));
    };
    select.from = vec![TableWithJoins {
        relation: inner,
        joins: Vec::new(),
    }];
    select.selection = selection;
    Ok(TableFactor::Derived {
        lateral: false,
        subquery: Box::new(query),
        alias,
        sample: None,
    })
}

fn object_name_values(name: &ast::ObjectName) -> Option<Vec<String>> {
    let mut out = Vec::with_capacity(name.0.len());
    for part in &name.0 {
        match part {
            ObjectNamePart::Identifier(ident) => out.push(ident.value.clone()),
            ObjectNamePart::Function(_) => return None,
        }
    }
    Some(out)
}

fn last_ident(name: &ast::ObjectName) -> Option<Ident> {
    match name.0.last()? {
        ObjectNamePart::Identifier(ident) => Some(ident.clone()),
        ObjectNamePart::Function(_) => None,
    }
}

#[derive(Clone)]
struct Mapping {
    original: Vec<String>,
    alias: Ident,
}

#[derive(Clone, Default)]
struct Scope {
    defined: BTreeSet<Vec<String>>,
    mappings: Vec<Mapping>,
}

impl Scope {
    fn defines(&self, qualifier: &[String]) -> bool {
        self.defined.iter().any(|defined| {
            defined == qualifier
                || (qualifier.len() <= defined.len()
                    && defined[defined.len() - qualifier.len()..] == *qualifier)
        })
    }
}

struct SampleRewriter {
    scopes: Vec<Scope>,
}

impl SampleRewriter {
    fn process_from(&mut self, select: &mut Select) -> Result<()> {
        let mut scope = Scope::default();
        let mut aliases = BTreeSet::new();
        // First collect already-defined aliases/names in this select.
        let mut defined = BTreeSet::new();
        let handle = |factor: &mut TableFactor,
                      scope: &mut Scope,
                      defined: &mut BTreeSet<Vec<String>>,
                      aliases: &mut BTreeSet<String>|
         -> Result<()> {
            match factor {
                TableFactor::Table {
                    name,
                    alias,
                    args,
                    with_hints,
                    version,
                    with_ordinality,
                    partitions,
                    json_path,
                    sample,
                    index_hints,
                } => {
                    if let Some(parts) = object_name_values(name) {
                        defined.insert(parts.clone());
                        if let Some(last) = parts.last() {
                            defined.insert(vec![last.clone()]);
                        }
                    }
                    if let Some(alias) = alias {
                        defined.insert(vec![alias.name.value.clone()]);
                    }
                    if let Some(kind) = sample.take() {
                        if args.is_some() {
                            return Err(EngineError::unsupported(
                                "SAMPLE on a table function is not supported.",
                            ));
                        }
                        let fraction = sample_fraction(kind)?;
                        let selection = sample_filter(fraction)?;
                        let parts = object_name_values(name)
                            .ok_or_else(|| EngineError::unsupported("Invalid SAMPLE table name"))?;
                        let table_last = last_ident(name)
                            .ok_or_else(|| EngineError::unsupported("Invalid SAMPLE table name"))?;
                        let existing_alias = alias.take();
                        let (outer_alias, mapping) = match existing_alias {
                            Some(alias) => (alias, None),
                            None => {
                                if !aliases.insert(table_last.value.clone()) {
                                    return Err(EngineError::unsupported(
                                        "SAMPLE requires explicit aliases when table names collide.",
                                    ));
                                }
                                let alias = TableAlias {
                                    explicit: false,
                                    name: table_last.clone(),
                                    columns: Vec::new(),
                                    at: None,
                                };
                                (
                                    alias,
                                    Some(Mapping {
                                        original: parts,
                                        alias: table_last,
                                    }),
                                )
                            }
                        };
                        let inner = TableFactor::Table {
                            name: name.clone(),
                            alias: None,
                            args: args.clone(),
                            with_hints: with_hints.clone(),
                            version: version.clone(),
                            with_ordinality: *with_ordinality,
                            partitions: partitions.clone(),
                            json_path: json_path.clone(),
                            sample: None,
                            index_hints: index_hints.clone(),
                        };
                        if let Some(mapping) = mapping {
                            scope.mappings.push(mapping);
                        }
                        *factor = wrap(inner, selection, Some(outer_alias))?;
                    } else if let Some(alias) = alias
                        && !aliases.insert(alias.name.value.clone())
                    {
                        // duplicate explicit aliases are left for the planner to reject
                    }
                }
                TableFactor::Derived {
                    lateral,
                    subquery,
                    alias,
                    sample,
                } => {
                    if let Some(alias) = alias {
                        defined.insert(vec![alias.name.value.clone()]);
                    }
                    if let Some(kind) = sample.take() {
                        if *lateral {
                            return Err(EngineError::unsupported(
                                "SAMPLE on a LATERAL derived table is not supported.",
                            ));
                        }
                        let fraction = sample_fraction(kind)?;
                        let selection = sample_filter(fraction)?;
                        let inner = TableFactor::Derived {
                            lateral: false,
                            subquery: subquery.clone(),
                            alias: None,
                            sample: None,
                        };
                        *factor = wrap(inner, selection, alias.take())?;
                    }
                }
                _ => {}
            }
            Ok(())
        };
        for item in &mut select.from {
            handle(&mut item.relation, &mut scope, &mut defined, &mut aliases)?;
            for join in &mut item.joins {
                handle(&mut join.relation, &mut scope, &mut defined, &mut aliases)?;
            }
        }
        scope.defined = defined;
        self.scopes.push(scope);
        Ok(())
    }

    fn rewrite_qualifier(&self, expr: &mut Expr) {
        let Expr::CompoundIdentifier(parts) = expr else {
            return;
        };
        if parts.len() < 2 {
            return;
        }
        let qualifier: Vec<String> = parts[..parts.len() - 1]
            .iter()
            .map(|i| i.value.clone())
            .collect();
        for (scope_index, scope) in self.scopes.iter().enumerate().rev() {
            // A closer scope that defines this qualifier shadows outer mappings.
            let shadowed = self.scopes[scope_index + 1..]
                .iter()
                .any(|inner| inner.defines(&qualifier));
            if shadowed {
                return;
            }
            for mapping in &scope.mappings {
                if qualifier == mapping.original
                    || (qualifier.len() <= mapping.original.len()
                        && mapping.original[mapping.original.len() - qualifier.len()..]
                            == qualifier[..])
                {
                    if qualifier.len() == 1 && qualifier[0] == mapping.alias.value {
                        return;
                    }
                    *parts = vec![
                        mapping.alias.clone(),
                        parts.last().cloned().expect("column part"),
                    ];
                    return;
                }
            }
        }
    }
}

impl VisitorMut for SampleRewriter {
    type Break = EngineError;

    fn pre_visit_select(&mut self, select: &mut Select) -> ControlFlow<EngineError> {
        if let Err(err) = self.process_from(select) {
            return ControlFlow::Break(err);
        }
        ControlFlow::Continue(())
    }

    fn post_visit_select(&mut self, _select: &mut Select) -> ControlFlow<EngineError> {
        self.scopes.pop();
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<EngineError> {
        self.rewrite_qualifier(expr);
        ControlFlow::Continue(())
    }
}

pub(crate) fn rewrite_statement(stmt: &mut ast::Statement) -> Result<()> {
    let mut rewriter = SampleRewriter { scopes: Vec::new() };
    match stmt.visit(&mut rewriter) {
        ControlFlow::Continue(()) => Ok(()),
        ControlFlow::Break(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use datafusion::arrow::array::{Array, Int64Array, RecordBatch};
    use datafusion::arrow::datatypes::{DataType, Field, Schema};
    use datafusion::datasource::MemTable;
    use datafusion::prelude::SessionContext;
    use std::sync::Arc;

    async fn session() -> SessionContext {
        let ctx = crate::engine::base_session(&crate::SecurityContext::default());
        let schema = Arc::new(Schema::new(vec![
            Field::new("N", DataType::Int64, false),
            Field::new("V", DataType::Utf8, true),
        ]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from_iter_values(0..2000)),
                Arc::new(datafusion::arrow::array::StringArray::from(vec![
                    Some("x");
                    2000
                ])),
            ],
        )
        .unwrap();
        crate::engine::register_provider(
            &ctx,
            "D.S.T",
            Arc::new(MemTable::try_new(schema, vec![vec![batch]]).unwrap()),
        )
        .unwrap();
        ctx
    }

    async fn run(sql: &str) -> Result<i64> {
        let ctx = session().await;
        let stmt = crate::engine::parse_one(sql)?;
        let datafusion::sql::parser::Statement::Statement(mut stmt) = stmt else {
            return Err(EngineError::syntax("expected statement"));
        };
        rewrite_statement(stmt.as_mut())?;
        let batches = ctx
            .sql(&stmt.to_string())
            .await
            .map_err(EngineError::from)?
            .collect()
            .await
            .map_err(EngineError::from)?;
        let mut total = 0i64;
        for batch in batches {
            let arr = batch
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .ok_or_else(|| EngineError::internal("expected COUNT"))?;
            for i in 0..arr.len() {
                if !arr.is_null(i) {
                    total += arr.value(i);
                }
            }
        }
        Ok(total)
    }

    #[tokio::test]
    async fn sample_zero_full_and_intermediate_rows() {
        assert_eq!(
            run("SELECT COUNT(*) AS C FROM D.S.T SAMPLE (0)")
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            run("SELECT COUNT(*) AS C FROM D.S.T SAMPLE (100)")
                .await
                .unwrap(),
            2000
        );
        let sampled = run("SELECT COUNT(*) AS C FROM D.S.T SAMPLE (25)")
            .await
            .unwrap();
        assert!(
            (400..=600).contains(&sampled),
            "SAMPLE (25) returned {sampled}"
        );
        assert_eq!(
            run("SELECT COUNT(D.S.T.N) AS C FROM D.S.T SAMPLE (0)")
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            run("SELECT COUNT(T.N) AS C FROM D.S.T AS T SAMPLE (0)")
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            run("SELECT COUNT(*) AS C FROM (SELECT * FROM D.S.T) AS S SAMPLE (0)")
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            run("SELECT COUNT(*) AS C FROM D.S.T SAMPLE (0) WHERE N >= 0")
                .await
                .unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn sample_unsupported_forms_are_explicit_errors() {
        for sql in [
            "SELECT * FROM D.S.T SAMPLE (10 ROWS)",
            "SELECT * FROM D.S.T SAMPLE (10) SEED (1)",
            "SELECT * FROM D.S.T TABLESAMPLE BERNOULLI (10)",
            "SELECT * FROM D.S.T SAMPLE (N)",
        ] {
            let err = run(sql).await.unwrap_err();
            assert_eq!(
                err.code,
                crate::error::ErrorCode::FeatureNotSupported,
                "{sql}: {err}"
            );
        }
        let err = run("SELECT * FROM D.S.T SAMPLE (101)").await.unwrap_err();
        assert_eq!(
            err.code,
            crate::error::ErrorCode::InvalidParameterValue,
            "{err}"
        );
    }
}
