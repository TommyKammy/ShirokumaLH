//! AI SQL 関数の SQL 書き換え計画（仕様書 ai-sql §3.1）。
//!
//! 通常の SELECT の最外層に現れる AI 関数を、通常の列と引用された一意な内部別名の
//! 引数列へ書き換える。正規表現は使わず、sqlparser の AST を訪問して検査・複製する。

use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;

use serde_json::{Map, Value as Json, json};
use shirokuma_core::error::{Error, ErrorCode, Result};
use sqlparser::ast::{
    Array, Expr, Function, FunctionArg, FunctionArgExpr, GroupByExpr, Ident, LimitClause,
    ObjectName, ObjectNamePart, OrderByKind, Query, Select, SelectFlavor, SelectItem, SetExpr,
    Statement, TableAlias, TableFactor, Value, ValueWithSpan, Visit, VisitMut, Visitor, VisitorMut,
};

use crate::classify::normalize_ident;
use crate::query;

fn unsupported(message: impl Into<String>) -> Error {
    Error::new(ErrorCode::FeatureNotSupported, message)
}

fn syntax(message: impl Into<String>) -> Error {
    Error::new(
        ErrorCode::SyntaxError,
        format!("SQL compilation error: {}", message.into()),
    )
}

fn ai_embed_error() -> Error {
    unsupported("AI_EMBED is not supported yet (planned for stage 2-23).")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AiKind {
    Complete,
    Classify,
    Extract,
    Summarize,
    Sentiment,
    Translate,
    Embed,
}

fn ai_kind(name: &str) -> Option<AiKind> {
    match name {
        "AI_COMPLETE" => Some(AiKind::Complete),
        "AI_CLASSIFY" => Some(AiKind::Classify),
        "AI_EXTRACT" => Some(AiKind::Extract),
        "AI_SUMMARIZE" => Some(AiKind::Summarize),
        "AI_SENTIMENT" => Some(AiKind::Sentiment),
        "AI_TRANSLATE" => Some(AiKind::Translate),
        "AI_EMBED" => Some(AiKind::Embed),
        _ => None,
    }
}

fn single_function_name(name: &ObjectName) -> Option<String> {
    let parts = crate::classify::normalize_name(name)?;
    if parts.len() == 1 {
        parts.into_iter().next()
    } else {
        None
    }
}

fn parts_are_cortex(parts: &[String]) -> bool {
    parts.len() == 3 && parts[..2] == crate::functions::CORTEX_SCHEMA
}

fn parts_are_ai_ish(parts: &[String]) -> bool {
    match parts {
        [name] => crate::functions::builtin(name)
            .is_some_and(|caps| caps.contains(shirokuma_contracts::capability::Capability::Egress)),
        _ => parts_are_cortex(parts),
    }
}

fn ai_ish_error(parts: &[String]) -> Error {
    if let [name] = parts {
        if ai_kind(name) == Some(AiKind::Embed) {
            return ai_embed_error();
        }
        unsupported(format!("Unsupported AI function {name}."))
    } else {
        unsupported("Snowflake Cortex AI functions are not supported in AI SQL queries.")
    }
}

/// 文全体で AI 関数（とくに AI_EMBED）の存在を調べる。
#[derive(Default)]
struct AiScan {
    target: bool,
    embed: bool,
}

impl AiScan {
    fn observe(&mut self, parts: Option<Vec<String>>) {
        let Some(parts) = parts else {
            return;
        };
        if let [name] = parts.as_slice() {
            match ai_kind(name) {
                Some(AiKind::Embed) => self.embed = true,
                Some(_) => self.target = true,
                None => {}
            }
        }
    }
}

impl Visitor for AiScan {
    type Break = ();

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
        if let Expr::Function(f) = expr {
            self.observe(crate::classify::normalize_name(&f.name));
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
        match factor {
            TableFactor::Function { name, .. } => {
                self.observe(crate::classify::normalize_name(name));
            }
            TableFactor::Table {
                name,
                args: Some(_),
                ..
            } => {
                self.observe(crate::classify::normalize_name(name));
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }
}

struct Draft {
    kind: AiKind,
    name: String,
    model: Option<String>,
    labels: Option<Vec<String>>,
    args: Vec<Expr>,
}

enum ItemDraft {
    Pass(Box<SelectItem>),
    Ai(Draft),
}

struct ProjectionMeta {
    expr: Expr,
    explicit_alias: Option<String>,
    ai_name: Option<String>,
    pass_index: Option<usize>,
}

fn expr_argument(arg: &FunctionArg) -> Result<&Expr> {
    match arg {
        FunctionArg::Unnamed(FunctionArgExpr::Expr(expr)) => Ok(expr),
        _ => Err(syntax(
            "AI functions require positional expression arguments without modifiers.",
        )),
    }
}

fn literal_value(expr: &Expr) -> Option<&Value> {
    match expr {
        Expr::Value(v) => Some(&v.value),
        Expr::Nested(inner) => literal_value(inner),
        _ => None,
    }
}

fn string_literal(expr: &Expr) -> Option<String> {
    literal_value(expr)?.clone().into_string()
}

fn parse_model(expr: &Expr) -> Result<String> {
    let Some(raw) = string_literal(expr) else {
        return Err(syntax(
            "AI_COMPLETE model must be a string literal naming a single SQL identifier.",
        ));
    };
    let ident = shirokuma_core::ident::Ident::parse(&raw, false)
        .map_err(|_| syntax("AI_COMPLETE model must be a single SQL identifier."))?;
    Ok(ident.as_str().to_string())
}

enum ParsedLabels {
    Static(Vec<String>),
    Null {
        expr: Box<Expr>,
        labels: Vec<String>,
    },
}

fn parse_label_elements(elems: &[Expr]) -> Result<ParsedLabels> {
    if elems.is_empty() {
        return Err(syntax(
            "AI_CLASSIFY labels must be a non-empty array of distinct string literals.",
        ));
    }
    let mut labels = Vec::new();
    let mut seen = BTreeSet::new();
    let mut null_expr = None;
    for elem in elems {
        let Some(value) = literal_value(elem) else {
            return Err(syntax(
                "AI_CLASSIFY labels must be a non-empty array of distinct string literals.",
            ));
        };
        if matches!(value, Value::Null) {
            if null_expr.is_some() {
                return Err(syntax(
                    "AI_CLASSIFY labels must not contain duplicate NULL candidates.",
                ));
            }
            null_expr = Some(elem.clone());
            continue;
        }
        let Some(label) = value.clone().into_string() else {
            return Err(syntax(
                "AI_CLASSIFY labels must be a non-empty array of distinct string literals.",
            ));
        };
        if !seen.insert(label.clone()) {
            return Err(syntax("AI_CLASSIFY labels must not contain duplicates."));
        }
        labels.push(label);
    }
    if let Some(null_expr) = null_expr {
        return Ok(ParsedLabels::Null {
            expr: Box::new(null_expr),
            labels,
        });
    }
    Ok(ParsedLabels::Static(labels))
}

fn parse_labels(expr: &Expr) -> Result<ParsedLabels> {
    let mut expr = expr;
    while let Expr::Nested(inner) = expr {
        expr = inner;
    }
    if let Some(value) = literal_value(expr) {
        if matches!(value, Value::Null) {
            return Ok(ParsedLabels::Null {
                expr: Box::new(expr.clone()),
                labels: Vec::new(),
            });
        }
        return Err(syntax(
            "AI_CLASSIFY labels must be a non-empty array of distinct string literals.",
        ));
    }
    match expr {
        Expr::Array(Array { elem, .. }) => parse_label_elements(elem),
        Expr::Function(f)
            if single_function_name(&f.name).as_deref() == Some("ARRAY_CONSTRUCT") =>
        {
            if f.uses_odbc_syntax {
                return Err(unsupported(
                    "AI_CLASSIFY ARRAY_CONSTRUCT labels do not accept modifiers.",
                ));
            }
            let args = query::arguments(f).ok_or_else(|| {
                unsupported("AI_CLASSIFY ARRAY_CONSTRUCT labels do not accept modifiers.")
            })?;
            let elems = args
                .iter()
                .map(expr_argument)
                .collect::<Result<Vec<&Expr>>>()?;
            let owned = elems.into_iter().cloned().collect::<Vec<_>>();
            parse_label_elements(&owned)
        }
        _ => Err(syntax(
            "AI_CLASSIFY labels must be a non-empty array of distinct string literals.",
        )),
    }
}

fn build_draft(f: &Function, kind: AiKind, normalized_name: String) -> Result<Draft> {
    if f.uses_odbc_syntax {
        return Err(unsupported(format!(
            "{normalized_name} does not accept ODBC syntax or modifiers."
        )));
    }
    let args = query::arguments(f).ok_or_else(|| {
        unsupported(format!(
            "{normalized_name} does not accept argument modifiers, DISTINCT, ORDER BY, or window clauses."
        ))
    })?;
    let positional = args
        .iter()
        .map(expr_argument)
        .collect::<Result<Vec<&Expr>>>()?;
    let expected = match kind {
        AiKind::Complete | AiKind::Classify | AiKind::Extract => 2,
        AiKind::Summarize | AiKind::Sentiment => 1,
        AiKind::Translate => 3,
        AiKind::Embed => 2,
    };
    if positional.len() != expected {
        return Err(syntax(format!(
            "{normalized_name} expects {expected} argument(s)."
        )));
    }
    let mut model = None;
    let mut labels = None;
    let mut dynamic = Vec::new();
    match kind {
        AiKind::Complete => {
            model = Some(parse_model(positional[0])?);
            dynamic.push(positional[1].clone());
        }
        AiKind::Classify => {
            dynamic.push(positional[0].clone());
            match parse_labels(positional[1])? {
                ParsedLabels::Static(list) => labels = Some(list),
                ParsedLabels::Null {
                    expr,
                    labels: valid,
                } => {
                    // Delay the row to NULL via the generic NULL argument rule.
                    labels = Some(if valid.is_empty() {
                        vec!["_".to_string()]
                    } else {
                        valid
                    });
                    dynamic.push(*expr);
                }
            }
        }
        AiKind::Extract => {
            dynamic.push(positional[0].clone());
            dynamic.push(positional[1].clone());
        }
        AiKind::Summarize | AiKind::Sentiment => {
            dynamic.push(positional[0].clone());
        }
        AiKind::Translate => {
            dynamic.push(positional[0].clone());
            dynamic.push(positional[1].clone());
            dynamic.push(positional[2].clone());
        }
        AiKind::Embed => return Err(ai_embed_error()),
    }
    Ok(Draft {
        kind,
        name: normalized_name,
        model,
        labels,
        args: dynamic,
    })
}

fn ai_root_draft(expr: &Expr, alias: Option<String>) -> Result<Option<Draft>> {
    let Expr::Function(f) = expr else {
        return Ok(None);
    };
    let Some(name) = single_function_name(&f.name) else {
        return Ok(None);
    };
    let Some(kind) = ai_kind(&name) else {
        return Ok(None);
    };
    if kind == AiKind::Embed {
        return Err(ai_embed_error());
    }
    let mut draft = build_draft(f, kind, name)?;
    if let Some(alias) = alias {
        draft.name = alias;
    }
    Ok(Some(draft))
}

struct Placement<'a> {
    allowed: &'a BTreeSet<usize>,
}

impl Visitor for Placement<'_> {
    type Break = Error;

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<Error> {
        let Expr::Function(f) = expr else {
            return ControlFlow::Continue(());
        };
        let Some(parts) = crate::classify::normalize_name(&f.name) else {
            return ControlFlow::Continue(());
        };
        if let [name] = parts.as_slice() {
            if ai_kind(name) == Some(AiKind::Embed) {
                return ControlFlow::Break(ai_embed_error());
            }
            if ai_kind(name).is_some() {
                if !self.allowed.contains(&(std::ptr::from_ref(expr) as usize)) {
                    return ControlFlow::Break(unsupported(format!(
                        "AI function {name} is only supported as a top-level SELECT expression."
                    )));
                }
                return ControlFlow::Continue(());
            }
        }
        if parts_are_ai_ish(&parts) {
            return ControlFlow::Break(ai_ish_error(&parts));
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<Error> {
        let name = match factor {
            TableFactor::Function { name, .. } => Some(name),
            TableFactor::Table {
                name,
                args: Some(_),
                ..
            } => Some(name),
            _ => None,
        };
        if let Some(name) = name
            && let Some(parts) = crate::classify::normalize_name(name)
            && parts_are_ai_ish(&parts)
        {
            return ControlFlow::Break(ai_ish_error(&parts));
        }
        ControlFlow::Continue(())
    }
}

struct AliasRef<'a> {
    aliases: &'a BTreeMap<String, BTreeSet<usize>>,
    own: Option<usize>,
    hit: bool,
}

impl Visitor for AliasRef<'_> {
    type Break = ();

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
        if let Expr::Identifier(ident) = expr
            && let Some(owners) = self.aliases.get(&normalize_ident(ident))
        {
            let hit = match self.own {
                Some(own) => owners.iter().any(|owner| *owner != own),
                None => true,
            };
            if hit {
                self.hit = true;
                return ControlFlow::Break(());
            }
        }
        ControlFlow::Continue(())
    }
}

