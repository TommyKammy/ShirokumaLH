//! SQL expansion for FLATTEN table functions and lateral FLATTEN joins.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ops::ControlFlow;

use datafusion::sql::sqlparser::ast::{
    self, Expr, FunctionArg, FunctionArgExpr, FunctionArguments, Ident, ObjectName, ObjectNamePart,
    Query, Select, SelectItem, SelectItemQualifiedWildcardKind, SetExpr, TableAlias, TableFactor,
    TableWithJoins, Visit, VisitMut, Visitor, VisitorMut, WildcardAdditionalOptions,
};

use crate::error::{EngineError, Result};

use super::logical_type::{
    Analyzer, ColumnInfo, ScopeStack, TypeCatalog, WildcardSelection, apply_wildcard_selection,
    join_constraint_ref, object_name_parts,
};
use super::rewrite::{
    is_flatten, make_call, parse_expr_sql, parse_query_sql, rewrite_cast, rewrite_cast_with,
    unnamed_projection_alias,
};

fn rows_function(outer: bool, recursive: bool) -> &'static str {
    match (outer, recursive) {
        (true, true) => "__lh_flatten_recursive_outer_rows",
        (false, true) => "__lh_flatten_recursive_rows",
        (true, false) => "__lh_flatten_outer_rows",
        (false, false) => "__lh_flatten_rows",
    }
}

struct Options {
    outer: bool,
    recursive: bool,
    prefix: String,
    mode: String,
}

// Parse the constant once, not once per input row. Never interpolate raw keys as SQL.
fn segments(path: &str) -> Result<String> {
    let invalid = || EngineError::syntax("Invalid FLATTEN PATH");
    let mut chars = path.chars().peekable();
    let mut parts = Vec::<serde_json::Value>::new();
    while chars.peek().is_some() {
        let bracket = chars.peek() == Some(&'[');
        if bracket {
            chars.next();
        } else if !parts.is_empty() && chars.next() != Some('.') {
            return Err(invalid());
        }
        let mut key = String::new();
        match chars.peek().copied() {
            Some(q) if q == '"' || (bracket && q == '\'') => {
                chars.next();
                loop {
                    let ch = chars.next().ok_or_else(invalid)?;
                    if ch == q {
                        if chars.peek() != Some(&q) {
                            break;
                        }
                        chars.next();
                    }
                    key.push(ch);
                }
                parts.push(key.into());
            }
            _ if bracket => {
                while chars.peek().is_some_and(char::is_ascii_digit) {
                    key.push(chars.next().ok_or_else(invalid)?);
                }
                parts.push(key.parse::<u64>().map_err(|_| invalid())?.into());
            }
            _ => {
                while let Some(&ch) = chars.peek() {
                    if matches!(ch, '.' | '[') {
                        break;
                    }
                    if matches!(ch, ']' | '"' | '\'') || ch.is_whitespace() {
                        return Err(invalid());
                    }
                    key.push(ch);
                    chars.next();
                }
                if key.is_empty() {
                    return Err(invalid());
                }
                parts.push(key.into());
            }
        }
        if bracket && chars.next() != Some(']') {
            return Err(invalid());
        }
    }
    serde_json::to_string(&parts).map_err(|_| invalid())
}

fn flatten_arg_list(args: &[FunctionArg]) -> Result<(Expr, Options)> {
    let mut input = None;
    let mut outer = None;
    let mut recursive = None;
    let mut prefix = None;
    let mut mode = None;
    for arg in args {
        match arg {
            FunctionArg::Unnamed(FunctionArgExpr::Expr(e))
                if input.is_none() && args.len() == 1 =>
            {
                input = Some(e.clone())
            }
            FunctionArg::Named {
                name,
                arg: FunctionArgExpr::Expr(e),
                ..
            } if input.is_none() && name.value.eq_ignore_ascii_case("INPUT") => {
                input = Some(e.clone())
            }
            FunctionArg::Named {
                name,
                arg: FunctionArgExpr::Expr(Expr::Value(v)),
                ..
            } if recursive.is_none() && name.value.eq_ignore_ascii_case("RECURSIVE") => {
                let ast::Value::Boolean(flag) = v.value else {
                    return Err(EngineError::syntax("RECURSIVE expects a boolean literal"));
                };
                recursive = Some(flag);
            }
            FunctionArg::Named {
                name,
                arg: FunctionArgExpr::Expr(Expr::Value(v)),
                ..
            } if outer.is_none() && name.value.eq_ignore_ascii_case("OUTER") => {
                let ast::Value::Boolean(flag) = v.value else {
                    return Err(EngineError::syntax("OUTER expects a boolean literal"));
                };
                outer = Some(flag);
            }
            FunctionArg::Named {
                name,
                arg: FunctionArgExpr::Expr(Expr::Value(v)),
                ..
            } if prefix.is_none() && name.value.eq_ignore_ascii_case("PATH") => {
                let ast::Value::SingleQuotedString(text) = &v.value else {
                    return Err(EngineError::syntax("PATH expects a string literal"));
                };
                prefix = Some(text.clone());
            }
            FunctionArg::Named {
                name,
                arg: FunctionArgExpr::Expr(Expr::Value(v)),
                ..
            } if mode.is_none() && name.value.eq_ignore_ascii_case("MODE") => {
                let ast::Value::SingleQuotedString(text) = &v.value else {
                    return Err(EngineError::syntax("MODE expects a string literal"));
                };
                let text = text.to_ascii_uppercase();
                if !matches!(text.as_str(), "ARRAY" | "OBJECT" | "BOTH") {
                    return Err(EngineError::syntax("Invalid FLATTEN MODE"));
                }
                mode = Some(text);
            }
            _ => {
                return Err(EngineError::unsupported(
                    "FLATTEN expects INPUT and optional PATH, MODE, OUTER and RECURSIVE",
                ));
            }
        }
    }
    let mut input = input.ok_or_else(|| EngineError::syntax("FLATTEN requires INPUT"))?;
    let prefix = prefix.unwrap_or_default();
    if !prefix.is_empty() {
        input = make_call(
            "__lh_variant_get",
            &[
                input,
                parse_expr_sql(&super::sql_string(&segments(&prefix)?))?,
            ],
        )?;
    }
    Ok((
        input,
        Options {
            outer: outer.unwrap_or(false),
            recursive: recursive.unwrap_or(false),
            prefix,
            mode: mode.unwrap_or_else(|| "BOTH".into()),
        },
    ))
}

