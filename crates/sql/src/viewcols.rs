//! ビューの出力の列と、実行する定義（`CREATE VIEW`。仕様書 §9.7）。
//!
//! 列の名前と型は、定義の中のテーブル・ビュー（カタログ）、派生表、CTEをたどって決める。
//! ワイルドカードの修飾（`ILIKE`・`EXCLUDE`・`EXCEPT`・`REPLACE`・`RENAME`）も適用する。
//! 決められない列があれば、空の列のまま公開せず `FEATURE_NOT_SUPPORTED` にする。
//!
//! 実行する定義:
//! - 名前のない式（`count(*)` など）には、式の文字列を大文字にした別名を付ける（Snowflakeの列名と同じ）。
//! - 列の名前を宣言した場合は、元の定義を派生表として包み、外側で別名を付ける
//!   （定義の中の別名への参照を壊さない）。

use std::collections::BTreeMap;

use shirokuma_core::catalog::{Catalog, NameContext, Principal};
use shirokuma_core::error::{Error, ErrorCode, Result};
use shirokuma_core::ident::ObjectName;
use shirokuma_core::kind::ObjectKind;
use shirokuma_core::vector::{VECTOR_ELEMENT_TYPE, VectorType};
use sqlparser::ast::{
    Expr, FunctionArg, FunctionArgExpr, FunctionArguments, Ident as SqlIdent, Query, Select,
    SelectItem, SelectItemQualifiedWildcardKind, SetExpr, Statement, TableAlias, TableFactor,
    WildcardAdditionalOptions,
};

use crate::classify::{normalize_ident, normalize_name};
use crate::control::like;
use crate::names::ident;

/// ビューの出力の列。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct OutCol {
    pub name: String,
    pub logical_type: String,
    pub nullable: bool,
}

/// 実行する定義と出力の列。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ViewPlan {
    pub definition: String,
    pub columns: Vec<OutCol>,
}

const UNKNOWN: &str = "UNKNOWN";

/// 1つのビューの定義で導く列の総数の上限（自己結合を重ねて列が指数的に増えるのを防ぐ）。
const MAX_DERIVED_COLUMNS: usize = 10_000;

fn undetermined(what: &str) -> Error {
    Error::new(
        ErrorCode::FeatureNotSupported,
        format!("Cannot determine the columns of this view ({what})."),
    )
}

fn quote(name: &str) -> String {
    SqlIdent::with_quote('"', name).to_string()
}

/// ビューの定義から、実行する定義と出力の列を決める。
pub fn plan_view(
    catalog: &Catalog,
    principal: &Principal,
    ctx: NameContext,
    mut stmt: Statement,
    declared: &[String],
) -> Result<ViewPlan> {
    let Statement::Query(q) = &mut stmt else {
        return Err(Error::new(ErrorCode::SyntaxError, "a query is expected"));
    };
    name_unnamed(q);
    let d = Deriver {
        catalog,
        principal,
        ctx,
        budget: std::cell::Cell::new(MAX_DERIVED_COLUMNS),
    };
    let cols = d.query(q, &BTreeMap::new())?;
    if declared.is_empty() {
        // 出力の名前が重なるビューは、エンジンが計画できない（Snowflakeでもエラー）。
        let mut seen = std::collections::BTreeSet::new();
        if let Some(dup) = cols.iter().find(|c| !seen.insert(c.name.as_str())) {
            return Err(Error::new(
                ErrorCode::SyntaxError,
                format!(
                    "SQL compilation error: duplicate column name '{}' in the view; give the columns distinct aliases",
                    dup.name
                ),
            ));
        }
        return Ok(ViewPlan {
            definition: stmt.to_string(),
            columns: cols,
        });
    }
    if declared.len() != cols.len() {
        return Err(Error::new(
            ErrorCode::SyntaxError,
            "SQL compilation error: the number of view columns does not match the query",
        ));
    }
    let mut declared_seen = std::collections::BTreeSet::new();
    if let Some(dup) = declared.iter().find(|n| !declared_seen.insert(n.as_str())) {
        return Err(Error::new(
            ErrorCode::SyntaxError,
            format!("SQL compilation error: duplicate column name '{dup}' in the view column list"),
        ));
    }
    let mut seen = std::collections::BTreeSet::new();
    if let Some(dup) = cols.iter().find(|c| !seen.insert(c.name.clone())) {
        return Err(Error::new(
            ErrorCode::FeatureNotSupported,
            format!(
                "The query has more than one column named {}; give them distinct aliases.",
                dup.name
            ),
        ));
    }
    let select = cols
        .iter()
        .zip(declared)
        .map(|(c, n)| format!("{} AS {}", quote(&c.name), quote(n)))
        .collect::<Vec<_>>()
        .join(", ");
    Ok(ViewPlan {
        definition: format!("SELECT {select} FROM ({stmt}) AS \"__SHIROKUMA_VIEW\""),
        columns: cols
            .into_iter()
            .zip(declared)
            .map(|(c, n)| OutCol {
                name: n.clone(),
                ..c
            })
            .collect(),
    })
}

/// 定義の中のすべてのSELECT（派生表・CTE・サブクエリを含む）の、名前のない式に別名を付ける。
/// 出力の名前を決めた名前と、エンジンが実際に付ける名前を一致させる。
fn name_unnamed(q: &mut Query) {
    struct Namer;
    impl sqlparser::ast::VisitorMut for Namer {
        type Break = ();
        fn pre_visit_select(&mut self, select: &mut Select) -> std::ops::ControlFlow<()> {
            for item in &mut select.projection {
                if let SelectItem::UnnamedExpr(e) = item
                    && !matches!(e, Expr::Identifier(_) | Expr::CompoundIdentifier(_))
                {
                    let alias = SqlIdent::with_quote('"', e.to_string().to_uppercase());
                    let expr = e.clone();
                    *item = SelectItem::ExprWithAlias { expr, alias };
                }
            }
            std::ops::ControlFlow::Continue(())
        }
    }
    let _ = sqlparser::ast::VisitMut::visit(q, &mut Namer);
}

