//! ML モデルの学習 SELECT と推論表関数の構文（仕様書 [ml-timeseries.md]）。
//!
//! 学習は通常の永続表 1 件の 2 列（時刻・数値）を直接指定する SELECT に限定する。
//! 推論は `SELECT * FROM TABLE(FORECAST(model, periods))` と
//! `SELECT * FROM TABLE(ANOMALY_DETECTION(model, timestamp, value))` だけを受け付ける。

use std::ops::ControlFlow;

use shirokuma_core::error::{Error, ErrorCode, Result};
use shirokuma_core::ml::MlModelKind;
use sqlparser::ast::{
    Expr, Function, FunctionArg, FunctionArgExpr, GroupByExpr, Query, Select, SelectFlavor,
    SelectItem, SetExpr, Statement, TableFactor, UnaryOperator, Value, Visit, Visitor,
};

use crate::classify::{normalize_ident, normalize_name};
use crate::query;

/// 学習・推論で実行する SELECT の行数上限（上限超過を切り詰めずに検出するため 4096 + 1）。
pub const ML_SELECT_LIMIT: u32 = 4097;

/// 学習に使う直接 2 列の SELECT。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct TrainingSelect {
    /// 正規化した表名（1〜3 部分）。
    pub table: Vec<String>,
    /// 時刻列（正規化済み）。
    pub time_column: String,
    /// 数値列（正規化済み）。
    pub value_column: String,
}

/// 推論の表関数。
#[derive(Clone, PartialEq, Debug)]
pub struct InferencePlan {
    pub kind: MlModelKind,
    /// 正規化したモデル名（1〜3 部分）。
    pub model: Vec<String>,
    pub periods: Option<u16>,
    pub timestamp: Option<String>,
    pub value: Option<f64>,
}

fn invalid(message: impl Into<String>) -> Error {
    Error::new(ErrorCode::InvalidParameterValue, message)
}

fn unsupported(message: impl Into<String>) -> Error {
    Error::new(ErrorCode::FeatureNotSupported, message)
}

fn direct_column(item: &SelectItem) -> Option<String> {
    let expr = match item {
        SelectItem::UnnamedExpr(expr) => expr,
        SelectItem::ExprWithAlias { expr, .. } => expr,
        _ => return None,
    };
    match expr {
        Expr::Identifier(ident) => Some(normalize_ident(ident)),
        Expr::CompoundIdentifier(parts) => parts.last().map(normalize_ident),
        _ => None,
    }
}

/// 追加の句・式・結合・修飾を含まない単純な SELECT 本体か確かめる。
fn validate_plain_select(select: &Select) -> Result<()> {
    if select.flavor != SelectFlavor::Standard
        || !select.optimizer_hints.is_empty()
        || select.distinct.is_some()
        || select.select_modifiers.is_some()
        || select.top.is_some()
        || select.exclude.is_some()
        || select.into.is_some()
        || !select.lateral_views.is_empty()
        || select.prewhere.is_some()
        || select.selection.is_some()
        || !select.connect_by.is_empty()
        || !select.cluster_by.is_empty()
        || !select.distribute_by.is_empty()
        || !select.sort_by.is_empty()
        || select.having.is_some()
        || !select.named_window.is_empty()
        || select.qualify.is_some()
        || select.value_table_mode.is_some()
    {
        return Err(unsupported(
            "ML statements do not support expressions, filters, joins, or modifiers.",
        ));
    }
    match &select.group_by {
        GroupByExpr::Expressions(expressions, modifiers)
            if expressions.is_empty() && modifiers.is_empty() => {}
        _ => return Err(unsupported("ML statements do not support GROUP BY.")),
    }
    Ok(())
}

fn validate_plain_query(query: &Query) -> Result<()> {
    if query.with.is_some()
        || query.order_by.is_some()
        || query.limit_clause.is_some()
        || query.fetch.is_some()
        || !query.locks.is_empty()
        || query.for_clause.is_some()
        || query.settings.is_some()
        || query.format_clause.is_some()
        || !query.pipe_operators.is_empty()
    {
        return Err(unsupported(
            "ML statements require a plain SELECT without additional clauses.",
        ));
    }
    Ok(())
}

/// 学習用の `SELECT <時刻>, <数値> FROM <表>` を検査して正規化する。
pub fn training_select(text: &str) -> Result<TrainingSelect> {
    let stmt = query::parse_statement(text)?;
    let Statement::Query(query) = stmt else {
        return Err(unsupported(
            "ML training requires a single SELECT statement.",
        ));
    };
    training_select_query(&query)
}

