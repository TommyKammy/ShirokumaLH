//! SQL expression, JSON path, and CAST rewriting.

use std::collections::BTreeSet;
use std::ops::ControlFlow;

use datafusion::sql::sqlparser::ast::{
    self, Expr, FunctionArg, FunctionArgExpr, FunctionArguments, Ident, JsonPathElem, ObjectName,
    ObjectNamePart, Query, Select, SelectItem, VisitorMut,
};
use datafusion::sql::sqlparser::dialect::SnowflakeDialect;
use datafusion::sql::sqlparser::parser::Parser;

use crate::error::{EngineError, Result};

use super::sql_string;

// ---- SQL rewrite ----

pub(super) fn function_parts(name: &ObjectName) -> Option<Vec<String>> {
    name.0
        .iter()
        .map(|p| match p {
            ObjectNamePart::Identifier(i) => Some(i.value.to_ascii_uppercase()),
            ObjectNamePart::Function(_) => None,
        })
        .collect()
}

pub(super) fn is_flatten(name: &ObjectName) -> bool {
    function_parts(name).is_some_and(|p| p == ["FLATTEN"])
}

pub(super) fn single_function_arg(f: &ast::Function) -> Option<&Expr> {
    let FunctionArguments::List(list) = &f.args else {
        return None;
    };
    if list.duplicate_treatment.is_some() || !list.clauses.is_empty() {
        return None;
    }
    match list.args.as_slice() {
        [FunctionArg::Unnamed(FunctionArgExpr::Expr(expr))] => Some(expr),
        _ => None,
    }
}

pub(super) fn unnamed_function_arg(arg: &FunctionArg) -> Option<&Expr> {
    match arg {
        FunctionArg::Unnamed(FunctionArgExpr::Expr(expr)) => Some(expr),
        _ => None,
    }
}

/// Returns the value argument of a supported type-preserving aggregate/window
/// function. Modifiers such as DISTINCT, FILTER, NULLS handling and OVER do not
/// change the result's logical type.
pub(super) fn type_preserving_function_arg<'a>(
    f: &'a ast::Function,
    name: &str,
) -> Option<&'a Expr> {
    if !matches!(f.parameters, FunctionArguments::None) {
        return None;
    }
    let FunctionArguments::List(list) = &f.args else {
        return None;
    };
    let max_args = match name {
        "MIN" | "MAX" | "FIRST_VALUE" | "LAST_VALUE" => 1,
        "NTH_VALUE" => 2,
        "LAG" | "LEAD" => 3,
        _ => return None,
    };
    if list.args.is_empty() || list.args.len() > max_args {
        return None;
    }
    if list
        .args
        .iter()
        .any(|arg| unnamed_function_arg(arg).is_none())
    {
        return None;
    }
    unnamed_function_arg(&list.args[0])
}

fn is_variant_function(name: &ObjectName) -> bool {
    function_parts(name).is_some_and(|parts| {
        let [name] = parts.as_slice() else {
            return false;
        };
        matches!(
            name.as_str(),
            "OBJECT_CONSTRUCT"
                | "__LH_OBJECT_CONSTRUCT"
                | "OBJECT_CONSTRUCT_KEEP_NULL"
                | "__LH_OBJECT_CONSTRUCT_KEEP_NULL"
                | "STRIP_NULL_VALUE"
                | "__LH_STRIP_NULL_VALUE"
                | "OBJECT_DELETE"
                | "__LH_OBJECT_DELETE"
                | "ARRAY_CONSTRUCT_COMPACT"
                | "__LH_ARRAY_CONSTRUCT_COMPACT"
                | "ARRAY_CAT"
                | "__LH_ARRAY_CAT"
                | "PARSE_JSON"
                | "TRY_PARSE_JSON"
                | "SPLIT"
                | "__LH_SPLIT"
                | "OBJECT_KEYS"
                | "ARRAY_COMPACT"
                | "__LH_ARRAY_COMPACT"
                | "ARRAY_REVERSE"
                | "__LH_OBJECT_KEYS"
                | "__LH_ARRAY_REVERSE"
                | "__LH_VARIANT_GET"
                | "__LH_VARIANT_CAST_VARIANT"
                | "__LH_VARIANT_TRY_CAST_VARIANT"
                | "__LH_VARIANT_CAST_OBJECT"
                | "__LH_VARIANT_TRY_CAST_OBJECT"
                | "__LH_VARIANT_CAST_ARRAY"
                | "__LH_VARIANT_TRY_CAST_ARRAY"
                | "__LH_FLAT_VALUE"
                | "__LH_FLAT_THIS"
                | "__LH_FLAT_PARENT"
        )
    })
}

