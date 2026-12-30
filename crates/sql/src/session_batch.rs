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
        "Unsupported session SQL or batch combination (64 writes, 256 point keys, 64 KiB generated SQL).",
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
    pub deferred: bool,
    pub join_table: Option<String>,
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

fn literal(ts: &[Token]) -> Result<String> {
    let quote = |v: &str| format!("'{}'", v.replace('\'', "''"));
    match ts {
        [
            Token {
                kind: Kind::Str(v), ..
            },
        ] => Ok(quote(v)),
        [
            d,
            Token {
                kind: Kind::Str(v), ..
            },
        ] if d.is_word("DATE") => Ok(format!("DATE {}", quote(v))),
        [n] if n.is_word("NULL") => Ok("NULL".into()),
        [n] => numeric(n),
        [sign, n] if sign.is_symbol("+") => numeric(n),
        [sign, n] if sign.is_symbol("-") => {
            if matches!(&n.kind, Kind::Number(s) if s.trim_start_matches('0') == "9223372036854775808")
            {
                return Ok("CAST('-9223372036854775808' AS BIGINT)".into());
            }
            Ok(format!("(-{})", numeric(n)?))
        }
        _ => Err(invalid()),
    }
}
fn numeric(t: &Token) -> Result<String> {
    let Kind::Number(s) = &t.kind else {
        return Err(invalid());
    };
    if let Some((a, b)) = s.split_once('.') {
        let digits = a.trim_start_matches('0').len() + b.len();
        if digits > 38 || b.is_empty() || !a.bytes().chain(b.bytes()).all(|c| c.is_ascii_digit()) {
            return Err(invalid());
        }
        return Ok(format!("CAST('{s}' AS DECIMAL({digits},{}))", b.len()));
    }
    if let Ok(value) = number(t) {
        return Ok(value.to_string());
    }
    let magnitude = s.trim_start_matches('0');
    if !(1..=38).contains(&magnitude.len()) || !magnitude.bytes().all(|c| c.is_ascii_digit()) {
        return Err(invalid());
    }
    Ok(format!(
        "CAST('{magnitude}' AS DECIMAL({},0))",
        magnitude.len()
    ))
}

fn insert(tokens: &[Token]) -> Result<(String, i64, Row)> {
    let [_, into, t, open, tail @ .., close] = tokens else {
        return Err(invalid());
    };
    let i = tail
        .iter()
        .position(|x| x.is_symbol(")"))
        .ok_or_else(invalid)?;
    let [_, v, l, values @ ..] = &tail[i..] else {
        return Err(invalid());
    };
    if !into.is_word("INTO")
        || !open.is_symbol("(")
        || !close.is_symbol(")")
        || !v.is_word("VALUES")
        || !l.is_symbol("(")
    {
        return Err(invalid());
    }
    let mut fields = BTreeMap::new();
    let mut key = None;
    let mut values = values.split(|t| t.is_symbol(","));
    for col in tail[..i].split(|t| t.is_symbol(",")) {
        let [c] = col else { return Err(invalid()) };
        let val = values.next().ok_or_else(invalid)?;
        if c.is_word("ID") {
            let [id] = val else { return Err(invalid()) };
            if key.replace(number(id)?).is_some() {
                return Err(invalid());
            }
        } else if fields.insert(ident(c)?, literal(val)?).is_some() {
            return Err(invalid());
        }
    }
    if values.next().is_some() || fields.is_empty() {
        return Err(invalid());
    }
    Ok((
        ident(t)?,
        key.ok_or_else(invalid)?,
        Row {
            fields,
            inserted: true,
            deleted: false,
        },
    ))
}

fn predicate(tokens: &[Token]) -> Result<Vec<i64>> {
    match tokens {
        [id, eq, n] if id.is_word("ID") && eq.is_symbol("=") => Ok(vec![number(n)?]),
        [id, b, l, and, h] if id.is_word("ID") && b.is_word("BETWEEN") && and.is_word("AND") => {
            let (lo, hi) = (number(l)?, number(h)?);
            if hi < lo || hi.abs_diff(lo) >= 256 {
                return Err(invalid());
            }
            Ok((lo..=hi).collect())
        }
        [id, op, l, items @ .., r]
            if id.is_word("ID") && op.is_word("IN") && l.is_symbol("(") && r.is_symbol(")") =>
        {
            let mut keys = items
                .split(|t| t.is_symbol(","))
                .map(|item| match item {
                    [n] => number(n),
                    _ => Err(invalid()),
                })
                .collect::<Result<Vec<_>>>()?;
            keys.sort_unstable();
            keys.dedup();
            if keys.len() > 256 {
                return Err(invalid());
            }
            Ok(keys)
        }
        _ => Err(invalid()),
    }
}

fn apply_set(row: &mut Row, assignments: &[Token], prefix: &str) -> Result<()> {
    let mut assigned = std::collections::BTreeSet::new();
    for item in assignments.split(|t| t.is_symbol(",")) {
        let [c, e, rest @ ..] = item else {
            return Err(invalid());
        };
        if !e.is_symbol("=") || c.is_word("ID") || !assigned.insert(ident(c)?) {
            return Err(invalid());
        }
        let col = ident(c)?;
        let prior = row
            .fields
            .get(&col)
            .cloned()
            .unwrap_or_else(|| format!("{prefix}{col}"));
        if row.inserted && !row.fields.contains_key(&col) {
            return Err(invalid());
        }
        let value = match rest {
            [a, op, b] if ident(a)? == col && (op.is_symbol("+") || op.is_symbol("-")) => {
                format!(
                    "({prior} {} {})",
                    if op.is_symbol("+") { "+" } else { "-" },
                    numeric(b)?
                )
            }
            _ => literal(rest)?,
        };
        if !row.deleted {
            row.fields.insert(col, value);
        }
    }
    Ok(())
}

