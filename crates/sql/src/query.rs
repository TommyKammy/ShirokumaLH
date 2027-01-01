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

/// Opt-in Native cast profile. Use the existing exact decimal storage and arithmetic paths.
pub fn wide_integer_casts(sql: &str) -> Result<String> {
    use sqlparser::ast::{DataType, ObjectNamePart, visit_expressions_mut};
    use std::ops::ControlFlow;
    // Native commands outside this dialect are validated by the normal dispatcher.
    let Ok(mut statement) = parse_statement(sql) else {
        return Ok(sql.to_owned());
    };
    fn widen(data_type: &mut DataType) -> bool {
        let integer = match data_type {
            DataType::TinyInt(None)
            | DataType::SmallInt(None)
            | DataType::Int(None)
            | DataType::Integer(None)
            | DataType::BigInt(None) => true,
            DataType::Custom(name, args) if args.is_empty() => {
                matches!(name.0.as_slice(), [ObjectNamePart::Identifier(i)] if i.quote_style.is_none() && i.value.eq_ignore_ascii_case("BYTEINT"))
            }
            _ => false,
        };
        if integer {
            *data_type = DataType::Custom(
                sqlparser::ast::ObjectName::from(sqlparser::ast::Ident::new("NUMBER")),
                vec!["38".into(), "0".into()],
            );
        }
        integer
    }
    let mut changed = false;
    let query = match &mut statement {
        Statement::CreateTable(t) => {
            for col in &mut t.columns {
                changed |= widen(&mut col.data_type);
            }
            t.query.as_deref_mut()
        }
        Statement::CreateView(v) => Some(v.query.as_mut()),
        Statement::Query(q) => Some(q.as_mut()),
        _ => None,
    };
    fn operand(mut expr: &mut Expr) -> &mut Expr {
        use sqlparser::ast::UnaryOperator;
        loop {
            match expr {
                Expr::Nested(inner)
                | Expr::UnaryOp {
                    op: UnaryOperator::Plus | UnaryOperator::Minus,
                    expr: inner,
                } => expr = inner,
                _ => return expr,
            }
        }
    }
    fn exact_operand(expr: &mut Expr, literal_pair: bool) -> bool {
        use sqlparser::ast::{CastKind, Value};
        let Expr::Value(v) = expr else { return false };
        let text = match &v.value {
            Value::SingleQuotedString(text) => text,
            Value::Number(text, _) if literal_pair => text,
            _ => return false,
        };
        let digits = text.trim().strip_prefix(['+', '-']).unwrap_or(text.trim());
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        let mut data_type = DataType::Int(None);
        widen(&mut data_type);
        *expr = Expr::Cast {
            kind: CastKind::Cast,
            expr: Box::new(expr.clone()),
            data_type,
            format: None,
            array: false,
        };
        true
    }
    let mut visit = |e: &mut Expr| {
        use sqlparser::ast::BinaryOperator::{Divide, Minus, Modulo, Multiply, Plus};
        if let Expr::BinaryOp {
            left,
            op: Plus | Minus | Multiply | Divide | Modulo,
            right,
        } = e
        {
            let left = operand(left);
            let right = operand(right);
            let literal_pair = matches!(left, Expr::Value(_)) && matches!(right, Expr::Value(_));
            changed |= exact_operand(left, literal_pair);
            changed |= exact_operand(right, literal_pair);
        }
        if let Expr::Cast { data_type, .. } = e {
            changed |= widen(data_type);
        }
        ControlFlow::<()>::Continue(())
    };
    if let Some(q) = query {
        let _ = visit_expressions_mut(q, &mut visit);
    } else if matches!(
        statement,
        Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_) | Statement::Merge(_)
    ) {
        let _ = visit_expressions_mut(&mut statement, &mut visit);
    }
    Ok(if changed {
        statement.to_string()
    } else {
        sql.to_owned()
    })
}

#[test]
fn wide_integer_cast_scope() {
    for sql in [
        "/* tag */ SELECT 1::INT",
        "(SELECT 1::INT)",
        "CREATE TEMPORARY TABLE t AS SELECT 1::INT AS a",
    ] {
        assert!(wide_integer_casts(sql).unwrap().contains("NUMBER("));
    }
    for sql in [
        "CREATE TABLE t (a INT NOT NULL, b BYTEINT)",
        "INSERT INTO t SELECT 1::INT",
        "MERGE INTO t USING s ON t.id=s.id WHEN MATCHED THEN UPDATE SET a=CAST(s.x AS INT)",
        "SELECT a % (-'2') FROM t",
        "SELECT x + (('2')) FROM t",
        "WITH t AS (SELECT 1::INT) INSERT INTO x SELECT * FROM t",
    ] {
        assert!(wide_integer_casts(sql).unwrap().contains("NUMBER("));
    }
    for sql in [
        "CREATE WAREHOUSE FORECAST",
        "CREATE TABLE t (a VARCHAR, b NUMBER(9,2))",
    ] {
        assert_eq!(wide_integer_casts(sql).unwrap(), sql);
    }
    let sql = "SELECT 'AS INT', CAST(a AS VARCHAR) AS bigint_col";
    assert_eq!(wide_integer_casts(sql).unwrap(), sql);
    let out =
        wide_integer_casts("SELECT CAST(a AS INT), TRY_CAST(b AS BYTEINT), c::BIGINT, 'AS INT'")
            .unwrap();
    assert_eq!(out.replace(' ', "").matches("NUMBER(38,0)").count(), 3);
    assert!(out.contains("'AS INT'"));
    parse_statement(&out).unwrap();
}

/// Collect unqualified relation references for Native publication CTEs.
pub fn publication_relations(sql: &str) -> Result<Vec<String>> {
    let mut names = Vec::new();
    let _: std::ops::ControlFlow<()> =
        sqlparser::ast::visit_relations(&parse_statement(sql)?, |name| {
            if let Some(parts) = crate::classify::normalize_name(name)
                && parts.len() == 1
            {
                names.extend(parts);
            }
            std::ops::ControlFlow::Continue(())
        });
    Ok(names)
}

#[test]
fn publication_relation_scope() {
    assert_eq!(publication_relations("SELECT 'FACT', x.summary FROM (SELECT * FROM orders) x JOIN GD.S.STOCK ON TRUE /* summary */").unwrap(), ["ORDERS"]);
}