fn expr_refs_aliases(
    expr: &Expr,
    aliases: &BTreeMap<String, BTreeSet<usize>>,
    own: Option<usize>,
) -> bool {
    let mut checker = AliasRef {
        aliases,
        own,
        hit: false,
    };
    let _ = Visit::visit(expr, &mut checker);
    checker.hit
}

struct NameRef<'a> {
    names: &'a BTreeSet<String>,
    hit: bool,
}

impl Visitor for NameRef<'_> {
    type Break = ();

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
        if let Expr::Identifier(ident) = expr
            && self.names.contains(&normalize_ident(ident))
        {
            self.hit = true;
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    }
}

fn expr_refs_names(expr: &Expr, names: &BTreeSet<String>) -> bool {
    let mut checker = NameRef { names, hit: false };
    let _ = Visit::visit(expr, &mut checker);
    checker.hit
}

fn ordinal(expr: &Expr) -> Option<usize> {
    let mut expr = expr;
    while let Expr::Nested(inner) = expr {
        expr = inner;
    }
    let Expr::Value(v) = expr else {
        return None;
    };
    let Value::Number(n, _) = &v.value else {
        return None;
    };
    let s = n.to_string();
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<usize>().ok()
}

fn validate_ordinal(expr: &Expr, metas: &[ProjectionMeta], clause: &str) -> Result<()> {
    let Some(n) = ordinal(expr) else {
        return Ok(());
    };
    if n == 0 || n > metas.len() {
        return Err(unsupported(format!(
            "{clause} ordinal {n} is out of range."
        )));
    }
    if metas[n - 1].pass_index != Some(n - 1) {
        return Err(unsupported(format!(
            "{clause} ordinal {n} changes meaning after rewriting AI functions."
        )));
    }
    Ok(())
}