// Only column-to-literal comparisons. Preserve SQL precedence and NULL semantics.
fn condition(ts: &[Token], cols: &mut std::collections::BTreeSet<String>) -> Result<String> {
    comparison(ts, cols, &BTreeMap::new())
}
fn comparison(
    ts: &[Token],
    cols: &mut std::collections::BTreeSet<String>,
    prior: &BTreeMap<String, String>,
) -> Result<String> {
    let mut out = String::new();
    let mut start = 0;
    for end in 0..=ts.len() {
        if end < ts.len() && !ts[end].is_word("AND") && !ts[end].is_word("OR") {
            continue;
        }
        let [c, op, rest @ ..] = &ts[start..end] else {
            return Err(invalid());
        };
        let name = ident(c)?;
        cols.insert(name.clone());
        let comparison = match (&op.kind, rest) {
            (_, [n]) if op.is_word("IS") && n.is_word("NULL") => "IS NULL".to_string(),
            (_, [not, n]) if op.is_word("IS") && not.is_word("NOT") && n.is_word("NULL") => {
                "IS NOT NULL".to_string()
            }
            (Kind::Symbol(sym @ ("=" | ">" | "<" | ">=" | "<=" | "<>" | "!=")), _) => {
                format!("{sym} {}", literal(rest)?)
            }
            _ => return Err(invalid()),
        };
        let lhs = prior.get(&name).unwrap_or(&name);
        if out.len() + lhs.len() + comparison.len() > 65536 {
            return Err(invalid());
        }
        out += &format!("{lhs} {comparison}");
        if end < ts.len() {
            out += if ts[end].is_word("AND") {
                " AND "
            } else {
                " OR "
            };
        }
        start = end + 1;
    }
    Ok(out)
}

struct Conditional {
    uniform: bool,
    filter: String,
    change: Row,
    deleted: Option<String>,
}
fn preview(
    tokens: &[Token],
    rows: &BTreeMap<i64, Row>,
    table: &str,
    conditional: Option<&Conditional>,
    appended: &[BTreeMap<String, String>],
) -> Result<(String, String)> {
    let from = tokens
        .iter()
        .position(|t| t.is_word("FROM"))
        .ok_or_else(invalid)?;
    let [t, mut_tail @ ..] = &tokens[from + 1..] else {
        return Err(invalid());
    };
    let target = ident(t)?;
    if !table.is_empty() && table != target {
        // Other tables are read through the normal bound session, without
        // projecting any uncommitted values from the write target.
        return preview(tokens, &BTreeMap::new(), "", None, &[]);
    }
    let mut cols = std::collections::BTreeSet::new();
    if !rows.is_empty() {
        cols.insert("ID".to_string());
    }
    let mut select = Vec::new();
    for part in tokens[1..from].split(|t| t.is_symbol(",")) {
        match part {
            [c] => {
                let col = ident(c)?;
                cols.insert(col.clone());
                select.push(col);
            }
            [agg, l, c, r] if l.is_symbol("(") && r.is_symbol(")") => {
                let op = ident(agg)?;
                if !matches!(op.as_str(), "SUM" | "COUNT" | "MIN" | "MAX" | "AVG") {
                    return Err(invalid());
                }
                let col = if op == "COUNT" && c.is_symbol("*") {
                    "*".into()
                } else {
                    let col = ident(c)?;
                    cols.insert(col.clone());
                    col
                };
                select.push(format!("{op}({col})"));
            }
            _ => return Err(invalid()),
        }
    }
    let (tail, group) = match mut_tail {
        [tail @ .., g, by, c] if g.is_word("GROUP") && by.is_word("BY") => {
            let col = ident(c)?;
            cols.insert(col.clone());
            (tail, format!(" GROUP BY {col}"))
        }
        _ => (mut_tail, String::new()),
    };
    let condition = match tail {
        [] => String::new(),
        [w, c, is, n] if w.is_word("WHERE") && is.is_word("IS") && n.is_word("NULL") => {
            let col = ident(c)?;
            cols.insert(col.clone());
            format!(" WHERE {col} IS NULL")
        }
        [w, c, is, no, n]
            if w.is_word("WHERE") && is.is_word("IS") && no.is_word("NOT") && n.is_word("NULL") =>
        {
            let col = ident(c)?;
            cols.insert(col.clone());
            format!(" WHERE {col} IS NOT NULL")
        }
        [w, rest @ ..] if w.is_word("WHERE") => {
            if let Ok(keys) = predicate(rest) {
                cols.insert("ID".to_string());
                format!(
                    " WHERE ID IN ({})",
                    keys.iter()
                        .map(i64::to_string)
                        .collect::<Vec<_>>()
                        .join(",")
                )
            } else {
                format!(" WHERE {}", condition(rest, &mut cols)?)
            }
        }
        _ => return Err(invalid()),
    };
    let mut source = target.clone();
    let mut shared = false;
    if let Some(cond) = conditional
        && cond.uniform
        && cols
            .iter()
            .filter(|c| cond.change.fields.contains_key(*c))
            .take(2)
            .count()
            == 2
    {
        let fields = cols.iter().cloned().collect::<Vec<_>>().join(",");
        source = format!(
            r#"(SELECT {fields}, ({}) AS "LhMatched" FROM {target})"#,
            cond.filter
        );
        shared = true;
    }
    let mut projections = vec![];
    for c in &cols {
        let mut cases = String::new();
        for (key, row) in rows {
            if !row.deleted
                && !row.inserted
                && let Some(v) = row.fields.get(c)
            {
                cases += &format!(" WHEN LHT.ID={key} THEN {v}");
            }
        }
        if let Some(cond) = conditional
            && let Some(v) = cond.change.fields.get(c)
        {
            if cond.uniform {
                let test = if shared {
                    r#"LHT."LhMatched""#
                } else {
                    &cond.filter
                };
                projections.push(format!("CASE WHEN {test} THEN {v} ELSE LHT.{c} END AS {c}"));
            } else {
                projections.push(format!("{v} AS {c}"));
            }
            continue;
        }
        projections.push(if cases.is_empty() {
            format!("LHT.{c} AS {c}")
        } else {
            format!("CASE{cases} ELSE LHT.{c} END AS {c}")
        });
    }
    let mut inserts = String::new();
    for row in appended {
        let mut values = Vec::new();
        for c in &cols {
            values.push(row.get(c).ok_or_else(invalid)?.clone());
        }
        if values.is_empty() {
            values.push("1".into())
        }
        inserts += &format!(" UNION ALL SELECT {}", values.join(","));
    }
    let mut filter = String::new();
    if projections.is_empty() {
        projections.push("1 AS LHONE".into());
    }
    if let Some(cond) = conditional
        && let Some(delete) = &cond.deleted
    {
        filter = format!(" AND NOT COALESCE(({delete}), FALSE)");
    }
    for (key, row) in rows {
        if row.deleted {
            if !row.inserted {
                filter += &format!(" AND (LHT.ID IS NULL OR LHT.ID <> {key})")
            }
        } else if row.inserted {
            let mut values = Vec::new();
            for c in &cols {
                values.push(if c == "ID" {
                    key.to_string()
                } else {
                    row.fields.get(c).ok_or_else(invalid)?.clone()
                });
            }
            inserts += &format!(" UNION ALL SELECT {}", values.join(","));
        }
    }
    let sql = format!(
        "SELECT {} FROM (SELECT {} FROM {source} LHT WHERE TRUE{filter}{inserts}) LHVIEW{condition}{group}",
        select.join(","),
        projections.join(",")
    );
    if sql.len() > 65536 {
        return Err(invalid());
    }
    Ok((target, sql))
}
pub fn plan(statements: &[String]) -> Result<Plan> {
    let (last, writes) = statements.split_last().ok_or_else(invalid)?;
    if writes.len() > 64 {
        return Err(invalid());
    }
    let mut ts = tokenize(last)?;
    if ts.first().is_some_and(|t| t.is_word("SELECT")) && ts.iter().any(|t| t.is_word("JOIN")) {
        if ts.last().is_some_and(|t| t.is_symbol(";")) {
            ts.pop();
        }
        return joined(&ts, writes);
    }
    local_plan(statements)
}