type Ctes = BTreeMap<String, Vec<OutCol>>;

struct Deriver<'a> {
    catalog: &'a Catalog,
    principal: &'a Principal,
    ctx: NameContext,
    /// 残りの列の数。列を写す・増やす前に差し引く。
    budget: std::cell::Cell<usize>,
}

fn rename_by_alias(cols: &mut [OutCol], alias: &Option<TableAlias>) -> Result<()> {
    if let Some(a) = alias
        && !a.columns.is_empty()
    {
        if a.columns.len() != cols.len() {
            return Err(Error::new(
                ErrorCode::SyntaxError,
                "SQL compilation error: the number of column aliases does not match",
            ));
        }
        for (c, n) in cols.iter_mut().zip(&a.columns) {
            c.name = normalize_ident(&n.name);
        }
    }
    Ok(())
}

impl Deriver<'_> {
    fn charge(&self, n: usize) -> Result<()> {
        let left = self.budget.get();
        if n > left {
            return Err(undetermined(&format!(
                "more than {MAX_DERIVED_COLUMNS} columns are derived"
            )));
        }
        self.budget.set(left - n);
        Ok(())
    }

    fn query(&self, q: &Query, outer: &Ctes) -> Result<Vec<OutCol>> {
        let mut ctes = outer.clone();
        if let Some(with) = &q.with {
            for cte in &with.cte_tables {
                let mut cols = self.query(&cte.query, &ctes)?;
                if !cte.alias.columns.is_empty() {
                    if cte.alias.columns.len() != cols.len() {
                        return Err(Error::new(
                            ErrorCode::SyntaxError,
                            "SQL compilation error: the number of column aliases does not match",
                        ));
                    }
                    for (c, n) in cols.iter_mut().zip(&cte.alias.columns) {
                        c.name = normalize_ident(&n.name);
                    }
                }
                ctes.insert(normalize_ident(&cte.alias.name), cols);
            }
        }
        self.set_expr(&q.body, &ctes)
    }

    fn set_expr(&self, body: &SetExpr, ctes: &Ctes) -> Result<Vec<OutCol>> {
        match body {
            SetExpr::Select(s) => self.select(s, ctes),
            SetExpr::SetOperation {
                left,
                right,
                set_quantifier,
                ..
            } => {
                use sqlparser::ast::SetQuantifier as Q;
                let mut cols = self.set_expr(left, ctes)?;
                let right_cols = self.set_expr(right, ctes)?;
                // `BY NAME` は名前で揃え、右にだけある列も出力する。位置で揃える場合は列の数が同じであること。
                if !matches!(set_quantifier, Q::ByName | Q::AllByName | Q::DistinctByName) {
                    if right_cols.len() != cols.len() {
                        return Err(Error::new(
                            ErrorCode::SyntaxError,
                            format!(
                                "SQL compilation error: the operands of a set operation have different numbers of columns ({} and {})",
                                cols.len(),
                                right_cols.len()
                            ),
                        ));
                    }
                    for (l, r) in cols.iter_mut().zip(&right_cols) {
                        reconcile(l, r);
                    }
                } else {
                    for c in right_cols {
                        match cols.iter_mut().find(|l| l.name == c.name) {
                            Some(l) => reconcile(l, &c),
                            None => {
                                self.charge(1)?;
                                cols.push(OutCol {
                                    nullable: true,
                                    ..c
                                });
                            }
                        }
                    }
                }
                Ok(cols)
            }
            SetExpr::Query(q) => self.query(q, ctes),
            _ => Err(undetermined("only SELECT and set operations are supported")),
        }
    }

    fn relation_columns(
        &self,
        factor: &TableFactor,
        ctes: &Ctes,
    ) -> Result<(Vec<String>, Vec<OutCol>)> {
        match factor {
            TableFactor::Table {
                name,
                alias,
                args: None,
                ..
            } => {
                let parts =
                    normalize_name(name).ok_or_else(|| undetermined(&format!("table {name}")))?;
                // 修飾子: 別名があれば別名だけ、CTEはその名前、テーブル・ビューは完全な名前（スキーマの違う同名の表を区別する）。
                let mut qualifier = alias.as_ref().map(|a| vec![normalize_ident(&a.name)]);
                let mut cols = if parts.len() == 1
                    && let Some(c) = ctes.get(&parts[0])
                {
                    self.charge(c.len())?;
                    qualifier.get_or_insert_with(|| parts.clone());
                    c.clone()
                } else {
                    let oname =
                        ObjectName::new(parts.iter().map(|s| ident(s)).collect::<Result<_>>()?)?;
                    let id = match self.catalog.resolve(
                        self.principal,
                        ObjectKind::Table,
                        self.ctx,
                        &oname,
                    ) {
                        Ok(id) => id,
                        Err(e) if e.code == ErrorCode::ObjectNotFound => self.catalog.resolve(
                            self.principal,
                            ObjectKind::View,
                            self.ctx,
                            &oname,
                        )?,
                        Err(e) => return Err(e),
                    };
                    qualifier.get_or_insert_with(|| full_parts(self.catalog, id));
                    self.catalog
                        .object(id)
                        .and_then(|o| o.detail.columns())
                        .unwrap_or(&[])
                        .iter()
                        .map(|c| OutCol {
                            name: c.name.as_str().to_string(),
                            logical_type: c.logical_type.clone(),
                            nullable: c.nullable,
                        })
                        .collect()
                };
                rename_by_alias(&mut cols, alias)?;
                Ok((qualifier.unwrap_or_default(), cols))
            }
            TableFactor::Derived {
                subquery, alias, ..
            } => {
                let mut cols = self.query(subquery, ctes)?;
                rename_by_alias(&mut cols, alias)?;
                let qualifier = alias
                    .as_ref()
                    .map(|a| vec![normalize_ident(&a.name)])
                    .unwrap_or_default();
                Ok((qualifier, cols))
            }
            other => Err(undetermined(&format!("FROM {other}"))),
        }
    }

    fn select(&self, s: &Select, ctes: &Ctes) -> Result<Vec<OutCol>> {
        let mut from: Vec<(Vec<String>, Vec<OutCol>)> = Vec::new();
        // 修飾のない `*` の列。FROMの項目（カンマ区切り）ごとに結合の出力を求めてから並べる。
        // `JOIN ... USING`・`NATURAL JOIN` の共通の列は1回だけ数え、半結合・反結合は片側だけを出力する。
        let mut star: Vec<OutCol> = Vec::new();
        for t in &s.from {
            let start = from.len();
            let first = self.relation_columns(&t.relation, ctes)?;
            self.charge(first.1.len())?;
            let mut item: Vec<OutCol> = first.1.clone();
            from.push(first);
            for j in &t.joins {
                let mut right = self.relation_columns(&j.relation, ctes)?;
                let shared: Vec<String> = match crate::bind::join_constraint(&j.join_operator) {
                    Some(sqlparser::ast::JoinConstraint::Using(cols)) => cols
                        .iter()
                        .filter_map(|n| normalize_name(n).and_then(|p| p.last().cloned()))
                        .collect(),
                    Some(sqlparser::ast::JoinConstraint::Natural) => right
                        .1
                        .iter()
                        .filter(|c| item.iter().any(|l| l.name == c.name))
                        .map(|c| c.name.clone())
                        .collect(),
                    _ => Vec::new(),
                };
                self.charge(right.1.len())?;
                use sqlparser::ast::JoinOperator as J;
                // Null extension applies only within this FROM item. USING keys
                // in the unqualified star come from the preserved side.
                if matches!(
                    j.join_operator,
                    J::Right(_) | J::RightOuter(_) | J::FullOuter(_)
                ) {
                    for (_, cols) in &mut from[start..] {
                        for col in cols {
                            col.nullable = true;
                        }
                    }
                    for col in &mut item {
                        if !matches!(j.join_operator, J::FullOuter(_))
                            && shared.contains(&col.name)
                            && let Some(key) = right.1.iter().find(|c| c.name == col.name)
                        {
                            col.nullable = key.nullable;
                        } else {
                            col.nullable = true;
                        }
                    }
                }
                if matches!(
                    j.join_operator,
                    J::Left(_) | J::LeftOuter(_) | J::FullOuter(_) | J::OuterApply
                ) {
                    for col in &mut right.1 {
                        col.nullable = true;
                    }
                }
                match &j.join_operator {
                    J::Semi(_) | J::LeftSemi(_) | J::Anti(_) | J::LeftAnti(_) => {}
                    J::RightSemi(_) | J::RightAnti(_) => item = right.1.clone(),
                    _ => item.extend(
                        right
                            .1
                            .iter()
                            .filter(|c| !shared.contains(&c.name))
                            .cloned(),
                    ),
                }
                from.push(right);
            }
            star.extend(item);
        }
        // 列の型を引く。修飾子（`t`・`s.t`・`d.s.t`）は、項目の修飾子の末尾と比べる（`t.*` と同じ）。
        // 一致する列が複数あって型が違えば、型は分からないとする。
        // 列を引く。`Err` は見つからない（定義が読めないので公開しない）、`Ok(None)` は複数あって型が違う。
        let types = ExprTypes {
            from: &from,
            output: &star,
        };
        let typed = |e: &Expr| -> Result<(String, bool)> { types.typed(e) };
        let mut out = Vec::new();
        for item in &s.projection {
            match item {
                SelectItem::ExprWithAlias { expr, alias } => {
                    let (t, n) = typed(expr)?;
                    out.push(OutCol {
                        name: normalize_ident(alias),
                        logical_type: t,
                        nullable: n,
                    });
                }
                SelectItem::UnnamedExpr(expr) => {
                    let name = match expr {
                        Expr::Identifier(i) => normalize_ident(i),
                        Expr::CompoundIdentifier(parts) => {
                            parts.last().map(normalize_ident).unwrap_or_default()
                        }
                        other => other.to_string().to_uppercase(),
                    };
                    let (t, n) = typed(expr)?;
                    out.push(OutCol {
                        name,
                        logical_type: t,
                        nullable: n,
                    });
                }
                SelectItem::ExprWithAliases { .. } => {
                    return Err(undetermined("multiple aliases"));
                }
                SelectItem::Wildcard(opts) => {
                    self.charge(star.len())?;
                    out.extend(apply_options(star.clone(), opts));
                }
                SelectItem::QualifiedWildcard(kind, opts) => {
                    let SelectItemQualifiedWildcardKind::ObjectName(n) = kind else {
                        return Err(undetermined("wildcard on an expression"));
                    };
                    // `t.*`・`s.t.*`・`d.s.t.*` は、修飾子の末尾がその名前と一致する項目だけ。
                    let wanted = normalize_name(n).unwrap_or_default();
                    let hit = |q: &Vec<String>| !wanted.is_empty() && q.ends_with(&wanted);
                    self.charge(
                        from.iter()
                            .filter(|(q, _)| hit(q))
                            .map(|(_, c)| c.len())
                            .sum(),
                    )?;
                    let cols: Vec<OutCol> = from
                        .iter()
                        .filter(|(q, _)| hit(q))
                        .flat_map(|(_, c)| c.iter().cloned())
                        .collect();
                    if cols.is_empty() {
                        return Err(undetermined(&format!("{n}.*")));
                    }
                    out.extend(apply_options(cols, opts));
                }
            }
        }
        Ok(out)
    }
}