fn flatten_input(args: &FunctionArguments) -> Result<(Expr, Options)> {
    let FunctionArguments::List(list) = args else {
        return Err(EngineError::unsupported(
            "FLATTEN requires INPUT => expression",
        ));
    };
    if list.duplicate_treatment.is_some() || !list.clauses.is_empty() {
        return Err(EngineError::unsupported(
            "FLATTEN supports only the INPUT argument",
        ));
    }
    flatten_arg_list(&list.args)
}

fn flat_columns() -> [&'static str; 6] {
    ["SEQ", "KEY", "PATH", "INDEX", "VALUE", "THIS"]
}

fn flat_function(column: &str) -> Option<&'static str> {
    match column.to_ascii_uppercase().as_str() {
        "SEQ" => Some("__lh_flat_seq"),
        "KEY" => Some("__lh_flat_key"),
        "PATH" => Some("__lh_flat_path"),
        "INDEX" => Some("__lh_flat_index"),
        "VALUE" => Some("__lh_flat_value"),
        "THIS" => Some("__lh_flat_this"),
        _ => None,
    }
}

struct FlatRefs<'a> {
    alias: &'a str,
    base_alias: &'a Ident,
    hidden: &'a str,
    input_hidden: &'a str,
}

impl FlatRefs<'_> {
    fn replacement(&self, column: &str) -> Result<Option<Expr>> {
        let Some(func) = flat_function(column) else {
            return Ok(None);
        };
        if column.eq_ignore_ascii_case("THIS") && !self.input_hidden.is_empty() {
            let input = Expr::CompoundIdentifier(vec![
                self.base_alias.clone(),
                Ident::with_quote('"', self.input_hidden.to_string()),
            ]);
            return Ok(Some(make_call(func, &[input])?));
        }
        let base = Expr::CompoundIdentifier(vec![
            self.base_alias.clone(),
            Ident::with_quote('"', self.hidden.to_string()),
        ]);
        Ok(Some(make_call(
            if func == "__lh_flat_this" {
                "__lh_flat_parent"
            } else {
                func
            },
            &[base],
        )?))
    }
}

impl VisitorMut for FlatRefs<'_> {
    type Break = EngineError;

    fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<EngineError> {
        if let Expr::CompoundIdentifier(parts) = expr
            && parts.len() == 2
            && parts[0].value.eq_ignore_ascii_case(self.alias)
        {
            return match self.replacement(&parts[1].value) {
                Ok(Some(call)) => {
                    *expr = call;
                    ControlFlow::Continue(())
                }
                Ok(None) => ControlFlow::Continue(()),
                Err(e) => ControlFlow::Break(e),
            };
        }
        ControlFlow::Continue(())
    }

    fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<EngineError> {
        if let Err(e) = rewrite_cast(expr, &BTreeSet::new()) {
            return ControlFlow::Break(e);
        }
        ControlFlow::Continue(())
    }
}

fn rewrite_flat_refs<T: VisitMut>(
    node: &mut T,
    alias: &str,
    base_alias: &Ident,
    hidden: &str,
    input_hidden: &str,
) -> Result<()> {
    let mut v = FlatRefs {
        alias,
        base_alias,
        hidden,
        input_hidden,
    };
    match node.visit(&mut v) {
        ControlFlow::Continue(()) => Ok(()),
        ControlFlow::Break(e) => Err(e),
    }
}

fn table_alias(factor: &TableFactor) -> Option<&TableAlias> {
    match factor {
        TableFactor::Table { alias, .. }
        | TableFactor::Derived { alias, .. }
        | TableFactor::TableFunction { alias, .. }
        | TableFactor::Function { alias, .. }
        | TableFactor::UNNEST { alias, .. }
        | TableFactor::NestedJoin { alias, .. } => alias.as_ref(),
        _ => None,
    }
}

fn table_name_alias(factor: &TableFactor) -> Result<Ident> {
    if let Some(alias) = table_alias(factor) {
        return Ok(alias.name.clone());
    }
    match factor {
        TableFactor::Table { name, .. } => name
            .0
            .last()
            .and_then(|p| match p {
                ObjectNamePart::Identifier(i) => Some(i.clone()),
                _ => None,
            })
            .ok_or_else(|| EngineError::syntax("Invalid FLATTEN base table")),
        _ => Err(EngineError::unsupported(
            "LATERAL FLATTEN requires a named base relation",
        )),
    }
}