fn validate_query(
    query: &Query,
    select: &Select,
    drafts: &[ItemDraft],
    metas: &[ProjectionMeta],
) -> Result<()> {
    let mut explicit_seen = BTreeSet::new();
    let mut all_order_aliases = BTreeSet::new();
    let mut removed_ai_aliases = BTreeSet::new();
    let mut risky_aliases: BTreeMap<String, BTreeSet<usize>> = BTreeMap::new();
    for (idx, meta) in metas.iter().enumerate() {
        if let Some(alias) = &meta.explicit_alias {
            if !explicit_seen.insert(alias.clone()) {
                return Err(unsupported(
                    "Duplicate SELECT aliases are not supported with AI functions.",
                ));
            }
            all_order_aliases.insert(alias.clone());
            if meta.ai_name.is_none() {
                let redundant = matches!(
                    &meta.expr,
                    Expr::Identifier(ident) if normalize_ident(ident) == *alias
                );
                if !redundant {
                    risky_aliases.entry(alias.clone()).or_default().insert(idx);
                }
            }
        }
        if let Some(ai_name) = &meta.ai_name {
            all_order_aliases.insert(ai_name.clone());
            removed_ai_aliases.insert(ai_name.clone());
            risky_aliases
                .entry(ai_name.clone())
                .or_default()
                .insert(idx);
        }
    }

    // SELECT alias dependencies must not change meaning when AI columns move or disappear.
    for (idx, draft) in drafts.iter().enumerate() {
        match draft {
            ItemDraft::Pass(_) => {
                if expr_refs_aliases(&metas[idx].expr, &risky_aliases, Some(idx)) {
                    return Err(unsupported(
                        "SELECT alias dependencies are not supported with AI functions.",
                    ));
                }
            }
            ItemDraft::Ai(ai) => {
                for arg in &ai.args {
                    if expr_refs_aliases(arg, &risky_aliases, Some(idx)) {
                        return Err(unsupported(
                            "SELECT alias dependencies are not supported with AI functions.",
                        ));
                    }
                }
            }
        }
    }

    if let Some(selection) = &select.selection
        && expr_refs_names(selection, &removed_ai_aliases)
    {
        return Err(unsupported(
            "WHERE references an AI SELECT alias that is removed from the rewritten query.",
        ));
    }

    if select.flavor != SelectFlavor::Standard {
        return Err(unsupported(
            "Non-standard SELECT syntax is not supported with AI functions.",
        ));
    }
    if select.distinct.is_some() {
        return Err(unsupported("DISTINCT is not supported with AI functions."));
    }
    if select.top.is_some()
        || select.select_modifiers.is_some()
        || !select.optimizer_hints.is_empty()
        || select.value_table_mode.is_some()
        || select.into.is_some()
        || select.exclude.is_some()
        || !select.lateral_views.is_empty()
        || select.prewhere.is_some()
    {
        return Err(unsupported(
            "SELECT modifiers or unsupported clauses are not supported with AI functions.",
        ));
    }
    if !select.connect_by.is_empty()
        || !select.cluster_by.is_empty()
        || !select.distribute_by.is_empty()
        || !select.sort_by.is_empty()
    {
        return Err(unsupported(
            "Unsupported SELECT ordering or grouping clauses with AI functions.",
        ));
    }

    if query.fetch.is_some()
        || !query.locks.is_empty()
        || query.for_clause.is_some()
        || query.settings.is_some()
        || query.format_clause.is_some()
        || !query.pipe_operators.is_empty()
    {
        return Err(unsupported("Unsupported query clauses with AI functions."));
    }
    if let Some(LimitClause::LimitOffset { limit_by, .. }) = &query.limit_clause
        && !limit_by.is_empty()
    {
        return Err(unsupported("LIMIT BY is not supported with AI functions."));
    }

    if let Some(order_by) = &query.order_by {
        if order_by.interpolate.is_some() {
            return Err(unsupported(
                "ORDER BY INTERPOLATE is not supported with AI functions.",
            ));
        }
        match &order_by.kind {
            OrderByKind::All(_) => {
                return Err(unsupported(
                    "ORDER BY ALL is not supported with AI functions.",
                ));
            }
            OrderByKind::Expressions(exprs) => {
                for o in exprs {
                    if o.with_fill.is_some() {
                        return Err(unsupported(
                            "ORDER BY WITH FILL is not supported with AI functions.",
                        ));
                    }
                    validate_ordinal(&o.expr, metas, "ORDER BY")?;
                    if expr_refs_names(&o.expr, &all_order_aliases) {
                        return Err(unsupported(
                            "ORDER BY by a SELECT alias is not supported with AI functions.",
                        ));
                    }
                }
            }
        }
    }

    match &select.group_by {
        GroupByExpr::All(_) => {
            return Err(unsupported(
                "GROUP BY ALL is not supported with AI functions.",
            ));
        }
        GroupByExpr::Expressions(exprs, modifiers) => {
            if !modifiers.is_empty() {
                return Err(unsupported(
                    "GROUP BY modifiers are not supported with AI functions.",
                ));
            }
            for expr in exprs {
                validate_ordinal(expr, metas, "GROUP BY")?;
                if expr_refs_aliases(expr, &risky_aliases, None) {
                    return Err(unsupported(
                        "GROUP BY by a SELECT alias is not supported with AI functions.",
                    ));
                }
            }
        }
    }
    for (clause, expr) in [("HAVING", &select.having), ("QUALIFY", &select.qualify)] {
        if let Some(expr) = expr
            && expr_refs_aliases(expr, &risky_aliases, None)
        {
            return Err(unsupported(format!(
                "{clause} by a SELECT alias is not supported with AI functions."
            )));
        }
    }
    Ok(())
}