fn merge_logical_types(types: impl IntoIterator<Item = String>) -> String {
    let mut out: Option<String> = None;
    let mut saw_null = false;
    for ty in types {
        if ty.is_empty() || ty.eq_ignore_ascii_case("NULL") {
            saw_null = true;
            continue;
        }
        if ty.eq_ignore_ascii_case(UNKNOWN) {
            return UNKNOWN.into();
        }
        match &out {
            None => out = Some(ty),
            Some(existing) if existing.eq_ignore_ascii_case(&ty) => {}
            Some(_) => return UNKNOWN.into(),
        }
    }
    out.unwrap_or_else(|| {
        if saw_null {
            "NULL".into()
        } else {
            UNKNOWN.into()
        }
    })
}

fn temporal_kind(ty: &str) -> Option<&'static str> {
    let base = ty
        .split('(')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_uppercase();
    Some(match base.as_str() {
        "DATE" => "date",
        "TIME" => "time",
        "TIMESTAMP" | "TIMESTAMP_NTZ" | "DATETIME" => "timestamp_ntz",
        "TIMESTAMP_LTZ" => "timestamp_ltz",
        "TIMESTAMP_TZ" => "timestamp_tz",
        _ => return None,
    })
}

fn date_part_name(expr: &Expr) -> Option<&'static str> {
    let text = match expr {
        Expr::Identifier(i) => i.value.as_str(),
        Expr::Value(v) => match &v.value {
            sqlparser::ast::Value::SingleQuotedString(s) => s.as_str(),
            _ => return None,
        },
        _ => return None,
    };
    canonical_date_part(text)
}