fn set_alias(factor: &mut TableFactor, alias: Ident) {
    let alias = Some(TableAlias {
        explicit: false,
        name: alias,
        columns: Vec::new(),
        at: None,
    });
    match factor {
        TableFactor::Table { alias: a, .. }
        | TableFactor::Derived { alias: a, .. }
        | TableFactor::TableFunction { alias: a, .. }
        | TableFactor::Function { alias: a, .. }
        | TableFactor::UNNEST { alias: a, .. }
        | TableFactor::NestedJoin { alias: a, .. } => *a = alias,
        _ => {}
    }
}

fn bool_expr(value: bool) -> Result<Expr> {
    parse_expr_sql(if value { "TRUE" } else { "FALSE" })
}

fn expr_references_this(expr: &Expr, alias: &str, unqualified: bool) -> bool {
    struct Checker<'a> {
        alias: &'a str,
        unqualified: bool,
        found: bool,
    }
    impl Visitor for Checker<'_> {
        type Break = ();
        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
            match expr {
                Expr::CompoundIdentifier(parts) if parts.len() >= 2 => {
                    let column = &parts[parts.len() - 1].value;
                    let qualifier = &parts[parts.len() - 2].value;
                    if column.eq_ignore_ascii_case("THIS")
                        && qualifier.eq_ignore_ascii_case(self.alias)
                    {
                        self.found = true;
                        return ControlFlow::Break(());
                    }
                }
                Expr::Identifier(i) if self.unqualified && i.value.eq_ignore_ascii_case("THIS") => {
                    self.found = true;
                    return ControlFlow::Break(());
                }
                _ => {}
            }
            ControlFlow::Continue(())
        }
    }
    let mut checker = Checker {
        alias,
        unqualified,
        found: false,
    };
    let _ = Visit::visit(expr, &mut checker);
    checker.found
}

fn wildcard_keeps_this(opts: &WildcardAdditionalOptions) -> bool {
    WildcardSelection::parse(opts, false)
        .map(|selection| selection.keep("THIS"))
        .unwrap_or(true)
}

#[derive(Default)]
struct JoinThisRefs {
    on_exprs: Vec<Expr>,
    using_this_relations: HashSet<String>,
    natural_this_relations: HashSet<String>,
}

impl JoinThisRefs {
    fn collect(
        from: &[TableWithJoins],
        catalog: &TypeCatalog,
        ctes: &BTreeMap<String, Vec<ColumnInfo>>,
    ) -> Self {
        let mut refs = Self::default();
        for item in from {
            refs.collect_table_with_joins(item, catalog, ctes);
        }
        refs
    }

    fn collect_table_with_joins(
        &mut self,
        item: &TableWithJoins,
        catalog: &TypeCatalog,
        ctes: &BTreeMap<String, Vec<ColumnInfo>>,
    ) {
        self.collect_nested_factor(&item.relation, catalog, ctes);
        let mut left = factor_this_info(&item.relation, catalog, ctes);
        for join in &item.joins {
            self.collect_nested_factor(&join.relation, catalog, ctes);
            let right = factor_this_info(&join.relation, catalog, ctes);
            match join_constraint_ref(&join.join_operator) {
                Some(ast::JoinConstraint::On(expr)) => self.on_exprs.push(expr.clone()),
                Some(ast::JoinConstraint::Using(names)) => {
                    if names.iter().any(|name| {
                        object_name_parts(name)
                            .last()
                            .is_some_and(|part| part.eq_ignore_ascii_case("THIS"))
                    }) {
                        for (name, _) in left.iter().chain(&right) {
                            self.using_this_relations.insert(name.to_ascii_uppercase());
                        }
                    }
                }
                Some(ast::JoinConstraint::Natural) => {
                    let left_has = left.iter().any(|(_, has)| *has);
                    let right_has = right.iter().any(|(_, has)| *has);
                    if left_has && right_has {
                        for (name, has) in left.iter().chain(&right) {
                            if *has {
                                self.natural_this_relations
                                    .insert(name.to_ascii_uppercase());
                            }
                        }
                    }
                }
                _ => {}
            }
            left.extend(right);
        }
    }

    fn collect_nested_factor(
        &mut self,
        factor: &TableFactor,
        catalog: &TypeCatalog,
        ctes: &BTreeMap<String, Vec<ColumnInfo>>,
    ) {
        if let TableFactor::NestedJoin {
            table_with_joins, ..
        } = factor
        {
            self.collect_table_with_joins(table_with_joins, catalog, ctes);
        }
    }

    fn references_this(&self, alias: &str, unqualified: bool) -> bool {
        let key = alias.to_ascii_uppercase();
        self.on_exprs
            .iter()
            .any(|expr| expr_references_this(expr, alias, unqualified))
            || self.using_this_relations.contains(&key)
            || self.natural_this_relations.contains(&key)
    }
}