pub fn training_select_query(query: &Query) -> Result<TrainingSelect> {
    validate_plain_query(query)?;
    let SetExpr::Select(select) = query.body.as_ref() else {
        return Err(unsupported(
            "ML training requires a single simple SELECT body.",
        ));
    };
    validate_plain_select(select)?;
    if select.projection.len() != 2 {
        return Err(unsupported(
            "ML training requires exactly two direct column references.",
        ));
    }
    let time_column = direct_column(&select.projection[0]).ok_or_else(|| {
        unsupported("ML training requires direct column references without expressions.")
    })?;
    let value_column = direct_column(&select.projection[1]).ok_or_else(|| {
        unsupported("ML training requires direct column references without expressions.")
    })?;
    if time_column == value_column {
        return Err(invalid(
            "ML training requires distinct time and value columns.",
        ));
    }
    let [table] = select.from.as_slice() else {
        return Err(unsupported(
            "ML training requires exactly one table in FROM.",
        ));
    };
    if !table.joins.is_empty() {
        return Err(unsupported("ML training does not support joins."));
    }
    let TableFactor::Table {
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
        ..
    } = &table.relation
    else {
        return Err(unsupported(
            "ML training requires a direct base table reference.",
        ));
    };
    if alias
        .as_ref()
        .is_some_and(|alias| !alias.columns.is_empty())
    {
        return Err(unsupported(
            "ML training does not support table alias column lists.",
        ));
    }
    if args.is_some()
        || !with_hints.is_empty()
        || version.is_some()
        || *with_ordinality
        || !partitions.is_empty()
        || json_path.is_some()
        || sample.is_some()
        || !index_hints.is_empty()
    {
        return Err(unsupported(
            "ML training does not support table functions, time travel, or table modifiers.",
        ));
    }
    let table = normalize_name(name)
        .filter(|parts| !parts.is_empty() && parts.len() <= 3)
        .ok_or_else(|| invalid("Invalid table name in the ML training SELECT."))?;
    Ok(TrainingSelect {
        table,
        time_column,
        value_column,
    })
}

fn ml_function_name(name: &sqlparser::ast::ObjectName) -> Option<String> {
    match normalize_name(name).as_deref() {
        Some([part])
            if matches!(
                part.as_str(),
                "FORECAST" | "ANOMALY_DETECTION" | "CLASSIFICATION"
            ) =>
        {
            Some(part.clone())
        }
        _ => None,
    }
}

fn direct_model_name(expr: &Expr) -> Option<Vec<String>> {
    let parts = match expr {
        Expr::Identifier(i) => vec![normalize_ident(i)],
        Expr::CompoundIdentifier(parts) => parts.iter().map(normalize_ident).collect::<Vec<_>>(),
        _ => return None,
    };
    (!parts.is_empty() && parts.len() <= 3).then_some(parts)
}

fn integer_literal(expr: &Expr) -> Option<i128> {
    let (negative, value) = match expr {
        Expr::Value(v) => (false, &v.value),
        Expr::UnaryOp { op, expr } => match (op, expr.as_ref()) {
            (UnaryOperator::Minus, Expr::Value(v)) => (true, &v.value),
            (UnaryOperator::Plus, Expr::Value(v)) => (false, &v.value),
            _ => return None,
        },
        _ => return None,
    };
    let Value::Number(text, _) = value else {
        return None;
    };
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let digits = text.parse::<i128>().ok()?;
    Some(if negative { -digits } else { digits })
}

fn number_literal(expr: &Expr) -> Option<f64> {
    let (negative, value) = match expr {
        Expr::Value(v) => (false, &v.value),
        Expr::UnaryOp { op, expr } => match (op, expr.as_ref()) {
            (UnaryOperator::Minus, Expr::Value(v)) => (true, &v.value),
            (UnaryOperator::Plus, Expr::Value(v)) => (false, &v.value),
            _ => return None,
        },
        _ => return None,
    };
    let Value::Number(text, _) = value else {
        return None;
    };
    let parsed = text.parse::<f64>().ok()?;
    let signed = if negative { -parsed } else { parsed };
    signed.is_finite().then_some(signed)
}

fn positional_args(f: &Function) -> Result<&[FunctionArg]> {
    query::arguments(f).ok_or_else(|| invalid("Invalid ML function arguments."))
}

fn arg_expr<'a>(arg: &'a FunctionArg, what: &str) -> Result<&'a Expr> {
    match arg {
        FunctionArg::Unnamed(FunctionArgExpr::Expr(expr)) => Ok(expr),
        _ => Err(invalid(format!("Invalid {what} argument."))),
    }
}