/// Normalize date parts identically for execution and view metadata.
pub fn canonical_date_part(name: &str) -> Option<&'static str> {
    let lower = name.to_ascii_lowercase();
    Some(match lower.as_str() {
        "year" | "years" | "yrs" | "yr" | "y" | "yy" | "yyy" | "yyyy" => "year",
        "quarter" | "quarters" | "qtrs" | "q" | "qtr" | "qq" => "quarter",
        "month" | "months" | "mons" | "mon" | "mm" => "month",
        "week" | "weekofyear" | "woy" | "wy" | "w" | "wk" | "ww" => "week",
        "day" | "days" | "d" | "dd" | "dayofmonth" => "day",
        "hour" | "hours" | "hrs" | "h" | "hh" | "hr" => "hour",
        "minute" | "minutes" | "mins" | "m" | "mi" | "min" => "minute",
        "second" | "seconds" | "secs" | "s" | "sec" | "ss" => "second",
        "millisecond" | "msec" | "milliseconds" | "ms" => "millisecond",
        "microsecond" | "usec" | "microseconds" | "us" => "microsecond",
        "nanosecond" | "nsec" | "nanoseconds" | "nanosec" | "nsecond" | "nanosecs" | "nseconds"
        | "ns" => "nanosecond",
        _ => return None,
    })
}

fn dateadd_type(part: &str, input: &str) -> String {
    let subday = matches!(
        part,
        "hour" | "minute" | "second" | "millisecond" | "microsecond" | "nanosecond"
    );
    match temporal_kind(input) {
        Some("date") if subday => "TIMESTAMP_NTZ".into(),
        Some("date") => "DATE".into(),
        Some("timestamp_ntz") => "TIMESTAMP_NTZ".into(),
        Some("timestamp_ltz") => "TIMESTAMP_LTZ".into(),
        Some("timestamp_tz") => "TIMESTAMP_TZ".into(),
        _ => UNKNOWN.into(),
    }
}

fn function_exprs(f: &sqlparser::ast::Function) -> Option<Vec<&Expr>> {
    let FunctionArguments::List(list) = &f.args else {
        return None;
    };
    list.args
        .iter()
        .map(|arg| match arg {
            FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => Some(e),
            _ => None,
        })
        .collect()
}

struct ExprTypes<'a> {
    output: &'a [OutCol],
    from: &'a [(Vec<String>, Vec<OutCol>)],
}