fn factor_this_info(
    factor: &TableFactor,
    catalog: &TypeCatalog,
    ctes: &BTreeMap<String, Vec<ColumnInfo>>,
) -> Vec<(String, bool)> {
    match factor {
        TableFactor::TableFunction {
            expr: Expr::Function(func),
            alias,
        } if is_flatten(&func.name) => {
            let name = alias
                .as_ref()
                .map(|a| a.name.value.clone())
                .unwrap_or_else(|| "__SHIROKUMA_FLATTEN".to_string());
            vec![(name, true)]
        }
        TableFactor::Function { name, alias, .. } if is_flatten(name) => {
            let name = alias
                .as_ref()
                .map(|a| a.name.value.clone())
                .unwrap_or_default();
            vec![(name, true)]
        }
        TableFactor::Derived {
            subquery, alias, ..
        } => {
            let name = alias
                .as_ref()
                .map(|a| a.name.value.clone())
                .unwrap_or_default();
            let exposed = match alias {
                Some(alias) if !alias.columns.is_empty() => alias_has_this_column(alias),
                _ => query_exposes_this(subquery),
            };
            vec![(name, exposed)]
        }
        TableFactor::Table { name, alias, .. } => {
            let relation = alias
                .as_ref()
                .map(|a| a.name.value.clone())
                .or_else(|| {
                    name.0.last().and_then(|part| match part {
                        ObjectNamePart::Identifier(ident) => Some(ident.value.clone()),
                        ObjectNamePart::Function(_) => None,
                    })
                })
                .unwrap_or_default();
            vec![(
                relation,
                table_exposes_this(name, alias.as_ref(), catalog, ctes),
            )]
        }
        TableFactor::NestedJoin {
            table_with_joins,
            alias,
        } => {
            if let Some(alias) = alias {
                let exposed = if !alias.columns.is_empty() {
                    alias_has_this_column(alias)
                } else {
                    factor_this_info(&table_with_joins.relation, catalog, ctes)
                        .iter()
                        .any(|(_, has)| *has)
                        || table_with_joins.joins.iter().any(|join| {
                            factor_this_info(&join.relation, catalog, ctes)
                                .iter()
                                .any(|(_, has)| *has)
                        })
                };
                vec![(alias.name.value.clone(), exposed)]
            } else {
                let mut infos = factor_this_info(&table_with_joins.relation, catalog, ctes);
                for join in &table_with_joins.joins {
                    infos.extend(factor_this_info(&join.relation, catalog, ctes));
                }
                infos
            }
        }
        _ => {
            let name = table_alias(factor)
                .map(|a| a.name.value.clone())
                .unwrap_or_default();
            if name.is_empty() {
                Vec::new()
            } else {
                vec![(name, false)]
            }
        }
    }
}

fn table_exposes_this(
    name: &ObjectName,
    alias: Option<&TableAlias>,
    catalog: &TypeCatalog,
    ctes: &BTreeMap<String, Vec<ColumnInfo>>,
) -> bool {
    let parts = object_name_parts(name);
    let from_cte = if parts.len() == 1 {
        ctes.get(&parts[0]).cloned().or_else(|| {
            ctes.iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(&parts[0]))
                .map(|(_, columns)| columns.clone())
        })
    } else {
        None
    };
    let Some(columns) = from_cte.or_else(|| catalog.lookup(&parts)) else {
        return true;
    };
    match alias {
        Some(alias) if !alias.columns.is_empty() => {
            if alias.columns.len() == columns.len() {
                alias_has_this_column(alias)
            } else {
                true
            }
        }
        _ => columns
            .iter()
            .any(|column| column.name.eq_ignore_ascii_case("THIS")),
    }
}

fn alias_has_this_column(alias: &TableAlias) -> bool {
    alias
        .columns
        .iter()
        .any(|column| column.name.value.eq_ignore_ascii_case("THIS"))
}

fn query_exposes_this(query: &Query) -> bool {
    set_expr_exposes_this(&query.body)
}

fn set_expr_exposes_this(body: &SetExpr) -> bool {
    match body {
        SetExpr::Select(select) => select.projection.iter().any(|item| match item {
            SelectItem::UnnamedExpr(Expr::Identifier(i)) => i.value.eq_ignore_ascii_case("THIS"),
            SelectItem::UnnamedExpr(Expr::CompoundIdentifier(parts)) => parts
                .last()
                .is_some_and(|i| i.value.eq_ignore_ascii_case("THIS")),
            SelectItem::ExprWithAlias { alias, .. } => alias.value.eq_ignore_ascii_case("THIS"),
            SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(..) => true,
            _ => false,
        }),
        SetExpr::Query(query) => query_exposes_this(query),
        SetExpr::SetOperation { left, .. } => set_expr_exposes_this(left),
        _ => false,
    }
}

struct ThisRefs<'a> {
    projection: &'a [SelectItem],
    selection: &'a Option<Expr>,
    group_by: &'a ast::GroupByExpr,
    having: &'a Option<Expr>,
    qualify: &'a Option<Expr>,
    order_by: &'a Option<ast::OrderBy>,
    joins: &'a JoinThisRefs,
}

impl ThisRefs<'_> {
    fn references_this(&self, alias: &str, unqualified: bool) -> bool {
        for item in self.projection {
            let hit = match item {
                SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } => {
                    expr_references_this(expr, alias, unqualified)
                }
                SelectItem::Wildcard(opts) => wildcard_keeps_this(opts),
                SelectItem::QualifiedWildcard(
                    SelectItemQualifiedWildcardKind::ObjectName(name),
                    opts,
                ) => {
                    let parts = object_name_parts(name);
                    parts
                        .last()
                        .is_some_and(|part| part.eq_ignore_ascii_case(alias))
                        && wildcard_keeps_this(opts)
                }
                _ => false,
            };
            if hit {
                return true;
            }
        }
        if self
            .selection
            .as_ref()
            .is_some_and(|expr| expr_references_this(expr, alias, unqualified))
        {
            return true;
        }
        if let ast::GroupByExpr::Expressions(exprs, _) = self.group_by
            && exprs
                .iter()
                .any(|expr| expr_references_this(expr, alias, unqualified))
        {
            return true;
        }
        if let Some(expr) = self.having
            && expr_references_this(expr, alias, unqualified)
        {
            return true;
        }
        if let Some(expr) = self.qualify
            && expr_references_this(expr, alias, unqualified)
        {
            return true;
        }
        if let Some(order_by) = self.order_by
            && let ast::OrderByKind::Expressions(exprs) = &order_by.kind
            && exprs
                .iter()
                .any(|item| expr_references_this(&item.expr, alias, unqualified))
        {
            return true;
        }
        self.joins.references_this(alias, unqualified)
    }
}