// Reuse each target's preview so inserts, deletes and assignments have exactly
// the single-table semantics. Issue one bound query for both snapshots.
fn joined(ts: &[Token], writes: &[String]) -> Result<Plan> {
    let from = ts
        .iter()
        .position(|t| t.is_word("FROM"))
        .ok_or_else(invalid)?;
    let (kind, tail) = match &ts[from + 1..] {
        [_, l, rest @ ..] if l.is_word("LEFT") => ("LEFT JOIN", rest),
        [_, inner, rest @ ..] if inner.is_word("INNER") => ("JOIN", rest),
        [_, rest @ ..] => ("JOIN", rest),
        _ => return Err(invalid()),
    };
    let left = &ts[from + 1];
    let [j, right, on, a, dot, x, eq, b, dot2, y, clauses @ ..] = tail else {
        return Err(invalid());
    };
    let names = [ident(left)?, ident(right)?];
    if !j.is_word("JOIN")
        || !on.is_word("ON")
        || !dot.is_symbol(".")
        || !eq.is_symbol("=")
        || !dot2.is_symbol(".")
        || names[0] == names[1]
        || ident(a)? != names[0]
        || ident(b)? != names[1]
    {
        return Err(invalid());
    }
    let keys = [ident(x)?, ident(y)?];
    let mut cols = keys.clone().map(|k| std::collections::BTreeSet::from([k]));
    let mut projections = Vec::new();
    for item in ts[1..from].split(|t| t.is_symbol(",")) {
        let (expr, alias) = match item {
            [rest @ .., kw, c] if kw.is_word("AS") => (rest, format!(" AS {}", ident(c)?)),
            _ => (item, String::new()),
        };
        let (field, agg) = match expr {
            [op, l, inner @ .., r] if l.is_symbol("(") && r.is_symbol(")") => {
                let func = ident(op)?;
                if !matches!(func.as_str(), "SUM" | "COUNT" | "MIN" | "MAX" | "AVG") {
                    return Err(invalid());
                }
                (inner, Some(func))
            }
            _ => (expr, None),
        };
        let val = match field {
            [star] if star.is_symbol("*") && agg.as_deref() == Some("COUNT") => "*".to_owned(),
            [t, d, c] if d.is_symbol(".") => {
                let name = ident(t)?;
                let side = names.iter().position(|n| n == &name).ok_or_else(invalid)?;
                let col = ident(c)?;
                cols[side].insert(col.clone());
                format!("LH{side}.{col}")
            }
            _ => return Err(invalid()),
        };
        let out = if let Some(op) = agg {
            format!("{op}({val})")
        } else {
            val
        };
        projections.push(out + &alias);
    }
    let mut suffix = String::new();
    let group = clauses
        .iter()
        .position(|t| t.is_word("GROUP"))
        .unwrap_or(clauses.len());
    let (where_part, group_part) = clauses.split_at(group);
    let mut qualified = |ts: &[Token]| -> Result<String> {
        let [t, d, c] = ts else { return Err(invalid()) };
        if !d.is_symbol(".") {
            return Err(invalid());
        }
        let table = ident(t)?;
        let index = names.iter().position(|n| n == &table).ok_or_else(invalid)?;
        let col = ident(c)?;
        cols[index].insert(col.clone());
        Ok(format!("LH{index}.{col}"))
    };
    if !where_part.is_empty() {
        if !where_part[0].is_word("WHERE") {
            return Err(invalid());
        }
        suffix += " WHERE ";
        let mut start = 1;
        for end in 1..=where_part.len() {
            if end < where_part.len()
                && !where_part[end].is_word("AND")
                && !where_part[end].is_word("OR")
            {
                continue;
            }
            let item = &where_part[start..end];
            let name = qualified(item.get(..3).ok_or_else(invalid)?)?;
            let test = condition(&item[2..], &mut Default::default())?;
            let col = ident(&item[2])?;
            suffix += &name;
            suffix += test.strip_prefix(&col).ok_or_else(invalid)?;
            if end < where_part.len() {
                suffix += if where_part[end].is_word("AND") {
                    " AND "
                } else {
                    " OR "
                };
            }
            start = end + 1;
        }
    }
    if !group_part.is_empty() {
        let [_, by, items @ ..] = group_part else {
            return Err(invalid());
        };
        if !by.is_word("BY") {
            return Err(invalid());
        }
        let groups = items
            .split(|t| t.is_symbol(","))
            .map(qualified)
            .collect::<Result<Vec<_>>>()?;
        suffix += &format!(" GROUP BY {}", groups.join(","));
    }
    let mut parts = [Vec::new(), Vec::new()];
    for text in writes {
        let target = direct_name(&tokenize(text)?).ok_or_else(invalid)?;
        let [name] = target.as_slice() else {
            return Err(invalid());
        };
        if let Some(i) = names.iter().position(|n| n == name) {
            parts[i].push(text.clone());
        }
    }
    let mut sources = Vec::new();
    for (i, fields) in cols.into_iter().enumerate() {
        let list = fields.into_iter().collect::<Vec<_>>().join(",");
        parts[i].push(format!("SELECT {list} FROM {}", names[i]));
        sources.push(local_plan(&parts[i])?.sql);
    }
    let sql = format!(
        "SELECT {} FROM ({}) LH0 {kind} ({}) LH1 ON LH0.{}=LH1.{}{suffix}",
        projections.join(","),
        sources[0],
        sources[1],
        keys[0],
        keys[1]
    );
    if sql.len() > 65536 {
        return Err(invalid());
    }
    let [table, right] = names;
    Ok(Plan {
        deferred: false,
        table,
        join_table: Some(right),
        keys: vec![],
        sql,
        read: true,
        insert_check: None,
    })
}