impl<'a> ExprTypes<'a> {
    fn find(&self, qualifier: &[String], name: &str) -> Result<Option<&'a OutCol>> {
        let mut hits = self
            .from
            .iter()
            .filter(|(q, _)| !qualifier.is_empty() && q.ends_with(qualifier))
            .flat_map(|(_, c)| c.iter())
            .chain(self.output.iter().filter(|_| qualifier.is_empty()))
            .filter(|c| c.name == name);
        let Some(first) = hits.next() else {
            let shown = qualifier
                .iter()
                .chain(std::iter::once(&name.to_string()))
                .cloned()
                .collect::<Vec<_>>()
                .join(".");
            return Err(Error::new(
                ErrorCode::ObjectNotFound,
                format!("SQL compilation error: invalid identifier '{shown}'"),
            ));
        };
        if hits.any(|c| c.logical_type != first.logical_type || c.nullable != first.nullable) {
            return Ok(None);
        }
        Ok(Some(first))
    }

    fn typed(&self, e: &Expr) -> Result<(String, bool)> {
        match e {
            Expr::Identifier(i) => Ok(self
                .find(&[], &normalize_ident(i))?
                .map(|c| (c.logical_type.clone(), c.nullable))
                .unwrap_or_else(|| (UNKNOWN.into(), true))),
            Expr::CompoundIdentifier(parts)
                if parts
                    .last()
                    .is_some_and(|i| normalize_ident(i) == "NEXTVAL") =>
            {
                Ok(("BIGINT".into(), false))
            }
            Expr::CompoundIdentifier(parts) if parts.len() >= 2 => {
                let qualifier: Vec<String> = parts[..parts.len() - 1]
                    .iter()
                    .map(normalize_ident)
                    .collect();
                Ok(self
                    .find(&qualifier, &normalize_ident(&parts[parts.len() - 1]))?
                    .map(|c| (c.logical_type.clone(), c.nullable))
                    .unwrap_or_else(|| (UNKNOWN.into(), true)))
            }
            Expr::JsonAccess { .. } => Ok(("VARIANT".into(), true)),
            Expr::Nested(inner) => self.typed(inner),
            Expr::BinaryOp { left, op, right } => {
                use sqlparser::ast::BinaryOperator::*;
                if !matches!(op, Multiply | Divide | Plus | Minus) {
                    return Ok((UNKNOWN.into(), true));
                }
                let (Some((p, a)), Some((q, b))) = (
                    fixed_shape(&self.typed(left)?.0),
                    fixed_shape(&self.typed(right)?.0),
                ) else {
                    return Ok((UNKNOWN.into(), true));
                };
                let (x, y) = (p - a, q - b);
                let (leading, scale) = match op {
                    Multiply => (x + y, (a + b).min(a.max(b).max(12))),
                    Divide => (x + b, a.max((a + 6).min(12))),
                    Plus | Minus => (x.max(y) + 1, a.max(b)),
                    _ => return Ok((UNKNOWN.into(), true)),
                };
                Ok((
                    format!("NUMBER({},{scale})", (leading + scale).min(38)),
                    true,
                ))
            }
            Expr::Cast { data_type, .. } => Ok((cast_type_name(&data_type.to_string())?, true)),
            Expr::TypedString(typed) => {
                let text = typed
                    .data_type
                    .to_string()
                    .split('(')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_ascii_uppercase();
                let ty = match text.as_str() {
                    "DATE" => "DATE",
                    "TIME" => "TIME",
                    "TIMESTAMP" | "TIMESTAMP_NTZ" | "DATETIME" => "TIMESTAMP_NTZ",
                    "TIMESTAMP_LTZ" => "TIMESTAMP_LTZ",
                    "TIMESTAMP_TZ" => "TIMESTAMP_TZ",
                    _ => UNKNOWN,
                };
                Ok((ty.into(), true))
            }
            Expr::Value(value) => {
                let ty = match &value.value {
                    sqlparser::ast::Value::Null => "NULL",
                    sqlparser::ast::Value::Boolean(_) => "BOOLEAN",
                    sqlparser::ast::Value::Number(n, _) if n.parse::<i64>().is_ok() => "BIGINT",
                    sqlparser::ast::Value::Number(..) => "UNKNOWN",
                    _ if matches!(
                        &value.value,
                        sqlparser::ast::Value::SingleQuotedString(_)
                            | sqlparser::ast::Value::DoubleQuotedString(_)
                            | sqlparser::ast::Value::DollarQuotedString(_)
                            | sqlparser::ast::Value::TripleSingleQuotedString(_)
                            | sqlparser::ast::Value::TripleDoubleQuotedString(_)
                            | sqlparser::ast::Value::EscapedStringLiteral(_)
                            | sqlparser::ast::Value::UnicodeStringLiteral(_)
                            | sqlparser::ast::Value::SingleQuotedByteStringLiteral(_)
                            | sqlparser::ast::Value::DoubleQuotedByteStringLiteral(_)
                            | sqlparser::ast::Value::TripleSingleQuotedByteStringLiteral(_)
                            | sqlparser::ast::Value::TripleDoubleQuotedByteStringLiteral(_)
                            | sqlparser::ast::Value::SingleQuotedRawStringLiteral(_)
                            | sqlparser::ast::Value::DoubleQuotedRawStringLiteral(_)
                            | sqlparser::ast::Value::TripleSingleQuotedRawStringLiteral(_)
                            | sqlparser::ast::Value::TripleDoubleQuotedRawStringLiteral(_)
                            | sqlparser::ast::Value::NationalStringLiteral(_)
                            | sqlparser::ast::Value::QuoteDelimitedStringLiteral(_)
                            | sqlparser::ast::Value::NationalQuoteDelimitedStringLiteral(_)
                            | sqlparser::ast::Value::HexStringLiteral(_)
                    ) =>
                    {
                        "VARCHAR"
                    }
                    _ => UNKNOWN,
                };
                Ok((ty.into(), true))
            }
            Expr::Case {
                conditions,
                else_result,
                ..
            } => {
                let types = conditions
                    .iter()
                    .map(|c| self.typed(&c.result).map(|(t, _)| t))
                    .chain(else_result.iter().map(|e| self.typed(e).map(|(t, _)| t)))
                    .collect::<Result<Vec<_>>>()?;
                Ok((merge_logical_types(types), true))
            }
            Expr::Function(f) => {
                let Some(parts) = normalize_name(&f.name) else {
                    return Ok((UNKNOWN.into(), true));
                };
                let [name] = parts.as_slice() else {
                    return Ok((UNKNOWN.into(), true));
                };
                let args = function_exprs(f).unwrap_or_default();
                let fixed = match name.as_str() {
                    "TO_NUMBER" | "TO_DECIMAL" | "TO_NUMERIC" | "TRY_TO_NUMBER"
                    | "TRY_TO_DECIMAL" | "TRY_TO_NUMERIC"
                        if (1..=3).contains(&args.len()) =>
                    {
                        let literal = |index: usize, default: u8| {
                            args.get(index)
                                .map_or(Some(default), |e| e.to_string().parse::<u8>().ok())
                        };
                        literal(1, 38).zip(literal(2, 0)).and_then(|(p, s)| {
                            ((1..=38).contains(&p)
                                && s <= p
                                && (s < 38 || !name.starts_with("TRY_")))
                            .then(|| format!("NUMBER({p},{s})"))
                        })
                    }
                    "OBJECT_CONSTRUCT" | "OBJECT_CONSTRUCT_KEEP_NULL" | "OBJECT_DELETE" => {
                        Some("OBJECT".to_string())
                    }
                    "STRIP_NULL_VALUE" | "PARSE_JSON" | "TRY_PARSE_JSON" => {
                        Some("VARIANT".to_string())
                    }
                    "TO_JSON" | "CHAR" | "CHR" | "SOUNDEX" | "SOUNDEX_P123" => {
                        Some("VARCHAR".to_string())
                    }
                    "BITSHIFTLEFT" | "BITSHIFTRIGHT" | "BIT_SHIFTLEFT" | "BIT_SHIFTRIGHT"
                    | "BIT_AND" | "BIT_OR" | "BIT_XOR" | "BIT_NOT" | "BITAND" | "BITOR"
                    | "BITXOR" | "BITNOT" => Some("NUMBER(38,0)".to_string()),
                    "RTRIMMED_LENGTH" | "GETBIT" | "BIT_LENGTH" | "UNICODE" | "BITAND_AGG"
                    | "BITOR_AGG" | "BITXOR_AGG" => Some("BIGINT".to_string()),
                    "BOOLAND" | "BOOLOR" | "BOOLXOR" | "BOOLNOT" | "BOOLAND_AGG" | "BOOLOR_AGG"
                    | "BOOLXOR_AGG" | "IS_ARRAY" | "IS_OBJECT" => Some("BOOLEAN".to_string()),
                    "ARRAY_CONSTRUCT_COMPACT"
                    | "ARRAY_CAT"
                    | "ARRAY_COMPACT"
                    | "ARRAY_REVERSE"
                    | "OBJECT_KEYS"
                    | "SPLIT" => Some("ARRAY".to_string()),
                    "YEAR" | "MONTH" | "DAY" | "DAYOFYEAR" | "DAYOFMONTH" | "DAYOFWEEK"
                    | "DAYOFWEEKISO" | "WEEK" | "WEEKISO" | "WEEKOFYEAR" | "YEAROFWEEK"
                    | "YEAROFWEEKISO" | "QUARTER"
                        if args.len() == 1 =>
                    {
                        Some("BIGINT".to_string())
                    }
                    "INITCAP" | "TRANSLATE" => Some("VARCHAR".to_string()),
                    "ARRAY_SIZE" | "EDITDISTANCE" | "CHARINDEX" => Some("BIGINT".to_string()),
                    "BASE64_ENCODE"
                    | "BASE64_DECODE_STRING"
                    | "TRY_BASE64_DECODE_STRING"
                    | "SPACE"
                    | "INSERT" => Some("VARCHAR".to_string()),
                    "SQUARE" | "HAVERSINE" => Some("DOUBLE".to_string()),
                    "ADD_MONTHS" if args.len() == 2 => Some(self.typed(args[0])?.0),
                    "HOUR" | "MINUTE" | "SECOND" => Some("BIGINT".to_string()),
                    "TIME_FROM_PARTS" => Some("TIME".to_string()),
                    "TO_TIMESTAMP_LTZ" | "TRY_TO_TIMESTAMP_LTZ" => Some("TIMESTAMP_LTZ".into()),
                    "TIMESTAMP_FROM_PARTS" | "TRY_TO_TIMESTAMP_NTZ" => {
                        Some("TIMESTAMP_NTZ".to_string())
                    }
                    "NEXT_DAY" | "PREVIOUS_DAY" | "DATE_FROM_PARTS" => Some("DATE".to_string()),
                    "IS_NULL_VALUE" | "RLIKE" | "REGEXP_LIKE" => Some("BOOLEAN".to_string()),
                    "LISTAGG" | "STRING_AGG" => Some("VARCHAR".to_string()),
                    "DATEDIFF" => Some("BIGINT".to_string()),
                    "ROUND" if (1..=3).contains(&args.len()) => {
                        let places = match args.get(1) {
                            None => Some(0),
                            Some(e) if null_round_scale(e) == Some(true) => Some(0),
                            Some(e) => round_places(e),
                        };
                        let dynamic = if places.is_none() {
                            let ty = self.typed(args[1])?.0;
                            matches!(
                                ty.as_str(),
                                "BIGINT"
                                    | "INT"
                                    | "INTEGER"
                                    | "SMALLINT"
                                    | "TINYINT"
                                    | "BYTEINT"
                                    | "NULL"
                            ) || matches!(fixed_shape(&ty), Some((_, 0)))
                        } else {
                            false
                        };
                        let input = self.typed(args[0])?.0;
                        let shape = match input.as_str() {
                            "BIGINT" | "INT" | "INTEGER" | "SMALLINT" | "TINYINT" | "BYTEINT" => {
                                Some((38, 0))
                            }
                            _ => fixed_shape(&input),
                        };
                        shape.and_then(|(_, s)| {
                            let n = places.or_else(|| dynamic.then_some(s.into()))?;
                            Some(format!("NUMBER(38,{})", n.clamp(0, s.into())))
                        })
                    }
                    "CONVERT_TIMEZONE" if args.len() == 3 => Some("TIMESTAMP_NTZ".into()),
                    "DATEADD" | "TIMEADD" | "TIMESTAMPADD" if args.len() == 3 => {
                        let part = date_part_name(args[0]);
                        let input = self.typed(args[2]).map(|(t, _)| t)?;
                        Some(
                            part.map(|p| dateadd_type(p, &input))
                                .unwrap_or_else(|| UNKNOWN.into()),
                        )
                    }
                    "IFF" if args.len() == 3 => {
                        let a = self.typed(args[1]).map(|(t, _)| t)?;
                        let b = self.typed(args[2]).map(|(t, _)| t)?;
                        Some(merge_logical_types([a, b]))
                    }
                    "DECODE" if args.len() >= 3 => {
                        let pairs = (args.len() - 1) / 2;
                        let mut types = Vec::with_capacity(pairs + 1);
                        for i in 0..pairs {
                            types.push(self.typed(args[2 + 2 * i]).map(|(t, _)| t)?);
                        }
                        if args.len().is_multiple_of(2) {
                            types.push(self.typed(args[args.len() - 1]).map(|(t, _)| t)?);
                        }
                        Some(merge_logical_types(types))
                    }
                    "DATE_TRUNC" if args.len() == 2 => {
                        let ty = self.typed(args[1])?.0;
                        Some(if temporal_kind(&ty).is_some() {
                            ty
                        } else {
                            UNKNOWN.into()
                        })
                    }
                    "COALESCE"
                    | "IFNULL"
                    | "NVL"
                    | "GREATEST"
                    | "LEAST"
                    | "GREATEST_IGNORE_NULLS"
                    | "LEAST_IGNORE_NULLS" => Some(merge_logical_types(
                        args.iter()
                            .map(|arg| self.typed(arg).map(|(t, _)| t))
                            .collect::<Result<Vec<_>>>()?,
                    )),
                    "NVL2" if args.len() == 3 => {
                        let a = self.typed(args[1]).map(|(t, _)| t)?;
                        let b = self.typed(args[2]).map(|(t, _)| t)?;
                        Some(merge_logical_types([a, b]))
                    }
                    "NULLIF" | "MIN" | "MAX" | "ANY_VALUE" | "FIRST_VALUE" | "LAST_VALUE"
                    | "LAG" | "LEAD" | "NTH_VALUE"
                        if !args.is_empty() =>
                    {
                        Some(self.typed(args[0]).map(|(t, _)| t)?)
                    }
                    _ => None,
                };
                Ok((fixed.unwrap_or_else(|| UNKNOWN.into()), true))
            }
            _ => Ok((UNKNOWN.into(), true)),
        }
    }
}