fn is_variant_expr(expr: &Expr, columns: &BTreeSet<String>) -> bool {
    match expr {
        Expr::JsonAccess { .. } => true,
        Expr::Function(f) => is_variant_function(&f.name),
        Expr::Identifier(i) => columns.contains(&i.value),
        Expr::CompoundIdentifier(parts) => parts.last().is_some_and(|i| columns.contains(&i.value)),
        _ => false,
    }
}

pub(super) fn parse_expr_sql(sql: &str) -> Result<Expr> {
    let mut parser = Parser::new(&SnowflakeDialect {})
        .try_with_sql(sql)
        .map_err(|_| EngineError::syntax("Invalid variant expression"))?;
    let expr = parser
        .parse_expr()
        .map_err(|_| EngineError::syntax("Invalid variant expression"))?;
    Ok(expr)
}

pub(super) fn make_call(name: &str, args: &[Expr]) -> Result<Expr> {
    let args: Vec<String> = args.iter().map(ToString::to_string).collect();
    parse_expr_sql(&format!("{name}({})", args.join(", ")))
}

pub(super) fn parse_query_sql(sql: &str) -> Result<Query> {
    let mut stmts = Parser::parse_sql(&SnowflakeDialect {}, sql)
        .map_err(|_| EngineError::syntax("Invalid variant query"))?;
    if stmts.len() != 1 {
        return Err(EngineError::syntax("Invalid variant query"));
    }
    match stmts.remove(0) {
        ast::Statement::Query(q) => Ok(*q),
        _ => Err(EngineError::syntax("Invalid variant query")),
    }
}

fn path_literal(path: &[JsonPathElem]) -> Result<Expr> {
    let mut segments = Vec::with_capacity(path.len());
    for elem in path {
        match elem {
            JsonPathElem::Dot { key, .. } => segments.push(serde_json::Value::String(key.clone())),
            JsonPathElem::Bracket { key } => match key {
                Expr::Value(v) => match &v.value {
                    ast::Value::Number(n, _) => {
                        let index: u64 = n
                            .parse()
                            .map_err(|_| EngineError::syntax("Invalid JSON path index"))?;
                        segments.push(serde_json::Value::Number(index.into()));
                    }
                    ast::Value::SingleQuotedString(s) => {
                        segments.push(serde_json::Value::String(s.clone()))
                    }
                    _ => return Err(EngineError::syntax("Invalid JSON path")),
                },
                _ => return Err(EngineError::syntax("Invalid JSON path")),
            },
            _ => return Err(EngineError::unsupported("Unsupported JSON path")),
        }
    }
    let text =
        serde_json::to_string(&segments).map_err(|_| EngineError::syntax("Invalid JSON path"))?;
    parse_expr_sql(&sql_string(&text))
}