fn columns(tokens: &[Token]) -> Result<Vec<String>> {
    let mut names = Vec::new();
    for part in tokens.split(|t| t.is_symbol(",")) {
        let [col] = part else { return Err(invalid()) };
        let name = ident(col)?;
        if names.contains(&name) {
            return Err(invalid());
        }
        names.push(name);
    }
    Ok(names)
}

// Optional local KEY clause is stripped before sending the ordinary INSERT.
// Without a declared key, a string ID is the only inferred uniqueness check.
fn literal_append(ts: &[Token], statements: &[String]) -> Result<Option<Plan>> {
    let [_, into, t, l, tail @ ..] = ts else {
        return Ok(None);
    };
    if !into.is_word("INTO") || !l.is_symbol("(") {
        return Ok(None);
    }
    let end = tail
        .iter()
        .position(|t| t.is_symbol(")"))
        .ok_or_else(invalid)?;
    let cols = columns(&tail[..end])?;
    let mut rest = &tail[end + 1..];
    let mut keys = vec![];
    if let [k, o, items @ ..] = rest
        && k.is_word("KEY")
        && o.is_symbol("(")
    {
        let e = items
            .iter()
            .position(|t| t.is_symbol(")"))
            .ok_or_else(invalid)?;
        keys = columns(&items[..e])?;
        rest = &items[e + 1..];
    }
    let [v, l, values @ .., r] = rest else {
        return Ok(None);
    };
    if !v.is_word("VALUES") || !l.is_symbol("(") || !r.is_symbol(")") {
        return Ok(None);
    }
    let fields = values.split(|t| t.is_symbol(",")).collect::<Vec<_>>();
    if keys.is_empty()
        && let Some(index) = cols.iter().position(|c| c == "ID")
    {
        if !matches!(
            fields.get(index),
            Some([Token {
                kind: Kind::Str(_),
                ..
            }])
        ) {
            return Ok(None);
        }
        keys.push("ID".into());
    }
    if fields.len() != cols.len() {
        return Err(invalid());
    }
    let vals = fields
        .into_iter()
        .map(literal)
        .collect::<Result<Vec<_>>>()?;
    let row = cols
        .iter()
        .cloned()
        .zip(vals.iter().cloned())
        .collect::<BTreeMap<_, _>>();
    let table = ident(t)?;
    let mut checks = Vec::new();
    for k in keys {
        let value = row.get(&k).ok_or_else(invalid)?;
        if value == "NULL" {
            return Err(invalid());
        }
        checks.push(format!("{k}={value}"));
    }
    if let [_, query] = statements {
        let mut tokens = tokenize(query)?;
        if tokens.last().is_some_and(|t| t.is_symbol(";")) {
            tokens.pop();
        }
        if !tokens.first().is_some_and(|t| t.is_word("SELECT")) {
            return Err(invalid());
        }
        let (table, sql) = preview(&tokens, &BTreeMap::new(), &table, None, &[row])?;
        return Ok(Some(Plan {
            deferred: false,
            table,
            join_table: None,
            sql,
            keys: vec![],
            insert_check: None,
            read: true,
        }));
    }
    if statements.len() != 1 {
        return Err(invalid());
    }
    let insert_check = (!checks.is_empty()).then(|| {
        format!(
            "SELECT 1 FROM {table} WHERE {} LIMIT 1",
            checks.join(" AND ")
        )
    });
    let sql = format!(
        "INSERT INTO {table} ({}) VALUES ({})",
        cols.join(","),
        vals.join(",")
    );
    Ok(Some(Plan {
        deferred: false,
        table,
        join_table: None,
        sql,
        keys: vec![],
        insert_check,
        read: false,
    }))
}