fn scale_decimal(ty: &str) -> Option<(u8, u8)> {
    if let Some(shape) = fixed_shape(ty) {
        return Some(shape);
    }
    let (base, p) = match ty.split_once('(') {
        Some((base, args)) => (
            base.trim(),
            args.strip_suffix(')')?.trim().parse::<u8>().ok()?,
        ),
        None => (ty, 38),
    };
    (matches!(base, "NUMBER" | "NUMERIC" | "DECIMAL") && (1..=38).contains(&p)).then_some((p, 0))
}

fn fits_scale_cast(ty: &str, n: i64) -> bool {
    match ty {
        "BYTEINT" | "TINYINT" | "SMALLINT" | "INT" | "INTEGER" | "BIGINT" => true,
        _ => matches!(scale_decimal(ty),Some((p,0)) if i128::from(n).abs()<10i128.pow(p.into())),
    }
}

/// Fold only lossless integer casts. The analyzer checks the ROUND range separately.
pub fn round_places(e: &Expr) -> Option<i64> {
    use sqlparser::ast::{UnaryOperator, Value};
    match e {
        Expr::Nested(x) => round_places(x),
        Expr::UnaryOp {
            op: UnaryOperator::Plus,
            expr,
        } => round_places(expr),
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => round_places(expr)?.checked_neg(),
        Expr::Cast {
            expr, data_type, ..
        } => {
            let ty = data_type.to_string().to_ascii_uppercase();
            round_places(expr).filter(|v| fits_scale_cast(&ty, *v))
        }
        Expr::Value(v) => match &v.value {
            Value::Number(n, _) => n.parse().ok(),
            _ => None,
        },
        _ => None,
    }
}