struct IdentCollector {
    names: BTreeSet<String>,
}

impl IdentCollector {
    fn add_ident(&mut self, ident: &Ident) {
        self.names.insert(ident.value.clone());
        self.names.insert(ident.value.to_ascii_uppercase());
    }

    fn add_object(&mut self, name: &ObjectName) {
        for part in &name.0 {
            if let ObjectNamePart::Identifier(ident) = part {
                self.add_ident(ident);
            }
        }
    }

    fn add_alias(&mut self, alias: &Option<TableAlias>) {
        if let Some(alias) = alias {
            self.add_ident(&alias.name);
            for col in &alias.columns {
                self.add_ident(&col.name);
            }
        }
    }
}

impl Visitor for IdentCollector {
    type Break = ();

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
        if let Some(with) = &query.with {
            for cte in &with.cte_tables {
                self.add_ident(&cte.alias.name);
                for col in &cte.alias.columns {
                    self.add_ident(&col.name);
                }
            }
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
        match expr {
            Expr::Identifier(ident) => self.add_ident(ident),
            Expr::CompoundIdentifier(idents) => {
                for ident in idents {
                    self.add_ident(ident);
                }
            }
            Expr::Function(f) => self.add_object(&f.name),
            _ => {}
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_relation(&mut self, relation: &ObjectName) -> ControlFlow<()> {
        self.add_object(relation);
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
        match factor {
            TableFactor::Table { name, alias, .. } => {
                self.add_object(name);
                self.add_alias(alias);
            }
            TableFactor::Derived { alias, .. }
            | TableFactor::TableFunction { alias, .. }
            | TableFactor::Function { alias, .. }
            | TableFactor::UNNEST { alias, .. }
            | TableFactor::JsonTable { alias, .. }
            | TableFactor::OpenJsonTable { alias, .. }
            | TableFactor::NestedJoin { alias, .. }
            | TableFactor::Pivot { alias, .. }
            | TableFactor::Unpivot { alias, .. }
            | TableFactor::MatchRecognize { alias, .. }
            | TableFactor::XmlTable { alias, .. } => {
                self.add_alias(alias);
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }
}

fn collect_identifiers(stmt: &Statement) -> BTreeSet<String> {
    let mut collector = IdentCollector {
        names: BTreeSet::new(),
    };
    let _ = Visit::visit(stmt, &mut collector);
    collector.names
}

fn next_internal_alias(used: &mut BTreeSet<String>, counter: &mut usize) -> String {
    loop {
        let candidate = format!("__SHIROKUMA_ARG_{}", *counter);
        *counter += 1;
        let upper = candidate.to_ascii_uppercase();
        if !used.contains(&candidate) && !used.contains(&upper) {
            used.insert(candidate.clone());
            used.insert(upper);
            return candidate;
        }
    }
}

/// SQL の文字列リテラルを Snowflake 方言のバックスラッシュエスケープで安全に書き戻す。
///
/// sqlparser の `Display` は文字列リテラル内のバックスラッシュを再エスケープしないため、
/// 値に `\` を含むと往復で値が変わり得る。ここでは複製した AST のリテラル値だけを
/// 表示用にエスケープし、書き換え後の SQL を再パースしたときに元の値へ戻るようにする。
struct LiteralEncoder;

impl VisitorMut for LiteralEncoder {
    type Break = ();

    fn pre_visit_value(&mut self, value: &mut ValueWithSpan) -> ControlFlow<()> {
        if let Value::SingleQuotedString(s) = &mut value.value {
            let mut encoded = String::with_capacity(s.len());
            for ch in s.chars() {
                match ch {
                    '\\' => encoded.push_str("\\\\"),
                    '\'' => encoded.push_str("\\'"),
                    _ => encoded.push(ch),
                }
            }
            *s = encoded;
        }
        ControlFlow::Continue(())
    }
}

fn purpose_name(kind: AiKind) -> &'static str {
    match kind {
        AiKind::Complete => "COMPLETE",
        AiKind::Classify => "CLASSIFY",
        AiKind::Extract => "EXTRACT",
        AiKind::Summarize => "SUMMARIZE",
        AiKind::Sentiment => "SENTIMENT",
        AiKind::Translate => "TRANSLATE",
        AiKind::Embed => unreachable!("AI_EMBED is rejected"),
    }
}

/// sqlparser の AST だけから AI SQL の書き換え計画を作る。
/// AI 関数を含まない通常の文では `Ok(None)`。対象外の文・関数は拒否する。
pub fn plan_statement(stmt: &Statement) -> Result<Option<Json>> {
    let mut scan = AiScan::default();
    let _ = Visit::visit(stmt, &mut scan);
    if scan.embed {
        return Err(ai_embed_error());
    }
    if !scan.target {
        return Ok(None);
    }

    let Statement::Query(query) = stmt else {
        return Err(unsupported(
            "AI functions are only supported in a top-level SELECT query.",
        ));
    };
    let SetExpr::Select(select) = query.body.as_ref() else {
        return Err(unsupported(
            "AI functions are not supported in set operations or non-SELECT queries.",
        ));
    };

    let mut drafts = Vec::new();
    let mut metas = Vec::new();
    let mut allowed = BTreeSet::new();
    let mut pass_count = 0usize;
    for item in &select.projection {
        match item {
            SelectItem::UnnamedExpr(expr) => {
                if let Some(ai) = ai_root_draft(expr, None)? {
                    allowed.insert(std::ptr::from_ref(expr) as usize);
                    metas.push(ProjectionMeta {
                        expr: expr.clone(),
                        explicit_alias: None,
                        ai_name: Some(ai.name.clone()),
                        pass_index: None,
                    });
                    drafts.push(ItemDraft::Ai(ai));
                } else {
                    let pass_index = pass_count;
                    pass_count += 1;
                    metas.push(ProjectionMeta {
                        expr: expr.clone(),
                        explicit_alias: None,
                        ai_name: None,
                        pass_index: Some(pass_index),
                    });
                    drafts.push(ItemDraft::Pass(Box::new(item.clone())));
                }
            }
            SelectItem::ExprWithAlias { expr, alias } => {
                let normalized_alias = normalize_ident(alias);
                if let Some(ai) = ai_root_draft(expr, Some(normalized_alias.clone()))? {
                    allowed.insert(std::ptr::from_ref(expr) as usize);
                    metas.push(ProjectionMeta {
                        expr: expr.clone(),
                        explicit_alias: Some(normalized_alias),
                        ai_name: Some(ai.name.clone()),
                        pass_index: None,
                    });
                    drafts.push(ItemDraft::Ai(ai));
                } else {
                    let pass_index = pass_count;
                    pass_count += 1;
                    metas.push(ProjectionMeta {
                        expr: expr.clone(),
                        explicit_alias: Some(normalized_alias),
                        ai_name: None,
                        pass_index: Some(pass_index),
                    });
                    drafts.push(ItemDraft::Pass(Box::new(item.clone())));
                }
            }
            SelectItem::Wildcard(_)
            | SelectItem::QualifiedWildcard(..)
            | SelectItem::ExprWithAliases { .. } => {
                return Err(unsupported(
                    "Wildcards and multi-alias projections are not supported with AI functions.",
                ));
            }
        }
    }

    let mut placement = Placement { allowed: &allowed };
    match Visit::visit(stmt, &mut placement) {
        ControlFlow::Continue(()) => {}
        ControlFlow::Break(error) => return Err(error),
    }

    validate_query(query, select, &drafts, &metas)?;

    let mut rewritten = stmt.clone();
    let mut used = collect_identifiers(stmt);
    for meta in &metas {
        if let Some(alias) = &meta.explicit_alias {
            used.insert(alias.clone());
            used.insert(alias.to_ascii_uppercase());
        }
        if let Some(name) = &meta.ai_name {
            used.insert(name.clone());
            used.insert(name.to_ascii_uppercase());
        }
    }
    let mut next_alias = 0usize;
    let mut columns = Vec::with_capacity(drafts.len());
    let mut pass_cursor = 0usize;
    {
        let Statement::Query(out_query) = &mut rewritten else {
            unreachable!("statement shape was validated");
        };
        let SetExpr::Select(out_select) = out_query.body.as_mut() else {
            unreachable!("query body was validated");
        };
        let mut new_projection = drafts
            .iter()
            .filter_map(|draft| match draft {
                ItemDraft::Pass(item) => Some(item.as_ref().clone()),
                ItemDraft::Ai(_) => None,
            })
            .collect::<Vec<_>>();
        for draft in &drafts {
            match draft {
                ItemDraft::Pass(_) => {
                    columns.push(json!({"kind": "pass", "index": pass_cursor}));
                    pass_cursor += 1;
                }
                ItemDraft::Ai(ai) => {
                    let mut arg_indices = Vec::with_capacity(ai.args.len());
                    for arg in &ai.args {
                        let alias = next_internal_alias(&mut used, &mut next_alias);
                        let index = new_projection.len();
                        new_projection.push(SelectItem::ExprWithAlias {
                            expr: arg.clone(),
                            alias: Ident::with_quote('"', alias),
                        });
                        arg_indices.push(index);
                    }
                    let mut column = Map::new();
                    column.insert("kind".into(), json!("ai"));
                    column.insert("name".into(), json!(ai.name));
                    column.insert("purpose".into(), json!(purpose_name(ai.kind)));
                    column.insert(
                        "model".into(),
                        match &ai.model {
                            Some(model) => json!(model),
                            None => Json::Null,
                        },
                    );
                    column.insert("args".into(), json!(arg_indices));
                    if let Some(labels) = &ai.labels {
                        column.insert("labels".into(), json!(labels));
                    }
                    columns.push(Json::Object(column));
                }
            }
        }
        out_select.projection = new_projection;
    }
    let mut encoder = LiteralEncoder;
    let _ = VisitMut::visit(&mut rewritten, &mut encoder);
    let sql = rewritten.to_string();
    Ok(Some(json!({"sql": sql, "columns": columns})))
}

/// SQL 文字列から AI SQL の書き換え計画を作る（通常の文では `Ok(None)`）。
pub fn plan_sql(sql: &str) -> Result<Option<Json>> {
    let stmt = query::parse_statement(sql)?;
    plan_statement(&stmt)
}
