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
        "Expected one table, integer ID points or bounded BETWEEN, at most 64 writes and keys.",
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
    n.parse::<i64>()
        .ok()
        .filter(|n| *n >= 0)
        .ok_or_else(invalid)
}
pub struct Plan {
    pub table: String,
    pub keys: Vec<i64>,
    pub sql: String,
    pub read: bool,
    pub insert_check: Option<String>,
}

#[derive(Default)]
struct Row {
    fields: BTreeMap<String, String>,
    inserted: bool,
    deleted: bool,
}

fn predicate(tokens: &[Token]) -> Result<(&[Token], i64, i64)> {
    let (head, key, lo, hi) = match tokens {
        [head @ .., w, k, eq, n] if w.is_word("WHERE") && eq.is_symbol("=") => {
            (head, k, number(n)?, number(n)?)
        }
        [head @ .., w, k, b, l, and, h]
            if w.is_word("WHERE") && b.is_word("BETWEEN") && and.is_word("AND") =>
        {
            (head, k, number(l)?, number(h)?)
        }
        _ => return Err(invalid()),
    };
    if !key.is_word("ID") || hi < lo || hi.abs_diff(lo) >= 64 {
        return Err(invalid());
    }
    Ok((head, lo, hi))
}

fn preview(
    head: &[Token],
    rows: &BTreeMap<i64, Row>,
    table: &str,
    lo: i64,
    hi: i64,
) -> Result<String> {
    let (projection, col) = match head {
        [s, id, comma, c, f, _]
            if s.is_word("SELECT")
                && id.is_word("ID")
                && comma.is_symbol(",")
                && f.is_word("FROM") =>
        {
            ("ID, V".to_owned(), ident(c)?)
        }
        [s, agg, l, c, r, f, _]
            if s.is_word("SELECT") && l.is_symbol("(") && r.is_symbol(")") && f.is_word("FROM") =>
        {
            let op = ident(agg)?;
            if !matches!(op.as_str(), "SUM" | "COUNT" | "MIN" | "MAX" | "AVG") {
                return Err(invalid());
            }
            if op == "COUNT" && c.is_symbol("*") {
                ("COUNT(*)".into(), "ID".into())
            } else {
                (format!("{op}(V)"), ident(c)?)
            }
        }
        _ => return Err(invalid()),
    };
    let mut cases = String::new();
    let mut inserts = String::new();
    let mut filter = String::new();
    for (key, row) in rows.range(lo..=hi) {
        if row.deleted {
            if !row.inserted {
                filter += &format!(" AND LHT.ID <> {key}");
            }
        } else if row.inserted {
            let val = if col == "ID" {
                key.to_string()
            } else {
                row.fields.get(&col).ok_or_else(invalid)?.clone()
            };
            inserts += &format!(" UNION ALL SELECT {key}, {val}");
        } else if let Some(val) = row.fields.get(&col) {
            cases += &format!(" WHEN LHT.ID={key} THEN {val}");
        }
    }
    let value = if cases.is_empty() {
        format!("LHT.{col}")
    } else {
        format!("CASE{cases} ELSE LHT.{col} END")
    };
    let select = if projection == "ID, V" {
        format!("ID, V AS {col}")
    } else {
        projection
    };
    Ok(format!(
        "SELECT {select} FROM (SELECT LHT.ID AS ID, {value} AS V FROM {table} LHT WHERE LHT.ID BETWEEN {lo} AND {hi}{filter}{inserts}) LHVIEW"
    ))
}