fn table_function_derived(
    func: &ast::Function,
    alias: Option<TableAlias>,
    this_used: bool,
) -> Result<TableFactor> {
    let (
        input,
        Options {
            outer,
            recursive,
            prefix,
            mode,
        },
    ) = flatten_input(&func.args)?;
    let prefix = super::sql_string(&prefix);
    let mode = super::sql_string(&mode);
    let rows_fn = rows_function(outer, recursive);
    let alias_name = alias
        .as_ref()
        .map(|a| a.name.value.clone())
        .unwrap_or_else(|| "__SHIROKUMA_FLATTEN".to_string());
    let input = input.to_string();
    let use_this = if this_used { "true" } else { "false" };
    let cols = flat_columns()
        .iter()
        .map(|name| {
            if *name == "THIS" && recursive {
                r#"__lh_flat_parent("__SHIROKUMA_FLAT") AS "THIS""#.to_string()
            } else if *name == "THIS" {
                "__lh_flat_this(\"__SHIROKUMA_FLAT_INPUT\") AS \"THIS\"".to_string()
            } else {
                format!(
                    "__lh_flat_{}(\"__SHIROKUMA_FLAT\") AS \"{}\"",
                    name.to_ascii_lowercase(),
                    name
                )
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "SELECT {cols} FROM (SELECT UNNEST({rows_fn}(\"__SHIROKUMA_FLAT_INPUT\", 1, {use_this}, {prefix}, {mode})) AS \"__SHIROKUMA_FLAT\", \"__SHIROKUMA_FLAT_INPUT\" FROM (SELECT ({input}) AS \"__SHIROKUMA_FLAT_INPUT\") AS \"__SHIROKUMA_FLAT_SRC\") AS \"__SHIROKUMA_FLAT_ROWS\""
    );
    let mut query = parse_query_sql(&sql)?;
    query.order_by = None;
    let alias = Some(TableAlias {
        explicit: true,
        name: Ident::with_quote('"', alias_name),
        columns: Vec::new(),
        at: None,
    });
    Ok(TableFactor::Derived {
        lateral: false,
        subquery: Box::new(query),
        alias,
        sample: None,
    })
}

#[derive(Default)]
struct FlattenTables {
    aliases: Vec<String>,
    unaliased: bool,
}

fn rewrite_relation_flatten(
    factor: &mut TableFactor,
    tables: &mut FlattenTables,
    this_refs: &ThisRefs<'_>,
) -> Result<()> {
    if let TableFactor::TableFunction {
        expr: Expr::Function(func),
        alias,
    } = factor
        && is_flatten(&func.name)
    {
        let this_used = match alias.as_ref() {
            Some(alias) => this_refs.references_this(&alias.name.value, true),
            None => this_refs.references_this("__SHIROKUMA_FLATTEN", true),
        };
        match alias.as_ref() {
            Some(alias) => tables.aliases.push(alias.name.value.clone()),
            None => tables.unaliased = true,
        }
        let replacement = table_function_derived(func, alias.clone(), this_used)?;
        *factor = replacement;
    }
    Ok(())
}

fn rewrite_from_table_functions(
    from: &mut [TableWithJoins],
    tables: &mut FlattenTables,
    this_refs: &ThisRefs<'_>,
) -> Result<()> {
    for item in from {
        rewrite_relation_flatten(&mut item.relation, tables, this_refs)?;
        for join in &mut item.joins {
            rewrite_relation_flatten(&mut join.relation, tables, this_refs)?;
        }
    }
    Ok(())
}

struct FlattenCasts<'a> {
    tables: &'a FlattenTables,
}

fn is_flat_variant_ref(expr: &Expr, tables: &FlattenTables) -> bool {
    match expr {
        Expr::CompoundIdentifier(parts) if parts.len() == 2 => {
            let alias = parts[0].value.as_str();
            (parts[1].value.eq_ignore_ascii_case("VALUE")
                || parts[1].value.eq_ignore_ascii_case("THIS"))
                && tables.aliases.iter().any(|a| a.eq_ignore_ascii_case(alias))
        }
        Expr::Identifier(i) if tables.unaliased => {
            i.value.eq_ignore_ascii_case("VALUE") || i.value.eq_ignore_ascii_case("THIS")
        }
        _ => false,
    }
}

impl VisitorMut for FlattenCasts<'_> {
    type Break = EngineError;

    fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<EngineError> {
        if let Err(e) = rewrite_cast_with(expr, &|inner| is_flat_variant_ref(inner, self.tables)) {
            return ControlFlow::Break(e);
        }
        ControlFlow::Continue(())
    }
}

fn rewrite_flat_variant_casts<T: VisitMut>(node: &mut T, tables: &FlattenTables) -> Result<()> {
    let mut v = FlattenCasts { tables };
    match node.visit(&mut v) {
        ControlFlow::Continue(()) => Ok(()),
        ControlFlow::Break(e) => Err(e),
    }
}

