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
use sqlparser::ast::{
    Expr, Ident as SqlIdent, Query, Select, SelectItem, SelectItemQualifiedWildcardKind, SetExpr,
    Statement, TableAlias, TableFactor, WildcardAdditionalOptions,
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
            SetExpr::SetOperation { left, .. } => self.set_expr(left, ctes),
            SetExpr::Query(q) => self.query(q, ctes),
            _ => Err(undetermined("only SELECT and set operations are supported")),
        }
    }

    fn relation_columns(&self, factor: &TableFactor, ctes: &Ctes) -> Result<(String, Vec<OutCol>)> {
        match factor {
            TableFactor::Table {
                name,
                alias,
                args: None,
                ..
            } => {
                let parts =
                    normalize_name(name).ok_or_else(|| undetermined(&format!("table {name}")))?;
                let qualifier = alias
                    .as_ref()
                    .map(|a| normalize_ident(&a.name))
                    .unwrap_or_else(|| parts.last().cloned().unwrap_or_default());
                let mut cols = if parts.len() == 1
                    && let Some(c) = ctes.get(&parts[0])
                {
                    self.charge(c.len())?;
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
                Ok((qualifier, cols))
            }
            TableFactor::Derived {
                subquery, alias, ..
            } => {
                let mut cols = self.query(subquery, ctes)?;
                rename_by_alias(&mut cols, alias)?;
                let qualifier = alias
                    .as_ref()
                    .map(|a| normalize_ident(&a.name))
                    .unwrap_or_default();
                Ok((qualifier, cols))
            }
            other => Err(undetermined(&format!("FROM {other}"))),
        }
    }

    fn select(&self, s: &Select, ctes: &Ctes) -> Result<Vec<OutCol>> {
        let mut from: Vec<(String, Vec<OutCol>)> = Vec::new();
        // 修飾のない `*` の列。`JOIN ... USING`・`NATURAL JOIN` の共通の列は1回だけ数える。
        let mut star: Vec<OutCol> = Vec::new();
        for t in &s.from {
            let first = self.relation_columns(&t.relation, ctes)?;
            self.charge(first.1.len())?;
            star.extend(first.1.iter().cloned());
            from.push(first);
            for j in &t.joins {
                let right = self.relation_columns(&j.relation, ctes)?;
                let shared: Vec<String> = match join_constraint(&j.join_operator) {
                    Some(sqlparser::ast::JoinConstraint::Using(cols)) => cols
                        .iter()
                        .filter_map(|n| normalize_name(n).and_then(|p| p.last().cloned()))
                        .collect(),
                    Some(sqlparser::ast::JoinConstraint::Natural) => right
                        .1
                        .iter()
                        .filter(|c| star.iter().any(|l| l.name == c.name))
                        .map(|c| c.name.clone())
                        .collect(),
                    _ => Vec::new(),
                };
                self.charge(right.1.len())?;
                use sqlparser::ast::JoinOperator as J;
                match &j.join_operator {
                    // 半結合・反結合は片側の列だけを出力する。
                    J::Semi(_) | J::LeftSemi(_) | J::Anti(_) | J::LeftAnti(_) => {}
                    J::RightSemi(_) | J::RightAnti(_) => star = right.1.clone(),
                    _ => star.extend(
                        right
                            .1
                            .iter()
                            .filter(|c| !shared.contains(&c.name))
                            .cloned(),
                    ),
                }
                from.push(right);
            }
        }
        let find = |qualifier: Option<&str>, name: &str| -> Option<&OutCol> {
            from.iter()
                .filter(|(q, _)| qualifier.is_none_or(|x| x == q))
                .flat_map(|(_, c)| c.iter())
                .find(|c| c.name == name)
        };
        let typed = |e: &Expr| -> (String, bool) {
            let col = match e {
                Expr::Identifier(i) => find(None, &normalize_ident(i)),
                Expr::CompoundIdentifier(parts) if parts.len() >= 2 => find(
                    Some(&normalize_ident(&parts[parts.len() - 2])),
                    &normalize_ident(&parts[parts.len() - 1]),
                ),
                _ => None,
            };
            col.map(|c| (c.logical_type.clone(), c.nullable))
                .unwrap_or_else(|| (UNKNOWN.into(), true))
        };
        let mut out = Vec::new();
        for item in &s.projection {
            match item {
                SelectItem::ExprWithAlias { expr, alias } => {
                    let (t, n) = typed(expr);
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
                    let (t, n) = typed(expr);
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
                    let qualifier = normalize_name(n)
                        .and_then(|p| p.last().cloned())
                        .unwrap_or_default();
                    self.charge(
                        from.iter()
                            .filter(|(q, _)| *q == qualifier)
                            .map(|(_, c)| c.len())
                            .sum(),
                    )?;
                    let cols: Vec<OutCol> = from
                        .iter()
                        .filter(|(q, _)| *q == qualifier)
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

/// 結合の条件。
fn join_constraint(op: &sqlparser::ast::JoinOperator) -> Option<&sqlparser::ast::JoinConstraint> {
    use sqlparser::ast::JoinOperator as J;
    match op {
        J::Join(c)
        | J::Inner(c)
        | J::Left(c)
        | J::LeftOuter(c)
        | J::Right(c)
        | J::RightOuter(c)
        | J::FullOuter(c) => Some(c),
        _ => None,
    }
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
    for (from, to) in renames {
        for c in cols.iter_mut().filter(|c| c.name == from) {
            c.name = to.clone();
        }
    }
    cols
}
