//! 文のパースと振り分け（仕様書 §9「振り分け」「パーサ」）。
//!
//! 管理系の文は手書きパーサで `contracts` のコマンド型に、クエリ・DMLはsqlparserの文にする。
//! どちらでもない文と、分類のない文は拒否する。

use shirokuma_contracts::capability::{Capabilities, Route};
use shirokuma_contracts::command::Command;
use shirokuma_core::error::{Error, ErrorCode, Result};

use crate::classify::{self, Definitions, NameScope};
use crate::lexer::{Kind, tokenize};
use crate::parser::{ADMIN_KEYWORDS, parse_command_version};
use crate::query;

/// パースした文。
#[derive(Clone, Debug)]
pub enum Statement {
    /// 手書きパーサの文。
    Command(Command),
    /// sqlparserの文（クエリ・DML）。
    Query(Box<sqlparser::ast::Statement>),
}

/// パースと振り分けの結果。
#[derive(Clone, Debug)]
pub struct Analysis {
    pub statement: Statement,
    pub route: Route,
}

impl Analysis {
    pub fn is_empty_create(&self) -> bool {
        matches!(
            &self.statement,
            Statement::Command(Command::CreateTable { .. } | Command::CreateTableLike { .. })
        )
    }

    /// Task admission and execution must agree. Joined UPDATE/DELETE
    /// also lower to MERGE, so require the original command here.
    pub fn task_write(&self, body: &str) -> Result<bool> {
        Ok(self.is_insert_select()
            || self.is_insert_values()
            || (self.is_merge()
                && crate::lexer::tokenize(body)?
                    .first()
                    .is_some_and(|t| t.is_word("MERGE"))))
    }

    pub fn is_merge(&self) -> bool {
        matches!(&self.statement, Statement::Query(s) if matches!(s.as_ref(),sqlparser::ast::Statement::Merge(_)))
    }

    pub fn is_overwrite(&self) -> bool {
        matches!(&self.statement, Statement::Query(s) if matches!(s.as_ref(),sqlparser::ast::Statement::Insert(i) if i.overwrite))
    }

    pub fn is_copy(&self) -> bool {
        matches!(self.statement, Statement::Command(Command::CopyInto { .. }))
    }

    pub fn is_copy_export(&self) -> bool {
        matches!(
            self.statement,
            Statement::Command(Command::CopyExport { .. })
        )
    }

    pub fn is_truncate(&self) -> bool {
        matches!(
            &self.statement,
            Statement::Command(Command::Truncate { .. })
        )
    }

    pub fn is_maintenance(&self) -> bool {
        self.maintenance_statement().is_some()
    }