/// A literal NULL may be converted from text to an integer scale.
pub fn null_round_scale(mut e: &Expr) -> Option<bool> {
    let mut outer = true;
    let mut valid = true;
    loop {
        match e {
            Expr::Nested(inner) => e = inner,
            Expr::Cast {
                expr, data_type, ..
            } => {
                let ty = data_type.to_string().to_ascii_uppercase();
                let text = match ty.split_once('(') {
                    None => ty.as_str(),
                    Some((base, args))
                        if args
                            .strip_suffix(')')
                            .and_then(|n| n.parse::<u32>().ok())
                            .is_some_and(|n| n > 0) =>
                    {
                        base.trim()
                    }
                    _ => "",
                };
                valid &= fits_scale_cast(&ty, 0)
                    || (!outer
                        && (scale_decimal(&ty).is_some()
                            || matches!(
                                ty.as_str(),
                                "FLOAT" | "DOUBLE" | "REAL" | "DOUBLE PRECISION"
                            )
                            || matches!(
                                text,
                                "VARCHAR" | "TEXT" | "STRING" | "CHAR" | "CHARACTER VARYING"
                            )));
                outer = false;
                e = expr;
            }
            Expr::Value(v) if matches!(v.value, sqlparser::ast::Value::Null) => return Some(valid),
            _ => return None,
        }
    }
}

pub fn ntz_microseconds(ty: &str) -> bool {
    matches!(
        ty,
        "TIMESTAMP_NTZ"
            | "TIMESTAMP_NTZ(6)"
            | "TIMESTAMPNTZ"
            | "TIMESTAMPNTZ(6)"
            | "DATETIME"
            | "DATETIME(6)"
    )
}

