//! ML モデルの学習 SELECT と推論表関数の構文（仕様書 [ml-timeseries.md]、[ml-classification.md]）。
//!
//! 時系列の学習は通常の永続表 1 件の 2 列（時刻・数値）を直接指定する SELECT に限定する。
//! 分類の学習は同じ表の 1〜16 列の特徴量と最後のラベル列を直接指定する SELECT に限定する。
//! 推論は `SELECT * FROM TABLE(FORECAST(model, periods))`、
//! `SELECT * FROM TABLE(ANOMALY_DETECTION(model, timestamp, value))`、
//! `SELECT * FROM TABLE(CLASSIFICATION(model, '<json>'))` だけを受け付ける。

use std::collections::BTreeSet;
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

/// 分類の学習に使う直接列の SELECT（特徴量の順を保存し、最後の列がラベル）。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ClassificationTrainingSelect {
    /// 正規化した表名（1〜3 部分）。
    pub table: Vec<String>,
    /// 特徴量列（正規化済み、1〜16 列）。
    pub features: Vec<String>,
    /// 正解ラベル列（正規化済み）。
    pub label: String,
}

impl ClassificationTrainingSelect {
    /// 学習・推論で使う全列（特徴量の順にラベルを続ける）。
    pub fn columns(&self) -> Vec<String> {
        self.features
            .iter()
            .cloned()
            .chain(std::iter::once(self.label.clone()))
            .collect()
    }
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
    /// 分類の特徴量（JSON 配列の文字列リテラルから解析した値）。
    pub features: Option<Vec<f64>>,
}

fn invalid(message: impl Into<String>) -> Error {
    Error::new(ErrorCode::InvalidParameterValue, message)
}

fn unsupported(message: impl Into<String>) -> Error {
    Error::new(ErrorCode::FeatureNotSupported, message)
}

/// 直接列参照の限定子（正規化済み）と列名（正規化済み）を取り出す。
fn direct_column_parts(expr: &Expr) -> Option<(Vec<String>, String)> {
    match expr {
        Expr::Identifier(ident) => Some((Vec::new(), normalize_ident(ident))),
        Expr::CompoundIdentifier(parts) => {
            let (column, qualifier) = parts.split_last()?;
            if qualifier.is_empty() {
                return None;
            }
            Some((
                qualifier.iter().map(normalize_ident).collect(),
                normalize_ident(column),
            ))
        }
        _ => None,
    }
}

fn direct_column(item: &SelectItem) -> Option<(Vec<String>, String)> {
    let expr = match item {
        SelectItem::UnnamedExpr(expr) => expr,
        SelectItem::ExprWithAlias { expr, .. } => expr,
        _ => return None,
    };
    direct_column_parts(expr)
}

/// 列の限定子が学習対象の表または別名と一致するか確認する。
fn validate_column_qualifiers(
    columns: &[(Vec<String>, String)],
    table: &[String],
    alias: Option<&str>,
    message: &str,
) -> Result<()> {
    for (qualifier, _) in columns {
        if qualifier.is_empty() {
            continue;
        }
        let valid = match alias {
            Some(alias) => qualifier.len() == 1 && qualifier[0].as_str() == alias,
            None => {
                qualifier.len() <= table.len()
                    && table[table.len() - qualifier.len()..] == qualifier[..]
            }
        };
        if !valid {
            return Err(invalid(message));
        }
    }
    Ok(())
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
    let mut columns = Vec::with_capacity(2);
    for item in &select.projection {
        columns.push(direct_column(item).ok_or_else(|| {
            unsupported("ML training requires direct column references without expressions.")
        })?);
    }
    let time_column = columns[0].1.clone();
    let value_column = columns[1].1.clone();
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
    let alias = alias.as_ref().map(|alias| normalize_ident(&alias.name));
    validate_column_qualifiers(
        &columns,
        &table,
        alias.as_deref(),
        "Invalid column qualification in the ML training SELECT.",
    )?;
    Ok(TrainingSelect {
        table,
        time_column,
        value_column,
    })
}

/// 分類の学習用の `SELECT <特徴量...>, <ラベル> FROM <表>` を検査して正規化する。
pub fn classification_training_select(text: &str) -> Result<ClassificationTrainingSelect> {
    let stmt = query::parse_statement(text)?;
    let Statement::Query(query) = stmt else {
        return Err(unsupported(
            "ML classification training requires a single SELECT statement.",
        ));
    };
    classification_training_select_query(&query)
}

