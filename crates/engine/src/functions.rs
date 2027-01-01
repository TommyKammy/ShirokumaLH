//! Snowflake SQL scalar/aggregate function contracts for stage 3A-05.
//!
//! - `DECODE`, `IFF`, `DATEADD`, `DATEDIFF`, `LISTAGG`, `RLIKE`
//! - private function names avoid collisions with DataFusion built-ins
//!   (notably binary `decode(binary, 'hex')` used by internal history views)
//! - NULL propagation, return types, argument validation and explicit errors

use std::cmp::Ordering;
use std::collections::HashSet;
use std::ops::ControlFlow;
use std::sync::Arc;

use chrono::{Datelike, Duration, NaiveDate, NaiveDateTime, TimeZone, Utc};
use datafusion::arrow::array::timezone::Tz;
use datafusion::arrow::array::{
    Array, ArrayRef, Int64Array, ListArray, StringArray, new_empty_array,
};
use datafusion::arrow::compute::{CastOptions, SortOptions, cast_with_options};
use datafusion::arrow::datatypes::{DataType, Field, TimeUnit};
use datafusion::common::utils::{SingleRowListArrayBuilder, compare_rows};
use datafusion::common::{Result as DFResult, ScalarValue};
use datafusion::error::DataFusionError;
use datafusion::logical_expr::function::{AccumulatorArgs, StateFieldsArgs};
use datafusion::logical_expr::utils::{AggregateOrderSensitivity, format_state_name};
use datafusion::logical_expr::{
    Accumulator, AggregateUDF, AggregateUDFImpl, ColumnarValue, ScalarFunctionArgs, ScalarUDF,
    ScalarUDFImpl, Signature, TypeSignature, Volatility,
};
use datafusion::physical_expr::expressions::Literal;
use datafusion::prelude::SessionContext;
use datafusion::sql::sqlparser::ast::{
    self, Expr, Function, FunctionArg, FunctionArgExpr, FunctionArgumentClause, FunctionArguments,
    Ident, ObjectName, ObjectNamePart, Value, VisitMut, VisitorMut,
};
use datafusion::sql::sqlparser::dialect::SnowflakeDialect;
use datafusion::sql::sqlparser::parser::Parser;
use datafusion::sql::sqlparser::tokenizer::Token;

use crate::error::{EngineError, ErrorCode, Result};

mod compatibility;
pub(crate) use compatibility::decimal as parse_fixed_text;

mod discrete;

fn engine_error(err: EngineError) -> DataFusionError {
    DataFusionError::External(Box::new(err))
}

fn unsupported(message: impl Into<String>) -> EngineError {
    EngineError::unsupported(message)
}

fn syntax(message: impl Into<String>) -> EngineError {
    EngineError::syntax(message)
}

fn invalid_type(message: impl Into<String>) -> EngineError {
    EngineError::new(ErrorCode::InvalidValueForType, message)
}

fn parse_expr_sql(sql: &str) -> Result<Expr> {
    let mut parser = Parser::new(&SnowflakeDialect {})
        .try_with_sql(sql)
        .map_err(|_| syntax("Invalid SQL function expression"))?;
    let expr = parser
        .parse_expr()
        .map_err(|_| syntax("Invalid SQL function expression"))?;
    if parser.peek_token().token != Token::EOF {
        return Err(syntax("Invalid SQL function expression"));
    }
    Ok(expr)
}

fn function_parts(name: &ObjectName) -> Option<Vec<String>> {
    name.0
        .iter()
        .map(|part| match part {
            ObjectNamePart::Identifier(ident) => Some(ident.value.to_ascii_uppercase()),
            ObjectNamePart::Function(_) => None,
        })
        .collect()
}

fn single_name(name: &ObjectName) -> Option<String> {
    let parts = function_parts(name)?;
    match parts.as_slice() {
        [one] => Some(one.clone()),
        _ => None,
    }
}

fn set_name(f: &mut Function, name: &str) -> Result<()> {
    f.name = ObjectName(vec![ObjectNamePart::Identifier(Ident::new(name))]);
    Ok(())
}

fn simple_list(f: &Function) -> Option<&ast::FunctionArgumentList> {
    if !matches!(f.parameters, FunctionArguments::None)
        || f.filter.is_some()
        || f.over.is_some()
        || f.null_treatment.is_some()
        || !f.within_group.is_empty()
    {
        return None;
    }
    let FunctionArguments::List(list) = &f.args else {
        return None;
    };
    if list.duplicate_treatment.is_some() || !list.clauses.is_empty() {
        return None;
    }
    Some(list)
}

fn positional_exprs(f: &Function) -> Option<Vec<Expr>> {
    let list = simple_list(f)?;
    list.args
        .iter()
        .map(|arg| match arg {
            FunctionArg::Unnamed(FunctionArgExpr::Expr(expr)) => Some(expr.clone()),
            _ => None,
        })
        .collect()
}

fn replace_args(f: &mut Function, args: Vec<Expr>) -> Result<()> {
    let FunctionArguments::List(list) = &mut f.args else {
        return Err(syntax("Invalid SQL function arguments."));
    };
    list.args = args
        .into_iter()
        .map(|expr| FunctionArg::Unnamed(FunctionArgExpr::Expr(expr)))
        .collect();
    Ok(())
}

