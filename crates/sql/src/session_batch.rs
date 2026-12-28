//! Bounded point mutations compiled together for a single Iceberg commit.
use crate::lexer::{Kind, Token, tokenize};
use shirokuma_core::{
    error::{Error, ErrorCode, Result},
    ident::Ident,
};
use std::collections::BTreeMap;

fn invalid() -> Error {
    Error::new(
        ErrorCode::FeatureNotSupported,
        "Expected disjoint integer ID updates/deletes on one table or SELECT id, column FROM table WHERE id = integer.",
    )
}
fn ident(t: &Token) -> Result<String> {
    let Kind::Word(w) = &t.kind else {
        return Err(invalid());
    };
    Ok(Ident::unquoted(w)?.to_sql())
}
fn number(t: &Token) -> Result<i64> {
    let Kind::Number(n) = &t.kind else {
        return Err(invalid());
    };
    n.parse().map_err(|_| invalid())
}
pub struct Plan {
    pub table: String,
    pub keys: Vec<i64>,
    pub sql: String,
    pub read: bool,
}

pub fn plan(statements: &[String]) -> Result<Plan> {
    if statements.is_empty() || statements.len() > 65 {
        return Err(invalid());
    }
    let mut table = String::new();
    let mut writes = BTreeMap::new();
    let mut clauses = Vec::new();
    for (index, sql) in statements.iter().enumerate() {
        let mut tokens = tokenize(sql)?;
        if tokens.last().is_some_and(|t| t.is_symbol(";")) {
            tokens.pop();
        }
        let [head @ .., w, k, eq, n] = tokens.as_slice() else {
            return Err(invalid());
        };
        if !w.is_word("WHERE") || !k.is_word("ID") || !eq.is_symbol("=") {
            return Err(invalid());
        }
        let key = number(n)?;
        let (target, change) = match head {
            [d, f, t] if d.is_word("DELETE") && f.is_word("FROM") => (ident(t)?, None),
            [u, t, s, c, e, rest @ ..]
                if u.is_word("UPDATE")
                    && s.is_word("SET")
                    && e.is_symbol("=")
                    && !c.is_word("ID") =>
            {
                let col = ident(c)?;
                let value = match rest {
                    [v] => number(v)?.to_string(),
                    [a, op, b] if ident(a)? == col && (op.is_symbol("+") || op.is_symbol("-")) => {
                        format!(
                            "LHT.{col} {} {}",
                            if op.is_symbol("+") { "+" } else { "-" },
                            number(b)?
                        )
                    }
                    _ => return Err(invalid()),
                };
                (ident(t)?, Some((col, value)))
            }
            [s, id, comma, c, f, t]
                if index + 1 == statements.len()
                    && s.is_word("SELECT")
                    && id.is_word("ID")
                    && comma.is_symbol(",")
                    && f.is_word("FROM") =>
            {
                let target = ident(t)?;
                if !table.is_empty() && target != table {
                    return Err(invalid());
                }
                let col = ident(c)?;
                let (value, filter) = match writes.get(&key) {
                    Some(None) => (format!("LHT.{col}"), " AND FALSE"),
                    Some(Some((column, value))) if column == &col => (
                        format!("CASE WHEN LHT.ID = {key} THEN {value} ELSE LHT.{col} END"),
                        "",
                    ),
                    _ => (format!("LHT.{col}"), ""),
                };
                return Ok(Plan {
                    table: target.clone(),
                    keys: vec![],
                    read: true,
                    sql: format!(
                        "SELECT LHT.ID,{value} AS {col} FROM {target} LHT WHERE LHT.ID = {key}{filter}"
                    ),
                });
            }
            _ => return Err(invalid()),
        };
        if (!table.is_empty() && table != target) || writes.len() >= 64 || writes.contains_key(&key)
        {
            return Err(invalid());
        }
        table = target;
        let action = match &change {
            Some((c, v)) => format!("UPDATE SET {c} = {v}"),
            None => "DELETE".into(),
        };
        clauses.push(format!("WHEN MATCHED AND LHS.K = {key} THEN {action}"));
        writes.insert(key, change);
    }
    let keys: Vec<_> = writes.into_keys().collect();
    let ids = keys
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let source = keys
        .iter()
        .map(|id| format!("SELECT {id} AS K"))
        .collect::<Vec<_>>()
        .join(" UNION ALL ");
    let sql = format!(
        "MERGE INTO {table} LHT USING ({source}) LHS ON LHT.ID=LHS.K AND LHT.ID IN ({ids}) {}",
        clauses.join(" ")
    );
    Ok(Plan {
        table,
        keys,
        sql,
        read: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn plan_batches() {
        let mut ops = vec![
            "UPDATE sales SET amount=amount+2 WHERE id=1".to_string(),
            "DELETE FROM SALES WHERE ID=50001".into(),
        ];
        let batch = plan(&ops).unwrap();
        assert_eq!(batch.keys, [1, 50001]);
        assert!(crate::parse(&batch.sql).is_ok());
        for invalid in [
            "DELETE FROM sales WHERE id=1",
            "DELETE FROM sales",
            "DELETE FROM other WHERE id=3",
            "UPDATE sales SET id=2 WHERE id=4",
            "UPDATE sales SET amount=2 WHERE id=3; DELETE FROM sales",
        ] {
            ops.push(invalid.into());
            assert!(plan(&ops).is_err());
            ops.pop();
        }
        ops.push("SELECT id, amount FROM sales WHERE id=50001".into());
        assert!(plan(&ops).unwrap().sql.ends_with("AND FALSE"));
    }
}