fn flat_extract_items(
    base_ident: &Ident,
    alias_hidden: &str,
    input_hidden: &str,
) -> Result<Vec<(String, SelectItem)>> {
    let base = Expr::CompoundIdentifier(vec![
        base_ident.clone(),
        Ident::with_quote('"', alias_hidden.to_string()),
    ]);
    let input = Expr::CompoundIdentifier(vec![
        base_ident.clone(),
        Ident::with_quote('"', input_hidden.to_string()),
    ]);
    let mut items = Vec::with_capacity(6);
    for column in flat_columns() {
        let func = flat_function(column).unwrap_or("__lh_flat_value");
        let expr = if column == "THIS" && input_hidden.is_empty() {
            make_call("__lh_flat_parent", std::slice::from_ref(&base))?
        } else if column == "THIS" {
            make_call(func, std::slice::from_ref(&input))?
        } else {
            make_call(func, std::slice::from_ref(&base))?
        };
        items.push((
            column.to_string(),
            SelectItem::ExprWithAlias {
                expr,
                alias: Ident::with_quote('"', column.to_string()),
            },
        ));
    }
    Ok(items)
}

fn base_column_items(base_ident: &Ident, columns: &[ColumnInfo]) -> Vec<(String, SelectItem)> {
    columns
        .iter()
        .map(|column| {
            (
                column.name.clone(),
                SelectItem::UnnamedExpr(Expr::CompoundIdentifier(vec![
                    base_ident.clone(),
                    Ident::with_quote('"', column.name.clone()),
                ])),
            )
        })
        .collect()
}