fn is_internal_hex_decode(f: &Function) -> bool {
    let Some(args) = positional_exprs(f) else {
        return false;
    };
    let [first, second] = args.as_slice() else {
        return false;
    };
    let Expr::Value(first) = first else {
        return false;
    };
    let Expr::Value(second) = second else {
        return false;
    };
    matches!(
        (&first.value, &second.value),
        (Value::SingleQuotedString(hex), Value::SingleQuotedString(format))
            if hex.bytes().all(|b| b.is_ascii_hexdigit())
                && format.eq_ignore_ascii_case("hex")
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum DatePart {
    Year,
    Quarter,
    Month,
    Week,
    Day,
    Hour,
    Minute,
    Second,
    Millisecond,
    Microsecond,
    Nanosecond,
}

impl DatePart {
    pub(crate) const ALL: [DatePart; 11] = [
        DatePart::Year,
        DatePart::Quarter,
        DatePart::Month,
        DatePart::Week,
        DatePart::Day,
        DatePart::Hour,
        DatePart::Minute,
        DatePart::Second,
        DatePart::Millisecond,
        DatePart::Microsecond,
        DatePart::Nanosecond,
    ];

    pub(crate) fn canonical(self) -> &'static str {
        match self {
            DatePart::Year => "year",
            DatePart::Quarter => "quarter",
            DatePart::Month => "month",
            DatePart::Week => "week",
            DatePart::Day => "day",
            DatePart::Hour => "hour",
            DatePart::Minute => "minute",
            DatePart::Second => "second",
            DatePart::Millisecond => "millisecond",
            DatePart::Microsecond => "microsecond",
            DatePart::Nanosecond => "nanosecond",
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        let canonical = shirokuma_sql::viewcols::canonical_date_part(name)?;
        Self::ALL
            .into_iter()
            .find(|part| part.canonical() == canonical)
    }

    fn is_subday(self) -> bool {
        matches!(
            self,
            DatePart::Hour
                | DatePart::Minute
                | DatePart::Second
                | DatePart::Millisecond
                | DatePart::Microsecond
                | DatePart::Nanosecond
        )
    }

    fn unit_nanos(self) -> Option<i128> {
        Some(match self {
            DatePart::Hour => 3_600_000_000_000,
            DatePart::Minute => 60_000_000_000,
            DatePart::Second => 1_000_000_000,
            DatePart::Millisecond => 1_000_000,
            DatePart::Microsecond => 1_000,
            DatePart::Nanosecond => 1,
            _ => return None,
        })
    }
}

fn date_part_arg(expr: &Expr) -> Result<DatePart> {
    let text = match expr {
        Expr::Identifier(i) => i.value.clone(),
        Expr::Value(v) => match &v.value {
            Value::SingleQuotedString(s) | Value::DoubleQuotedString(s) => s.clone(),
            _ => {
                return Err(syntax("Date part must be an identifier or string literal."));
            }
        },
        _ => {
            return Err(syntax("Date part must be an identifier or string literal."));
        }
    };
    DatePart::from_name(&text).ok_or_else(|| syntax(format!("Unsupported date part '{text}'.")))
}

struct FunctionRewriter {
    /// Compatibility for SQL text generated by existing upload paths:
    /// `CAST(decode('<hex>', 'hex') AS VARCHAR)` inside INSERT VALUES is
    /// translated to the private UTF-8 decoder, never accepted as DECODE.
    upload_hex_in_values: bool,
}

fn same_column(a: &Ident, b: &Ident) -> bool {
    a == b
        || (a.quote_style.is_none()
            && b.quote_style.is_none()
            && a.value.eq_ignore_ascii_case(&b.value))
}

/// Resolve ANY against the same bound, policy-filtered session as the final query.
pub(crate) async fn dynamic_pivot(ctx: &SessionContext, q: &mut ast::Query) -> Result<()> {
    let ast::SetExpr::Select(sel) = q.body.as_mut() else {
        return Ok(());
    };
    if let Some(ast::Top {
        percent: false,
        with_ties: false,
        quantity: Some(ast::TopQuantity::Constant(n)),
    }) = &sel.top
        && q.limit_clause.is_none()
        && q.fetch.is_none()
    {
        q.limit_clause = Some(ast::LimitClause::LimitOffset {
            limit: Some(Expr::Value(Value::Number(n.to_string(), false).into())),
            offset: None,
            limit_by: vec![],
        });
        sel.top = None;
    }
    let [from] = sel.from.as_mut_slice() else {
        return Ok(());
    };
    let ast::TableFactor::Pivot {
        table,
        value_column,
        value_source,
        ..
    } = &mut from.relation
    else {
        return Ok(());
    };
    let ast::PivotValueSource::Any(order) = value_source else {
        return Ok(());
    };
    let bad = || {
        unsupported(
            "ANY requires a projected text or integer column, ordered by that column, with 1 to 128 values",
        )
    };
    let [Expr::Identifier(key)] = value_column.as_slice() else {
        return Err(bad());
    };
    let ast::TableFactor::Derived { subquery, .. } = table.as_ref() else {
        return Err(bad());
    };
    let ast::SetExpr::Select(inner) = subquery.body.as_ref() else {
        return Err(bad());
    };
    let id = inner
        .projection
        .iter()
        .find_map(|item| match item {
            ast::SelectItem::UnnamedExpr(Expr::Identifier(id)) if same_column(id, key) => Some(id),
            _ => None,
        })
        .ok_or_else(bad)?;
    let options = match order.as_slice() {
        [] => String::new(),
        [o] if matches!(&o.expr,Expr::Identifier(sort) if same_column(sort,key))
            && o.with_fill.is_none() =>
        {
            o.options.to_string()
        }
        _ => return Err(bad()),
    };
    let with = q.with.as_ref().map(ToString::to_string).unwrap_or_default();
    let sql = format!("{with} SELECT DISTINCT {id} FROM {table} ORDER BY {id} {options} LIMIT 129");
    let mut values = Vec::new();
    for batch in ctx.sql(&sql).await?.collect().await? {
        let col = batch.column(0);
        for i in 0..batch.num_rows() {
            if values.len() >= 128 {
                return Err(bad());
            }
            let v = ScalarValue::try_from_array(col, i)?;
            let lit = if v.is_null() {
                Value::Null
            } else {
                match v {
                    ScalarValue::Utf8(Some(s))
                    | ScalarValue::Utf8View(Some(s))
                    | ScalarValue::LargeUtf8(Some(s))
                        if s.len() <= 256 =>
                    {
                        Value::SingleQuotedString(s)
                    }
                    ScalarValue::Int64(Some(n)) => Value::Number(n.to_string(), false),
                    ScalarValue::Int32(Some(n)) => Value::Number(n.to_string(), false),
                    _ => return Err(bad()),
                }
            };
            values.push(ast::ExprWithAlias {
                expr: Expr::Value(lit.into()),
                alias: None,
            });
        }
    }
    if values.is_empty() {
        return Err(bad());
    }
    *value_source = ast::PivotValueSource::List(values);
    lower_pivot(&mut from.relation)
}

// Restrict pivots to explicit projections so no grouping column is lost.
fn lower_pivot(node: &mut ast::TableFactor) -> Result<()> {
    if let ast::TableFactor::Unpivot {
        table,
        value: Expr::Identifier(value),
        name,
        columns,
        null_inclusion,
        alias,
    } = node
    {
        let bad = || unsupported("UNPIVOT requires explicit projected column names");
        let ast::TableFactor::Derived { subquery, .. } = table.as_ref() else {
            return Err(bad());
        };
        let ast::SetExpr::Select(inner) = subquery.body.as_ref() else {
            return Err(bad());
        };
        if columns.is_empty() || columns.len() > 128 {
            return Err(bad());
        }
        let mut remaining = inner
            .projection
            .iter()
            .map(|item| match item {
                ast::SelectItem::UnnamedExpr(Expr::Identifier(id))
                | ast::SelectItem::ExprWithAlias { alias: id, .. } => Ok(id.clone()),
                _ => Err(bad()),
            })
            .collect::<Result<Vec<_>>>()?;
        let mut labels = vec![];
        let mut fields = vec![];
        for c in columns {
            let Expr::Identifier(id) = &c.expr else {
                return Err(bad());
            };
            let idx = remaining
                .iter()
                .position(|a| same_column(a, id))
                .ok_or_else(bad)?;
            fields.push(remaining.remove(idx).to_string());
            let label = c.alias.as_ref().unwrap_or(id);
            labels.push(
                Value::SingleQuotedString(if label.quote_style.is_none() {
                    label.value.to_ascii_uppercase()
                } else {
                    label.value.clone()
                })
                .to_string(),
            );
        }
        let mut projection = remaining
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        projection.push(format!("UNNEST([{}]) AS {name}", labels.join(",")));
        projection.push(format!("UNNEST([{}]) AS {value}", fields.join(",")));
        let filter = if matches!(null_inclusion, Some(ast::NullInclusion::IncludeNulls)) {
            String::new()
        } else {
            format!(" WHERE {value} IS NOT NULL")
        };
        let suffix = alias
            .as_ref()
            .map(|a| format!(" AS {a}"))
            .unwrap_or_default();
        let sql = format!(
            "(SELECT * FROM (SELECT {} FROM {table}) LHUP{filter}){suffix}",
            projection.join(",")
        );
        let mut parser = Parser::new(&SnowflakeDialect {})
            .try_with_sql(&sql)
            .map_err(|_| bad())?;
        *node = parser.parse_table_factor().map_err(|_| bad())?;
        if parser.peek_token().token != Token::EOF {
            return Err(bad());
        }
        return Ok(());
    }
    let ast::TableFactor::Pivot {
        table,
        aggregate_functions,
        value_column,
        value_source: ast::PivotValueSource::List(values),
        default_on_null,
        alias,
    } = node
    else {
        return Ok(());
    };
    let bad = || unsupported("Expected static aggregate pivot over projected columns");
    let ast::TableFactor::Derived { subquery, .. } = table.as_ref() else {
        return Err(bad());
    };
    let ast::SetExpr::Select(sel) = subquery.body.as_ref() else {
        return Err(bad());
    };
    let ([agg], [Expr::Identifier(key)]) =
        (aggregate_functions.as_slice(), value_column.as_slice())
    else {
        return Err(bad());
    };
    let Expr::Function(f) = &agg.expr else {
        return Err(bad());
    };
    let aggregate = single_name(&f.name).ok_or_else(bad)?;
    if agg.alias.is_some() || !matches!(aggregate.as_str(), "SUM" | "MAX" | "MIN" | "AVG" | "COUNT")
    {
        return Err(bad());
    }
    let args = positional_exprs(f).ok_or_else(bad)?;
    let [Expr::Identifier(metric)] = args.as_slice() else {
        return Err(bad());
    };
    let mut groups = vec![];
    let mut found = (None, None);
    for item in &sel.projection {
        let ast::SelectItem::UnnamedExpr(Expr::Identifier(id)) = item else {
            return Err(bad());
        };
        if same_column(id, key) {
            found.0 = Some(id);
        } else if same_column(id, metric) {
            found.1 = Some(id);
        } else {
            groups.push(id.to_string());
        }
    }
    let (Some(key), Some(metric)) = found else {
        return Err(bad());
    };
    let by = if groups.is_empty() {
        String::new()
    } else {
        format!(" GROUP BY {}", groups.join(","))
    };
    for v in values {
        let Expr::Value(lit) = &v.expr else {
            return Err(bad());
        };
        let col = v
            .alias
            .clone()
            .unwrap_or_else(|| ast::Ident::with_quote('"', lit.to_string()));
        let expr =
            format!("{aggregate}(CASE WHEN {key} IS NOT DISTINCT FROM {lit} THEN {metric} END)");
        let expr = match default_on_null.as_ref() {
            None => expr,
            Some(v @ Expr::Value(_)) => format!("COALESCE({expr},{v})"),
            _ => return Err(bad()),
        };
        groups.push(format!("{expr} AS {col}"));
    }
    let suffix = alias
        .as_ref()
        .map(|a| format!(" AS {a}"))
        .unwrap_or_default();
    let sql = format!("(SELECT {} FROM {table}{by}){suffix}", groups.join(","));
    let mut parser = Parser::new(&SnowflakeDialect {})
        .try_with_sql(&sql)
        .map_err(|_| bad())?;
    *node = parser.parse_table_factor().map_err(|_| bad())?;
    if parser.peek_token().token != Token::EOF {
        return Err(bad());
    }
    Ok(())
}

impl VisitorMut for FunctionRewriter {
    type Break = EngineError;

    fn post_visit_table_factor(&mut self, t: &mut ast::TableFactor) -> ControlFlow<EngineError> {
        match lower_pivot(t) {
            Ok(()) => ControlFlow::Continue(()),
            Err(e) => ControlFlow::Break(e),
        }
    }
    fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<EngineError> {
        if let Err(err) = rewrite_expr_inner(expr, self.upload_hex_in_values) {
            return ControlFlow::Break(err);
        }
        ControlFlow::Continue(())
    }
}

pub(crate) fn preserve_offset(expr: &mut Expr) -> Result<()> {
    if let Expr::Function(f) = expr
        && single_name(&f.name).as_deref() == Some("TO_TIMESTAMP_TZ")
    {
        set_name(f, "__lh_tz_store")?;
    }
    Ok(())
}
pub(crate) fn offset_insert(q: &mut ast::Query, indices: &[usize]) -> Result<()> {
    for &i in indices {
        match q.body.as_mut() {
            ast::SetExpr::Values(v) => {
                for row in &mut v.rows {
                    if let Some(expr) = row.get_mut(i) {
                        preserve_offset(expr)?;
                    }
                }
            }
            ast::SetExpr::Select(s) if s.distinct.is_none() => {
                if let Some(
                    ast::SelectItem::UnnamedExpr(expr)
                    | ast::SelectItem::ExprWithAlias { expr, .. },
                ) = s.projection.get_mut(i)
                {
                    preserve_offset(expr)?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

pub(crate) fn offset_results(q: &mut ast::Query) -> Result<()> {
    let ast::SetExpr::Select(select) = q.body.as_mut() else {
        return Ok(());
    };
    if matches!(select.distinct, Some(ast::Distinct::On(_)))
        || select.having.is_some()
        || select.qualify.is_some()
        || !matches!(&select.group_by,ast::GroupByExpr::Expressions(exprs,mods) if exprs.is_empty() && mods.is_empty())
    {
        return Ok(());
    }
    for item in &mut select.projection {
        let (expr, alias) = match item {
            ast::SelectItem::UnnamedExpr(expr) => (expr, None),
            ast::SelectItem::ExprWithAlias { expr, alias } => (expr, Some(alias.value.as_str())),
            _ => continue,
        };
        let Expr::Function(f) = expr else { continue };
        if single_name(&f.name).as_deref() != Some("TO_TIMESTAMP_TZ") {
            continue;
        }
        // Preserve the single-offset Arrow type only for literal text. A
        // computed input can become a literal later during constant folding.
        let literal =
            positional_exprs(f).is_some_and(|args| {
                !args.is_empty() && args.iter().all(|mut e| {
                while let Expr::Nested(inner)=e {e=inner;}
                matches!(e,Expr::Value(v) if matches!(v.value,ast::Value::SingleQuotedString(_)))
            })
            });
        // An ordinal or an expression in ORDER BY can depend on this result.
        // Do not change the sort key to a pair of instant and offset.
        if !literal
            && let Some(order) = &q.order_by
            && !matches!(&order.kind,ast::OrderByKind::Expressions(keys)
                if keys.iter().all(|key| matches!(&key.expr,Expr::Identifier(i)
                    if !alias.is_some_and(|a|a.eq_ignore_ascii_case(&i.value)))))
        {
            continue;
        }
        let name = alias
            .is_none()
            .then(|| Ident::with_quote('"', f.to_string()));
        if !literal {
            set_name(f, "__lh_tz_result")?;
        }
        if let Some(alias) = name {
            *item = ast::SelectItem::ExprWithAlias {
                expr: expr.clone(),
                alias,
            };
        }
    }
    Ok(())
}

fn week_extractor(unit: &str) -> Option<&'static str> {
    Some(match unit {
        "week" | "wk" | "w" | "ww" | "weekofyear" | "woy" => "__lh_week",
        "weekiso" | "week_iso" | "weekofyeariso" => "__lh_weekiso",
        "dayofweek" | "dow" | "dw" => "__lh_dayofweek",
        "dayofweekiso" | "dayofweek_iso" | "isodow" => "__lh_dayofweekiso",
        "yearofweek" => "__lh_yearofweek",
        "yearofweekiso" => "__lh_yearofweekiso",
        _ => return None,
    })
}

fn rewrite_expr_inner(expr: &mut Expr, upload_hex_in_values: bool) -> Result<()> {
    if let Expr::Function(f) = expr
        && matches!(single_name(&f.name).as_deref(), Some("NVL" | "IFNULL"))
        && simple_list(f).is_some_and(|l| l.args.len() == 2)
    {
        set_name(f, "COALESCE")?;
    }
    if let Expr::Extract {
        field, expr: value, ..
    } = expr
        && let Some(target) = week_extractor(&field.to_string().to_ascii_lowercase())
    {
        *expr = parse_expr_sql(&format!("{target}({value})"))?;
        return Ok(());
    }
    if let Expr::Cast {
        kind: ast::CastKind::TryCast,
        expr: input,
        data_type,
        format: None,
        ..
    } = expr
        && shirokuma_sql::viewcols::ntz_microseconds(&data_type.to_string().to_ascii_uppercase())
    {
        *expr = parse_expr_sql(&format!("TRY_TO_TIMESTAMP_NTZ({input})"))?;
        return Ok(());
    }
    if let Expr::Cast {
        kind: ast::CastKind::Cast | ast::CastKind::DoubleColon,
        expr: input,
        data_type,
        format: None,
        ..
    } = expr
        && let mut name = data_type.to_string().to_ascii_uppercase()
        && (shirokuma_sql::viewcols::ntz_microseconds(&name)
            || matches!(name.as_str(), "TIMESTAMP_TZ" | "TIMESTAMP_LTZ"))
    {
        if shirokuma_sql::viewcols::ntz_microseconds(&name) {
            name = "TIMESTAMP_NTZ".into();
        }
        *expr = parse_expr_sql(&format!("TO_{name}({input})"))?;
        return Ok(());
    }
    if let Expr::RLike {
        negated,
        expr: subject,
        pattern,
        ..
    } = expr
    {
        let call = parse_expr_sql(&format!("__lh_rlike(({subject}), ({pattern}))"))?;
        *expr = if *negated {
            parse_expr_sql(&format!("NOT ({call})"))?
        } else {
            call
        };
        return Ok(());
    }
    let Expr::Function(f) = expr else {
        return Ok(());
    };
    let Some(name) = single_name(&f.name) else {
        return Ok(());
    };
    let over = match (name.as_str(), &f.over) {
        (
            "RATIO_TO_REPORT" | "MODE" | "PERCENTILE_DISC" | "BITAND_AGG" | "BITOR_AGG"
            | "BITXOR_AGG" | "BOOLXOR_AGG",
            Some(ast::WindowType::WindowSpec(spec)),
        ) if spec.window_name.is_none()
            && spec.order_by.is_empty()
            && spec.window_frame.is_none() =>
        {
            format!(" OVER ({spec})")
        }
        (
            "RATIO_TO_REPORT" | "MODE" | "PERCENTILE_DISC" | "BITAND_AGG" | "BITOR_AGG"
            | "BITXOR_AGG" | "BOOLXOR_AGG",
            Some(_),
        ) => {
            return Err(unsupported("Only full partition windows are supported"));
        }
        _ => String::new(),
    };
    match name.as_str() {
        "BITAND_AGG" | "BITOR_AGG" | "BITXOR_AGG" | "BOOLXOR_AGG" => {
            f.over = None;
            if name != "BOOLXOR_AGG"
                && let FunctionArguments::List(list) = &mut f.args
            {
                // Snowflake ignores DISTINCT for bitwise aggregates, including XOR.
                list.duplicate_treatment = None;
            }
            let args = positional_exprs(f).ok_or_else(|| syntax("Expected one aggregate input"))?;
            let [x] = args.as_slice() else {
                return Err(syntax("Expected one aggregate input"));
            };
            let sql = match name.as_str() {
                "BOOLXOR_AGG" => {
                    format!("(SUM(CAST(__lh_aggregate_bool({x}) AS BIGINT)){over} = 1)")
                }
                _ => {
                    let fun = match name.as_str() {
                        "BITAND_AGG" => "bit_and",
                        "BITOR_AGG" => "bit_or",
                        _ => "bit_xor",
                    };
                    format!("{fun}(__lh_bit_integer({x})){over}")
                }
            };
            *expr = parse_expr_sql(&sql)?;
        }
        "DATE_TRUNC" | "DATE_PART" => {
            if let Some(args) = positional_exprs(f)
                && let [unit, value] = args.as_slice()
            {
                let part = match unit {
                    Expr::Identifier(i) => i.value.to_ascii_lowercase(),
                    Expr::Value(v) => match &v.value {
                        Value::SingleQuotedString(t) => t.to_ascii_lowercase(),
                        _ => return Ok(()),
                    },
                    _ => return Ok(()),
                };
                let target = match (name.as_str(), part.as_str()) {
                    ("DATE_TRUNC", "week" | "wk" | "w" | "ww") => "__lh_week_trunc",
                    ("DATE_PART", unit) => {
                        let Some(target) = week_extractor(unit) else {
                            return Ok(());
                        };
                        target
                    }
                    _ => return Ok(()),
                };
                set_name(f, target)?;
                replace_args(f, vec![value.clone()])?;
            }
        }
        "MIN_BY" | "MAX_BY" => {
            // positional_exprs rejects filters, windows and DISTINCT.

            let args = positional_exprs(f).ok_or_else(|| unsupported("Expected two arguments"))?;
            let [x, y] = args.as_slice() else {
                return Err(unsupported("Expected two arguments"));
            };
            let dir = if name == "MIN_BY" { "ASC" } else { "DESC" };
            *expr = parse_expr_sql(&format!(
                "CASE WHEN COUNT({y})=0 THEN NULL ELSE FIRST_VALUE({x} ORDER BY {y} {dir} NULLS LAST) END"
            ))?;
        }
        "CONDITIONAL_TRUE_EVENT" => {
            let Some(ast::WindowType::WindowSpec(spec)) = f.over.take() else {
                return Err(unsupported("Expected ordered window"));
            };
            if spec.window_frame.is_some() || spec.window_name.is_some() || spec.order_by.is_empty()
            {
                return Err(unsupported("Expected ordered window"));
            }
            let args = positional_exprs(f).ok_or_else(|| syntax("Invalid conditional event"))?;
            let [x] = args.as_slice() else {
                return Err(syntax("Expected one argument"));
            };
            *expr = parse_expr_sql(&format!(
                "SUM(CASE WHEN ({x}) THEN 1 ELSE 0 END) OVER ({spec} ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW)"
            ))?;
        }
        "RATIO_TO_REPORT" => {
            if over.is_empty() {
                return Err(syntax("Expected OVER"));
            }
            f.over = None;
            let args = positional_exprs(f).ok_or_else(|| syntax("Invalid ratio"))?;
            let [x] = args.as_slice() else {
                return Err(syntax("Expected one argument"));
            };
            *expr = parse_expr_sql(&format!(
                "(CAST(({x}) AS DOUBLE) / NULLIF(SUM({x}){over},0))"
            ))?;
        }
        "MODE" => {
            f.over = None;
            let a = positional_exprs(f).ok_or_else(|| syntax("Invalid MODE"))?;
            let [x] = a.as_slice() else {
                return Err(syntax("MODE expects one argument"));
            };
            *expr = parse_expr_sql(&format!("__lh_mode(array_agg({x}){over})"))?;
        }

        "ROUND" if positional_exprs(f).is_some_and(|a| matches!(a.len(), 2 | 3)) => {
            let mut args = positional_exprs(f).unwrap();
            match shirokuma_sql::viewcols::null_round_scale(&args[1]) {
                Some(false) => return Err(invalid_type("Expected integer ROUND scale")),
                Some(true) => args[1] = parse_expr_sql("NULL")?,
                None => {
                    if let Some(n) = shirokuma_sql::viewcols::round_places(&args[1]) {
                        args[1] = parse_expr_sql(&n.to_string())?;
                    }
                }
            }
            if args.len() == 2 {
                return replace_args(f, args);
            }
            let Some(Expr::Value(mode)) = args.pop() else {
                return Err(invalid_type("ROUND requires a literal rounding mode"));
            };
            let ast::Value::SingleQuotedString(mode) = mode.value else {
                return Err(invalid_type("ROUND requires a literal rounding mode"));
            };
            let name = match mode.to_ascii_uppercase().as_str() {
                "HALF_TO_EVEN" => "__lh_round_even",
                "HALF_AWAY_FROM_ZERO" => "__lh_round_away",
                _ => return Err(invalid_type("Invalid ROUND mode")),
            };
            replace_args(f, args)?;
            set_name(f, name)?;
        }
        "CONVERT_TIMEZONE" => set_name(f, "__lh_convert_timezone")?,
        "PERCENTILE_DISC" => {
            f.over = None;
            let order = std::mem::take(&mut f.within_group);
            let [order] = order.as_slice() else {
                return Err(syntax("Expected one ordering"));
            };
            let args = positional_exprs(f).ok_or_else(|| syntax("Invalid percentile"))?;
            let [Expr::Value(v)] = args.as_slice() else {
                return Err(syntax("Expected literal percentile"));
            };
            let p = v
                .to_string()
                .parse::<f64>()
                .map_err(|_| syntax("Invalid percentile"))?;
            if !(0.0..=1.0).contains(&p) {
                return Err(syntax("Invalid percentile"));
            }
            let x = &order.expr;
            let direction = if order.options.asc == Some(false) {
                "DESC"
            } else {
                "ASC"
            };
            *expr = parse_expr_sql(&format!(
                "array_element(array_sort(array_agg({x}){over}, '{direction}', 'NULLS LAST'), greatest(1, CAST(ceil(count({x}){over} * {p}) AS BIGINT)))"
            ))?;
        }
        "ANY_VALUE" => set_name(f, "first_value")?,
        "APPROX_COUNT_DISTINCT" => set_name(f, "approx_distinct")?,
        "LEN" => set_name(f, "character_length")?,
        "VARIANCE" => set_name(f, "var_samp")?,
        "CEILING" => set_name(f, "ceil")?,
        "SIGN" => set_name(f, "signum")?,
        "TRUNCATE" => set_name(f, "trunc")?,
        "UUID_STRING" => set_name(f, "uuid")?,
        "GETDATE" | "SYSDATE" => set_name(f, "now")?,
        "TO_NUMBER" | "TO_NUMERIC" | "TO_DECIMAL" | "TO_BOOLEAN" | "TO_DOUBLE" | "EQUAL_NULL"
        | "MOD" | "REGEXP_SUBSTR" | "UNIFORM" | "CHAR" | "CHR" => {
            let args =
                positional_exprs(f).ok_or_else(|| syntax("Expected positional arguments"))?;
            let sql = match (name.as_str(), args.as_slice()) {
                ("TO_BOOLEAN", [x]) => format!("CAST(({x}) AS BOOLEAN)"),
                ("TO_DOUBLE", [x]) => format!("CAST(({x}) AS DOUBLE)"),
                ("TO_DECIMAL" | "TO_NUMBER" | "TO_NUMERIC", [x]) => {
                    format!("CAST(({x}) AS DECIMAL(38,0))")
                }
                ("TO_DECIMAL" | "TO_NUMBER" | "TO_NUMERIC", [x, p] | [x, p, _]) => {
                    let integer = |e: &Expr| {
                        e.to_string()
                            .parse::<u8>()
                            .map_err(|_| syntax("Expected literal precision or scale"))
                    };
                    let precision = integer(p)?;
                    let scale = args.get(2).map(integer).transpose()?.unwrap_or(0);
                    if !(1..=38).contains(&precision) || scale > precision {
                        return Err(syntax("Invalid NUMBER precision or scale"));
                    }
                    format!("CAST(({x}) AS DECIMAL({precision},{scale}))")
                }
                ("EQUAL_NULL", [x, y]) => format!("(({x}) IS NOT DISTINCT FROM ({y}))"),
                ("MOD", [x, y]) => format!("(({x}) % ({y}))"),
                ("CHAR" | "CHR", [n]) => format!("chr(__lh_integer_arg({n}))"),
                ("UNIFORM", [lo, hi, seed]) => format!(
                    "__lh_uniform(__lh_integer_arg({lo}),__lh_integer_arg({hi}),__lh_integer_arg({seed}))"
                ),
                ("REGEXP_SUBSTR", [x, y]) => format!("__lh_substr_re({x},{y},1,1,'',0)"),
                ("REGEXP_SUBSTR", [x, y, p]) => {
                    format!("__lh_substr_re({x},{y},__lh_integer_arg({p}),1,'',0)")
                }
                ("REGEXP_SUBSTR", [x, y, p, n]) => format!(
                    "__lh_substr_re({x},{y},__lh_integer_arg({p}),__lh_integer_arg({n}),'',0)"
                ),
                ("REGEXP_SUBSTR", [x, y, p, n, flags]) => {
                    format!(
                        "__lh_substr_re({x},{y},__lh_integer_arg({p}),__lh_integer_arg({n}),{flags},0)"
                    )
                }
                ("REGEXP_SUBSTR", [x, y, p, n, flags, g]) => {
                    format!(
                        "__lh_substr_re({x},{y},__lh_integer_arg({p}),__lh_integer_arg({n}),{flags},__lh_integer_arg({g}))"
                    )
                }
                _ => return Err(unsupported(format!("Unsupported {name} arguments"))),
            };
            *expr = parse_expr_sql(&sql)?;
        }
        n if crate::functions::is_calendar_extractor(n) => compatibility::rewrite(f, n)?,
        "BOOLAND"
        | "BOOLOR"
        | "BOOLXOR"
        | "BOOLNOT"
        | "BOOLAND_AGG"
        | "BOOLOR_AGG"
        | "COUNT_IF"
        | "TRY_TO_NUMBER"
        | "TRY_TO_NUMERIC"
        | "TRY_TO_DECIMAL"
        | "LAST_DAY"
        | "SPLIT"
        | "DAYNAME"
        | "DIV0"
        | "DIV0NULL"
        | "TRY_TO_TIMESTAMP"
        | "MONTHNAME"
        | "TRY_TO_DATE"
        | "EDITDISTANCE"
        | "INITCAP"
        | "TRANSLATE"
        | "CHARINDEX"
        | "BASE64_ENCODE"
        | "BASE64_DECODE_STRING"
        | "TRY_BASE64_DECODE_STRING"
        | "SPACE"
        | "INSERT"
        | "GETBIT"
        | "BITSHIFTLEFT"
        | "BITSHIFTRIGHT"
        | "BIT_AND"
        | "BIT_OR"
        | "BIT_XOR"
        | "BIT_NOT"
        | "BIT_SHIFTLEFT"
        | "BIT_SHIFTRIGHT"
        | "BITAND"
        | "BITOR"
        | "BITXOR"
        | "BITNOT"
        | "RTRIMMED_LENGTH"
        | "SOUNDEX"
        | "SOUNDEX_P123"
        | "UNICODE"
        | "BIT_LENGTH"
        | "SQUARE"
        | "HAVERSINE"
        | "SPLIT_PART"
        | "NULLIFZERO"
        | "ZEROIFNULL"
        | "STRTOK"
        | "STARTSWITH"
        | "ENDSWITH"
        | "TRY_TO_BOOLEAN"
        | "TRY_TO_DOUBLE"
        | "DATE_FROM_PARTS"
        | "HOUR"
        | "MINUTE"
        | "SECOND"
        | "TIME_FROM_PARTS"
        | "TIMESTAMP_FROM_PARTS"
        | "NEXT_DAY"
        | "PREVIOUS_DAY"
        | "ADD_MONTHS" => {
            compatibility::rewrite(f, &name)?;
        }
        "IFF" => {
            let Some(args) = positional_exprs(f) else {
                return Err(syntax("IFF expects exactly three positional arguments."));
            };
            if args.len() != 3 {
                return Err(syntax("IFF expects exactly three arguments."));
            }
        }
        "RLIKE" => {
            let Some(args) = positional_exprs(f) else {
                return Err(syntax("RLIKE expects positional arguments."));
            };
            if !(2..=3).contains(&args.len()) {
                return Err(syntax("RLIKE expects two or three arguments."));
            }
            set_name(f, "__lh_rlike")?;
        }
        "DECODE" => {
            if upload_hex_in_values && is_internal_hex_decode(f) {
                let Some(args) = positional_exprs(f) else {
                    return Err(syntax("Invalid internal hex decoder."));
                };
                let [first, _] = args.as_slice() else {
                    return Err(syntax("Invalid internal hex decoder."));
                };
                let Expr::Value(value) = first else {
                    return Err(syntax("Invalid internal hex decoder."));
                };
                let Value::SingleQuotedString(hex) = &value.value else {
                    return Err(syntax("Invalid internal hex decoder."));
                };
                *expr = parse_expr_sql(&format!("__lh_text_from_hex('{hex}')"))?;
                return Ok(());
            }
            let Some(args) = positional_exprs(f) else {
                return Err(syntax(
                    "DECODE expects positional arguments (expression, search, result, ... [, default]).",
                ));
            };
            if args.len() < 3 {
                return Err(syntax(
                    "DECODE expects at least 3 arguments: expression, search, result.",
                ));
            }
            set_name(f, "__lh_decode")?;
        }
        "DATEADD" | "DATEDIFF" | "TIMESTAMPADD" | "TIMESTAMPDIFF" | "TIMEADD" | "TIMEDIFF" => {
            let Some(args) = positional_exprs(f) else {
                return Err(syntax(format!(
                    "{name} expects three positional arguments."
                )));
            };
            let [part_expr, first, second] = args.as_slice() else {
                return Err(syntax(format!(
                    "{name} expects three arguments: part, value, expression."
                )));
            };
            let part = date_part_arg(part_expr)?;
            let private = if name.ends_with("ADD") {
                format!("__lh_dateadd_{}", part.canonical())
            } else {
                format!("__lh_datediff_{}", part.canonical())
            };
            set_name(f, &private)?;
            replace_args(f, vec![first.clone(), second.clone()])?;
        }
        "LISTAGG" => {
            let FunctionArguments::List(list) = &f.args else {
                return Err(syntax("LISTAGG expects positional arguments."));
            };
            if !matches!(f.parameters, FunctionArguments::None) {
                return Err(unsupported("Unsupported LISTAGG parameters."));
            }
            let mut args = Vec::with_capacity(2);
            for arg in &list.args {
                let FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) = arg else {
                    return Err(syntax("LISTAGG expects positional arguments."));
                };
                args.push(e.clone());
            }
            if args.is_empty() || args.len() > 2 {
                return Err(syntax("LISTAGG expects one or two arguments."));
            }
            if args.len() == 1 {
                args.push(Expr::Value(
                    Value::SingleQuotedString(String::new()).with_empty_span(),
                ));
            }
            match &args[1] {
                Expr::Value(value) if value.value == Value::Null => {
                    if f.over.is_some() || f.filter.is_some() {
                        return Err(unsupported(
                            "LISTAGG with a NULL delimiter and a window/filter is not supported.",
                        ));
                    }
                    *expr = parse_expr_sql("CAST(MAX(CAST(NULL AS VARCHAR)) AS VARCHAR)")?;
                    return Ok(());
                }
                Expr::Value(value) if matches!(value.value, Value::SingleQuotedString(_)) => {}
                _ => {
                    return Err(syntax(
                        "LISTAGG delimiter must be a constant string literal.",
                    ));
                }
            }
            let mut list = list.clone();
            if list
                .clauses
                .iter()
                .any(|clause| !matches!(clause, FunctionArgumentClause::OrderBy(_)))
            {
                return Err(unsupported("Unsupported LISTAGG clause."));
            }
            if !f.within_group.is_empty() {
                if list
                    .clauses
                    .iter()
                    .any(|clause| matches!(clause, FunctionArgumentClause::OrderBy(_)))
                {
                    return Err(syntax(
                        "LISTAGG cannot use both an inline ORDER BY and WITHIN GROUP.",
                    ));
                }
                list.clauses
                    .push(FunctionArgumentClause::OrderBy(f.within_group.clone()));
            }
            // Keep the exact parser position/order of WITHIN GROUP ordering.
            f.within_group.clear();
            f.args = FunctionArguments::List(list);
            replace_args(f, args)?;
            set_name(f, "__lh_listagg")?;
        }
        _ => {}
    }
    Ok(())
}

/// DATE/TIMESTAMP extractors returning integral calendar fields.
pub(crate) fn is_calendar_extractor(name: &str) -> bool {
    matches!(
        name,
        "DAY"
            | "DAYOFMONTH"
            | "DAYOFYEAR"
            | "DAYOFWEEK"
            | "DAYOFWEEKISO"
            | "WEEK"
            | "WEEKOFYEAR"
            | "WEEKISO"
            | "YEAROFWEEK"
            | "YEAROFWEEKISO"
            | "YEAR"
            | "MONTH"
            | "QUARTER"
    )
}

/// Rewrite Snowflake function forms into engine-private, unambiguous calls.
pub(crate) fn rewrite_expr(expr: &mut Expr) -> Result<()> {
    let mut rewriter = FunctionRewriter {
        upload_hex_in_values: false,
    };
    match expr.visit(&mut rewriter) {
        ControlFlow::Continue(()) => Ok(()),
        ControlFlow::Break(err) => Err(err),
    }
}

pub(crate) fn rewrite_statement(stmt: &mut ast::Statement) -> Result<()> {
    let upload_hex_in_values = matches!(
        stmt,
        ast::Statement::Insert(insert)
            if insert
                .source
                .as_ref()
                .is_some_and(|q| matches!(q.body.as_ref(), ast::SetExpr::Values(_)))
    );
    let mut rewriter = FunctionRewriter {
        upload_hex_in_values,
    };
    match stmt.visit(&mut rewriter) {
        ControlFlow::Continue(()) => Ok(()),
        ControlFlow::Break(err) => Err(err),
    }
}

fn is_string_like(ty: &DataType) -> bool {
    matches!(
        ty,
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
    )
}

fn is_binary_like(ty: &DataType) -> bool {
    matches!(
        ty,
        DataType::Binary | DataType::LargeBinary | DataType::BinaryView
    )
}

fn is_numeric_type(ty: &DataType) -> bool {
    matches!(
        ty,
        DataType::Int8
            | DataType::Int16
            | DataType::Int32
            | DataType::Int64
            | DataType::UInt8
            | DataType::UInt16
            | DataType::UInt32
            | DataType::UInt64
            | DataType::Float32
            | DataType::Float64
            | DataType::Decimal128(_, _)
            | DataType::Decimal256(_, _)
    )
}

// Inspect the original branches together: widening an intermediate integer
// to Int64 or Decimal128(38, 0) would inflate the next merge's digit budget.
fn numeric_common(types: &[DataType]) -> Result<DataType> {
    use DataType::*;
    let mut integer_digits = 0;
    let mut scale = 0;
    let mut has_decimal = false;
    let mut has_float = false;
    for ty in types {
        let digits = match ty {
            Null => continue,
            Float32 | Float64 => {
                has_float = true;
                continue;
            }
            Int8 | UInt8 => 3,
            Int16 | UInt16 => 5,
            Int32 | UInt32 => 10,
            Int64 => 19,
            UInt64 => 20,
            Decimal128(p, s) | Decimal256(p, s) => {
                has_decimal = true;
                scale = scale.max(*s);
                i16::from(*p) - i16::from(*s)
            }
            _ => {
                return Err(unsupported(format!(
                    "Incompatible numeric result type {ty}."
                )));
            }
        };
        integer_digits = integer_digits.max(digits);
    }
    if has_float {
        return Ok(Float64);
    }
    if !has_decimal {
        return Ok(if types.contains(&UInt64) {
            Decimal128(38, 0)
        } else {
            Int64
        });
    }
    let precision = integer_digits + i16::from(scale);
    if precision > 38 {
        // Reducing scale could make distinct DECODE keys compare equal.
        return Err(unsupported(format!(
            "Exact common decimal type requires {precision} digits (maximum 38)."
        )));
    }
    Ok(Decimal128(precision as u8, scale))
}

/// Common physical type for DECODE/IFF result or comparison branches.
fn common_type(types: &[DataType]) -> Result<DataType> {
    let mut out: Option<DataType> = None;
    for ty in types {
        if *ty == DataType::Null {
            continue;
        }
        let Some(current) = out.as_ref() else {
            out = Some(ty.clone());
            continue;
        };
        if current == ty {
            continue;
        }
        if crate::formats::stored_tz(current)
            && (crate::formats::stored_tz(ty) || matches!(ty, DataType::Timestamp(_, Some(_))))
        {
            continue;
        }
        if crate::formats::stored_tz(ty) && matches!(current, DataType::Timestamp(_, Some(_))) {
            out = Some(ty.clone());
            continue;
        }
        let merged = if is_string_like(current) && is_string_like(ty) {
            DataType::Utf8
        } else if is_binary_like(current) && is_binary_like(ty) {
            DataType::Binary
        } else if is_numeric_type(current) && is_numeric_type(ty) {
            return numeric_common(types);
        } else if let (DataType::Timestamp(lu, ltz), DataType::Timestamp(ru, rtz)) = (current, ty)
            && ltz == rtz
            && lu == ru
        {
            current.clone()
        } else {
            return Err(unsupported(format!(
                "Incompatible result types {current} and {ty}."
            )));
        };
        out = Some(merged);
    }
    Ok(out.unwrap_or(DataType::Null))
}

fn null_scalar(ty: &DataType) -> Result<ScalarValue> {
    if *ty == DataType::Null {
        return Ok(ScalarValue::Null);
    }
    let array = datafusion::arrow::array::new_null_array(ty, 1);
    ScalarValue::try_from_array(&array, 0).map_err(EngineError::from)
}

fn cast_array(array: &ArrayRef, target: &DataType) -> Result<ArrayRef> {
    if crate::formats::stored_tz(target)
        && array.data_type() != target
        && (crate::formats::stored_tz(array.data_type())
            || matches!(array.data_type(), DataType::Timestamp(_, Some(_))))
    {
        return crate::formats::native_pairs(array, target).map_err(EngineError::from);
    }
    if array.data_type() == target {
        return Ok(Arc::clone(array));
    }
    if array.data_type() == &DataType::Null {
        return Ok(datafusion::arrow::array::new_null_array(
            target,
            array.len(),
        ));
    }
    cast_with_options(
        array,
        target,
        &CastOptions {
            safe: false,
            ..Default::default()
        },
    )
    .map_err(EngineError::from)
}

fn scalar_from_array(array: &ArrayRef, index: usize) -> Result<ScalarValue> {
    ScalarValue::try_from_array(array, index).map_err(EngineError::from)
}

fn all_scalar(args: &[ColumnarValue]) -> bool {
    args.iter().all(|a| matches!(a, ColumnarValue::Scalar(_)))
}

fn finish_values(values: Vec<ScalarValue>, scalar: bool, ty: &DataType) -> DFResult<ColumnarValue> {
    if *ty == DataType::Null {
        if scalar {
            return Ok(ColumnarValue::Scalar(ScalarValue::Null));
        }
        return Ok(ColumnarValue::Array(
            datafusion::arrow::array::new_null_array(&DataType::Null, values.len()),
        ));
    }
    if scalar && values.len() == 1 {
        return Ok(ColumnarValue::Scalar(values[0].clone()));
    }
    let arr = if values.is_empty() {
        datafusion::arrow::array::new_empty_array(ty)
    } else {
        ScalarValue::iter_to_array(values)?
    };
    Ok(ColumnarValue::Array(arr))
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct DecodeFn {
    name: &'static str,
    signature: Signature,
}

impl DecodeFn {
    fn new() -> Self {
        Self {
            name: "__lh_decode",
            signature: Signature::variadic_any(Volatility::Immutable),
        }
    }

    fn indexes(arg_len: usize) -> Result<(Vec<usize>, Option<usize>)> {
        if arg_len < 3 {
            return Err(syntax(
                "DECODE expects at least 3 arguments: expression, search, result.",
            ));
        }
        let pairs = (arg_len - 1) / 2;
        let results = (0..pairs).map(|i| 2 + 2 * i).collect();
        let default = if arg_len.is_multiple_of(2) {
            Some(arg_len - 1)
        } else {
            None
        };
        Ok((results, default))
    }
}

impl ScalarUDFImpl for DecodeFn {
    fn name(&self) -> &str {
        self.name
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, arg_types: &[DataType]) -> DFResult<DataType> {
        let (results, default) = DecodeFn::indexes(arg_types.len()).map_err(engine_error)?;
        let mut types: Vec<DataType> = results.iter().map(|&i| arg_types[i].clone()).collect();
        if let Some(index) = default {
            types.push(arg_types[index].clone());
        }
        common_type(&types).map_err(engine_error)
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> DFResult<ColumnarValue> {
        let scalar = all_scalar(&args.args);
        let arrays = ColumnarValue::values_to_arrays(&args.args)?;
        let len = arrays.first().map_or(0, |a| a.len());
        let (results, default) = DecodeFn::indexes(arrays.len()).map_err(engine_error)?;
        let mut compare_types = vec![arrays[0].data_type().clone()];
        for i in 0..(arrays.len() - 1) / 2 {
            compare_types.push(arrays[1 + 2 * i].data_type().clone());
        }
        let compare_ty = common_type(&compare_types).map_err(engine_error)?;
        let mut result_types: Vec<DataType> = results
            .iter()
            .map(|&i| arrays[i].data_type().clone())
            .collect();
        if let Some(index) = default {
            result_types.push(arrays[index].data_type().clone());
        }
        let out_ty = common_type(&result_types).map_err(engine_error)?;
        // DECODE compares instants; result branches keep the original offset.
        let comparison = |array: &ArrayRef| -> Result<ArrayRef> {
            let typed = cast_array(array, &compare_ty)?;
            if crate::formats::stored_tz(&compare_ty) {
                let pair = typed
                    .as_any()
                    .downcast_ref::<datafusion::arrow::array::StructArray>()
                    .ok_or_else(|| EngineError::internal("Expected timestamp pair"))?;
                return Ok(pair.flatten().1[0].clone());
            }
            Ok(typed)
        };
        let expr = comparison(&arrays[0]).map_err(engine_error)?;
        let searches: Vec<ArrayRef> = (0..(arrays.len() - 1) / 2)
            .map(|i| comparison(&arrays[1 + 2 * i]))
            .collect::<Result<Vec<_>>>()
            .map_err(engine_error)?;
        let outputs: Vec<ArrayRef> = results
            .iter()
            .map(|&i| cast_array(&arrays[i], &out_ty))
            .collect::<Result<Vec<_>>>()
            .map_err(engine_error)?;
        let default_array = match default {
            Some(i) => Some(cast_array(&arrays[i], &out_ty).map_err(engine_error)?),
            None => None,
        };
        let null_out = null_scalar(&out_ty).map_err(engine_error)?;
        let mut values = Vec::with_capacity(len);
        for row in 0..len {
            let expr_value = scalar_from_array(&expr, row).map_err(engine_error)?;
            let mut selected = None;
            for k in 0..outputs.len() {
                let search = scalar_from_array(&searches[k], row).map_err(engine_error)?;
                let equal = if expr_value.is_null() || search.is_null() {
                    expr_value.is_null() && search.is_null()
                } else {
                    expr_value == search
                };
                if equal {
                    selected = Some(scalar_from_array(&outputs[k], row).map_err(engine_error)?);
                    break;
                }
            }
            let value = match selected {
                Some(value) => value,
                None => match &default_array {
                    Some(array) => scalar_from_array(array, row).map_err(engine_error)?,
                    None => null_out.clone(),
                },
            };
            values.push(if value.is_null() {
                null_out.clone()
            } else {
                value
            });
        }
        finish_values(values, scalar, &out_ty)
    }
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct IffFn {
    signature: Signature,
}

impl IffFn {
    fn new() -> Self {
        Self {
            signature: Signature::any(3, Volatility::Immutable),
        }
    }
}

impl ScalarUDFImpl for IffFn {
    fn name(&self) -> &str {
        "iff"
    }

    fn aliases(&self) -> &[String] {
        &[]
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, arg_types: &[DataType]) -> DFResult<DataType> {
        if arg_types.len() != 3 {
            return Err(engine_error(syntax("IFF expects exactly three arguments.")));
        }
        if !matches!(arg_types[0], DataType::Boolean | DataType::Null) {
            return Err(engine_error(syntax("IFF condition must be BOOLEAN.")));
        }
        common_type(&arg_types[1..]).map_err(engine_error)
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> DFResult<ColumnarValue> {
        let scalar = all_scalar(&args.args);
        let arrays = ColumnarValue::values_to_arrays(&args.args)?;
        let len = arrays[0].len();
        let condition = cast_array(&arrays[0], &DataType::Boolean).map_err(engine_error)?;
        let condition = condition
            .as_any()
            .downcast_ref::<datafusion::arrow::array::BooleanArray>()
            .ok_or_else(|| engine_error(EngineError::internal("Invalid IFF condition")))?;
        let out_ty = common_type(&[arrays[1].data_type().clone(), arrays[2].data_type().clone()])
            .map_err(engine_error)?;
        let when_true = cast_array(&arrays[1], &out_ty).map_err(engine_error)?;
        let when_false = cast_array(&arrays[2], &out_ty).map_err(engine_error)?;
        let null_out = null_scalar(&out_ty).map_err(engine_error)?;
        let mut values = Vec::with_capacity(len);
        for row in 0..len {
            let chosen = if !condition.is_null(row) && condition.value(row) {
                &when_true
            } else {
                &when_false
            };
            let value = scalar_from_array(chosen, row).map_err(engine_error)?;
            values.push(if value.is_null() {
                null_out.clone()
            } else {
                value
            });
        }
        finish_values(values, scalar, &out_ty)
    }
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct ListAggFn {
    aliases: Vec<String>,
    signature: Signature,
}

impl ListAggFn {
    fn new() -> Self {
        Self {
            aliases: vec!["listagg".into(), "LISTAGG".into()],
            signature: Signature::one_of(
                vec![TypeSignature::Any(1), TypeSignature::Any(2)],
                Volatility::Immutable,
            ),
        }
    }
}

impl AggregateUDFImpl for ListAggFn {
    fn name(&self) -> &str {
        "__lh_listagg"
    }

    fn aliases(&self) -> &[String] {
        &self.aliases
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> DFResult<DataType> {
        Ok(DataType::Utf8View)
    }

    fn is_nullable(&self) -> bool {
        false
    }

    fn state_fields(&self, args: StateFieldsArgs) -> DFResult<Vec<Arc<Field>>> {
        let mut fields: Vec<Arc<Field>> = Vec::with_capacity(1 + args.ordering_fields.len());
        fields.push(Arc::new(Field::new(
            format_state_name(args.name, "lh_listagg_values"),
            DataType::List(Arc::new(Field::new("item", DataType::Utf8, true))),
            true,
        )));
        for (index, field) in args.ordering_fields.iter().enumerate() {
            fields.push(Arc::new(Field::new(
                format_state_name(args.name, &format!("lh_listagg_order_{index}")),
                DataType::List(Arc::new(Field::new(
                    "item",
                    field.data_type().clone(),
                    true,
                ))),
                true,
            )));
        }
        Ok(fields)
    }

    fn order_sensitivity(&self) -> AggregateOrderSensitivity {
        // Ordering is applied by the accumulator itself from the keys carried
        // with each row. This avoids DataFusion choosing a common input
        // ordering for multiple ordered aggregates whose ORDER BY clauses
        // conflict (for example ASC and DESC in the same SELECT).
        AggregateOrderSensitivity::Beneficial
    }

    fn with_beneficial_ordering(
        self: Arc<Self>,
        _beneficial_ordering: bool,
    ) -> DFResult<Option<Arc<dyn AggregateUDFImpl>>> {
        Ok(Some(self))
    }

    fn accumulator(&self, args: AccumulatorArgs) -> DFResult<Box<dyn Accumulator>> {
        let arg_count = args.exprs.len();
        if !(1..=2).contains(&arg_count) {
            return Err(DataFusionError::Execution(
                "LISTAGG expects one or two arguments".into(),
            ));
        }
        let delimiter = match args.exprs.get(1) {
            None => String::new(),
            Some(expr) => match expr.downcast_ref::<Literal>() {
                Some(literal) => match literal.value().try_as_str() {
                    Some(Some(value)) => value.to_string(),
                    Some(None) | None => {
                        return Err(DataFusionError::Execution(
                            "LISTAGG delimiter must be a constant string literal".into(),
                        ));
                    }
                },
                None => {
                    return Err(DataFusionError::Execution(
                        "LISTAGG delimiter must be a constant string literal".into(),
                    ));
                }
            },
        };
        let sort_options = args
            .order_bys
            .iter()
            .map(|order| order.options)
            .collect::<Vec<_>>();
        let key_types = args
            .order_bys
            .iter()
            .map(|order| order.expr.data_type(args.schema))
            .collect::<DFResult<Vec<_>>>()?;
        Ok(Box::new(ListAggAccumulator {
            delimiter,
            arg_count,
            rows: Vec::new(),
            sort_options,
            key_types,
            is_distinct: args.is_distinct,
        }))
    }
}

#[derive(Debug)]
struct ListAggRow {
    value: String,
    keys: Vec<ScalarValue>,
}

#[derive(Debug)]
struct ListAggAccumulator {
    delimiter: String,
    arg_count: usize,
    rows: Vec<ListAggRow>,
    sort_options: Vec<SortOptions>,
    key_types: Vec<DataType>,
    is_distinct: bool,
}

impl ListAggAccumulator {
    fn list_scalar(array: ArrayRef) -> ScalarValue {
        SingleRowListArrayBuilder::new(array).build_list_scalar()
    }

    fn state_array(values: Vec<ScalarValue>, data_type: &DataType) -> DFResult<ArrayRef> {
        if values.is_empty() {
            Ok(new_empty_array(data_type))
        } else {
            ScalarValue::iter_to_array(values)
        }
    }
}

impl Accumulator for ListAggAccumulator {
    fn update_batch(&mut self, values: &[ArrayRef]) -> DFResult<()> {
        if values.len() != self.arg_count + self.key_types.len() {
            return Err(DataFusionError::Execution(
                "LISTAGG received an unexpected number of arguments".into(),
            ));
        }
        let strings = cast_array(&values[0], &DataType::Utf8).map_err(engine_error)?;
        let strings = strings
            .as_any()
            .downcast_ref::<StringArray>()
            .ok_or_else(|| DataFusionError::Execution("LISTAGG value must be a string".into()))?;
        for row in 0..strings.len() {
            if strings.is_null(row) {
                continue;
            }
            let keys = values[self.arg_count..]
                .iter()
                .map(|array| ScalarValue::try_from_array(array, row))
                .collect::<DFResult<Vec<_>>>()?;
            self.rows.push(ListAggRow {
                value: strings.value(row).to_string(),
                keys,
            });
        }
        Ok(())
    }

    fn merge_batch(&mut self, states: &[ArrayRef]) -> DFResult<()> {
        if states.len() != 1 + self.key_types.len() {
            return Err(DataFusionError::Execution(
                "LISTAGG received an unexpected number of state fields".into(),
            ));
        }
        let value_lists = states[0]
            .as_any()
            .downcast_ref::<ListArray>()
            .ok_or_else(|| DataFusionError::Execution("LISTAGG value state is invalid".into()))?;
        let key_lists = states[1..]
            .iter()
            .map(|state| {
                state.as_any().downcast_ref::<ListArray>().ok_or_else(|| {
                    DataFusionError::Execution("LISTAGG order state is invalid".into())
                })
            })
            .collect::<DFResult<Vec<_>>>()?;
        for row in 0..value_lists.len() {
            if value_lists.is_null(row) {
                continue;
            }
            if key_lists.iter().any(|list| list.is_null(row)) {
                return Err(DataFusionError::Execution(
                    "LISTAGG order state is NULL".into(),
                ));
            }
            let value_array = value_lists.value(row);
            let strings = value_array
                .as_any()
                .downcast_ref::<StringArray>()
                .ok_or_else(|| {
                    DataFusionError::Execution("LISTAGG value state is not a string list".into())
                })?;
            let key_arrays = key_lists
                .iter()
                .map(|list| list.value(row))
                .collect::<Vec<_>>();
            for index in 0..strings.len() {
                if strings.is_null(index) {
                    continue;
                }
                let keys = key_arrays
                    .iter()
                    .map(|array| ScalarValue::try_from_array(array, index))
                    .collect::<DFResult<Vec<_>>>()?;
                self.rows.push(ListAggRow {
                    value: strings.value(index).to_string(),
                    keys,
                });
            }
        }
        Ok(())
    }

    fn state(&mut self) -> DFResult<Vec<ScalarValue>> {
        let values_array: ArrayRef = Arc::new(StringArray::from(
            self.rows
                .iter()
                .map(|row| row.value.clone())
                .collect::<Vec<_>>(),
        ));
        let mut states = vec![Self::list_scalar(values_array)];
        for (key_index, data_type) in self.key_types.iter().enumerate() {
            let values = self
                .rows
                .iter()
                .map(|row| row.keys[key_index].clone())
                .collect::<Vec<_>>();
            states.push(Self::list_scalar(Self::state_array(values, data_type)?));
        }
        Ok(states)
    }

    fn evaluate(&mut self) -> DFResult<ScalarValue> {
        let mut order: Vec<usize> = (0..self.rows.len()).collect();
        if !self.sort_options.is_empty() {
            let mut comparison_error = None;
            order.sort_by(|&left, &right| {
                match compare_rows(
                    &self.rows[left].keys,
                    &self.rows[right].keys,
                    &self.sort_options,
                ) {
                    Ok(ordering) => ordering,
                    Err(error) => {
                        if comparison_error.is_none() {
                            comparison_error = Some(error);
                        }
                        Ordering::Equal
                    }
                }
            });
            if let Some(error) = comparison_error {
                return Err(error);
            }
        }
        let mut seen = HashSet::new();
        let mut out = String::new();
        let mut first = true;
        for index in order {
            let row = &self.rows[index];
            if self.is_distinct && !seen.insert(row.value.clone()) {
                continue;
            }
            if !first {
                out.push_str(&self.delimiter);
            }
            out.push_str(&row.value);
            first = false;
        }
        Ok(ScalarValue::Utf8View(Some(out)))
    }

    fn size(&self) -> usize {
        std::mem::size_of_val(self)
            + self.delimiter.capacity()
            + self.rows.capacity() * std::mem::size_of::<ListAggRow>()
            + self
                .rows
                .iter()
                .map(|row| {
                    row.value.capacity()
                        + row.keys.capacity() * std::mem::size_of::<ScalarValue>()
                        + row.keys.iter().map(ScalarValue::size).sum::<usize>()
                })
                .sum::<usize>()
            + self.key_types.capacity() * std::mem::size_of::<DataType>()
            + self.sort_options.capacity() * std::mem::size_of::<SortOptions>()
    }
}

fn rlike_flags(flags: Option<&str>) -> Result<String> {
    let Some(flags) = flags else {
        return Ok(String::new());
    };
    let mut inline = String::new();
    let mut insensitive = false;
    let mut sensitive = false;
    for flag in flags.chars() {
        match flag {
            'c' => sensitive = true,
            'i' => {
                insensitive = true;
                inline.push('i');
            }
            'm' => inline.push('m'),
            's' => inline.push('s'),
            _ => {
                return Err(EngineError::new(
                    ErrorCode::InvalidParameterValue,
                    format!(
                        "Invalid RLIKE parameter '{flag}'. Supported parameters are c, i, m, s."
                    ),
                ));
            }
        }
    }
    if insensitive && sensitive {
        return Err(EngineError::new(
            ErrorCode::InvalidParameterValue,
            "RLIKE parameters 'c' and 'i' cannot be combined.",
        ));
    }
    Ok(inline)
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct RlikeFn {
    aliases: Vec<String>,
    signature: Signature,
}

impl RlikeFn {
    fn new() -> Self {
        Self {
            aliases: vec!["rlike".into(), "RLIKE".into()],
            signature: Signature::one_of(
                vec![TypeSignature::Any(2), TypeSignature::Any(3)],
                Volatility::Immutable,
            ),
        }
    }
}

impl ScalarUDFImpl for RlikeFn {
    fn name(&self) -> &str {
        "__lh_rlike"
    }

    fn aliases(&self) -> &[String] {
        &self.aliases
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, arg_types: &[DataType]) -> DFResult<DataType> {
        if !(2..=3).contains(&arg_types.len()) {
            return Err(engine_error(syntax(
                "RLIKE expects two or three arguments.",
            )));
        }
        Ok(DataType::Boolean)
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> DFResult<ColumnarValue> {
        let scalar = all_scalar(&args.args);
        let arrays = ColumnarValue::values_to_arrays(&args.args)?;
        let len = arrays[0].len();
        let subjects = cast_array(&arrays[0], &DataType::Utf8).map_err(engine_error)?;
        let patterns = cast_array(&arrays[1], &DataType::Utf8).map_err(engine_error)?;
        let flags = if arrays.len() == 3 {
            Some(cast_array(&arrays[2], &DataType::Utf8).map_err(engine_error)?)
        } else {
            None
        };
        let subjects = subjects
            .as_any()
            .downcast_ref::<StringArray>()
            .ok_or_else(|| engine_error(EngineError::internal("Invalid RLIKE subject")))?;
        let patterns = patterns
            .as_any()
            .downcast_ref::<StringArray>()
            .ok_or_else(|| engine_error(EngineError::internal("Invalid RLIKE pattern")))?;
        let flags = match &flags {
            Some(array) => Some(
                array
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .ok_or_else(|| engine_error(EngineError::internal("Invalid RLIKE flags")))?,
            ),
            None => None,
        };
        let mut wrapped = Vec::with_capacity(len);
        for row in 0..len {
            if subjects.is_null(row) || patterns.is_null(row) {
                wrapped.push(None);
                continue;
            }
            let flag = match flags {
                Some(flags) if flags.is_null(row) => {
                    wrapped.push(None);
                    continue;
                }
                Some(flags) => Some(flags.value(row)),
                None => None,
            };
            let inline = rlike_flags(flag).map_err(engine_error)?;
            let prefix = if inline.is_empty() {
                String::new()
            } else {
                format!("(?{inline})")
            };
            // Snowflake RLIKE implicitly anchors both ends of the subject.
            wrapped.push(Some(format!("{prefix}\\A(?:{})\\z", patterns.value(row))));
        }
        let wrapped = StringArray::from(wrapped);
        let no_flags: Option<&StringArray> = None;
        let result = datafusion::arrow::compute::kernels::regexp::regexp_is_match(
            subjects, &wrapped, no_flags,
        )
        .map_err(|error| {
            engine_error(EngineError::syntax(format!(
                "Invalid RLIKE regular expression: {error}"
            )))
        })?;
        let array: ArrayRef = Arc::new(result);
        if scalar && len == 1 {
            let value = ScalarValue::try_from_array(&array, 0)
                .map_err(EngineError::from)
                .map_err(engine_error)?;
            return Ok(ColumnarValue::Scalar(value));
        }
        Ok(ColumnarValue::Array(array))
    }
}

const NANOS_PER_SECOND: i128 = 1_000_000_000;
const NANOS_PER_MILLI: i128 = 1_000_000;
const NANOS_PER_MICRO: i128 = 1_000;

fn epoch_date() -> NaiveDate {
    NaiveDate::from_ymd_opt(1970, 1, 1).expect("valid epoch date")
}

fn epoch_nanos_from_naive(value: NaiveDateTime) -> i128 {
    i128::from(value.and_utc().timestamp()) * NANOS_PER_SECOND
        + i128::from(value.and_utc().timestamp_subsec_nanos())
}

fn naive_from_epoch_nanos(nanos: i128) -> Result<NaiveDateTime> {
    let secs = nanos.div_euclid(NANOS_PER_SECOND);
    let sub = nanos.rem_euclid(NANOS_PER_SECOND) as u32;
    let secs = i64::try_from(secs).map_err(|_| {
        EngineError::new(
            ErrorCode::NumericValueOutOfRange,
            "DATEADD/DATEDIFF overflow",
        )
    })?;
    chrono::DateTime::<Utc>::from_timestamp(secs, sub)
        .map(|dt| dt.naive_utc())
        .ok_or_else(|| {
            EngineError::new(
                ErrorCode::NumericValueOutOfRange,
                "DATEADD/DATEDIFF timestamp is out of range",
            )
        })
}

fn parse_tz(text: &str) -> Result<Tz> {
    text.parse::<Tz>().map_err(|_| {
        EngineError::new(
            ErrorCode::InvalidValueForType,
            format!("Invalid timestamp timezone '{text}'."),
        )
    })
}

fn unit_nanos(unit: TimeUnit) -> i128 {
    match unit {
        TimeUnit::Second => NANOS_PER_SECOND,
        TimeUnit::Millisecond => NANOS_PER_MILLI,
        TimeUnit::Microsecond => NANOS_PER_MICRO,
        TimeUnit::Nanosecond => 1,
    }
}

fn raw_to_epoch_nanos(raw: i64, unit: TimeUnit) -> i128 {
    i128::from(raw) * unit_nanos(unit)
}

fn epoch_nanos_to_raw(nanos: i128, unit: TimeUnit) -> Result<i64> {
    let unit = unit_nanos(unit);
    if nanos % unit != 0 {
        return Err(invalid_type(
            "The timestamp result cannot be represented with the input precision.",
        ));
    }
    i64::try_from(nanos / unit).map_err(|_| {
        EngineError::new(
            ErrorCode::NumericValueOutOfRange,
            "DATEADD/DATEDIFF timestamp is out of range",
        )
    })
}

#[derive(Clone, Debug)]
enum TemporalValue {
    Date(NaiveDate),
    Naive(NaiveDateTime),
    Zoned {
        local: NaiveDateTime,
        tz: Tz,
        epoch: i128,
    },
}

impl TemporalValue {
    fn local(&self) -> NaiveDateTime {
        match self {
            TemporalValue::Date(date) => date.and_hms_opt(0, 0, 0).expect("valid midnight"),
            TemporalValue::Naive(dt) | TemporalValue::Zoned { local: dt, .. } => *dt,
        }
    }

    fn date(&self) -> NaiveDate {
        match self {
            TemporalValue::Date(date) => *date,
            TemporalValue::Naive(dt) | TemporalValue::Zoned { local: dt, .. } => dt.date(),
        }
    }
}

fn decode_temporal(value: &ScalarValue, dtype: &DataType) -> Result<Option<TemporalValue>> {
    if value.is_null() {
        return Ok(None);
    }
    match dtype {
        ty if crate::formats::stored_tz(ty) => {
            let ScalarValue::Struct(pair) = value else {
                return Err(invalid_type("Expected timestamp pair"));
            };
            let ScalarValue::Int32(Some(m)) = scalar_from_array(pair.column(1), 0)? else {
                return Err(invalid_type("Missing timestamp offset"));
            };
            let offset = m
                .checked_mul(60)
                .and_then(chrono::FixedOffset::east_opt)
                .ok_or_else(|| invalid_type("Invalid timestamp offset"))?;
            decode_temporal(
                &scalar_from_array(pair.column(0), 0)?,
                &DataType::Timestamp(TimeUnit::Microsecond, Some(offset.to_string().into())),
            )
        }
        DataType::Time64(unit) => {
            let raw = match value {
                ScalarValue::Time64Microsecond(Some(v))
                | ScalarValue::Time64Nanosecond(Some(v)) => *v,
                _ => return Err(invalid_type("Expected time")),
            };
            Ok(Some(TemporalValue::Naive(naive_from_epoch_nanos(
                raw_to_epoch_nanos(raw, *unit),
            )?)))
        }
        DataType::Date32 => {
            let days = match value {
                ScalarValue::Date32(Some(v)) => i64::from(*v),
                _ => {
                    return Err(invalid_type("Expected a DATE value."));
                }
            };
            let date = epoch_date()
                .checked_add_signed(Duration::days(days))
                .ok_or_else(|| {
                    EngineError::new(ErrorCode::NumericValueOutOfRange, "DATE overflow")
                })?;
            Ok(Some(TemporalValue::Date(date)))
        }
        DataType::Date64 => {
            let ms = match value {
                ScalarValue::Date64(Some(v)) => *v,
                _ => return Err(invalid_type("Expected a DATE value.")),
            };
            let dt = naive_from_epoch_nanos(i128::from(ms) * NANOS_PER_MILLI)?;
            Ok(Some(TemporalValue::Date(dt.date())))
        }
        DataType::Timestamp(unit, tz) => {
            let raw = match value {
                ScalarValue::TimestampSecond(Some(v), _) => *v,
                ScalarValue::TimestampMillisecond(Some(v), _) => *v,
                ScalarValue::TimestampMicrosecond(Some(v), _) => *v,
                ScalarValue::TimestampNanosecond(Some(v), _) => *v,
                _ => return Err(invalid_type("Expected a TIMESTAMP value.")),
            };
            let nanos = raw_to_epoch_nanos(raw, *unit);
            if let Some(zone) = tz {
                let tz = parse_tz(zone)?;
                let utc = naive_from_epoch_nanos(nanos)?;
                let local = Utc.from_utc_datetime(&utc).with_timezone(&tz).naive_local();
                Ok(Some(TemporalValue::Zoned {
                    local,
                    tz,
                    epoch: nanos,
                }))
            } else {
                Ok(Some(TemporalValue::Naive(naive_from_epoch_nanos(nanos)?)))
            }
        }
        other => Err(unsupported(format!(
            "DATEADD/DATEDIFF does not support input type {other}."
        ))),
    }
}

fn local_to_epoch_nanos(local: NaiveDateTime, zone: Option<Tz>) -> Result<i128> {
    let Some(tz) = zone else {
        return Ok(epoch_nanos_from_naive(local));
    };
    let datetime = match tz.from_local_datetime(&local) {
        chrono::LocalResult::Single(dt) => dt,
        chrono::LocalResult::Ambiguous(earliest, _) => earliest,
        chrono::LocalResult::None => {
            return Err(invalid_type(
                "The resulting timestamp does not exist in the timestamp timezone.",
            ));
        }
    };
    Ok(epoch_nanos_from_naive(
        datetime.with_timezone(&Utc).naive_utc(),
    ))
}

fn encode_temporal(value: &TemporalValue, dtype: &DataType) -> Result<ScalarValue> {
    match dtype {
        DataType::Time64(unit) => {
            let t = value.local().time();
            let n = t
                .signed_duration_since(chrono::NaiveTime::MIN)
                .num_nanoseconds()
                .unwrap_or_default();
            Ok(if *unit == TimeUnit::Nanosecond {
                ScalarValue::Time64Nanosecond(Some(n))
            } else {
                ScalarValue::Time64Microsecond(Some(n / 1000))
            })
        }
        DataType::Date32 => {
            let days = value.date().signed_duration_since(epoch_date()).num_days();
            let days = i32::try_from(days).map_err(|_| {
                EngineError::new(ErrorCode::NumericValueOutOfRange, "DATE overflow")
            })?;
            Ok(ScalarValue::Date32(Some(days)))
        }
        DataType::Date64 => {
            let ms = value
                .date()
                .signed_duration_since(epoch_date())
                .num_milliseconds();
            Ok(ScalarValue::Date64(Some(ms)))
        }
        DataType::Struct(fields) if crate::formats::stored_tz(dtype) => {
            use chrono::Offset;
            use datafusion::arrow::array::{Int32Array, StructArray, TimestampMicrosecondArray};
            let TemporalValue::Zoned { local, tz, epoch } = value else {
                return Err(invalid_type("Expected zoned result"));
            };
            let utc = epoch_nanos_to_raw(*epoch, TimeUnit::Microsecond)?;
            let minutes = tz
                .offset_from_local_datetime(local)
                .single()
                .ok_or_else(|| invalid_type("Invalid offset"))?
                .fix()
                .local_minus_utc()
                / 60;
            let instant = TimestampMicrosecondArray::from(vec![utc])
                .with_data_type(fields[0].data_type().clone());
            Ok(ScalarValue::Struct(Arc::new(StructArray::try_new(
                fields.clone(),
                vec![Arc::new(instant), Arc::new(Int32Array::from(vec![minutes]))],
                None,
            )?)))
        }
        DataType::Timestamp(unit, tz) => {
            let nanos = match value {
                TemporalValue::Date(date) => {
                    epoch_nanos_from_naive(date.and_hms_opt(0, 0, 0).expect("valid midnight"))
                }
                TemporalValue::Naive(dt) => epoch_nanos_from_naive(*dt),
                TemporalValue::Zoned { epoch, .. } => *epoch,
            };
            let raw = epoch_nanos_to_raw(nanos, *unit)?;
            let tz = tz.clone();
            Ok(match unit {
                TimeUnit::Second => ScalarValue::TimestampSecond(Some(raw), tz),
                TimeUnit::Millisecond => ScalarValue::TimestampMillisecond(Some(raw), tz),
                TimeUnit::Microsecond => ScalarValue::TimestampMicrosecond(Some(raw), tz),
                TimeUnit::Nanosecond => ScalarValue::TimestampNanosecond(Some(raw), tz),
            })
        }
        other => Err(unsupported(format!(
            "DATEADD does not support result type {other}."
        ))),
    }
}

fn days_in_month(year: i32, month: u32) -> Result<u32> {
    let (next_year, next_month) = if month == 12 {
        (
            year.checked_add(1).ok_or_else(|| {
                EngineError::new(ErrorCode::NumericValueOutOfRange, "DATEADD overflow")
            })?,
            1,
        )
    } else {
        (year, month + 1)
    };
    NaiveDate::from_ymd_opt(next_year, next_month, 1)
        .and_then(|date| date.pred_opt())
        .map(|date| date.day())
        .ok_or_else(|| EngineError::new(ErrorCode::NumericValueOutOfRange, "DATEADD overflow"))
}

fn add_months(date: NaiveDate, months: i64) -> Result<NaiveDate> {
    let total = i64::from(date.year())
        .checked_mul(12)
        .and_then(|v| v.checked_add(i64::from(date.month0())))
        .and_then(|v| v.checked_add(months))
        .ok_or_else(|| EngineError::new(ErrorCode::NumericValueOutOfRange, "DATEADD overflow"))?;
    let year = i32::try_from(total.div_euclid(12))
        .map_err(|_| EngineError::new(ErrorCode::NumericValueOutOfRange, "DATEADD overflow"))?;
    let month = (total.rem_euclid(12) as u32) + 1;
    let day = date.day().min(days_in_month(year, month)?);
    NaiveDate::from_ymd_opt(year, month, day)
        .ok_or_else(|| EngineError::new(ErrorCode::NumericValueOutOfRange, "DATEADD overflow"))
}

fn add_days(date: NaiveDate, days: i64) -> Result<NaiveDate> {
    let result = if days >= 0 {
        date.checked_add_days(chrono::Days::new(days as u64))
    } else {
        date.checked_sub_days(chrono::Days::new(days.unsigned_abs()))
    };
    result.ok_or_else(|| EngineError::new(ErrorCode::NumericValueOutOfRange, "DATEADD overflow"))
}

fn add_duration_nanos(dt: NaiveDateTime, nanos: i128) -> Result<NaiveDateTime> {
    let base = epoch_nanos_from_naive(dt);
    let next = base
        .checked_add(nanos)
        .ok_or_else(|| EngineError::new(ErrorCode::NumericValueOutOfRange, "DATEADD overflow"))?;
    naive_from_epoch_nanos(next)
}

fn calendar_add_temporal(
    part: DatePart,
    amount: i64,
    value: &TemporalValue,
) -> Result<TemporalValue> {
    if amount == 0 && matches!(value, TemporalValue::Zoned { .. }) {
        return Ok(value.clone());
    }
    let adjust_date = |date: NaiveDate| -> Result<NaiveDate> {
        match part {
            DatePart::Year => add_months(
                date,
                amount.checked_mul(12).ok_or_else(|| {
                    EngineError::new(ErrorCode::NumericValueOutOfRange, "DATEADD overflow")
                })?,
            ),
            DatePart::Quarter => add_months(
                date,
                amount.checked_mul(3).ok_or_else(|| {
                    EngineError::new(ErrorCode::NumericValueOutOfRange, "DATEADD overflow")
                })?,
            ),
            DatePart::Month => add_months(date, amount),
            DatePart::Week => add_days(
                date,
                amount.checked_mul(7).ok_or_else(|| {
                    EngineError::new(ErrorCode::NumericValueOutOfRange, "DATEADD overflow")
                })?,
            ),
            DatePart::Day => add_days(date, amount),
            _ => unreachable!(),
        }
    };
    if part.is_subday() {
        let unit = part.unit_nanos().unwrap_or(1);
        let delta = i128::from(amount).checked_mul(unit).ok_or_else(|| {
            EngineError::new(ErrorCode::NumericValueOutOfRange, "DATEADD overflow")
        })?;
        let base = match value {
            TemporalValue::Date(date) => date.and_hms_opt(0, 0, 0).expect("valid midnight"),
            TemporalValue::Naive(dt) | TemporalValue::Zoned { local: dt, .. } => *dt,
        };
        if let TemporalValue::Zoned { tz, epoch, .. } = value {
            let epoch = epoch
                .checked_add(delta)
                .ok_or_else(|| invalid_type("DATEADD overflow"))?;
            let local = Utc
                .from_utc_datetime(&naive_from_epoch_nanos(epoch)?)
                .with_timezone(tz)
                .naive_local();
            return Ok(TemporalValue::Zoned {
                local,
                tz: *tz,
                epoch,
            });
        }
        let next = add_duration_nanos(base, delta)?;
        return Ok(TemporalValue::Naive(next));
    }
    match value {
        TemporalValue::Date(date) => Ok(TemporalValue::Date(adjust_date(*date)?)),
        TemporalValue::Naive(dt) => Ok(TemporalValue::Naive(NaiveDateTime::new(
            adjust_date(dt.date())?,
            dt.time(),
        ))),
        TemporalValue::Zoned { local, tz, .. } => {
            let local = NaiveDateTime::new(adjust_date(local.date())?, local.time());
            Ok(TemporalValue::Zoned {
                local,
                tz: *tz,
                epoch: local_to_epoch_nanos(local, Some(*tz))?,
            })
        }
    }
}

fn datediff_scalar(
    weeks: compatibility::WeekRules,
    part: DatePart,
    start: &TemporalValue,
    end: &TemporalValue,
) -> Result<i64> {
    let diff = if part.is_subday() {
        let unit = part.unit_nanos().unwrap_or(1);
        let boundary = |v: &TemporalValue| -> Result<i128> {
            let nanos = match v {
                TemporalValue::Zoned { epoch, .. }
                    if matches!(
                        (start, end),
                        (TemporalValue::Zoned { .. }, TemporalValue::Zoned { .. })
                    ) =>
                {
                    *epoch
                }
                _ => epoch_nanos_from_naive(v.local()),
            };
            Ok(nanos.div_euclid(unit))
        };
        let start = boundary(start)?;
        let end = boundary(end)?;
        i64::try_from(end.checked_sub(start).ok_or_else(|| {
            EngineError::new(ErrorCode::NumericValueOutOfRange, "DATEDIFF overflow")
        })?)
        .map_err(|_| EngineError::new(ErrorCode::NumericValueOutOfRange, "DATEDIFF overflow"))?
    } else {
        let start_date = start.date();
        let end_date = end.date();
        match part {
            DatePart::Year => i64::from(end_date.year()) - i64::from(start_date.year()),
            DatePart::Quarter => {
                (i64::from(end_date.year()) * 4 + i64::from(end_date.month0()) / 3)
                    - (i64::from(start_date.year()) * 4 + i64::from(start_date.month0()) / 3)
            }
            DatePart::Month => {
                (i64::from(end_date.year()) * 12 + i64::from(end_date.month0()))
                    - (i64::from(start_date.year()) * 12 + i64::from(start_date.month0()))
            }
            DatePart::Week => {
                let index = |date: NaiveDate| -> i64 {
                    let days = date.signed_duration_since(epoch_date()).num_days();
                    let offset = weeks.offset(date);
                    (days - offset).div_euclid(7)
                };
                index(end_date) - index(start_date)
            }
            DatePart::Day => end_date.signed_duration_since(start_date).num_days(),
            _ => unreachable!(),
        }
    };
    Ok(diff)
}

fn dateadd_return_type(part: DatePart, input: &DataType) -> Result<DataType> {
    match input {
        DataType::Time64(_) if part.is_subday() => Ok(input.clone()),
        DataType::Date32 | DataType::Date64 => {
            if part.is_subday() {
                Ok(DataType::Timestamp(TimeUnit::Microsecond, None))
            } else {
                Ok(DataType::Date32)
            }
        }
        t if crate::formats::stored_tz(t) => Ok(input.clone()),
        DataType::Timestamp(_, _) => Ok(input.clone()),
        DataType::Null => Ok(DataType::Null),
        other => Err(unsupported(format!(
            "DATEADD does not support input type {other}."
        ))),
    }
}

fn datediff_return_type() -> DataType {
    DataType::Int64
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct DateAddFn {
    part: DatePart,
    name: &'static str,
    signature: Signature,
}

impl DateAddFn {
    fn for_part(part: DatePart) -> (&'static str, Self) {
        let name: &'static str = match part {
            DatePart::Year => "__lh_dateadd_year",
            DatePart::Quarter => "__lh_dateadd_quarter",
            DatePart::Month => "__lh_dateadd_month",
            DatePart::Week => "__lh_dateadd_week",
            DatePart::Day => "__lh_dateadd_day",
            DatePart::Hour => "__lh_dateadd_hour",
            DatePart::Minute => "__lh_dateadd_minute",
            DatePart::Second => "__lh_dateadd_second",
            DatePart::Millisecond => "__lh_dateadd_millisecond",
            DatePart::Microsecond => "__lh_dateadd_microsecond",
            DatePart::Nanosecond => "__lh_dateadd_nanosecond",
        };
        (
            name,
            Self {
                part,
                name,
                signature: Signature::any(2, Volatility::Immutable),
            },
        )
    }
}

impl ScalarUDFImpl for DateAddFn {
    fn name(&self) -> &str {
        self.name
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, arg_types: &[DataType]) -> DFResult<DataType> {
        if arg_types.len() != 2 {
            return Err(engine_error(syntax("DATEADD expects three arguments.")));
        }
        if !is_numeric_type(&arg_types[0]) && arg_types[0] != DataType::Null {
            return Err(engine_error(syntax("DATEADD value must be numeric.")));
        }
        dateadd_return_type(self.part, &arg_types[1]).map_err(engine_error)
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> DFResult<ColumnarValue> {
        let scalar = all_scalar(&args.args);
        let arrays = ColumnarValue::values_to_arrays(&args.args)?;
        let len = arrays[0].len();
        let out_ty = dateadd_return_type(self.part, arrays[1].data_type()).map_err(engine_error)?;
        let amounts = cast_array(&arrays[0], &DataType::Int64).map_err(engine_error)?;
        let amounts = amounts
            .as_any()
            .downcast_ref::<Int64Array>()
            .ok_or_else(|| engine_error(EngineError::internal("Invalid DATEADD amount")))?;
        let null_out = null_scalar(&out_ty).map_err(engine_error)?;
        let mut values = Vec::with_capacity(len);
        for row in 0..len {
            let input = scalar_from_array(&arrays[1], row).map_err(engine_error)?;
            let Some(temporal) =
                decode_temporal(&input, arrays[1].data_type()).map_err(engine_error)?
            else {
                values.push(null_out.clone());
                continue;
            };
            if amounts.is_null(row) {
                values.push(null_out.clone());
                continue;
            }
            let result = calendar_add_temporal(self.part, amounts.value(row), &temporal)
                .and_then(|v| encode_temporal(&v, &out_ty))
                .map_err(engine_error)?;
            values.push(result);
        }
        finish_values(values, scalar, &out_ty)
    }
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct DateDiffFn {
    weeks: compatibility::WeekRules,
    part: DatePart,
    name: &'static str,
    signature: Signature,
}

impl DateDiffFn {
    fn for_part(part: DatePart) -> (&'static str, Self) {
        let name: &'static str = match part {
            DatePart::Year => "__lh_datediff_year",
            DatePart::Quarter => "__lh_datediff_quarter",
            DatePart::Month => "__lh_datediff_month",
            DatePart::Week => "__lh_datediff_week",
            DatePart::Day => "__lh_datediff_day",
            DatePart::Hour => "__lh_datediff_hour",
            DatePart::Minute => "__lh_datediff_minute",
            DatePart::Second => "__lh_datediff_second",
            DatePart::Millisecond => "__lh_datediff_millisecond",
            DatePart::Microsecond => "__lh_datediff_microsecond",
            DatePart::Nanosecond => "__lh_datediff_nanosecond",
        };
        (
            name,
            Self {
                weeks: Default::default(),
                part,
                name,
                signature: Signature::any(2, Volatility::Immutable),
            },
        )
    }
}

impl ScalarUDFImpl for DateDiffFn {
    fn name(&self) -> &str {
        self.name
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, arg_types: &[DataType]) -> DFResult<DataType> {
        if arg_types.len() != 2 {
            return Err(engine_error(syntax("DATEDIFF expects three arguments.")));
        }
        if self.part.is_subday()
            && arg_types
                .iter()
                .all(|t| matches!(t, DataType::Time64(_) | DataType::Null))
        {
            return Ok(datediff_return_type());
        }
        for ty in arg_types {
            if !crate::formats::stored_tz(ty)
                && !matches!(
                    ty,
                    DataType::Date32
                        | DataType::Date64
                        | DataType::Timestamp(_, _)
                        | DataType::Null
                )
            {
                return Err(engine_error(unsupported(format!(
                    "DATEDIFF does not support input type {ty}."
                ))));
            }
        }
        Ok(datediff_return_type())
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> DFResult<ColumnarValue> {
        let scalar = all_scalar(&args.args);
        let arrays = ColumnarValue::values_to_arrays(&args.args)?;
        let len = arrays[0].len();
        let null_out = ScalarValue::Int64(None);
        let mut values = Vec::with_capacity(len);
        for row in 0..len {
            let start = scalar_from_array(&arrays[0], row).map_err(engine_error)?;
            let end = scalar_from_array(&arrays[1], row).map_err(engine_error)?;
            let Some(start) =
                decode_temporal(&start, arrays[0].data_type()).map_err(engine_error)?
            else {
                values.push(null_out.clone());
                continue;
            };
            let Some(end) = decode_temporal(&end, arrays[1].data_type()).map_err(engine_error)?
            else {
                values.push(null_out.clone());
                continue;
            };
            let diff =
                datediff_scalar(self.weeks, self.part, &start, &end).map_err(engine_error)?;
            values.push(ScalarValue::Int64(Some(diff)));
        }
        finish_values(values, scalar, &DataType::Int64)
    }
}

fn substr_re(args: &[ColumnarValue]) -> DFResult<ColumnarValue> {
    let scalar = args.iter().all(|v| matches!(v, ColumnarValue::Scalar(_)));
    let arrays = ColumnarValue::values_to_arrays(args)?;
    let mut values = Vec::new();
    let mut last: Option<regex::Regex> = None;
    for i in 0..arrays[0].len() {
        let [
            ScalarValue::Utf8(Some(text)),
            ScalarValue::Utf8(Some(pattern)),
            ScalarValue::Int64(Some(pos)),
            ScalarValue::Int64(Some(n)),
            ScalarValue::Utf8(Some(flags)),
            ScalarValue::Int64(Some(group)),
        ] = [
            ScalarValue::try_from_array(&arrays[0], i)?,
            ScalarValue::try_from_array(&arrays[1], i)?,
            ScalarValue::try_from_array(&arrays[2], i)?,
            ScalarValue::try_from_array(&arrays[3], i)?,
            ScalarValue::try_from_array(&arrays[4], i)?,
            ScalarValue::try_from_array(&arrays[5], i)?,
        ]
        else {
            values.push(ScalarValue::Utf8(None));
            continue;
        };
        if pos < 1 || n < 1 {
            return Err(DataFusionError::Execution(
                "Expected positive position and occurrence".into(),
            ));
        }
        if !(0..=1024).contains(&group) || !flags.chars().all(|c| "icmse".contains(c)) {
            return Err(DataFusionError::Execution(
                "Invalid REGEXP_SUBSTR options".into(),
            ));
        }
        let mut opts = String::new();
        if flags
            .rfind(['c', 'i'])
            .is_some_and(|i| flags[i..].starts_with('i'))
        {
            opts.push('i');
        }
        for c in ['m', 's'] {
            if flags.contains(c) {
                opts.push(c);
            }
        }
        let pattern = if opts.is_empty() {
            pattern
        } else {
            format!("(?{opts}){pattern}")
        };
        let group = if group == 0 && flags.contains('e') {
            1
        } else {
            group as usize
        };
        if last.as_ref().is_none_or(|r| r.as_str() != pattern) {
            last = Some(
                regex::Regex::new(&pattern)
                    .map_err(|e| DataFusionError::Execution(e.to_string()))?,
            );
        }
        let start = if pos == 1 {
            Some(0)
        } else {
            text.char_indices()
                .nth((pos - 1) as usize)
                .map(|(offset, _)| offset)
        };
        let found = start
            .and_then(|start| {
                last.as_ref()?
                    .captures_iter(&text[start..])
                    .nth((n - 1) as usize)
            })
            .and_then(|m| m.get(group).map(|v| v.as_str().to_owned()));
        values.push(ScalarValue::Utf8(found));
    }
    finish_values(values, scalar, &DataType::Utf8)
}

/// Register Snowflake-compatible functions. DECODE uses a private function and
/// does not shadow DataFusion's internal binary hex decode.
pub(crate) fn register(ctx: &SessionContext, security: &crate::SecurityContext) {
    let weeks = compatibility::WeekRules::new(&security.formats);
    compatibility::register(ctx, weeks);
    for udf in [
        datafusion::functions::core::coalesce(),
        datafusion::functions::core::nullif(),
        datafusion::functions::core::greatest(),
        datafusion::functions::core::least(),
        datafusion::functions::datetime::date_part(),
        datafusion::functions::datetime::date_trunc(),
    ] {
        if matches!(udf.name(), "greatest" | "least") {
            ctx.register_udf(crate::numeric::OffsetAware::wrap(udf.clone(), true));
        }
        ctx.register_udf(crate::numeric::OffsetAware::wrap(udf, false));
    }
    ctx.register_udf(datafusion::logical_expr::create_udf(
        "__lh_substr_re",
        vec![
            DataType::Utf8,
            DataType::Utf8,
            DataType::Int64,
            DataType::Int64,
            DataType::Utf8,
            DataType::Int64,
        ],
        DataType::Utf8,
        Volatility::Immutable,
        Arc::new(substr_re),
    ));
    for (name, signature) in [
        ("__lh_round_even", Signature::any(2, Volatility::Immutable)),
        ("__lh_round_away", Signature::any(2, Volatility::Immutable)),
        ("__lh_mode", Signature::any(1, Volatility::Immutable)),
        (
            "__lh_convert_timezone",
            Signature::one_of(
                [
                    TimeUnit::Nanosecond,
                    TimeUnit::Microsecond,
                    TimeUnit::Millisecond,
                    TimeUnit::Second,
                ]
                .into_iter()
                .map(|unit| {
                    TypeSignature::Exact(vec![
                        DataType::Utf8,
                        DataType::Utf8,
                        DataType::Timestamp(unit, None),
                    ])
                })
                .collect(),
                Volatility::Immutable,
            ),
        ),
        (
            "__lh_uniform",
            Signature::exact(vec![DataType::Int64; 3], Volatility::Immutable),
        ),
    ] {
        ctx.register_udf(ScalarUDF::new_from_impl(discrete::Discrete {
            name,
            signature,
        }));
    }
    ctx.register_udf(ScalarUDF::new_from_impl(DecodeFn::new()));
    ctx.register_udf(ScalarUDF::new_from_impl(IffFn::new()));
    for part in DatePart::ALL {
        let (_, add) = DateAddFn::for_part(part);
        ctx.register_udf(ScalarUDF::new_from_impl(add));
        let (_, mut diff) = DateDiffFn::for_part(part);
        diff.weeks = weeks;
        ctx.register_udf(ScalarUDF::new_from_impl(diff));
    }
    ctx.register_udaf(AggregateUDF::new_from_impl(ListAggFn::new()));
    ctx.register_udf(ScalarUDF::new_from_impl(RlikeFn::new()));
}

#[cfg(test)]
mod tests {
    use super::*;
    use datafusion::arrow::array::{RecordBatch, StringArray};
    use datafusion::arrow::util::display::array_value_to_string;
    use datafusion::datasource::MemTable;
    #[tokio::test]
    async fn fourth_gap_boundaries() {
        assert!(
            run("SELECT MIN_BY(a,b) OVER () FROM (VALUES (1,2)) t(a,b)")
                .await
                .is_err()
        );
        assert!(
            run("SELECT MAX_BY(DISTINCT a,b) FROM (VALUES (1,2)) t(a,b)")
                .await
                .is_err()
        );
        let included=run("SELECT col,val FROM (SELECT 1 AS a,CAST(NULL AS INT) AS b) UNPIVOT INCLUDE NULLS (val FOR col IN (a,b)) ORDER BY col").await.unwrap();
        assert_eq!(included[1], vec![Some("B".into()), None]);

        let rows=run("SELECT k,col,val FROM (SELECT 1 AS k, 10 AS a, CAST(NULL AS INT) AS b) UNPIVOT(val FOR col IN (a,b))").await.unwrap();
        assert_eq!(
            rows,
            vec![vec![Some("1".into()), Some("A".into()), Some("10".into())]]
        );
        let rows =
            run("SELECT MIN_BY(g,n),MAX_BY(g,n) FROM (VALUES ('z',NULL),('b',2),('a',1)) t(g,n)")
                .await
                .unwrap();
        assert_eq!(rows[0], vec![Some("a".into()), Some("b".into())]);
        let rows = run("SELECT MIN_BY(g,n) FROM (VALUES ('z',CAST(NULL AS INT))) t(g,n)")
            .await
            .unwrap();
        assert_eq!(rows[0], vec![None]);
    }
    #[tokio::test]
    async fn third_gap_boundaries() {
        let rows=run("SELECT * FROM (SELECT k,g,v FROM (VALUES (1,'a',7),(2,'b',8)) t(k,g,v)) PIVOT(SUM(V) FOR G IN ('a' AS aa,'b' AS bb)) ORDER BY k").await.unwrap();
        assert_eq!(rows[0], vec![Some("1".into()), Some("7".into()), None]);
        assert_eq!(rows[1], vec![Some("2".into()), None, Some("8".into())]);
        let rows = run("SELECT RATIO_TO_REPORT(v) OVER () FROM (VALUES (3),(-3)) t(v)")
            .await
            .unwrap();
        assert_eq!(rows, vec![vec![None], vec![None]]);
        let rows = run(
            "SELECT REGEXP_SUBSTR('A1a2','a([0-9])',1,2,'ie'),REGEXP_SUBSTR('a','(a)',1,1,'e',2)",
        )
        .await
        .unwrap();
        assert_eq!(rows[0], vec![Some("2".into()), None]);
    }
    #[tokio::test]
    async fn regexp_empty_and_unicode() {
        let rows=run("SELECT REGEXP_SUBSTR('', 'a*'),REGEXP_SUBSTR('あ1い2','[0-9]',3),REGEXP_SUBSTR('a','a',1,2)").await.unwrap();
        assert_eq!(rows[0], [Some(String::new()), Some("2".into()), None]);
    }
    #[tokio::test]
    async fn window_aggregates_keep_rows() {
        let rows=run("SELECT MODE(x) OVER (), PERCENTILE_DISC(0.5) WITHIN GROUP (ORDER BY x DESC) OVER (PARTITION BY k) FROM (VALUES (1,1),(1,1),(1,2),(2,9),(2,NULL)) t(k,x) ORDER BY k").await.unwrap();
        assert_eq!(rows.len(), 5);
        for (i, row) in rows.iter().enumerate() {
            assert_eq!(row[0].as_deref(), Some("1"));
            assert_eq!(row[1].as_deref(), Some(if i < 3 { "1" } else { "9" }));
        }
        assert!(
            run("SELECT MODE(x) OVER (ORDER BY x) FROM (VALUES (1)) t(x)")
                .await
                .is_err()
        );
    }

    fn session_with_table() -> SessionContext {
        let ctx = crate::engine::base_session(&crate::SecurityContext::default());
        let schema = Arc::new(datafusion::arrow::datatypes::Schema::new(vec![
            datafusion::arrow::datatypes::Field::new("ID", DataType::Int64, false),
            datafusion::arrow::datatypes::Field::new("NAME", DataType::Utf8, true),
            datafusion::arrow::datatypes::Field::new("D", DataType::Date32, true),
            datafusion::arrow::datatypes::Field::new(
                "TS",
                DataType::Timestamp(TimeUnit::Microsecond, None),
                true,
            ),
        ]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(vec![1, 2, 3])),
                Arc::new(StringArray::from(vec![Some("a"), Some("b"), None])),
                Arc::new(datafusion::arrow::array::Date32Array::from(vec![
                    Some(20089),
                    Some(20090),
                    None,
                ])),
                Arc::new(datafusion::arrow::array::TimestampMicrosecondArray::from(
                    vec![Some(0), Some(86_400_000_000), None],
                )),
            ],
        )
        .unwrap();
        ctx.register_table(
            datafusion::sql::TableReference::bare("T"),
            Arc::new(MemTable::try_new(schema, vec![vec![batch]]).unwrap()),
        )
        .unwrap();
        ctx
    }

    async fn run(sql: &str) -> Result<Vec<Vec<Option<String>>>> {
        run_with_ctx(&session_with_table(), sql).await
    }

    async fn run_with_ctx(ctx: &SessionContext, sql: &str) -> Result<Vec<Vec<Option<String>>>> {
        let stmt = crate::engine::parse_one(sql)?;
        let sql = match stmt {
            datafusion::sql::parser::Statement::Statement(mut s) => {
                rewrite_statement(s.as_mut())?;
                s.to_string()
            }
            other => other.to_string(),
        };
        let batches = ctx
            .sql(&sql)
            .await
            .map_err(EngineError::from)?
            .collect()
            .await
            .map_err(EngineError::from)?;
        Ok(batches
            .iter()
            .flat_map(|b| {
                (0..b.num_rows()).map(move |i| {
                    (0..b.num_columns())
                        .map(|c| {
                            if b.column(c).is_null(i) {
                                None
                            } else {
                                array_value_to_string(b.column(c), i).ok()
                            }
                        })
                        .collect()
                })
            })
            .collect())
    }

    #[tokio::test]
    async fn mixed_decimal_decode_is_order_independent() {
        let rows = run(
            "SELECT DECODE(1, 1, 1, 2, CAST(0.1 AS DECIMAL(2,1)), CAST(0.01 AS DECIMAL(3,2))),
                    DECODE(1, 2, CAST(0.1 AS DECIMAL(2,1)), 3, CAST(0.01 AS DECIMAL(3,2)), 1)",
        )
        .await
        .unwrap();
        assert_eq!(rows[0], [Some("1.00".into()), Some("1.00".into())]);
    }

    #[test]
    fn mixed_decimal_digit_budget() {
        use DataType::{Decimal128 as D, Int8, Int16, Int64, UInt64};
        for types in [[Int64, D(2, 1), D(3, 2)], [D(3, 2), D(2, 1), Int64]] {
            assert_eq!(common_type(&types).unwrap(), D(21, 2));
        }
        assert_eq!(common_type(&[Int8, Int16, D(33, 33)]).unwrap(), D(38, 33));
        assert_eq!(common_type(&[UInt64, D(18, 18)]).unwrap(), D(38, 18));
        assert!(common_type(&[UInt64, D(19, 19)]).is_err());
    }

    #[test]
    fn decimal_branch_precision_limit() {
        use DataType::Decimal128 as D;
        assert_eq!(common_type(&[D(5, 4), D(5, 0)]).unwrap(), D(9, 4));
        assert_eq!(common_type(&[D(34, 0), D(5, 4)]).unwrap(), D(38, 4));
        assert_eq!(common_type(&[D(3, -2), D(5, 4)]).unwrap(), D(9, 4));
        let err = common_type(&[D(35, 0), D(5, 4)]).unwrap_err();
        assert!(err.to_string().contains("requires 39 digits"), "{err}");
    }

    #[tokio::test]
    async fn decimal_branch_preserves_integer_and_fractional_digits() {
        let rows = run(
            "SELECT IFF(TRUE, CAST(99999 AS DECIMAL(5,0)), CAST(0.1234 AS DECIMAL(5,4))),
                    IFF(FALSE, CAST(99999 AS DECIMAL(5,0)), CAST(0.1234 AS DECIMAL(5,4))),
                    DECODE(1, 1, CAST(99999 AS DECIMAL(5,0)), CAST(0.1234 AS DECIMAL(5,4))),
                    DECODE(CAST(99999 AS DECIMAL(5,0)), CAST(0.1234 AS DECIMAL(5,4)), 1, 2)",
        )
        .await
        .unwrap();
        assert_eq!(
            rows[0],
            ["99999.0000", "0.1234", "99999.0000", "2"].map(|v| Some(v.to_owned()))
        );
    }

    #[tokio::test]
    async fn decode_iff_and_rlike_semantics() {
        assert_eq!(
            run("SELECT DECODE(1,1,'a','b') AS C").await.unwrap(),
            vec![vec![Some("a".into())]]
        );
        assert_eq!(
            run("SELECT DECODE(NULL,NULL,'match','other') AS C")
                .await
                .unwrap(),
            vec![vec![Some("match".into())]]
        );
        assert_eq!(
            run("SELECT DECODE(2,1,'a','b') AS C").await.unwrap(),
            vec![vec![Some("b".into())]]
        );
        assert_eq!(
            run("SELECT DECODE(2,1,'a') AS C").await.unwrap(),
            vec![vec![None]]
        );
        assert_eq!(
            run("SELECT DECODE(1,1,'a',2,'b','z') AS C").await.unwrap(),
            vec![vec![Some("a".into())]]
        );
        assert_eq!(
            run("SELECT IFF(TRUE,1,2) AS A, IFF(FALSE,1,2) AS B, IFF(NULL,1,2) AS C")
                .await
                .unwrap(),
            vec![vec![Some("1".into()), Some("2".into()), Some("2".into())]]
        );
        assert_eq!(
            run("SELECT RLIKE('abc','a.*') AS A, RLIKE('abc','b') AS B, RLIKE('abc','.*b.*') AS C")
                .await
                .unwrap(),
            vec![vec![
                Some("true".into()),
                Some("false".into()),
                Some("true".into())
            ]]
        );
        assert_eq!(
            run("SELECT RLIKE('Abc','abc') AS A, RLIKE('Abc','abc','i') AS B, RLIKE('Abc','abc','c') AS C").await.unwrap(),
            vec![vec![
                Some("false".into()),
                Some("true".into()),
                Some("false".into())
            ]]
        );
        assert_eq!(
            run("SELECT RLIKE('a\nb','a.b') AS A, RLIKE('a\nb','a.b','s') AS B, RLIKE('a\nb','a\n^b','m') AS C").await.unwrap(),
            vec![vec![
                Some("false".into()),
                Some("true".into()),
                Some("true".into())
            ]]
        );
        assert_eq!(
            run("SELECT RLIKE(NULL,'a') AS A, RLIKE('a',NULL) AS B, RLIKE('a','a',NULL) AS C")
                .await
                .unwrap(),
            vec![vec![None, None, None]]
        );
        assert_eq!(
            run("SELECT 'abc' RLIKE 'b' AS A, 'abc' RLIKE 'a.*' AS B, 'abc' NOT RLIKE 'b' AS C")
                .await
                .unwrap(),
            vec![vec![
                Some("false".into()),
                Some("true".into()),
                Some("true".into())
            ]]
        );
        assert_eq!(
            run("SELECT NAME FROM T WHERE NAME RLIKE 'a' ORDER BY ID")
                .await
                .unwrap(),
            vec![vec![Some("a".into())]]
        );
        assert_eq!(
            run("SELECT CAST(__lh_text_from_hex('6162') AS VARCHAR) AS H")
                .await
                .unwrap(),
            vec![vec![Some("ab".into())]]
        );
        let err = run("SELECT CAST(decode('6162', 'hex') AS VARCHAR)")
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::SyntaxError, "{err}");
        let err = run("SELECT DECODE(1, 1)").await.unwrap_err();
        assert_eq!(err.code, ErrorCode::SyntaxError, "{err}");
        let err = run("SELECT RLIKE('abc')").await.unwrap_err();
        assert!(
            matches!(
                err.code,
                ErrorCode::SyntaxError | ErrorCode::InvalidValueForType
            ),
            "{err}"
        );
        let err = run("SELECT RLIKE('abc','abc','g')").await.unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidParameterValue, "{err}");
        let err = run("SELECT RLIKE('abc','(')").await.unwrap_err();
        assert_eq!(err.code, ErrorCode::SyntaxError, "{err}");
    }

    #[test]
    fn snowflake_minute_and_month_are_distinct() {
        assert_eq!(
            super::DatePart::from_name("M"),
            Some(super::DatePart::Minute)
        );
        assert_eq!(
            super::DatePart::from_name("MM"),
            Some(super::DatePart::Month)
        );
        assert_eq!(
            super::DatePart::from_name("usec"),
            Some(super::DatePart::Microsecond)
        );
    }

    #[tokio::test]
    async fn dateadd_and_datediff_types_nulls_and_boundaries() {
        assert_eq!(
            run("SELECT DATEADD(day,1,DATE '2025-01-01') AS D")
                .await
                .unwrap(),
            vec![vec![Some("2025-01-02".into())]]
        );
        assert_eq!(
            run("SELECT DATEADD(month,1,DATE '2025-01-31') AS D")
                .await
                .unwrap(),
            vec![vec![Some("2025-02-28".into())]]
        );
        assert_eq!(
            run("SELECT DATEADD(year,1,DATE '2024-02-29') AS D")
                .await
                .unwrap(),
            vec![vec![Some("2025-02-28".into())]]
        );
        assert_eq!(
            run("SELECT DATEADD(day,1,CAST(NULL AS DATE)) AS D, DATEADD(day,NULL,DATE '2025-01-01') AS N").await.unwrap(),
            vec![vec![None, None]]
        );
        assert_eq!(
            run("SELECT DATEDIFF(day,DATE '2025-01-01',DATE '2025-01-03') AS D, DATEDIFF(month,DATE '2025-01-31',DATE '2025-02-01') AS M").await.unwrap(),
            vec![vec![Some("2".into()), Some("1".into())]]
        );
        assert_eq!(
            run("SELECT DATEDIFF(day,DATE '2025-01-03',DATE '2025-01-01') AS D, DATEDIFF(day,NULL,DATE '2025-01-01') AS N").await.unwrap(),
            vec![vec![Some("-2".into()), None]]
        );
        assert_eq!(
            run("SELECT DATEADD(day,1,TS) AS D FROM T WHERE ID=1")
                .await
                .unwrap(),
            vec![vec![Some("1970-01-02T00:00:00".into())]]
        );
        assert_eq!(
            run("SELECT DATEDIFF(hour, TIMESTAMP '1969-12-31 23:30:00', TIMESTAMP '1970-01-01 00:30:00') AS H, DATEDIFF(day, DATE '1969-12-31', DATE '1970-01-01') AS D").await.unwrap(),
            vec![vec![Some("1".into()), Some("1".into())]]
        );
        assert_eq!(
            run("SELECT DATEDIFF(second, TIMESTAMP '1969-12-31 23:59:59.500', TIMESTAMP '1970-01-01 00:00:00.500') AS S, DATEDIFF(hour, TIMESTAMP '1970-01-01 00:30:00', TIMESTAMP '1969-12-31 23:30:00') AS N").await.unwrap(),
            vec![vec![Some("1".into()), Some("-1".into())]]
        );
        let err = run("SELECT DATEADD(day,1,'2025-01-01')").await.unwrap_err();
        assert_eq!(err.code, ErrorCode::FeatureNotSupported, "{err}");
        let err = run("SELECT DATEADD(nope,1,DATE '2025-01-01')")
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::SyntaxError, "{err}");
    }

    #[tokio::test]
    async fn listagg_default_delimiter_and_within_group_order() {
        assert_eq!(
            run("SELECT LISTAGG('a', ',') AS C").await.unwrap(),
            vec![vec![Some("a".into())]]
        );
        assert_eq!(
            run("SELECT LISTAGG(NAME) WITHIN GROUP (ORDER BY ID) AS C FROM T")
                .await
                .unwrap(),
            vec![vec![Some("ab".into())]]
        );
        assert_eq!(
            run("SELECT LISTAGG(NAME, '-' ORDER BY ID DESC) AS C FROM T")
                .await
                .unwrap(),
            vec![vec![Some("b-a".into())]]
        );
        assert_eq!(
            run("SELECT LISTAGG(NAME, '-' ORDER BY ID) AS C FROM T")
                .await
                .unwrap(),
            vec![vec![Some("a-b".into())]]
        );
        assert_eq!(
            run("SELECT LISTAGG(DISTINCT NAME, ',') WITHIN GROUP (ORDER BY NAME) AS C FROM (VALUES ('x'),('x'),('y')) AS V(NAME)").await.unwrap(),
            vec![vec![Some("x,y".into())]]
        );
        assert_eq!(
            run("SELECT LISTAGG(NAME, '-') WITHIN GROUP (ORDER BY ID DESC) AS C FROM T")
                .await
                .unwrap(),
            vec![vec![Some("b-a".into())]]
        );
        assert_eq!(
            run("SELECT LISTAGG(NAME, '-') WITHIN GROUP (ORDER BY ID) AS C FROM T WHERE NAME IS NULL").await.unwrap(),
            vec![vec![Some("".into())]]
        );
        assert_eq!(
            run("SELECT LISTAGG(NAME, ',') AS C FROM T WHERE ID < 0")
                .await
                .unwrap(),
            vec![vec![Some("".into())]]
        );
        assert_eq!(
            run("SELECT LISTAGG(NAME, NULL) AS C FROM T").await.unwrap(),
            vec![vec![None]]
        );
        let err = run("SELECT LISTAGG(NAME, ID) AS C FROM T")
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::SyntaxError, "{err}");
        let err = run("SELECT LISTAGG(NAME, CONCAT(',', '-')) AS C FROM T")
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::SyntaxError, "{err}");
    }

    #[tokio::test]
    async fn listagg_mixed_orderings_in_one_select_are_independent() {
        assert_eq!(
            run("SELECT
                   LISTAGG(NAME, ',') WITHIN GROUP (ORDER BY ID) AS L_ASC,
                   LISTAGG(NAME, '-') WITHIN GROUP (ORDER BY ID DESC) AS L_DESC,
                   LISTAGG(NAME) WITHIN GROUP (ORDER BY ID) AS L_DEFAULT,
                   LISTAGG(NAME, NULL) AS L_NULL_DELIM,
                   LISTAGG(NAME, '/') WITHIN GROUP (ORDER BY NAME DESC) AS L_NAME_DESC
                 FROM T")
            .await
            .unwrap(),
            vec![vec![
                Some("a,b".into()),
                Some("b-a".into()),
                Some("ab".into()),
                None,
                Some("b/a".into()),
            ]]
        );
    }

    #[tokio::test]
    async fn listagg_mixed_orderings_merge_across_partitions_and_groups() {
        let ctx = crate::engine::base_session(&crate::SecurityContext::default());
        let schema = Arc::new(datafusion::arrow::datatypes::Schema::new(vec![
            Field::new("G", DataType::Utf8, false),
            Field::new("ID", DataType::Int64, false),
            Field::new("NAME", DataType::Utf8, true),
        ]));
        let partition_one = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(StringArray::from(vec!["x", "x", "y"])),
                Arc::new(Int64Array::from(vec![2, 5, 1])),
                Arc::new(StringArray::from(vec![Some("b"), Some("e"), Some("p")])),
            ],
        )
        .unwrap();
        let partition_two = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(StringArray::from(vec!["x", "x", "x", "y", "y"])),
                Arc::new(Int64Array::from(vec![1, 4, 3, 3, 2])),
                Arc::new(StringArray::from(vec![
                    Some("a"),
                    Some("d"),
                    None,
                    Some("q"),
                    Some("r"),
                ])),
            ],
        )
        .unwrap();
        ctx.register_table(
            datafusion::sql::TableReference::bare("PART"),
            Arc::new(
                MemTable::try_new(schema, vec![vec![partition_one], vec![partition_two]]).unwrap(),
            ),
        )
        .unwrap();

        assert_eq!(
            run_with_ctx(
                &ctx,
                "SELECT
                   G,
                   LISTAGG(NAME, ',') WITHIN GROUP (ORDER BY ID ASC) AS L_ASC,
                   LISTAGG(NAME, '-') WITHIN GROUP (ORDER BY ID DESC) AS L_DESC,
                   LISTAGG(NAME, '/') WITHIN GROUP (ORDER BY NAME) AS L_NAME,
                   LISTAGG(NAME) WITHIN GROUP (ORDER BY ID DESC) AS L_DEFAULT
                 FROM PART
                 GROUP BY G
                 ORDER BY G"
            )
            .await
            .unwrap(),
            vec![
                vec![
                    Some("x".into()),
                    Some("a,b,d,e".into()),
                    Some("e-d-b-a".into()),
                    Some("a/b/d/e".into()),
                    Some("edba".into()),
                ],
                vec![
                    Some("y".into()),
                    Some("p,r,q".into()),
                    Some("q-r-p".into()),
                    Some("p/q/r".into()),
                    Some("qrp".into()),
                ],
            ]
        );
        assert_eq!(
            run_with_ctx(
                &ctx,
                "SELECT
                   LISTAGG(NAME, ',') WITHIN GROUP (ORDER BY NAME ASC) AS L_ASC,
                   LISTAGG(NAME, '-') WITHIN GROUP (ORDER BY NAME DESC) AS L_DESC
                 FROM PART"
            )
            .await
            .unwrap(),
            vec![vec![
                Some("a,b,d,e,p,q,r".into()),
                Some("r-q-p-e-d-b-a".into()),
            ]]
        );
    }

    #[test]
    fn decode_two_args_is_rejected_but_generated_insert_hex_text_is_private() {
        let parse = |sql: &str| {
            let stmt = crate::engine::parse_one(sql).unwrap();
            match stmt {
                datafusion::sql::parser::Statement::Statement(mut s) => {
                    let result = rewrite_statement(s.as_mut());
                    (result, s.to_string())
                }
                other => panic!("expected statement: {other}"),
            }
        };
        let (result, text) = parse("SELECT DECODE(1,1,'a','b'), DATEADD(day,1,DATE '2025-01-01')");
        result.unwrap();
        assert!(text.contains("__lh_decode(1, 1, 'a', 'b')"), "{text}");
        assert!(text.contains("__lh_dateadd_day(1"), "{text}");

        for sql in [
            "SELECT DECODE('6162', 'hex')",
            "SELECT CAST(decode('6162', 'hex') AS VARCHAR)",
        ] {
            let (result, _) = parse(sql);
            assert_eq!(result.unwrap_err().code, ErrorCode::SyntaxError, "{sql}");
        }

        let sql = "INSERT INTO T (NAME) VALUES (CAST(decode('6162', 'hex') AS VARCHAR))";
        let (result, text) = parse(sql);
        result.unwrap();
        assert!(text.contains("__lh_text_from_hex('6162')"), "{text}");
        assert!(!text.contains("decode("), "{text}");
    }

    #[tokio::test]
    async fn function_return_types_and_null_propagation() {
        let ctx = session_with_table();
        let run_one = |sql: &str| {
            let ctx = ctx.clone();
            let sql = sql.to_string();
            async move {
                let stmt = crate::engine::parse_one(&sql).unwrap();
                let sql = match stmt {
                    datafusion::sql::parser::Statement::Statement(mut s) => {
                        rewrite_statement(s.as_mut()).unwrap();
                        s.to_string()
                    }
                    other => other.to_string(),
                };
                let batches = ctx.sql(&sql).await.unwrap().collect().await.unwrap();
                batches[0].schema().field(0).data_type().clone()
            }
        };
        assert_eq!(
            run_one("SELECT DECODE(1, 1, 'a', 'b')").await,
            DataType::Utf8
        );
        assert_eq!(run_one("SELECT IFF(TRUE, 1, 2)").await, DataType::Int64);
        assert_eq!(run_one("SELECT RLIKE('a', 'a')").await, DataType::Boolean);
        assert_eq!(
            run_one("SELECT DATEADD(day, 1, DATE '2025-01-01')").await,
            DataType::Date32
        );
        assert_eq!(
            run_one("SELECT DATEADD(hour, 1, DATE '2025-01-01')").await,
            DataType::Timestamp(TimeUnit::Microsecond, None)
        );
        assert_eq!(
            run_one("SELECT DATEDIFF(day, DATE '2025-01-01', DATE '2025-01-02')").await,
            DataType::Int64
        );
        assert_eq!(
            run_one("SELECT LISTAGG(NAME, ',') FROM T").await,
            DataType::Utf8View
        );
        assert_eq!(
            run("SELECT RLIKE(NULL, 'a') AS A, RLIKE('a', NULL) AS B")
                .await
                .unwrap(),
            vec![vec![None, None]]
        );
        let err = run("SELECT IFF(1, 'a', 'b')").await.unwrap_err();
        assert_eq!(err.code, ErrorCode::SyntaxError, "{err}");
        let err = run("SELECT DATEADD(day, 1, TIME '00:00:00')")
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::FeatureNotSupported, "{err}");
    }
}

#[cfg(test)]
mod compatibility_tests;
