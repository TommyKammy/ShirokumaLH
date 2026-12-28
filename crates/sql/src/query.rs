//! sqlparser-rs（`SnowflakeDialect`）に任せる文と式（仕様書 §9「sqlparser」）。
//!
//! 版は Cargo.toml で `=0.62.0` に固定する（DataFusion 54.2.0 と同じ版）。

use shirokuma_core::error::{Error, ErrorCode, Result};
use sqlparser::ast::{Expr, FunctionArg, FunctionArguments, Statement};
use sqlparser::dialect::SnowflakeDialect;
use sqlparser::parser::Parser;

/// 固定したsqlparserの版（記録用）。
pub const SQLPARSER_VERSION: &str = "0.62.0";

fn parse_error(e: sqlparser::parser::ParserError) -> Error {
    let message = match e {
        sqlparser::parser::ParserError::ParserError(m)
        | sqlparser::parser::ParserError::TokenizerError(m) => m,
        sqlparser::parser::ParserError::RecursionLimitExceeded => {
            "statement is nested too deeply".into()
        }
    };
    Error::new(
        ErrorCode::SyntaxError,
        format!("SQL compilation error: {message}"),
    )
}

/// 文を1つパースする（複数の文は受け付けない）。
pub fn parse_statement(sql: &str) -> Result<Statement> {
    let mut statements = Parser::parse_sql(&SnowflakeDialect {}, sql).map_err(parse_error)?;
    match statements.len() {
        1 => Ok(statements.remove(0)),
        0 => Err(Error::new(ErrorCode::SyntaxError, "empty statement")),
        _ => Err(Error::new(
            ErrorCode::SyntaxError,
            "Multiple statements are not supported in one request.",
        )),
    }
}

/// 式をパースする（全体が1つの式でなければエラー）。
pub fn parse_expr(text: &str) -> Result<Expr> {
    let dialect = SnowflakeDialect {};
    let mut parser = Parser::new(&dialect)
        .try_with_sql(text)
        .map_err(parse_error)?;
    let expr = parser.parse_expr().map_err(parse_error)?;
    let next = parser.peek_token();
    if next.token != sqlparser::tokenizer::Token::EOF {
        return Err(Error::new(
            ErrorCode::SyntaxError,
            format!(
                "SQL compilation error: unexpected '{}' after the expression",
                next.token
            ),
        ));
    }
    Ok(expr)
}

/// ビューの定義などのSELECTを確かめる。
pub fn check_query(text: &str) -> Result<()> {
    match parse_statement(text)? {
        Statement::Query(_) => Ok(()),
        _ => Err(Error::new(
            ErrorCode::SyntaxError,
            "SQL compilation error: a query (SELECT) is expected",
        )),
    }
}

/// ポリシーの本体や列の既定値の式を確かめる。
pub fn check_expr(text: &str) -> Result<()> {
    parse_expr(text).map(|_| ())
}

/// Ordinary arguments, without DISTINCT, window or aggregate modifiers.
pub(crate) fn arguments(f: &sqlparser::ast::Function) -> Option<&[FunctionArg]> {
    let FunctionArguments::List(list) = &f.args else {
        return None;
    };
    (list.duplicate_treatment.is_none()
        && list.clauses.is_empty()
        && f.filter.is_none()
        && f.over.is_none()
        && f.within_group.is_empty()
        && f.null_treatment.is_none()
        && matches!(f.parameters, FunctionArguments::None))
    .then_some(&list.args)
}

/// Lower a single-source joined change before binding, so MERGE checks both
/// tables' privileges and rejects duplicate matches before writing any file.
pub fn lower_joined_change(stmt: &mut sqlparser::ast::Statement) {
    use sqlparser::ast::*;
    let (target, sources, on, token, action) = match &*stmt {
        Statement::Update(u)
            if u.returning.is_none()
                && u.output.is_none()
                && u.or.is_none()
                && u.limit.is_none()
                && u.order_by.is_empty()
                && u.optimizer_hints.is_empty() =>
        {
            let Some(UpdateTableFromKind::AfterSet(s)) = &u.from else {
                return;
            };
            (
                &u.table,
                s,
                &u.selection,
                &u.update_token,
                MergeAction::Update(MergeUpdateExpr {
                    update_token: u.update_token.clone(),
                    assignments: u.assignments.clone(),
                    update_predicate: None,
                    delete_predicate: None,
                }),
            )
        }
        Statement::Delete(d)
            if d.tables.is_empty()
                && d.returning.is_none()
                && d.output.is_none()
                && d.limit.is_none()
                && d.order_by.is_empty()
                && d.optimizer_hints.is_empty() =>
        {
            let (FromTable::WithFromKeyword(t), Some(s)) = (&d.from, &d.using) else {
                return;
            };
            let [target] = t.as_slice() else { return };
            (
                target,
                s,
                &d.selection,
                &d.delete_token,
                MergeAction::Delete {
                    delete_token: d.delete_token.clone(),
                },
            )
        }
        _ => return,
    };
    let (
        [source],
        Some(
            on @ Expr::BinaryOp {
                op: BinaryOperator::Eq,
                left,
                right,
            },
        ),
    ) = (sources.as_slice(), on)
    else {
        return;
    };
    fn qualifier(table: &TableWithJoins) -> Option<&Ident> {
        let TableFactor::Table {
            name,
            alias,
            args: None,
            ..
        } = &table.relation
        else {
            return None;
        };
        if !table.joins.is_empty() {
            return None;
        }
        match alias {
            Some(a) => Some(&a.name),
            None => name.0.last()?.as_ident(),
        }
    }
    let (Some(t), Some(s), Expr::CompoundIdentifier(l), Expr::CompoundIdentifier(r)) = (
        qualifier(target),
        qualifier(source),
        left.as_ref(),
        right.as_ref(),
    ) else {
        return;
    };
    let same = |a: &Ident, b: &Ident| {
        if a.quote_style.is_none() && b.quote_style.is_none() {
            a.value.eq_ignore_ascii_case(&b.value)
        } else {
            a.value == b.value && a.quote_style == b.quote_style
        }
    };
    if l.len() < 2 || r.len() < 2 || same(t, s) {
        return;
    }
    let (a, b) = (&l[l.len() - 2], &r[r.len() - 2]);
    if !(same(a, t) && same(b, s) || same(a, s) && same(b, t)) {
        return;
    }
    *stmt = Statement::Merge(Merge {
        merge_token: token.clone(),
        optimizer_hints: vec![],
        into: true,
        table: target.relation.clone(),
        source: source.relation.clone(),
        on: Box::new(on.clone()),
        clauses: vec![MergeClause {
            when_token: token.clone(),
            clause_kind: MergeClauseKind::Matched,
            predicate: None,
            action,
        }],
        output: None,
    });
}