// If no assignment can change the common predicate, keep it outside SET.
fn uniform_updates(statements: &[String], tail: &[Token]) -> Result<bool> {
    if statements.len() == 1
        || (statements.len() == 2
            && tokenize(&statements[1])?
                .first()
                .is_some_and(|t| t.is_word("SELECT")))
    {
        return Ok(true);
    }
    let mut referenced = std::collections::BTreeSet::new();
    let filter = condition(tail, &mut referenced)?;
    for (i, sql) in statements.iter().enumerate() {
        let mut ts = tokenize(sql)?;
        if ts.last().is_some_and(|t| t.is_symbol(";")) {
            ts.pop();
        }
        if i + 1 == statements.len() && ts.first().is_some_and(|t| t.is_word("SELECT")) {
            break;
        }
        if !ts.first().is_some_and(|t| t.is_word("UPDATE")) {
            return Ok(false);
        }
        let idx = ts
            .iter()
            .position(|t| t.is_word("WHERE"))
            .ok_or_else(invalid)?;
        if idx < 4 || condition(&ts[idx + 1..], &mut Default::default())? != filter {
            return Ok(false);
        }
        for assignment in ts[3..idx].split(|t| t.is_symbol(",")) {
            if referenced.contains(&ident(assignment.first().ok_or_else(invalid)?)?) {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

// Captured INSERT SELECT input is a bounded literal relation. Parse it again
// on restart and in the engine rather than trusting a client-supplied plan.
fn captured_insert(ts: &[Token], statements: &[String]) -> Result<Option<Plan>> {
    let [ins, into, t, l, rest @ ..] = ts else {
        return Ok(None);
    };
    if !ins.is_word("INSERT") || !into.is_word("INTO") || !l.is_symbol("(") {
        return Ok(None);
    }
    let end = rest
        .iter()
        .position(|t| t.is_symbol(")"))
        .ok_or_else(invalid)?;
    let mut source = &rest[end + 1..];
    if !source.first().is_some_and(|t| t.is_word("SELECT"))
        || source.iter().any(|t| t.is_word("FROM"))
    {
        return Ok(None);
    }
    let table = ident(t)?;
    let cols = columns(&rest[..end])?;
    let mut rows = Vec::new();
    let mut tuples = Vec::new();
    loop {
        let [select, tail @ ..] = source else {
            return Err(invalid());
        };
        if !select.is_word("SELECT") || rows.len() >= 64 {
            return Err(invalid());
        }
        let n = tail
            .iter()
            .position(|t| t.is_word("UNION"))
            .unwrap_or(tail.len());
        let args = tail[..n]
            .split(|t| t.is_symbol(","))
            .map(literal)
            .collect::<Result<Vec<_>>>()?;
        if args.len() != cols.len() {
            return Err(invalid());
        }
        tuples.push(format!("({})", args.join(",")));
        rows.push(cols.iter().cloned().zip(args).collect());
        if n == tail.len() {
            break;
        }
        let [_, all, more @ ..] = &tail[n..] else {
            return Err(invalid());
        };
        if !all.is_word("ALL") {
            return Err(invalid());
        }
        source = more;
    }
    let (sql, read) = match statements {
        [_] => (
            format!(
                "INSERT INTO {table} ({}) VALUES {}",
                cols.join(","),
                tuples.join(",")
            ),
            false,
        ),
        [_, query] => {
            let mut q = tokenize(query)?;
            if q.last().is_some_and(|t| t.is_symbol(";")) {
                q.pop();
            }
            if !q.first().is_some_and(|t| t.is_word("SELECT")) {
                return Err(invalid());
            }
            let (target, sql) = preview(&q, &BTreeMap::new(), &table, None, &rows)?;
            if target != table {
                return Err(invalid());
            }
            (sql, true)
        }
        _ => return Err(invalid()),
    };
    Ok(Some(Plan {
        table,
        sql,
        read,
        keys: vec![],
        insert_check: None,
        join_table: None,
        deferred: false,
    }))
}

fn local_plan(statements: &[String]) -> Result<Plan> {
    if statements.is_empty() || statements.len() > 65 {
        return Err(invalid());
    }
    let mut conditional: Option<Conditional> = None;
    let mut uniform = false;
    // Only narrow a reservation when every OR branch of every write
    // contains an immutable integer ID equality. Unknown coverage is sticky.
    let mut guarded = Some(std::collections::BTreeSet::new());
    let mut table = String::new();
    let mut rows = BTreeMap::<i64, Row>::new();
    for (i, sql) in statements.iter().enumerate() {
        let mut tokens = tokenize(sql)?;
        if tokens.last().is_some_and(|t| t.is_symbol(";")) {
            tokens.pop();
        }
        let first = tokens.first().ok_or_else(invalid)?;
        if first.is_word("SELECT") && i + 1 == statements.len() {
            let (table, sql) = preview(&tokens, &rows, &table, conditional.as_ref(), &[])?;
            return Ok(Plan {
                deferred: false,
                join_table: None,
                table,
                sql,
                keys: vec![],
                read: true,
                insert_check: None,
            });
        }
        if i >= 64 || (conditional.is_some() && first.is_word("INSERT")) {
            return Err(invalid());
        }
        if i == 0
            && sql.ends_with(" /*LH_CAPTURE*/")
            && let Some(p) = captured_insert(&tokens, statements)?
        {
            return Ok(p);
        }
        // Source-bearing DML is bound by the ordinary operation path at
        // COMMIT. Never expose an unmodified target as a transaction preview.
        if first.is_word("MERGE")
            || (first.is_word("INSERT") && tokens.iter().any(|t| t.is_word("SELECT")))
        {
            let [_, into, target, rest @ ..] = tokens.as_slice() else {
                return Err(invalid());
            };
            if statements.len() != 1
                || !into.is_word("INTO")
                || rest.first().is_some_and(|t| t.is_symbol("."))
                || tokens.iter().any(|t| t.is_symbol(";"))
            {
                return Err(invalid());
            }
            let table = ident(target)?;
            if direct_name(&tokens) != Some(vec![table.clone()]) {
                return Err(invalid());
            }
            let analysis = crate::parse(sql)?;
            if !(analysis.is_merge() || analysis.is_insert_select()) {
                return Err(invalid());
            }
            return Ok(Plan {
                deferred: true,
                table,
                sql: sql.clone(),
                join_table: None,
                keys: vec![],
                insert_check: None,
                read: false,
            });
        }
        if first.is_word("INSERT") {
            if let Some(p) = literal_append(&tokens, statements)? {
                if i != 0 {
                    return Err(invalid());
                }
                return Ok(p);
            }
            let start = tokens
                .iter()
                .position(|t| t.is_word("VALUES"))
                .ok_or_else(invalid)?
                + 1;
            let mut rest = &tokens[start..];
            loop {
                let end = rest
                    .iter()
                    .position(|t| t.is_symbol(")"))
                    .ok_or_else(invalid)?;
                let mut one = tokens[..start].to_vec();
                one.extend_from_slice(&rest[..=end]);
                let (name, key, row) = insert(&one)?;
                if (!table.is_empty() && table != name)
                    || rows.len() >= 256
                    || rows.insert(key, row).is_some()
                {
                    return Err(invalid());
                }
                table = name;
                rest = &rest[end + 1..];
                if rest.is_empty() {
                    break;
                }
                if !rest[0].is_symbol(",") {
                    return Err(invalid());
                }
                rest = &rest[1..];
            }
            continue;
        }
        let idx = tokens
            .iter()
            .position(|t| t.is_word("WHERE"))
            .ok_or_else(invalid)?;
        let head = &tokens[..idx];
        let name = ident(
            head.get(if first.is_word("DELETE") { 2 } else { 1 })
                .ok_or_else(invalid)?,
        )?;
        if !table.is_empty() && table != name {
            return Err(invalid());
        }
        table = name;
        let tail = &tokens[idx + 1..];
        let Ok(points) = predicate(tail) else {
            if !rows.is_empty() {
                return Err(invalid());
            }
            // Do not reinterpret an overflowing point ID as a broad update.
            if matches!(tail,[id,eq,n] if id.is_word("ID") && eq.is_symbol("=") && matches!(n.kind,Kind::Number(_)))
            {
                return Err(invalid());
            }
            if i == 0 && first.is_word("UPDATE") {
                uniform = uniform_updates(statements, tail)?;
            }
            let prior = conditional.get_or_insert_with(|| Conditional {
                uniform,
                filter: String::new(),
                change: Row::default(),
                deleted: None,
            });
            let filter = comparison(tail, &mut Default::default(), &prior.change.fields)?;
            if let Some(keys) = &mut guarded {
                for branch in tail.split(|t| t.is_word("OR")) {
                    let point = branch
                        .split(|t| t.is_word("AND"))
                        .find_map(|part| match part {
                            [id, eq, n] if id.is_word("ID") && eq.is_symbol("=") => number(n).ok(),
                            _ => None,
                        });
                    if let Some(id) = point
                        && keys.len() < 256
                    {
                        keys.insert(id);
                    } else {
                        guarded = None;
                        break;
                    }
                }
            }
            let mut change = Row::default();
            match head {
                [d, f, _] if d.is_word("DELETE") && f.is_word("FROM") => change.deleted = true,
                [u, _, set, items @ ..] if u.is_word("UPDATE") && set.is_word("SET") => {
                    apply_set(&mut change, items, "")?
                }
                _ => return Err(invalid()),
            }
            if uniform {
                apply_set(&mut prior.change, &head[3..], "")?;
                // SET arithmetic only permits left-associative +/- literals.
                // Keep the chain flat to avoid exceeding parser nesting limits.
                for v in prior.change.fields.values_mut() {
                    if let Some(flat) = v.strip_prefix('(').and_then(|s| s.strip_suffix(')')) {
                        *v = flat.to_owned();
                    }
                }
                prior.filter = filter;
                continue;
            }
            if change.deleted {
                let combined = match prior.deleted.take() {
                    Some(old) => format!("{old} OR ({filter})"),
                    None => filter,
                };
                if combined.len() > 65536 {
                    return Err(invalid());
                }
                prior.deleted = Some(combined);
            } else {
                // Move the condition to the increment. Repeating the entire
                // previous value in both branches doubled SQL size each step.
                // Preserve left-to-right evaluation and never sum deltas ahead
                // of time (intermediate overflow must remain visible).
                for assignment in head[3..].split(|t| t.is_symbol(",")) {
                    let [col, _, rhs @ ..] = assignment else {
                        return Err(invalid());
                    };
                    let c = ident(col)?;
                    let old = prior.change.fields.get(&c).unwrap_or(&c);
                    let expr = match rhs {
                        [lhs, op, n]
                            if ident(lhs)? == c
                                && (op.is_symbol("+") || op.is_symbol("-"))
                                && number(n).is_ok() =>
                        {
                            let op = if op.is_symbol("+") { "+" } else { "-" };
                            format!(
                                "{old} {op} (CASE WHEN {filter} THEN {} ELSE 0 END)",
                                number(n)?
                            )
                        }
                        _ => {
                            let mut tmp = Row::default();
                            tmp.fields.insert(c.clone(), old.clone());
                            apply_set(&mut tmp, assignment, "")?;
                            format!(
                                "(CASE WHEN {filter} THEN {} ELSE {old} END)",
                                tmp.fields[&c]
                            )
                        }
                    };
                    prior.change.fields.insert(c.clone(), expr);
                    if prior.change.fields.values().map(String::len).sum::<usize>() > 65536 {
                        return Err(invalid());
                    }
                }
                prior.filter = if prior.filter.is_empty() {
                    filter
                } else {
                    format!("{} OR ({filter})", prior.filter)
                };
                if prior.filter.len() > 65536 {
                    return Err(invalid());
                }
            }
            continue;
        };
        if conditional.is_some() {
            return Err(invalid());
        }
        for k in points {
            let row = rows.entry(k).or_default();
            match head {
                [d, f, _] if d.is_word("DELETE") && f.is_word("FROM") => row.deleted = true,
                [u, _, s, assignments @ ..] if u.is_word("UPDATE") && s.is_word("SET") => {
                    apply_set(row, assignments, "LHT.")?;
                }
                _ => return Err(invalid()),
            }
        }
        if rows.len() > 256 {
            return Err(invalid());
        }
    }
    // Empty write keys denote an exclusive table reservation in the local coordinator.
    if let Some(Conditional {
        filter,
        change,
        deleted,
        ..
    }) = conditional
    {
        let set = change
            .fields
            .iter()
            .map(|(c, v)| format!("{c}={v}"))
            .collect::<Vec<_>>()
            .join(",");
        let sql = match deleted {
            Some(d) if set.is_empty() => format!("DELETE FROM {table} WHERE {d}"),
            Some(d) => format!(
                "MERGE INTO {table} LHT USING (SELECT 1 AS \"LhInternalMarker\") LHS ON ({filter}) OR ({d}) WHEN MATCHED AND ({d}) THEN DELETE WHEN MATCHED THEN UPDATE SET {set}"
            ),
            None => format!("UPDATE {table} SET {set} WHERE {filter}"),
        };
        if sql.len() > 65536 {
            return Err(invalid());
        }
        return Ok(Plan {
            deferred: false,
            join_table: None,
            table,
            keys: guarded.unwrap_or_default().into_iter().collect(),
            sql,
            read: false,
            insert_check: None,
        });
    }
    let keys = rows.keys().copied().collect::<Vec<_>>();
    let ids = keys
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(",");
    // A single Values node avoids planning a union of up to 256 projections.
    let source = if keys.len() == 1 {
        format!("SELECT {ids} AS K")
    } else {
        let values = keys
            .iter()
            .map(|id| format!("({id})"))
            .collect::<Vec<_>>()
            .join(",");
        format!("SELECT K FROM (VALUES {values}) LHV(K)")
    };
    let mut clauses = Vec::new();
    let mut matched = BTreeMap::<String, Vec<String>>::new();
    let mut inserts = Vec::new();
    for (key, row) in rows {
        if row.inserted {
            if row.deleted {
                continue;
            }
            inserts.push(key.to_string());
            let c = row.fields.keys().cloned().collect::<Vec<_>>().join(",");
            let v = row.fields.values().cloned().collect::<Vec<_>>().join(",");
            clauses.push(format!(
                "WHEN NOT MATCHED AND LHS.K={key} THEN INSERT (ID,{c}) VALUES ({key},{v})"
            ));
            continue;
        }
        let action = if row.deleted {
            "DELETE".into()
        } else {
            let set = row
                .fields
                .iter()
                .map(|(c, v)| format!("{c}={v}"))
                .collect::<Vec<_>>()
                .join(",");
            format!("UPDATE SET {set}")
        };
        matched.entry(action).or_default().push(key.to_string());
    }
    for (action, points) in matched {
        let guard = if points.len() == keys.len() {
            String::new()
        } else {
            format!(" AND LHS.K IN ({})", points.join(","))
        };
        clauses.push(format!("WHEN MATCHED{guard} THEN {action}"));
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
        deferred: false,
        join_table: None,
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
            "DELETE FROM sales WHERE id BETWEEN 1 AND 257",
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
        assert!(
            plan(&ops)
                .unwrap()
                .sql
                .contains("LHT.ID IS NULL OR LHT.ID <> 50001")
        );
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

#[test]
fn typed_values_and_sets() {
    let mut s = vec![
        "INSERT INTO t (name,id,net,d) VALUES ('O''Brien',1,2.30,DATE '2024-02-29')".to_owned(),
        "UPDATE t SET net=net+0.01 WHERE id IN (2,1,2)".into(),
    ];
    let p = plan(&s).unwrap();
    assert_eq!(p.keys, [1, 2]);
    crate::parse(&p.sql).unwrap();
    assert!(p.sql.contains("'O''Brien'"));
    s.push("SELECT name, SUM(net), COUNT(*) FROM t WHERE net>1.00 GROUP BY name".into());
    crate::parse(&plan(&s).unwrap().sql).unwrap();
    for bad in [
        "INSERT INTO t (id,a,a) VALUES(1,2,3)",
        "INSERT INTO t (id,a) VALUES(1,2,3)",
        "UPDATE t SET x=3 WHERE id IN ()",
        "UPDATE t SET x=1e3 WHERE id=1",
        "SELECT COUNT(*) FROM t WHERE id=1 OR",
    ] {
        assert!(plan(&[bad.into()]).is_err(), "{bad}");
    }
}

#[test]
fn multiple_values_and_nulls() {
    let mut sql = vec![
        "INSERT INTO t (id,a,b) VALUES (1,NULL,2),(2,'x',3)".into(),
        "UPDATE t SET a=NULL,b=b+2 WHERE ID IN (1,2)".into(),
    ];
    assert_eq!(plan(&sql).unwrap().keys, vec![1, 2]);
    sql.push("SELECT COUNT(*) FROM t WHERE a IS NULL".into());
    assert!(plan(&sql).unwrap().read);
    for bad in [
        "INSERT INTO t(id,a) VALUES(1,NULL),(1,3)",
        "UPDATE t SET a=1,a=NULL WHERE id=1",
        "INSERT INTO t(id,a) VALUES(1,NULL),",
    ] {
        assert!(plan(&[bad.into()]).is_err());
    }
}

#[test]
fn coalesce_identical_mutations() {
    let plan = plan(&[
        "UPDATE t SET a=a+1 WHERE id BETWEEN 1 AND 64".into(),
        "DELETE FROM t WHERE id=2".into(),
    ])
    .unwrap();
    assert_eq!(plan.sql.matches("WHEN MATCHED").count(), 2);
    assert!(plan.sql.contains("LHS.K IN (2) THEN DELETE"));
    assert_eq!(plan.keys.len(), 64);
}

#[test]
fn expanded_bounds() {
    for n in [65, 256, 257] {
        let p = plan(&[format!("UPDATE t SET v=v+1 WHERE id BETWEEN 1 AND {n}")]);
        assert_eq!(p.is_ok(), n <= 256);
    }
}

#[test]
fn separate_read_target() {
    let p = plan(&[
        "UPDATE a SET v=42 WHERE id=1".into(),
        "SELECT id,v FROM b".into(),
    ])
    .unwrap();
    assert!(p.read && p.table == "B" && !p.sql.contains("42"));
}

#[test]
fn signed_and_fixed_point_boundaries() {
    for (literal, expected) in [
        (
            "-9223372036854775808",
            "CAST('-9223372036854775808' AS BIGINT)",
        ),
        ("+9223372036854775807", "9223372036854775807"),
        ("99999999999999999999999999999999999999", "DECIMAL(38,0)"),
        ("0.12345678901234567890123456789012345678", "DECIMAL(38,38)"),
    ] {
        let batch = plan(&[format!("UPDATE t SET v={literal} WHERE id=1")]).unwrap();
        assert!(batch.sql.contains(expected), "{}", batch.sql);
        crate::parse(&batch.sql).unwrap();
    }
    for sql in [
        "UPDATE t SET v=100000000000000000000000000000000000000 WHERE id=1",
        "UPDATE t SET v=1 WHERE id=9223372036854775808",
        "UPDATE t SET v=1.12345678901234567890123456789012345678 WHERE id=1",
    ] {
        assert!(plan(&[sql.into()]).is_err());
    }
}

#[test]
fn conditional_writes() {
    let update = "UPDATE t SET v=v+2 WHERE code='a''b' AND d>=DATE '2025-01-01' OR v IS NULL";
    let p = plan(&[update.into()]).unwrap();
    assert!(p.keys.is_empty() && !p.read);
    crate::parse(&p.sql).unwrap();
    let read = plan(&[
        update.into(),
        "SELECT SUM(v) FROM t WHERE code='a''b' AND v>1".into(),
    ])
    .unwrap();
    assert!(read.sql.contains("CASE WHEN CODE = 'a''b'"));
    crate::parse(&read.sql).unwrap();
    for query in [
        "SELECT v FROM t WHERE id=1",
        "SELECT COUNT(*) FROM t WHERE id IN (1,2)",
    ] {
        let view = plan(&[update.into(), query.into()]).unwrap();
        assert!(view.sql.contains("LHT.ID AS ID"));
    }
    for other in ["UPDATE t SET v=9 WHERE id=1", "DELETE FROM t WHERE id=2"] {
        assert!(plan(&[update.into(), other.into()]).is_err());
        assert!(plan(&[other.into(), update.into()]).is_err());
    }
    for bad in [
        "DELETE FROM t WHERE v > 1 OR",
        "UPDATE t SET v=1 WHERE code=other",
        "DELETE FROM t WHERE v=1; DELETE FROM t",
    ] {
        assert!(plan(&[bad.into()]).is_err());
    }
}

#[test]
fn joined_previews_use_each_table_only() {
    let mut lines = vec![
        "UPDATE a SET n=n+7 WHERE code='x'".into(),
        "DELETE FROM b WHERE id=11".into(),
        "UPDATE c SET n=99 WHERE id=12".into(),
        "SELECT a.n AS k,b.n FROM a JOIN b ON a.code=b.code".into(),
    ];
    let p = plan(&lines).unwrap();
    assert_eq!(p.join_table.as_deref(), Some("B"));
    assert!(p.read && p.sql.contains("CODE = 'x'") && !p.sql.contains("99"));
    assert!(p.sql.contains("LHT.ID <> 11"));
    crate::parse(&p.sql).unwrap();
    for sql in [
        "SELECT c.n FROM a JOIN b ON a.code=b.code",
        "SELECT a.n FROM a JOIN b ON a.code=a.code",
        "SELECT a.n FROM a JOIN a ON a.code=a.code",
        "SELECT a.n FROM a JOIN b ON a.code=b.code; DELETE FROM a",
    ] {
        *lines.last_mut().unwrap() = sql.into();
        assert!(plan(&lines).is_err());
    }
}

#[test]
fn sequential_conditionals() {
    let mut ops = vec![
        "UPDATE t SET v=v+2 WHERE code='A'".into(),
        "UPDATE t SET v=v+3 WHERE v=17".into(),
        "DELETE FROM t WHERE v=20".into(),
    ];
    let p = plan(&ops).unwrap();
    assert!(p.sql.starts_with("MERGE INTO T") && p.sql.contains("THEN DELETE"));
    crate::parse(&p.sql).unwrap();
    ops.push("SELECT v FROM t".into());
    let p = plan(&ops).unwrap();
    assert!(p.sql.contains("NOT COALESCE"));
    crate::parse(&p.sql).unwrap();
}

#[test]
fn named_insert_keys() {
    let stmt = "INSERT INTO t (sku,site,v) KEY (sku,site) VALUES ('A','JP',1)";
    let p = plan(&[stmt.into()]).unwrap();
    assert!(p.insert_check.unwrap().contains("SKU='A' AND SITE='JP'"));
    assert!(!p.sql.contains(" KEY "));
    crate::parse(&p.sql).unwrap();
    let preview = plan(&[stmt.into(), "SELECT COUNT(*) FROM t".into()]).unwrap();
    assert!(preview.sql.contains("UNION ALL SELECT 1"));
    for bad in [
        stmt.replace("sku,site)", "sku,sku)"),
        stmt.replace("'JP'", "NULL"),
        stmt.replace("sku,site)", "missing)"),
    ] {
        assert!(plan(&[bad]).is_err())
    }
}

#[test]
fn filtered_left_group() {
    let query = "SELECT a.k, SUM(b.v) FROM a LEFT JOIN b ON a.id=b.id WHERE b.n IS NULL OR a.x>2 GROUP BY a.k";
    let p = plan(&[query.into()]).unwrap();
    assert!(
        p.sql.contains("LEFT JOIN")
            && p.sql
                .contains("WHERE LH1.N IS NULL OR LH0.X > 2 GROUP BY LH0.K")
    );
    crate::parse(&p.sql).unwrap();
    assert!(plan(&[query.replace("a.x", "c.x")]).is_err());
}

#[test]
fn deferred_sources() {
    for sql in [
        "INSERT INTO t SELECT id,v FROM src",
        "MERGE INTO t USING src ON t.id=src.id WHEN MATCHED THEN DELETE",
    ] {
        let p = plan(&[sql.into()]).unwrap();
        assert!(p.deferred && p.keys.is_empty() && !p.read && p.sql == sql);
        assert!(plan(&[sql.into(), "SELECT v FROM t".into()]).is_err());
        assert!(plan(&[format!("{sql}; DELETE FROM t")]).is_err());
    }
}

#[test]
fn reservation_coverage() {
    let a = "UPDATE t SET v=3 WHERE id=1 AND v=2 OR v=4 AND id=8".to_string();
    let b = "DELETE FROM t WHERE id=2 AND v>0".to_string();
    let broad = "DELETE FROM t WHERE id=3 OR v=0".to_string();
    assert_eq!(plan(&[a.clone(), b.clone()]).unwrap().keys, [1, 2, 8]);
    assert!(plan(&[a, broad.clone(), b]).unwrap().keys.is_empty());
    assert!(plan(&[broad]).unwrap().keys.is_empty());
}

#[test]
fn guarded_batch_limits() {
    assert!(plan(&["UPDATE t SET id=2 WHERE id=1 AND v=10".into()]).is_err());
    let mut ops = vec!["UPDATE t SET v=v+1 WHERE grp=1".into(); 64];
    let p = plan(&ops).unwrap();
    assert!(p.sql.len() < 1024 && !p.sql.contains("CASE"));
    crate::parse(&p.sql).unwrap();
    ops.push("SELECT v FROM t".into());
    assert_eq!(plan(&ops).unwrap().sql.matches("CASE").count(), 1);
    let fields = (0..50)
        .map(|i| format!("v{i}=1"))
        .collect::<Vec<_>>()
        .join(",");
    let wide = format!(
        "UPDATE t SET grp='new',{fields} WHERE grp='{}'",
        "x".repeat(1400)
    );
    assert!(plan(std::slice::from_ref(&wide)).unwrap().sql.len() < 2048);
    let list = (0..50)
        .map(|i| format!("v{i}"))
        .collect::<Vec<_>>()
        .join(",");
    let view = plan(&[wide, format!("SELECT {list} FROM t")]).unwrap();
    assert_eq!(view.sql.matches(&"x".repeat(1400)).count(), 1);
    assert!(view.sql.len() < 8192);
    crate::parse(&view.sql).unwrap();
    assert!(
        plan(&[
            "INSERT INTO t (sku,v) KEY (missing) VALUES ('A',1)".into(),
            "SELECT v FROM t".into()
        ])
        .is_err()
    );
}

#[test]
fn captured_rows_are_stable() {
    let sql = "INSERT INTO t (id,v) SELECT 1,10 UNION ALL SELECT 1,20 /*LH_CAPTURE*/";
    let p = plan(&[sql.into()]).unwrap();
    assert!(!p.deferred && p.keys.is_empty() && p.sql.ends_with("VALUES (1,10),(1,20)"));
    let p = plan(&[sql.into(), "SELECT SUM(v) FROM t".into()]).unwrap();
    assert!(p.read && p.sql.contains("UNION ALL SELECT 10 UNION ALL SELECT 20"));
    assert!(
        plan(&["INSERT INTO t (id,v) SELECT 1,2+3".into()])
            .unwrap()
            .deferred
    );
}
#[test]
fn varying_predicate_length() {
    for rhs in ["w+1", "10+1", "w", "v*2", "10-v"] {
        assert!(
            plan(&[
                "UPDATE t SET v=v+1 WHERE grp=1".into(),
                format!("UPDATE t SET v={rhs} WHERE grp=2"),
            ])
            .is_err()
        );
    }
    let mut writes = Vec::new();
    for i in 1..=64 {
        writes.push(format!("UPDATE t SET v=v+1 WHERE grp={i}"));
        let p = plan(&writes).unwrap();
        assert!(p.sql.len() < 100 + i * 60);
        crate::parse(&p.sql).unwrap();
    }
}