    /// The internal action name and snapshot summary marker for manual table maintenance.
    pub fn maintenance_action(&self) -> Option<&'static str> {
        match &self.statement {
            Statement::Command(Command::ClusterBy { .. }) => Some("cluster"),
            Statement::Command(Command::DropClusteringKey { .. }) => Some("uncluster"),
            Statement::Command(Command::Compact { .. }) => Some("compact"),
            _ => None,
        }
    }

    /// The operation ledger statement label for manual table maintenance.
    pub fn maintenance_statement(&self) -> Option<&'static str> {
        match &self.statement {
            Statement::Command(Command::ClusterBy { .. }) => Some("CLUSTER BY"),
            Statement::Command(Command::DropClusteringKey { .. }) => Some("DROP CLUSTERING KEY"),
            Statement::Command(Command::Compact { .. }) => Some("COMPACT"),
            _ => None,
        }
    }

    /// Single-target UPDATE eligible for the operation-ID route.
    pub fn is_simple_update(&self) -> bool {
        use sqlparser::ast::{AssignmentTarget, Statement as Ast, TableFactor};
        matches!(&self.statement, Statement::Query(stmt)
            if matches!(stmt.as_ref(), Ast::Update(u)
                if u.table.joins.is_empty() && matches!(&u.table.relation, TableFactor::Table { args: None, .. })
                    && !u.assignments.is_empty()
                    && u.assignments.iter().all(|a| matches!(a.target, AssignmentTarget::ColumnName(_)))
                    && u.from.is_none() && u.returning.is_none() && u.output.is_none()
                    && u.or.is_none() && u.order_by.is_empty() && u.limit.is_none()))
    }

    /// Single-target DELETE eligible for the operation-ID route.
    pub fn is_simple_delete(&self) -> bool {
        use sqlparser::ast::{FromTable, Statement as Ast, TableFactor};
        let Statement::Query(stmt) = &self.statement else {
            return false;
        };
        let Ast::Delete(d) = stmt.as_ref() else {
            return false;
        };
        let FromTable::WithFromKeyword(tables) = &d.from else {
            return false;
        };
        matches!(tables.as_slice(), [t] if t.joins.is_empty() && matches!(&t.relation, TableFactor::Table { args: None, .. }))
            && d.tables.is_empty()
            && d.using.is_none()
            && d.returning.is_none()
            && d.output.is_none()
            && d.order_by.is_empty()
            && d.limit.is_none()
    }

    /// The first durable data writer accepts a single VALUES source.
    pub fn is_insert_values(&self) -> bool {
        use sqlparser::ast::{SetExpr, Statement as Ast};
        matches!(&self.statement, Statement::Query(stmt)
            if matches!(stmt.as_ref(), Ast::Insert(insert)
                if insert.into && !insert.overwrite && !insert.replace_into && insert.on.is_none()
                    && insert.multi_table_insert_type.is_none() && insert.source.as_ref().is_some_and(|q| matches!(q.body.as_ref(), SetExpr::Values(_)))))
    }

    /// Classify SELECT appends separately so admission can freeze the source bindings.
    pub fn is_insert_select(&self) -> bool {
        use sqlparser::ast::{SetExpr, Statement as Ast};
        fn select(expr: &SetExpr) -> bool {
            match expr {
                SetExpr::Select(s) => s.into.is_none(),
                SetExpr::Query(q) => select(&q.body),
                SetExpr::SetOperation { left, right, .. } => select(left) && select(right),
                _ => false,
            }
        }
        matches!(&self.statement, Statement::Query(stmt)
            if matches!(stmt.as_ref(), Ast::Insert(i)
                if i.into && !i.overwrite && !i.replace_into && i.on.is_none()
                    && i.returning.is_none() && i.multi_table_insert_type.is_none()
                    && i.source.as_ref().is_some_and(|q| select(&q.body))))
    }

    /// 必要な能力。ビュー・UDF・ポリシーの本体を `defs` で展開して合成する。
    pub fn capabilities(&self, defs: &dyn Definitions, scope: &NameScope) -> Result<Capabilities> {
        match &self.statement {
            Statement::Command(c) => Ok(c.capabilities()),
            Statement::Query(s) => classify::statement_capabilities(s, defs, scope),
        }
    }
}

/// 文を1つパースし、振り分け先を決める。
pub fn parse(sql: &str) -> Result<Analysis> {
    parse_ddl_version(sql, true)
}

/// アカウント記録を当時のDDL文法で再生する。新規のSQLには `parse` を使う。
pub fn parse_ddl_version(sql: &str, ddl_v2: bool) -> Result<Analysis> {
    let tokens = tokenize(sql)?;
    let first = tokens
        .first()
        .ok_or_else(|| Error::new(ErrorCode::SyntaxError, "empty statement"))?;
    if first.is_word("BEGIN") && tokens.iter().filter(|t| t.is_symbol(";")).count() >= 2 {
        return insert_transaction(sql, &tokens);
    }
    if first.is_word("SHIROKUMA_MAINTAIN") {
        return Err(Error::new(
            ErrorCode::SyntaxError,
            "syntax error at position 1: expected statement",
        ));
    }
    if let Kind::Word(w) = &first.kind
        && ADMIN_KEYWORDS.iter().any(|k| w.eq_ignore_ascii_case(k))
    {
        let command = parse_command_version(sql, ddl_v2)?;
        let route = command.route();
        return Ok(Analysis {
            statement: Statement::Command(command),
            route,
        });
    }
    // sqlparser and DataFusion spell the format clause FORMAT; preserve the query for binding.
    let normalized;
    let sql = if first.is_word("EXPLAIN") && tokens.get(1).is_some_and(|t| t.is_word("USING")) {
        if !tokens
            .get(2)
            .is_some_and(|t| t.is_word("TEXT") || t.is_word("JSON"))
        {
            return Err(Error::new(
                ErrorCode::SyntaxError,
                "EXPLAIN USING expects TEXT or JSON",
            ));
        }
        normalized = format!("EXPLAIN FORMAT {}", &sql[tokens[2].start..]);
        &normalized
    } else {
        sql
    };
    let mut stmt = query::parse_statement(sql)?;
    query::lower_joined_change(&mut stmt);
    check_supported(&stmt)?;
    let route = if classify::is_ai_usage_history(sql) {
        Route::Control
    } else {
        Route::Warehouse
    };
    Ok(Analysis {
        statement: Statement::Query(Box::new(stmt)),
        route,
    })
}