pub(super) enum CastTarget {
    Variant(&'static str),
    Varchar,
    Bigint,
    Other,
}

pub(super) fn parse_cast_target(data_type: &ast::DataType) -> Result<CastTarget> {
    let text = data_type.to_string().trim().to_ascii_uppercase();
    let (base, args) = match text.find('(') {
        Some(i) => (text[..i].trim(), Some(text[i + 1..].trim_end_matches(')'))),
        None => (text.as_str(), None),
    };
    if matches!(base, "VARIANT" | "OBJECT" | "ARRAY") {
        if args.is_some() {
            return Err(EngineError::syntax(format!("invalid type: {text}")));
        }
        return Ok(CastTarget::Variant(match base {
            "VARIANT" => "VARIANT",
            "OBJECT" => "OBJECT",
            _ => "ARRAY",
        }));
    }
    Ok(match base {
        "VARCHAR" | "STRING" | "TEXT" | "CHAR" | "CHARACTER" | "CHAR VARYING"
        | "CHARACTER VARYING" => CastTarget::Varchar,
        "BIGINT" | "INT" | "INTEGER" | "SMALLINT" | "TINYINT" | "BYTEINT" => CastTarget::Bigint,
        _ => CastTarget::Other,
    })
}

pub(super) fn cast_is_try(kind: &ast::CastKind) -> bool {
    matches!(kind, ast::CastKind::TryCast | ast::CastKind::SafeCast)
}

pub(super) fn cast_function_name(target: &CastTarget, try_cast: bool) -> Option<String> {
    let prefix = if try_cast {
        "__lh_variant_try_cast_"
    } else {
        "__lh_variant_cast_"
    };
    match target {
        CastTarget::Variant(kind) => Some(format!("{prefix}{}", kind.to_ascii_lowercase())),
        CastTarget::Varchar => Some(format!("{prefix}varchar")),
        CastTarget::Bigint => Some(format!("{prefix}bigint")),
        CastTarget::Other => None,
    }
}

pub(super) fn rewrite_cast_with(expr: &mut Expr, variant: &dyn Fn(&Expr) -> bool) -> Result<()> {
    let Expr::Cast {
        kind,
        expr: inner,
        data_type,
        ..
    } = expr
    else {
        return Ok(());
    };
    let target = parse_cast_target(data_type)?;
    let try_cast = cast_is_try(kind);
    let replacement = match &target {
        CastTarget::Variant(_) => cast_function_name(&target, try_cast),
        CastTarget::Varchar | CastTarget::Bigint => variant(inner)
            .then(|| cast_function_name(&target, try_cast))
            .flatten(),
        CastTarget::Other => None,
    };
    if let Some(name) = replacement {
        let call = make_call(&name, std::slice::from_ref(inner))?;
        *expr = call;
    }
    Ok(())
}

pub(super) fn rewrite_cast(expr: &mut Expr, columns: &BTreeSet<String>) -> Result<()> {
    rewrite_cast_with(expr, &|inner| is_variant_expr(inner, columns))
}

pub(super) fn unnamed_projection_alias(expr: &Expr) -> Ident {
    match expr {
        Expr::Identifier(i) => i.clone(),
        Expr::CompoundIdentifier(parts) => parts
            .last()
            .cloned()
            .unwrap_or_else(|| Ident::with_quote('"', expr.to_string())),
        _ => Ident::with_quote('"', expr.to_string()),
    }
}

pub(super) struct ExprRewriter<'a> {
    pub(super) columns: &'a BTreeSet<String>,
    pub(super) projections: Vec<Vec<(String, Ident)>>,
}

impl VisitorMut for ExprRewriter<'_> {
    type Break = EngineError;

    fn pre_visit_select(&mut self, select: &mut Select) -> ControlFlow<EngineError> {
        let names = select
            .projection
            .iter()
            .map(|item| match item {
                SelectItem::UnnamedExpr(expr) => (expr.to_string(), unnamed_projection_alias(expr)),
                _ => (String::new(), Ident::with_quote('"', "")),
            })
            .collect();
        self.projections.push(names);
        ControlFlow::Continue(())
    }

    fn post_visit_select(&mut self, select: &mut Select) -> ControlFlow<EngineError> {
        let Some(names) = self.projections.pop() else {
            return ControlFlow::Continue(());
        };
        for (item, (original, alias)) in select.projection.iter_mut().zip(names) {
            if original.is_empty() {
                continue;
            }
            if let SelectItem::UnnamedExpr(expr) = item
                && expr.to_string() != original
            {
                *item = SelectItem::ExprWithAlias {
                    expr: expr.clone(),
                    alias,
                };
            }
        }
        ControlFlow::Continue(())
    }

    fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<EngineError> {
        if let Expr::JsonAccess { value, path } = expr {
            let path = match path_literal(&path.path) {
                Ok(p) => p,
                Err(e) => return ControlFlow::Break(e),
            };
            let value = (**value).clone();
            match make_call("__lh_variant_get", &[value, path]) {
                Ok(call) => {
                    *expr = call;
                    return ControlFlow::Continue(());
                }
                Err(e) => return ControlFlow::Break(e),
            }
        }
        if let Err(e) = rewrite_cast(expr, self.columns) {
            return ControlFlow::Break(e);
        }
        ControlFlow::Continue(())
    }
}