fn correlated_flatten_query(
    select: &mut Select,
    order_by: &mut Option<ast::OrderBy>,
    catalog: &TypeCatalog,
    ctes: &BTreeMap<String, Vec<ColumnInfo>>,
) -> Result<()> {
    let join_this = JoinThisRefs::collect(&select.from, catalog, ctes);
    let mut flat_tables = FlattenTables::default();
    {
        let this_refs = ThisRefs {
            projection: &select.projection,
            selection: &select.selection,
            group_by: &select.group_by,
            having: &select.having,
            qualify: &select.qualify,
            order_by,
            joins: &join_this,
        };
        rewrite_from_table_functions(&mut select.from, &mut flat_tables, &this_refs)?;
    }
    if !flat_tables.aliases.is_empty() || flat_tables.unaliased {
        rewrite_flat_variant_casts(&mut select.projection, &flat_tables)?;
        rewrite_flat_variant_casts(&mut select.selection, &flat_tables)?;
        rewrite_flat_variant_casts(&mut select.having, &flat_tables)?;
        rewrite_flat_variant_casts(&mut select.qualify, &flat_tables)?;
        rewrite_flat_variant_casts(&mut select.group_by, &flat_tables)?;
        rewrite_flat_variant_casts(order_by, &flat_tables)?;
    }
    // Identify comma-separated LATERAL FLATTEN factors after the base relation.
    let mut flatten_indices = Vec::new();
    for (i, item) in select.from.iter().enumerate() {
        if let TableFactor::Function {
            lateral: true,
            name,
            ..
        } = &item.relation
            && is_flatten(name)
        {
            flatten_indices.push(i);
        } else if let TableFactor::Function { lateral: true, .. } = &item.relation {
            return Err(EngineError::unsupported(
                "Only FLATTEN is supported as a LATERAL table function",
            ));
        }
    }
    if flatten_indices.is_empty() {
        return Ok(());
    }
    if flatten_indices[0] == 0 {
        return Err(EngineError::unsupported(
            "LATERAL FLATTEN requires a preceding relation",
        ));
    }
    for (i, item) in select.from.iter().enumerate() {
        if i > 0 && !flatten_indices.contains(&i) {
            return Err(EngineError::unsupported(
                "LATERAL FLATTEN must follow the base relation with a comma",
            ));
        }
        if !item.joins.is_empty() || matches!(item.relation, TableFactor::NestedJoin { .. }) {
            return Err(EngineError::unsupported(
                "Joined LATERAL FLATTEN is not supported",
            ));
        }
    }
    let base_alias = table_name_alias(&select.from[0].relation)?;
    let base_ident = base_alias.clone();
    let base_wildcard_names: Vec<String> = table_alias(&select.from[0].relation)
        .map(|a| vec![a.name.value.clone()])
        .unwrap_or_else(|| match &select.from[0].relation {
            TableFactor::Table { name, .. } => object_name_parts(name),
            _ => Vec::new(),
        });
    let base_schema = Analyzer::new(catalog).table_factor_columns(
        &mut select.from[0].relation,
        ctes,
        &ScopeStack::default(),
    )?;
    let base_columns: Vec<ColumnInfo> = base_schema
        .into_iter()
        .flat_map(|relation| relation.columns)
        .collect();
    let matches_base = |parts: &[String]| -> bool {
        let last = parts.last().map(String::as_str).unwrap_or("");
        if parts.len() == 1 && last.eq_ignore_ascii_case(&base_ident.value) {
            return true;
        }
        let wanted = parts;
        base_wildcard_names.len() >= wanted.len()
            && base_wildcard_names[base_wildcard_names.len() - wanted.len()..]
                .iter()
                .zip(wanted)
                .all(|(a, b)| a.eq_ignore_ascii_case(b))
    };
    let mut current = TableWithJoins {
        relation: select.from[0].relation.clone(),
        joins: select.from[0].joins.clone(),
    };
    set_alias(&mut current.relation, base_ident.clone());
    let mut aliases: Vec<(String, String, String)> = Vec::new();
    let flatten_specs: Vec<_> = flatten_indices
        .iter()
        .map(|idx| match &select.from[*idx].relation {
            TableFactor::Function {
                name, args, alias, ..
            } if is_flatten(name) => {
                let (input, outer) = flatten_arg_list(args)?;
                let alias = alias
                    .as_ref()
                    .map(|a| a.name.value.clone())
                    .ok_or_else(|| EngineError::unsupported("LATERAL FLATTEN requires an alias"))?;
                Ok((input, alias, outer))
            }
            _ => Err(EngineError::unsupported(
                "Only FLATTEN is supported as a LATERAL table function",
            )),
        })
        .collect::<Result<Vec<_>>>()?;
    let this_used = {
        let this_refs = ThisRefs {
            projection: &select.projection,
            selection: &select.selection,
            group_by: &select.group_by,
            having: &select.having,
            qualify: &select.qualify,
            order_by,
            joins: &join_this,
        };
        flatten_specs
            .iter()
            .enumerate()
            .map(|(i, (_, alias, _))| {
                this_refs.references_this(alias, false)
                    || flatten_specs.iter().enumerate().any(|(j, (input, _, _))| {
                        j != i && expr_references_this(input, alias, false)
                    })
            })
            .collect::<Vec<_>>()
    };
    for (
        n,
        (
            input,
            alias,
            Options {
                outer,
                recursive,
                prefix,
                mode,
            },
        ),
    ) in flatten_specs.into_iter().enumerate()
    {
        let mut input = input;
        for (prior_alias, prior_hidden, prior_input_hidden) in &aliases {
            rewrite_flat_refs(
                &mut input,
                prior_alias,
                &base_ident,
                prior_hidden,
                prior_input_hidden,
            )?;
        }
        let hidden = format!("__shirokuma_flatten_{n}");
        let hidden_ident = Ident::with_quote('"', hidden.clone());
        let seq_hidden = format!("__shirokuma_seq_{n}");
        let seq_ident = Ident::with_quote('"', seq_hidden.clone());
        let input_hidden = format!("__shirokuma_input_{n}");
        let input_hidden_ident = Ident::with_quote('"', input_hidden.clone());
        let base_wildcard = SelectItem::QualifiedWildcard(
            SelectItemQualifiedWildcardKind::ObjectName(ObjectName(vec![
                ObjectNamePart::Identifier(base_ident.clone()),
            ])),
            WildcardAdditionalOptions::default(),
        );
        let seq_expr = parse_expr_sql("CAST(ROW_NUMBER() OVER () AS BIGINT)")?;
        let mut seq_query = parse_query_sql("SELECT 1")?;
        let SetExpr::Select(seq_select) = seq_query.body.as_mut() else {
            unreachable!()
        };
        seq_select.projection = vec![
            base_wildcard.clone(),
            SelectItem::ExprWithAlias {
                expr: input.clone(),
                alias: input_hidden_ident.clone(),
            },
            SelectItem::ExprWithAlias {
                expr: seq_expr,
                alias: seq_ident.clone(),
            },
        ];
        seq_select.from = vec![current.clone()];
        let seq_alias = TableAlias {
            explicit: false,
            name: base_ident.clone(),
            columns: Vec::new(),
            at: None,
        };
        let seq_source = TableWithJoins {
            relation: TableFactor::Derived {
                lateral: false,
                subquery: Box::new(seq_query),
                alias: Some(seq_alias),
                sample: None,
            },
            joins: Vec::new(),
        };
        let input_ref = Expr::CompoundIdentifier(vec![base_ident.clone(), input_hidden_ident]);
        let seq_ref = Expr::CompoundIdentifier(vec![base_ident.clone(), seq_ident]);
        let use_this = bool_expr(this_used[n])?;
        let rows = make_call(
            rows_function(outer, recursive),
            &[
                input_ref,
                seq_ref,
                use_this,
                parse_expr_sql(&super::sql_string(&prefix))?,
                parse_expr_sql(&super::sql_string(&mode))?,
            ],
        )?;
        let unnested = make_call("UNNEST", &[rows])?;
        let mut inner = parse_query_sql("SELECT 1")?;
        let SetExpr::Select(inner_select) = inner.body.as_mut() else {
            unreachable!()
        };
        inner_select.projection = vec![
            base_wildcard,
            SelectItem::ExprWithAlias {
                expr: unnested,
                alias: hidden_ident.clone(),
            },
        ];
        inner_select.from = vec![seq_source];
        let derived_alias = TableAlias {
            explicit: false,
            name: base_ident.clone(),
            columns: Vec::new(),
            at: None,
        };
        current = TableWithJoins {
            relation: TableFactor::Derived {
                lateral: false,
                subquery: Box::new(inner),
                alias: Some(derived_alias),
                sample: None,
            },
            joins: Vec::new(),
        };
        // Recursive THIS is carried by each encoded row.
        aliases.push((
            alias,
            hidden,
            if recursive {
                String::new()
            } else {
                input_hidden
            },
        ));
    }
    select.from = vec![current];
    // Expand wildcards before replacing alias references: bare `*` is the
    // source columns plus the six FLATTEN columns, never internal helpers.
    let mut projection = Vec::new();
    for item in select.projection.drain(..) {
        match item {
            SelectItem::Wildcard(opts) => {
                if base_columns.is_empty() {
                    return Err(EngineError::unsupported(
                        "Cannot determine the columns of the FLATTEN input relation.",
                    ));
                }
                let mut expanded = base_column_items(&base_ident, &base_columns);
                for (_, hidden, input_hidden) in &aliases {
                    expanded.extend(flat_extract_items(&base_ident, hidden, input_hidden)?);
                }
                projection.extend(apply_wildcard_selection(expanded, &opts)?);
            }
            SelectItem::QualifiedWildcard(
                SelectItemQualifiedWildcardKind::ObjectName(name),
                opts,
            ) => {
                let parts = object_name_parts(&name);
                if let Some((_, hidden, input_hidden)) = aliases.iter().find(|(alias, _, _)| {
                    parts
                        .last()
                        .is_some_and(|part| part.eq_ignore_ascii_case(alias))
                }) {
                    let expanded = flat_extract_items(&base_ident, hidden, input_hidden)?;
                    projection.extend(apply_wildcard_selection(expanded, &opts)?);
                } else if matches_base(&parts) {
                    if base_columns.is_empty() {
                        return Err(EngineError::unsupported(
                            "Cannot determine the columns of the FLATTEN input relation.",
                        ));
                    }
                    let expanded = base_column_items(&base_ident, &base_columns);
                    projection.extend(apply_wildcard_selection(expanded, &opts)?);
                } else {
                    projection.push(SelectItem::QualifiedWildcard(
                        SelectItemQualifiedWildcardKind::ObjectName(name),
                        opts,
                    ));
                }
            }
            other => projection.push(other),
        }
    }
    if projection.is_empty() {
        return Err(EngineError::syntax(
            "SELECT list cannot be empty after FLATTEN wildcard expansion.",
        ));
    }
    select.projection = projection;
    let original: Vec<Option<(String, Ident)>> = select
        .projection
        .iter()
        .map(|item| match item {
            SelectItem::UnnamedExpr(expr) => {
                Some((expr.to_string(), unnamed_projection_alias(expr)))
            }
            _ => None,
        })
        .collect();
    // Rewrite references to each FLATTEN alias in the outer query.
    for (alias, hidden, input_hidden) in &aliases {
        rewrite_flat_refs(
            &mut select.projection,
            alias,
            &base_ident,
            hidden,
            input_hidden,
        )?;
        rewrite_flat_refs(
            &mut select.selection,
            alias,
            &base_ident,
            hidden,
            input_hidden,
        )?;
        rewrite_flat_refs(&mut select.having, alias, &base_ident, hidden, input_hidden)?;
        rewrite_flat_refs(
            &mut select.qualify,
            alias,
            &base_ident,
            hidden,
            input_hidden,
        )?;
        rewrite_flat_refs(
            &mut select.group_by,
            alias,
            &base_ident,
            hidden,
            input_hidden,
        )?;
        rewrite_flat_refs(order_by, alias, &base_ident, hidden, input_hidden)?;
    }
    for (item, original) in select.projection.iter_mut().zip(original) {
        if let Some((before, alias_name)) = original
            && let SelectItem::UnnamedExpr(expr) = item
            && expr.to_string() != before
        {
            *item = SelectItem::ExprWithAlias {
                expr: expr.clone(),
                alias: alias_name,
            };
        }
    }
    Ok(())
}