/// sqlparserに任せる文のうち、受け付ける種類か。
fn check_supported(stmt: &sqlparser::ast::Statement) -> Result<()> {
    use sqlparser::ast::Statement as S;
    match stmt {
        S::Query(_) | S::Update(_) | S::Delete(_) => Ok(()),
        S::Insert(i)
            if i.overwrite
                && (!i.into
                    || i.replace_into
                    || i.partitioned.is_some()
                    || !i.after_columns.is_empty()
                    || i.output.is_some()
                    || i.table_alias.is_some()
                    || i.insert_alias.is_some()
                    || i.settings.is_some()
                    || !i.assignments.is_empty()
                    || i.on.is_some()
                    || i.returning.is_some()
                    || i.multi_table_insert_type.is_some()
                    || i.source.is_none()) =>
        {
            Err(Error::new(
                ErrorCode::FeatureNotSupported,
                "Expected INSERT OVERWRITE INTO table VALUES or SELECT.",
            ))
        }
        S::Insert(_) | S::Merge(_) => Ok(()),
        S::Explain { statement, .. } => check_supported(statement),
        other => Err(classify::unclassified(other)),
    }
}

// A closed transaction is planned as one warehouse write. Never accept a prefix
// of a batch or leave transaction state on a pooled session.
fn insert_transaction(sql: &str, tokens: &[crate::lexer::Token]) -> Result<Analysis> {
    use sqlparser::ast::{Expr, SetExpr, Statement as Ast};
    let invalid = || {
        Error::new(
            ErrorCode::FeatureNotSupported,
            "Expected BEGIN TRANSACTION; INSERT INTO one_table VALUES (literals); ... COMMIT or ROLLBACK.",
        )
    };
    let mut parts: Vec<_> = tokens.split(|t| t.is_symbol(";")).collect();
    if parts.last().is_some_and(|p| p.is_empty()) {
        parts.pop();
    }
    let [begin, body @ .., [finish]] = parts.as_slice() else {
        return Err(invalid());
    };
    if !(begin.len() == 1 || (begin.len() == 2 && begin[1].is_word("TRANSACTION")))
        || !(finish.is_word("COMMIT") || finish.is_word("ROLLBACK"))
        || body.is_empty()
    {
        return Err(invalid());
    }
    let mut template = None;
    let mut rows = Vec::new();
    for part in body {
        let mut stmt = query::parse_statement(
            &sql[part.first().ok_or_else(invalid)?.start..part.last().ok_or_else(invalid)?.end],
        )?;
        if !crate::wap::is_insert_values(&stmt) {
            return Err(invalid());
        }
        let Ast::Insert(i) = &mut stmt else {
            return Err(invalid());
        };
        let q = i.source.as_mut().ok_or_else(invalid)?;
        if !matches!(i.table, sqlparser::ast::TableObject::TableName(_))
            || i.ignore
            || i.or.is_some()
            || i.priority.is_some()
            || i.table_alias.is_some()
            || i.insert_alias.is_some()
            || !i.assignments.is_empty()
            || !i.after_columns.is_empty()
            || i.settings.is_some()
            || i.format_clause.is_some()
            || !q.locks.is_empty()
            || !q.pipe_operators.is_empty()
            || q.settings.is_some()
            || q.for_clause.is_some()
            || q.format_clause.is_some()
            || q.with.is_some()
            || q.limit_clause.is_some()
            || q.order_by.is_some()
            || q.fetch.is_some()
            || i.returning.is_some()
            || i.output.is_some()
            || i.partitioned.is_some()
        {
            return Err(invalid());
        }
        let SetExpr::Values(v) = q.body.as_mut() else {
            return Err(invalid());
        };
        if v.rows
            .iter()
            .any(|r| r.iter().any(|e| !matches!(e, Expr::Value(_))))
        {
            return Err(invalid());
        }
        rows.append(&mut v.rows);
        if template.as_ref().is_some_and(|t| t != &stmt) {
            return Err(invalid());
        }
        template = Some(stmt);
    }
    if finish.is_word("ROLLBACK") {
        return Ok(Analysis {
            statement: Statement::Command(Command::Rollback),
            route: Route::Control,
        });
    }
    let mut stmt = template.ok_or_else(invalid)?;
    let Ast::Insert(i) = &mut stmt else {
        return Err(invalid());
    };
    let SetExpr::Values(v) = i.source.as_mut().ok_or_else(invalid)?.body.as_mut() else {
        return Err(invalid());
    };
    v.rows = rows;
    Ok(Analysis {
        statement: Statement::Query(Box::new(stmt)),
        route: Route::Warehouse,
    })
}