// Mirror the fixed-point analyzer only for explicit, valid decimal shapes.
fn fixed_shape(ty: &str) -> Option<(u8, u8)> {
    let (name, args) = ty.strip_suffix(')')?.split_once('(')?;
    if !matches!(name.trim(), "NUMBER" | "DECIMAL" | "NUMERIC") {
        return None;
    }
    let (p, s) = args.split_once(',')?;
    let p = p.trim().parse().ok()?;
    let s = s.trim().parse().ok()?;
    (p > 0 && p <= 38 && s <= p).then_some((p, s))
}

fn cast_type_name(text: &str) -> Result<String> {
    let upper = text.trim().to_ascii_uppercase();
    if ntz_microseconds(&upper) {
        return Ok("TIMESTAMP_NTZ".into());
    }
    let (base, has_args) = match upper.split_once('(') {
        Some((base, _)) => (base.trim(), true),
        None => (upper.as_str(), false),
    };
    if base == "VECTOR" {
        let Some(inner) = upper
            .find('(')
            .and_then(|i| upper[i + 1..].strip_suffix(')'))
        else {
            return Err(Error::new(
                ErrorCode::SyntaxError,
                format!("invalid type: {text}"),
            ));
        };
        let mut parts = inner.split(',').map(str::trim);
        let element = parts.next();
        let dimension = parts.next();
        if parts.next().is_some() {
            return Err(Error::new(
                ErrorCode::SyntaxError,
                format!("invalid type: {text}"),
            ));
        }
        if element != Some(VECTOR_ELEMENT_TYPE) {
            return Err(Error::new(
                ErrorCode::InvalidParameterValue,
                format!("VECTOR element type must be {VECTOR_ELEMENT_TYPE}."),
            ));
        }
        let dimension = dimension
            .ok_or_else(|| Error::new(ErrorCode::SyntaxError, format!("invalid type: {text}")))?;
        let dimension = dimension
            .parse::<u32>()
            .map_err(|_| Error::new(ErrorCode::SyntaxError, format!("invalid type: {text}")))?;
        let ty = VectorType::new(dimension)?;
        return Ok(format!(
            "VECTOR({},{})",
            VECTOR_ELEMENT_TYPE,
            ty.dimension()
        ));
    }
    if has_args && matches!(base, "VARIANT" | "OBJECT" | "ARRAY") {
        return Err(Error::new(
            ErrorCode::SyntaxError,
            format!("invalid type: {text}"),
        ));
    }
    Ok(match base {
        "VARIANT" | "OBJECT" | "ARRAY" => base.to_string(),
        "VARCHAR" | "STRING" | "TEXT" | "CHAR" | "CHARACTER" | "CHAR VARYING"
        | "CHARACTER VARYING" => "VARCHAR".into(),
        "BIGINT" | "INT" | "INTEGER" | "SMALLINT" | "TINYINT" | "BYTEINT" => "BIGINT".into(),
        _ => upper,
    })
}

/// 集合演算で対応する列の型を合わせる。型が違えば（エンジンが共通の型に強制するので）型は分からないとする。
fn reconcile(left: &mut OutCol, right: &OutCol) {
    if left.logical_type != right.logical_type {
        left.logical_type = UNKNOWN.into();
    }
    left.nullable |= right.nullable;
}

/// オブジェクトの完全な名前の部分（データベース、スキーマ、名前）。
fn full_parts(catalog: &Catalog, id: shirokuma_core::id::ObjectId) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = Some(id);
    while let Some(c) = current.and_then(|i| catalog.object(i)) {
        parts.push(c.name.as_str().to_string());
        current = c.parent;
    }
    parts.reverse();
    parts
}

/// ワイルドカードの修飾を適用する。
fn apply_options(mut cols: Vec<OutCol>, o: &WildcardAdditionalOptions) -> Vec<OutCol> {
    use sqlparser::ast::{ExcludeSelectItem, RenameSelectItem};
    let last = |n: &sqlparser::ast::ObjectName| {
        normalize_name(n)
            .and_then(|p| p.last().cloned())
            .unwrap_or_default()
    };
    if let Some(i) = &o.opt_ilike {
        cols.retain(|c| like(&i.pattern, &c.name));
    }
    let mut excluded: Vec<String> = match &o.opt_exclude {
        Some(ExcludeSelectItem::Single(n)) => vec![last(n)],
        Some(ExcludeSelectItem::Multiple(ns)) => ns.iter().map(last).collect(),
        None => Vec::new(),
    };
    if let Some(e) = &o.opt_except {
        excluded.push(normalize_ident(&e.first_element));
        excluded.extend(e.additional_elements.iter().map(normalize_ident));
    }
    cols.retain(|c| !excluded.contains(&c.name));
    if let Some(r) = &o.opt_replace {
        for item in &r.items {
            let n = normalize_ident(&item.column_name);
            for c in cols.iter_mut().filter(|c| c.name == n) {
                c.logical_type = UNKNOWN.into();
                c.nullable = true;
            }
        }
    }
    let renames: Vec<(String, String)> = match &o.opt_rename {
        Some(RenameSelectItem::Single(r)) => {
            vec![(normalize_ident(&r.ident), normalize_ident(&r.alias))]
        }
        Some(RenameSelectItem::Multiple(rs)) => rs
            .iter()
            .map(|r| (normalize_ident(&r.ident), normalize_ident(&r.alias)))
            .collect(),
        None => Vec::new(),
    };
    // 改名は元の名前に一度だけ当てる（`RENAME (a AS b, b AS c)` は B, C）。
    for c in &mut cols {
        if let Some((_, to)) = renames.iter().find(|(from, _)| *from == c.name) {
            c.name = to.clone();
        }
    }
    cols
}