pub(super) struct FlattenRewriter<'a> {
    pub(super) catalog: &'a TypeCatalog,
}

impl FlattenRewriter<'_> {
    fn cte_columns(&self, query: &Query) -> Result<BTreeMap<String, Vec<ColumnInfo>>> {
        let mut ctes = BTreeMap::new();
        if let Some(with) = &query.with {
            for cte in &with.cte_tables {
                let mut nested = (*cte.query).clone();
                let mut cols = Analyzer::new(self.catalog).rewrite_query(&mut nested, &ctes)?;
                if !cte.alias.columns.is_empty() && cte.alias.columns.len() == cols.len() {
                    for (col, new_name) in cols.iter_mut().zip(&cte.alias.columns) {
                        col.name = new_name.name.value.clone();
                    }
                }
                ctes.insert(cte.alias.name.value.clone(), cols);
            }
        }
        Ok(ctes)
    }
}

impl VisitorMut for FlattenRewriter<'_> {
    type Break = EngineError;

    fn post_visit_query(&mut self, query: &mut Query) -> ControlFlow<EngineError> {
        let ctes = match self.cte_columns(query) {
            Ok(ctes) => ctes,
            Err(e) => return ControlFlow::Break(e),
        };
        let Query { body, order_by, .. } = query;
        if let SetExpr::Select(select) = body.as_mut()
            && let Err(e) = correlated_flatten_query(select, order_by, self.catalog, &ctes)
        {
            return ControlFlow::Break(e);
        }
        ControlFlow::Continue(())
    }
}

#[cfg(test)]
mod option_tests {
    use super::segments;

    #[test]
    fn quoted_and_indexed_paths() {
        assert_eq!(segments(r#""a b"."x""y""#).unwrap(), r#"["a b","x\"y"]"#);
        assert_eq!(
            segments(r#"a[0]."b.c"['d''e']["雪"]"#).unwrap(),
            r#"["a",0,"b.c","d'e","雪"]"#
        );
        for bad in [
            "a.",
            ".a",
            "a..b",
            "a.'b'",
            "'a'",
            "a[]",
            "a[-1]",
            "a[1",
            "[1]k",
            "a['x]",
            "a[18446744073709551616]",
        ] {
            assert!(segments(bad).is_err(), "{bad}");
        }
    }
}
