//! Inline only the call sites the control plane authorized. Arguments remain AST
//! nodes, never SQL text interpolated into a definition.
use crate::{
    SecurityContext,
    error::{EngineError, Result},
};
use datafusion::sql::sqlparser::{
    ast::{Expr, FunctionArg, FunctionArgExpr, FunctionArguments, VisitMut, VisitorMut},
    dialect::SnowflakeDialect,
    parser::Parser,
    tokenizer::Token,
};
use std::collections::BTreeMap;
use std::ops::ControlFlow;

pub(crate) fn expand(node: &mut impl VisitMut, security: &SecurityContext) -> Result<()> {
    if security.functions.is_empty() {
        return Ok(());
    }
    let mut visitor = Inline {
        security,
        remaining: 256 * 1024,
        depth: 0,
    };
    match node.visit(&mut visitor) {
        ControlFlow::Break(err) => Err(err),
        ControlFlow::Continue(()) => Ok(()),
    }
}

struct Inline<'a> {
    security: &'a SecurityContext,
    remaining: usize,
    depth: usize,
}

fn invalid() -> EngineError {
    EngineError::syntax("Invalid SQL function binding.")
}
fn limit() -> EngineError {
    EngineError::unsupported("SQL function expansion limit exceeded.")
}

impl VisitorMut for Inline<'_> {
    type Break = EngineError;
    fn post_visit_expr(&mut self, e: &mut Expr) -> ControlFlow<EngineError> {
        match self.inline(e) {
            Ok(()) => ControlFlow::Continue(()),
            Err(err) => ControlFlow::Break(err),
        }
    }
}

impl Inline<'_> {
    fn inline(&mut self, e: &mut Expr) -> Result<()> {
        let Expr::Function(f) = e else { return Ok(()) };
        let Some(def) = self.security.functions.get(&f.name.to_string()) else {
            return Ok(());
        };
        if self.depth >= 16 {
            return Err(limit());
        }
        self.remaining = self
            .remaining
            .checked_sub(def.expression.len())
            .ok_or_else(limit)?;
        let FunctionArguments::List(list) = &f.args else {
            return Err(invalid());
        };
        if def.parameters.len() != list.args.len() {
            return Err(invalid());
        }
        let mut args = BTreeMap::new();
        for (key, a) in def.parameters.iter().zip(&list.args) {
            let FunctionArg::Unnamed(FunctionArgExpr::Expr(arg)) = a else {
                return Err(invalid());
            };
            args.insert(key.as_str(), (arg, arg.to_string().len()));
        }
        let mut parser = Parser::new(&SnowflakeDialect {})
            .try_with_sql(&def.expression)
            .map_err(|_| invalid())?;
        let mut body = parser.parse_expr().map_err(|_| invalid())?;
        if parser.peek_token().token != Token::EOF {
            return Err(invalid());
        }
        // Do not visit replacements as formal parameters of this function.
        if let ControlFlow::Break(err) = body.visit(&mut Substitute {
            args,
            remaining: &mut self.remaining,
        }) {
            return Err(err);
        }
        self.depth += 1;
        if let ControlFlow::Break(err) = body.visit(self) {
            return Err(err);
        }
        self.depth -= 1;
        *e = body;
        Ok(())
    }
}

struct Substitute<'a> {
    args: BTreeMap<&'a str, (&'a Expr, usize)>,
    remaining: &'a mut usize,
}
impl VisitorMut for Substitute<'_> {
    type Break = EngineError;
    fn post_visit_expr(&mut self, e: &mut Expr) -> ControlFlow<EngineError> {
        if let Expr::Identifier(i) = e
            && let Some(&(arg, len)) = self.args.get(i.value.as_str())
        {
            let Some(rest) = self.remaining.checked_sub(len) else {
                return ControlFlow::Break(limit());
            };
            *self.remaining = rest;
            *e = arg.clone();
        }
        ControlFlow::Continue(())
    }
}