fn parse_inference_function(f: &Function, name: &str) -> Result<InferencePlan> {
    if name == "CLASSIFICATION" {
        return Err(unsupported(
            "CLASSIFICATION is not supported yet (planned for 2-27).",
        ));
    }
    let args = positional_args(f)?;
    match name {
        "FORECAST" => {
            if args.len() != 2 {
                return Err(invalid("FORECAST expects a model and a period count."));
            }
            let model = direct_model_name(arg_expr(&args[0], "model")?)
                .ok_or_else(|| invalid("FORECAST expects a model name."))?;
            let periods = integer_literal(arg_expr(&args[1], "periods")?)
                .ok_or_else(|| invalid("FORECAST periods must be an integer literal."))?;
            if !(1..=64).contains(&periods) {
                return Err(invalid("FORECAST periods must be between 1 and 64."));
            }
            Ok(InferencePlan {
                kind: MlModelKind::Forecast,
                model,
                periods: Some(periods as u16),
                timestamp: None,
                value: None,
            })
        }
        "ANOMALY_DETECTION" => {
            if args.len() != 3 {
                return Err(invalid(
                    "ANOMALY_DETECTION expects a model, a timestamp, and a value.",
                ));
            }
            let model = direct_model_name(arg_expr(&args[0], "model")?)
                .ok_or_else(|| invalid("ANOMALY_DETECTION expects a model name."))?;
            let timestamp = integer_literal(arg_expr(&args[1], "timestamp")?).ok_or_else(|| {
                invalid("ANOMALY_DETECTION timestamp must be a signed 64-bit integer.")
            })?;
            let timestamp = i64::try_from(timestamp).map_err(|_| {
                invalid("ANOMALY_DETECTION timestamp must be a signed 64-bit integer.")
            })?;
            let value = number_literal(arg_expr(&args[2], "value")?)
                .ok_or_else(|| invalid("ANOMALY_DETECTION value must be a finite number."))?;
            Ok(InferencePlan {
                kind: MlModelKind::AnomalyDetection,
                model,
                periods: None,
                timestamp: Some(timestamp.to_string()),
                value: Some(value),
            })
        }
        _ => Err(invalid("Unknown ML table function.")),
    }
}

fn top_level_table_function(query: &Query) -> Option<&Function> {
    let SetExpr::Select(select) = query.body.as_ref() else {
        return None;
    };
    let [table] = select.from.as_slice() else {
        return None;
    };
    let TableFactor::TableFunction {
        expr: Expr::Function(f),
        ..
    } = &table.relation
    else {
        return None;
    };
    ml_function_name(&f.name).map(|_| f)
}

struct MlFactorFinder(bool);

impl Visitor for MlFactorFinder {
    type Break = ();

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
        let found = match factor {
            TableFactor::TableFunction {
                expr: Expr::Function(f),
                ..
            } => ml_function_name(&f.name).is_some(),
            TableFactor::Table {
                name,
                args: Some(_),
                ..
            } => ml_function_name(name).is_some(),
            _ => false,
        };
        if found {
            self.0 = true;
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    }
}

fn contains_ml_table_function(stmt: &Statement) -> bool {
    let mut finder = MlFactorFinder(false);
    match stmt.visit(&mut finder) {
        ControlFlow::Continue(()) => finder.0,
        ControlFlow::Break(()) => true,
    }
}

/// 文が ML 推論の表関数なら、その内容を検査して返す。ML でなければ `None`。
pub fn inference_statement(stmt: &Statement) -> Result<Option<InferencePlan>> {
    let Statement::Query(query) = stmt else {
        // 表関数はクエリの中にしか現れない。
        if contains_ml_table_function(stmt) {
            return Err(unsupported(
                "ML inference requires SELECT * FROM TABLE(FORECAST(...)) or ANOMALY_DETECTION(...).",
            ));
        }
        return Ok(None);
    };
    if let Some(f) = top_level_table_function(query) {
        let name = ml_function_name(&f.name).expect("checked by top_level_table_function");
        validate_plain_query(query)?;
        let SetExpr::Select(select) = query.body.as_ref() else {
            return Err(unsupported("ML inference requires a simple SELECT body."));
        };
        validate_plain_select(select)?;
        if select.projection.len() != 1
            || !matches!(
                &select.projection[0],
                SelectItem::Wildcard(options)
                    if options.opt_ilike.is_none()
                        && options.opt_exclude.is_none()
                        && options.opt_except.is_none()
                        && options.opt_replace.is_none()
                        && options.opt_rename.is_none()
                        && options.opt_alias.is_none()
            )
        {
            return Err(unsupported(
                "ML inference requires SELECT * FROM TABLE(...).",
            ));
        }
        let [table] = select.from.as_slice() else {
            return Err(unsupported(
                "ML inference requires exactly one table function in FROM.",
            ));
        };
        if !table.joins.is_empty() {
            return Err(unsupported("ML inference does not support joins."));
        }
        if let TableFactor::TableFunction { alias, .. } = &table.relation
            && alias.is_some()
        {
            return Err(unsupported("ML inference does not support an alias."));
        }
        return parse_inference_function(f, &name).map(Some);
    }
    if contains_ml_table_function(stmt) {
        return Err(unsupported(
            "ML inference requires SELECT * FROM TABLE(FORECAST(...)) or ANOMALY_DETECTION(...).",
        ));
    }
    Ok(None)
}

