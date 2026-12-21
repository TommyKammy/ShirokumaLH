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