pub fn plan(statements: &[String]) -> Result<Plan> {
    if statements.is_empty() || statements.len() > 65 {
        return Err(invalid());
    }
    let mut table = String::new();
    let mut rows = BTreeMap::<i64, Row>::new();
    for (i, sql) in statements.iter().enumerate() {
        let mut tokens = tokenize(sql)?;
        if tokens.last().is_some_and(|t| t.is_symbol(";")) {
            tokens.pop();
        }
        let (head, lo, hi) = if tokens.first().is_some_and(|t| t.is_word("INSERT")) {
            let [
                _,
                into,
                t,
                l,
                id,
                comma,
                c,
                r,
                v,
                l2,
                key,
                comma2,
                value,
                r2,
            ] = tokens.as_slice()
            else {
                return Err(invalid());
            };
            if !into.is_word("INTO")
                || !id.is_word("ID")
                || !v.is_word("VALUES")
                || !l.is_symbol("(")
                || !l2.is_symbol("(")
                || !r.is_symbol(")")
                || !r2.is_symbol(")")
                || !comma.is_symbol(",")
                || !comma2.is_symbol(",")
                || c.is_word("ID")
                || i >= 64
            {
                return Err(invalid());
            }
            let name = ident(t)?;
            if !table.is_empty() && table != name {
                return Err(invalid());
            }
            table = name;
            let key = number(key)?;
            if rows.len() >= 64 || rows.contains_key(&key) {
                return Err(invalid());
            }
            rows.insert(
                key,
                Row {
                    inserted: true,
                    fields: BTreeMap::from([(ident(c)?, number(value)?.to_string())]),
                    deleted: false,
                },
            );
            continue;
        } else {
            predicate(&tokens)?
        };
        let read = head.first().is_some_and(|t| t.is_word("SELECT"));
        let target = if read {
            head.last()
        } else if head.first().is_some_and(|t| t.is_word("DELETE")) {
            head.get(2)
        } else {
            head.get(1)
        };
        let name = ident(target.ok_or_else(invalid)?)?;
        if !table.is_empty() && name != table {
            return Err(invalid());
        }
        table = name;
        if read && i + 1 == statements.len() {
            let sql = preview(head, &rows, &table, lo, hi)?;
            return Ok(Plan {
                table,
                sql,
                keys: vec![],
                read: true,
                insert_check: None,
            });
        }
        if i >= 64 {
            return Err(invalid());
        }
        for k in lo..=hi {
            let row = rows.entry(k).or_default();
            match head {
                [d, f, _] if d.is_word("DELETE") && f.is_word("FROM") => row.deleted = true,
                [u, _, s, c, e, rest @ ..]
                    if u.is_word("UPDATE")
                        && s.is_word("SET")
                        && e.is_symbol("=")
                        && !c.is_word("ID") =>
                {
                    let col = ident(c)?;
                    let prior = row
                        .fields
                        .get(&col)
                        .cloned()
                        .unwrap_or_else(|| format!("LHT.{col}"));
                    if row.inserted && !row.fields.contains_key(&col) {
                        return Err(invalid());
                    }
                    let value = match rest {
                        [v] => number(v)?.to_string(),
                        [a, op, b]
                            if ident(a)? == col && (op.is_symbol("+") || op.is_symbol("-")) =>
                        {
                            format!(
                                "({prior} {} {})",
                                if op.is_symbol("+") { "+" } else { "-" },
                                number(b)?
                            )
                        }
                        _ => return Err(invalid()),
                    };
                    if !row.deleted {
                        row.fields.insert(col, value);
                    }
                }
                _ => return Err(invalid()),
            }
        }
        if rows.len() > 64 {
            return Err(invalid());
        }
    }
    let keys = rows.keys().copied().collect::<Vec<_>>();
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
    let mut clauses = Vec::new();
    let mut inserts = Vec::new();
    for (key, row) in rows {
        let action = if row.inserted {
            if row.deleted {
                continue;
            }
            inserts.push(key.to_string());
            let (c, v) = row.fields.first_key_value().ok_or_else(invalid)?;
            format!("NOT MATCHED AND LHS.K={key} THEN INSERT (ID,{c}) VALUES ({key},{v})")
        } else if row.deleted {
            format!("MATCHED AND LHS.K={key} THEN DELETE")
        } else {
            let set = row
                .fields
                .iter()
                .map(|(c, v)| format!("{c}={v}"))
                .collect::<Vec<_>>()
                .join(",");
            format!("MATCHED AND LHS.K={key} THEN UPDATE SET {set}")
        };
        clauses.push(format!("WHEN {action}"));
    }
    if clauses.is_empty() {
        clauses.push("WHEN MATCHED AND FALSE THEN DELETE".into());
    }
    let sql = format!(
        "MERGE INTO {table} LHT USING ({source}) LHS ON LHT.ID=LHS.K AND LHT.ID IN ({ids}) {}",
        clauses.join(" ")
    );
    if sql.len() > 65536 {
        return Err(invalid());
    }
    let insert_check = (!inserts.is_empty()).then(|| {
        format!(
            "SELECT ID FROM {table} WHERE ID IN ({}) LIMIT 1",
            inserts.join(",")
        )
    });
    Ok(Plan {
        table,
        keys,
        sql,
        read: false,
        insert_check,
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
            "DELETE FROM sales WHERE id BETWEEN 1 AND 65",
            "DELETE FROM sales WHERE id BETWEEN -1 AND 2",
            "DELETE FROM sales WHERE id BETWEEN 0 AND 9223372036854775807",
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
        assert!(plan(&ops).unwrap().sql.contains("AND LHT.ID <> 50001"));
    }
}

#[test]
fn range_and_insert() {
    let mut ops = vec![
        "INSERT INTO t (id,v) VALUES (3,8)".to_owned(),
        "UPDATE t SET v=v+1 WHERE id BETWEEN 1 AND 3".into(),
        "UPDATE t SET v=v-2 WHERE id=3".into(),
    ];
    let p = plan(&ops).unwrap();
    assert_eq!(p.keys, [1, 2, 3]);
    assert!(p.sql.contains("((8 + 1) - 2)"));
    crate::parse(&p.sql).unwrap();
    ops.push("SELECT SUM(v) FROM t WHERE id BETWEEN 1 AND 3".into());
    crate::parse(&plan(&ops).unwrap().sql).unwrap();
}

/// Conservative name for direct-write exclusion. Unknown syntax uses a global fence.
pub fn direct_name(tokens: &[Token]) -> Option<Vec<String>> {
    let (first, mut rest) = tokens.split_first()?;
    if first.is_word("DELETE") {
        if !rest.first()?.is_word("FROM") {
            return None;
        }
        rest = &rest[1..];
    } else if first.is_word("INSERT")
        || first.is_word("MERGE")
        || first.is_word("TRUNCATE")
        || first.is_word("COPY")
    {
        while rest.first().is_some_and(|t| {
            ["INTO", "OVERWRITE", "TABLE"]
                .iter()
                .any(|kw| t.is_word(kw))
        }) {
            rest = &rest[1..];
        }
    } else if !first.is_word("UPDATE") {
        return None;
    }
    let mut parts = vec![];
    loop {
        parts.push(match &rest.first()?.kind {
            Kind::Word(w) => w.to_ascii_uppercase(),
            Kind::Quoted(q) => q.clone(),
            _ => return None,
        });
        if !rest.get(1).is_some_and(|t| t.is_symbol(".")) {
            break;
        }
        rest = &rest[2..];
    }
    (parts.len() <= 3).then_some(parts)
}