/// SQL テキストから推論表関数を検査する。
pub fn inference_sql(sql: &str) -> Result<Option<InferencePlan>> {
    let stmt = query::parse_statement(sql)?;
    inference_statement(&stmt)
}

/// 推論文の `select_sql` を作る。呼び出し側はモデルの定義と認可対象の表を解決して渡す。
pub fn inference_select_sql(table: &[String], time_column: &str, value_column: &str) -> String {
    let quote = |part: &str| format!("\"{}\"", part.replace('"', "\"\""));
    let table = table
        .iter()
        .map(|part| quote(part))
        .collect::<Vec<_>>()
        .join(".");
    format!(
        "SELECT {}, {} FROM {table} LIMIT {ML_SELECT_LIMIT}",
        quote(time_column),
        quote(value_column)
    )
}

/// 正規化した識別子を SQL の引用符付きにする。
pub fn quote_ident(part: &str) -> String {
    format!("\"{}\"", part.replace('"', "\"\""))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn training_select_accepts_two_direct_columns() {
        let s = training_select("SELECT ts, y FROM db.s.sales").unwrap();
        assert_eq!(s.table, vec!["DB", "S", "SALES"]);
        assert_eq!(s.time_column, "TS");
        assert_eq!(s.value_column, "Y");
        assert!(training_select("SELECT ts, y * 2 FROM db.s.sales").is_err());
        assert!(training_select("SELECT ts, y FROM db.s.sales WHERE y > 0").is_err());
        assert!(training_select("SELECT ts, y FROM db.s.sales AT(OFFSET => 0)").is_err());
    }

    #[test]
    fn training_select_rejects_table_alias_column_list_but_keeps_alias() {
        let s = training_select("SELECT s.ts, s.y FROM db.s.sales AS s").unwrap();
        assert_eq!(s.table, vec!["DB", "S", "SALES"]);
        assert_eq!(s.time_column, "TS");
        assert_eq!(s.value_column, "Y");
        for sql in [
            "SELECT s.ts, s.y FROM db.s.sales AS s(y, ts)",
            "SELECT s.ts, s.y FROM db.s.sales s(y, ts)",
        ] {
            assert_eq!(
                training_select(sql).unwrap_err().code,
                ErrorCode::FeatureNotSupported,
                "{sql}"
            );
        }
    }

    #[test]
    fn inference_requires_table_function_shape() {
        let p = inference_sql("SELECT * FROM TABLE(FORECAST(db.s.f, 14))")
            .unwrap()
            .unwrap();
        assert_eq!(p.kind, MlModelKind::Forecast);
        assert_eq!(p.model, vec!["DB", "S", "F"]);
        assert_eq!(p.periods, Some(14));
        let a = inference_sql("SELECT * FROM TABLE(ANOMALY_DETECTION(db.s.a, -70, 123.5))")
            .unwrap()
            .unwrap();
        assert_eq!(a.timestamp.as_deref(), Some("-70"));
        assert_eq!(a.value, Some(123.5));
        assert!(inference_sql("SELECT * FROM TABLE(FORECAST(db.s.f, 0))").is_err());
        assert!(inference_sql("SELECT * FROM TABLE(FORECAST(db.s.f, 65))").is_err());
        assert!(inference_sql("SELECT * FROM TABLE(FORECAST(db.s.f, 1.5))").is_err());
        assert!(inference_sql("SELECT * FROM TABLE(ANOMALY_DETECTION(db.s.a, 70, NULL))").is_err());
        assert!(inference_sql("SELECT * FROM TABLE(CLASSIFICATION(db.s.f, 1))").is_err());
        assert!(inference_sql("SELECT ts FROM TABLE(FORECAST(db.s.f, 1))").is_err());
    }
}