pub fn classification_training_select_query(query: &Query) -> Result<ClassificationTrainingSelect> {
    validate_plain_query(query)?;
    let SetExpr::Select(select) = query.body.as_ref() else {
        return Err(unsupported(
            "ML classification training requires a single simple SELECT body.",
        ));
    };
    validate_plain_select(select)?;
    if !(2..=17).contains(&select.projection.len()) {
        return Err(unsupported(
            "ML classification training requires 1 to 16 feature columns followed by one label column.",
        ));
    }
    let mut columns = Vec::with_capacity(select.projection.len());
    for item in &select.projection {
        let expr = match item {
            SelectItem::UnnamedExpr(expr) => expr,
            SelectItem::ExprWithAlias { .. } | SelectItem::ExprWithAliases { .. } => {
                return Err(unsupported(
                    "ML classification training does not support column aliases.",
                ));
            }
            _ => {
                return Err(unsupported(
                    "ML classification training requires direct column references without wildcards.",
                ));
            }
        };
        let column = direct_column_parts(expr).ok_or_else(|| {
            unsupported(
                "ML classification training requires direct column references without expressions.",
            )
        })?;
        columns.push(column);
    }
    let [table] = select.from.as_slice() else {
        return Err(unsupported(
            "ML classification training requires exactly one table in FROM.",
        ));
    };
    if !table.joins.is_empty() {
        return Err(unsupported(
            "ML classification training does not support joins.",
        ));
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
            "ML classification training requires a direct base table reference.",
        ));
    };
    if alias
        .as_ref()
        .is_some_and(|alias| !alias.columns.is_empty())
    {
        return Err(unsupported(
            "ML classification training does not support table alias column lists.",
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
            "ML classification training does not support table functions, time travel, or table modifiers.",
        ));
    }
    let table = normalize_name(name)
        .filter(|parts| !parts.is_empty() && parts.len() <= 3)
        .ok_or_else(|| invalid("Invalid table name in the ML classification training SELECT."))?;
    let alias = alias.as_ref().map(|alias| normalize_ident(&alias.name));
    let mut seen = BTreeSet::new();
    for (_, column) in &columns {
        if !seen.insert(column.clone()) {
            return Err(invalid(
                "ML classification training requires distinct columns.",
            ));
        }
    }
    validate_column_qualifiers(
        &columns,
        &table,
        alias.as_deref(),
        "Invalid column qualification in the ML classification training SELECT.",
    )?;
    let label = columns
        .pop()
        .map(|(_, column)| column)
        .expect("projection length checked");
    let features = columns.into_iter().map(|(_, column)| column).collect();
    Ok(ClassificationTrainingSelect {
        table,
        features,
        label,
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

fn classification_features(expr: &Expr) -> Result<Vec<f64>> {
    let Expr::Value(value) = expr else {
        return Err(invalid(
            "CLASSIFICATION features must be a JSON array string literal.",
        ));
    };
    let Value::SingleQuotedString(text) = &value.value else {
        return Err(invalid(
            "CLASSIFICATION features must be a JSON array string literal.",
        ));
    };
    let parsed: serde_json::Value = serde_json::from_str(text)
        .map_err(|_| invalid("CLASSIFICATION features must be a valid JSON array."))?;
    let items = parsed
        .as_array()
        .ok_or_else(|| invalid("CLASSIFICATION features must be a JSON array."))?;
    if items.is_empty() || items.len() > 16 {
        return Err(invalid(
            "CLASSIFICATION features must contain between 1 and 16 numbers.",
        ));
    }
    let mut features = Vec::with_capacity(items.len());
    for item in items {
        let value = item
            .as_number()
            .and_then(|number| number.as_f64())
            .filter(|value| value.is_finite())
            .ok_or_else(|| invalid("CLASSIFICATION features must contain only finite numbers."))?;
        features.push(value);
    }
    Ok(features)
}

fn parse_inference_function(f: &Function, name: &str) -> Result<InferencePlan> {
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
            if !(1..=120).contains(&periods) {
                return Err(invalid("FORECAST periods must be between 1 and 120."));
            }
            Ok(InferencePlan {
                kind: MlModelKind::Forecast,
                model,
                periods: Some(periods as u16),
                timestamp: None,
                value: None,
                features: None,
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
                features: None,
            })
        }
        "CLASSIFICATION" => {
            if args.len() != 2 {
                return Err(invalid(
                    "CLASSIFICATION expects a model and a JSON feature array.",
                ));
            }
            let model = direct_model_name(arg_expr(&args[0], "model")?)
                .ok_or_else(|| invalid("CLASSIFICATION expects a model name."))?;
            let features = classification_features(arg_expr(&args[1], "features")?)?;
            Ok(InferencePlan {
                kind: MlModelKind::Classification,
                model,
                periods: None,
                timestamp: None,
                value: None,
                features: Some(features),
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
                "ML inference requires SELECT * FROM TABLE(FORECAST(...)), ANOMALY_DETECTION(...), or CLASSIFICATION(...).",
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
            "ML inference requires SELECT * FROM TABLE(FORECAST(...)), ANOMALY_DETECTION(...), or CLASSIFICATION(...).",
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

/// 分類の学習・推論で使う SELECT を作る。全列を順序通りに引用し、表で完全修飾する。
pub fn classification_select_sql(
    table: &[String],
    columns: &[String],
    limit: Option<u32>,
) -> String {
    let quoted_table = table
        .iter()
        .map(|part| quote_ident(part))
        .collect::<Vec<_>>()
        .join(".");
    let selected = columns
        .iter()
        .map(|column| format!("{quoted_table}.{}", quote_ident(column)))
        .collect::<Vec<_>>()
        .join(", ");
    match limit {
        Some(limit) => format!("SELECT {selected} FROM {quoted_table} LIMIT {limit}"),
        None => format!("SELECT {selected} FROM {quoted_table}"),
    }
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
    fn training_select_checks_column_qualifiers_against_table_or_alias() {
        for sql in [
            "SELECT wrong.ts, s.y FROM db.s.sales AS s",
            "SELECT s.ts, wrong.y FROM db.s.sales AS s",
            "SELECT other.ts, y FROM db.s.sales",
            "SELECT db.s.other.ts, y FROM db.s.sales",
            "SELECT \"s\".ts, s.y FROM db.s.sales AS s",
            "SELECT \"S\".ts, \"s\".y FROM db.s.sales AS s",
            "SELECT \"sales\".ts, \"sales\".y FROM db.s.sales",
            "SELECT db.s.sales.ts, y FROM \"db\".\"s\".\"sales\"",
        ] {
            assert_eq!(
                training_select(sql).unwrap_err().code,
                ErrorCode::InvalidParameterValue,
                "{sql}"
            );
        }
        for (sql, table, time_column, value_column) in [
            (
                "SELECT ts, y FROM db.s.sales",
                vec!["DB", "S", "SALES"],
                "TS",
                "Y",
            ),
            (
                "SELECT s.ts, s.y FROM db.s.sales AS s",
                vec!["DB", "S", "SALES"],
                "TS",
                "Y",
            ),
            (
                "SELECT db.s.sales.ts, db.s.sales.y FROM db.s.sales",
                vec!["DB", "S", "SALES"],
                "TS",
                "Y",
            ),
            (
                "SELECT sales.ts, sales.y FROM db.s.sales",
                vec!["DB", "S", "SALES"],
                "TS",
                "Y",
            ),
            (
                "SELECT \"S\".ts, \"S\".y FROM db.s.sales AS s",
                vec!["DB", "S", "SALES"],
                "TS",
                "Y",
            ),
            (
                "SELECT \"SALES\".ts, \"SALES\".y FROM db.s.sales",
                vec!["DB", "S", "SALES"],
                "TS",
                "Y",
            ),
            (
                "SELECT \"db\".\"s\".\"sales\".ts, \"db\".\"s\".\"sales\".y FROM \"db\".\"s\".\"sales\"",
                vec!["db", "s", "sales"],
                "TS",
                "Y",
            ),
        ] {
            let s = training_select(sql).unwrap();
            assert_eq!(s.table, table, "{sql}");
            assert_eq!(s.time_column, time_column, "{sql}");
            assert_eq!(s.value_column, value_column, "{sql}");
        }
    }

    #[test]
    fn classification_training_select_accepts_ordered_direct_columns() {
        let s = classification_training_select("SELECT x1, s.x2, s.label FROM db.s.samples AS s")
            .unwrap();
        assert_eq!(s.table, vec!["DB", "S", "SAMPLES"]);
        assert_eq!(s.features, vec!["X1", "X2"]);
        assert_eq!(s.label, "LABEL");
        assert_eq!(s.columns(), vec!["X1", "X2", "LABEL"]);
        let full = classification_training_select(
            "SELECT db.s.samples.x1, db.s.samples.label FROM db.s.samples",
        )
        .unwrap();
        assert_eq!(full.features, vec!["X1"]);
        assert_eq!(full.label, "LABEL");
        let max = classification_training_select(
            "SELECT x1, x2, x3, x4, x5, x6, x7, x8, x9, x10, x11, x12, x13, x14, x15, x16, label FROM db.s.samples",
        )
        .unwrap();
        assert_eq!(max.features.len(), 16);
        for sql in [
            "SELECT x1, x1, label FROM db.s.samples",
            "SELECT s.x1, x1, label FROM db.s.samples AS s",
            "SELECT x1 AS feature, label FROM db.s.samples",
            "SELECT wrong.x1, label FROM db.s.samples",
            "SELECT other.x1, label FROM db.s.samples",
            "SELECT \"s\".x1, label FROM db.s.samples AS s",
            "SELECT \"samples\".x1, \"samples\".label FROM db.s.samples",
            "SELECT db.s.label, x1 FROM db.s.samples AS s",
            "SELECT s.x1, label FROM db.s.samples AS s WHERE label = 1",
            "SELECT s.x1, label FROM db.s.samples AS s JOIN db.s.other o ON 1 = 1",
            "SELECT x1, label FROM db.s.samples AS s(x1, label)",
            "SELECT x1, label FROM db.s.samples AT(OFFSET => 0)",
            "SELECT label FROM db.s.samples",
            "SELECT x1, x2, x3, x4, x5, x6, x7, x8, x9, x10, x11, x12, x13, x14, x15, x16, x17, label FROM db.s.samples",
        ] {
            assert!(classification_training_select(sql).is_err(), "{sql}");
        }
        for sql in [
            "SELECT \"S\".x1, \"S\".label FROM db.s.samples AS s",
            "SELECT \"SAMPLES\".x1, \"SAMPLES\".label FROM db.s.samples",
            "SELECT \"db\".\"s\".\"samples\".x1, \"db\".\"s\".\"samples\".label FROM \"db\".\"s\".\"samples\"",
        ] {
            assert!(classification_training_select(sql).is_ok(), "{sql}");
        }
        assert!(training_select("SELECT ts, y FROM db.s.sales AS s").is_ok());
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
        let c = inference_sql("SELECT * FROM TABLE(CLASSIFICATION(db.s.c, '[1.25,-0.5]'))")
            .unwrap()
            .unwrap();
        assert_eq!(c.kind, MlModelKind::Classification);
        assert_eq!(c.model, vec!["DB", "S", "C"]);
        assert_eq!(c.features, Some(vec![1.25, -0.5]));
        assert_eq!(c.periods, None);
        assert_eq!(c.value, None);
        for periods in [1_u16, 64, 65, 120] {
            let p = inference_sql(&format!("SELECT * FROM TABLE(FORECAST(db.s.f, {periods}))"))
                .unwrap()
                .unwrap();
            assert_eq!(p.kind, MlModelKind::Forecast);
            assert_eq!(p.periods, Some(periods));
        }
        for periods in [0, 121, -1] {
            assert_eq!(
                inference_sql(&format!("SELECT * FROM TABLE(FORECAST(db.s.f, {periods}))"))
                    .unwrap_err()
                    .code,
                ErrorCode::InvalidParameterValue,
                "periods {periods}"
            );
        }
        assert!(inference_sql("SELECT * FROM TABLE(FORECAST(db.s.f, 1.5))").is_err());
        assert!(inference_sql("SELECT * FROM TABLE(ANOMALY_DETECTION(db.s.a, 70, NULL))").is_err());
        for sql in [
            "SELECT * FROM TABLE(CLASSIFICATION(db.s.c, 1))",
            "SELECT * FROM TABLE(CLASSIFICATION(db.s.c, '[1,2]' || '[3]'))",
            "SELECT * FROM TABLE(CLASSIFICATION(db.s.c, '[]'))",
            "SELECT * FROM TABLE(CLASSIFICATION(db.s.c, '[1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17]'))",
            "SELECT * FROM TABLE(CLASSIFICATION(db.s.c, '[1,\"2\"]'))",
            "SELECT * FROM TABLE(CLASSIFICATION(db.s.c, '[1,true]'))",
            "SELECT * FROM TABLE(CLASSIFICATION(db.s.c, '[1,null]'))",
            "SELECT * FROM TABLE(CLASSIFICATION(db.s.c, '[[1]]'))",
            "SELECT * FROM TABLE(CLASSIFICATION(db.s.c, '[1,2] trailing'))",
            "SELECT * FROM TABLE(CLASSIFICATION(db.s.c, '[1e999]'))",
        ] {
            assert!(inference_sql(sql).is_err(), "{sql}");
        }
        assert!(inference_sql("SELECT ts FROM TABLE(FORECAST(db.s.f, 1))").is_err());
    }
}
