//! AI SQL 関数の解析計画（仕様書 ai-sql §1・§3.1）。

use serde_json::{Value as Json, json};
use shirokuma_contracts::capability::{Capabilities, Capability};
use shirokuma_core::error::ErrorCode;
use shirokuma_sql::ai_sql::plan_sql;
use shirokuma_sql::classify::{NameScope, NoDefinitions};
use shirokuma_sql::parse;
use shirokuma_sql::query::parse_statement;
use sqlparser::ast::{
    Expr, Function, SelectItem, SetExpr, Statement, TableFactor, Value as AstValue, Visit, Visitor,
};
use std::ops::ControlFlow;

fn plan(sql: &str) -> Json {
    plan_sql(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"))
        .unwrap_or_else(|| panic!("{sql}: expected an AI plan"))
}

fn err(sql: &str) -> ErrorCode {
    plan_sql(sql).expect_err(sql).code
}

fn parse_plan(plan: &Json) -> Statement {
    parse_statement(plan["sql"].as_str().expect("sql string")).expect("rewritten SQL must parse")
}

fn projection(stmt: &Statement) -> Vec<SelectItem> {
    let Statement::Query(query) = stmt else {
        panic!("expected query");
    };
    let SetExpr::Select(select) = query.body.as_ref() else {
        panic!("expected select");
    };
    select.projection.clone()
}

struct NoAi;

impl Visitor for NoAi {
    type Break = ();

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
        if let Expr::Function(Function { name, .. }) = expr
            && let Some(parts) = shirokuma_sql::classify::normalize_name(name)
            && let [name] = parts.as_slice()
            && shirokuma_sql::functions::builtin(name)
                .is_some_and(|caps| caps.contains(Capability::Egress))
        {
            panic!("rewritten SQL still calls AI function {name}");
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
        if let TableFactor::Function { name, .. } = factor
            && let Some(parts) = shirokuma_sql::classify::normalize_name(name)
            && let [name] = parts.as_slice()
            && shirokuma_sql::functions::builtin(name)
                .is_some_and(|caps| caps.contains(Capability::Egress))
        {
            panic!("rewritten SQL still calls AI function {name}");
        }
        ControlFlow::Continue(())
    }
}

fn assert_no_ai(stmt: &Statement) {
    let _ = Visit::visit(stmt, &mut NoAi);
}

fn string_value(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Value(v) => v.value.clone().into_string(),
        _ => None,
    }
}

#[test]
fn normal_statements_have_no_ai_plan() {
    for sql in [
        "SELECT 1",
        "SELECT id FROM t WHERE x = 1 ORDER BY id LIMIT 5",
        "SELECT AI_AGG(x) FROM t",
        "INSERT INTO t VALUES (1)",
        "SHOW AI MODELS",
    ] {
        assert!(plan_sql(sql).unwrap().is_none(), "{sql}");
    }
}

#[test]
fn basic_summary_rewrites_arguments_and_preserves_output_columns() {
    let p = plan(
        "SELECT id, AI_SUMMARIZE(note) AS summary, upper(tag), AI_SENTIMENT(note) FROM t \
         WHERE active ORDER BY id LIMIT 5",
    );
    assert_eq!(
        p["columns"],
        json!([
            {"kind":"pass","index":0},
            {"kind":"ai","name":"SUMMARY","purpose":"SUMMARIZE","model":null,"args":[2]},
            {"kind":"pass","index":1},
            {"kind":"ai","name":"AI_SENTIMENT","purpose":"SENTIMENT","model":null,"args":[3]}
        ])
    );
    let stmt = parse_plan(&p);
    assert_no_ai(&stmt);
    let proj = projection(&stmt);
    assert_eq!(proj.len(), 4);
    assert_eq!(proj[0].to_string(), "id");
    assert_eq!(proj[1].to_string(), "upper(tag)");
    let sql = p["sql"].as_str().unwrap();
    assert!(sql.contains(" AS \"__SHIROKUMA_ARG_0\""), "{sql}");
    assert!(sql.contains(" AS \"__SHIROKUMA_ARG_1\""), "{sql}");
    assert!(!sql.to_uppercase().contains("AI_SUMMARIZE"), "{sql}");
    assert!(!sql.to_uppercase().contains("AI_SENTIMENT"), "{sql}");

    let collision = plan("SELECT id AS \"__SHIROKUMA_ARG_0\", AI_SUMMARIZE(note) FROM t");
    let sql = collision["sql"].as_str().unwrap();
    assert!(sql.contains(" AS \"__SHIROKUMA_ARG_1\""), "{sql}");
}

#[test]
fn all_six_purposes_and_model_normalization() {
    let p = plan(
        "SELECT AI_COMPLETE('my_model', prompt) AS complete_col, \
                AI_CLASSIFY(note, ['fruit', 'other']) AS class_col, \
                AI_EXTRACT(note, 'what?') AS extract_col, \
                ai_summarize(note), \
                AI_SENTIMENT(note) AS sentiment_col, \
                AI_TRANSLATE(note, 'en', 'ja') AS translate_col FROM t",
    );
    assert_eq!(
        p["columns"],
        json!([
            {"kind":"ai","name":"COMPLETE_COL","purpose":"COMPLETE","model":"MY_MODEL","args":[0]},
            {"kind":"ai","name":"CLASS_COL","purpose":"CLASSIFY","model":null,"args":[1],"labels":["fruit","other"]},
            {"kind":"ai","name":"EXTRACT_COL","purpose":"EXTRACT","model":null,"args":[2,3]},
            {"kind":"ai","name":"AI_SUMMARIZE","purpose":"SUMMARIZE","model":null,"args":[4]},
            {"kind":"ai","name":"SENTIMENT_COL","purpose":"SENTIMENT","model":null,"args":[5]},
            {"kind":"ai","name":"TRANSLATE_COL","purpose":"TRANSLATE","model":null,"args":[6,7,8]}
        ])
    );
    let stmt = parse_plan(&p);
    assert_no_ai(&stmt);
    assert_eq!(projection(&stmt).len(), 9);

    let quoted = plan("SELECT AI_COMPLETE('\"Mixed_Case\"', prompt) FROM t");
    assert_eq!(quoted["columns"][0]["model"], "Mixed_Case");
    let escaped = plan("SELECT AI_COMPLETE('\"A\"\"B\"', prompt) FROM t");
    assert_eq!(escaped["columns"][0]["model"], "A\"B");
    assert_eq!(
        plan("SELECT AI_COMPLETE('lowercase', 'p')")["columns"][0]["model"],
        "LOWERCASE"
    );
}

#[test]
fn classify_arrays_and_null_labels() {
    let bracket = plan("SELECT AI_CLASSIFY(note, ['a', 'b']) FROM t");
    assert_eq!(bracket["columns"][0]["labels"], json!(["a", "b"]));
    assert_eq!(bracket["columns"][0]["args"], json!([0]));
    assert_no_ai(&parse_plan(&bracket));

    let construct = plan("SELECT AI_CLASSIFY(note, array_construct('yes', 'no')) FROM t");
    assert_eq!(construct["columns"][0]["labels"], json!(["yes", "no"]));

    let null_arg = plan("SELECT AI_CLASSIFY(note, NULL) FROM t");
    assert_eq!(null_arg["columns"][0]["args"].as_array().unwrap().len(), 2);
    assert!(
        null_arg["columns"][0]["labels"]
            .as_array()
            .is_some_and(|l| !l.is_empty())
    );
    let stmt = parse_plan(&null_arg);
    assert_no_ai(&stmt);
    let proj = projection(&stmt);
    assert!(proj.iter().any(|item| match item {
        SelectItem::ExprWithAlias { expr, .. } => {
            matches!(expr, Expr::Value(v) if matches!(v.value, AstValue::Null))
        }
        _ => false,
    }));

    let null_element = plan("SELECT AI_CLASSIFY(note, [NULL]) FROM t");
    assert_eq!(
        null_element["columns"][0]["args"].as_array().unwrap().len(),
        2
    );
    let mixed_null = plan("SELECT AI_CLASSIFY(note, ['a', NULL]) FROM t");
    assert_eq!(mixed_null["columns"][0]["labels"], json!(["a"]));
    assert_eq!(
        mixed_null["columns"][0]["args"].as_array().unwrap().len(),
        2
    );
    let null_text = plan("SELECT AI_CLASSIFY(NULL, ['a']) FROM t");
    assert_eq!(null_text["columns"][0]["args"], json!([0]));
    assert_eq!(null_text["columns"][0]["labels"], json!(["a"]));

    for bad in [
        "SELECT AI_CLASSIFY(note, []) FROM t",
        "SELECT AI_CLASSIFY(note, ['a', 'a']) FROM t",
        "SELECT AI_CLASSIFY(note, [1]) FROM t",
        "SELECT AI_CLASSIFY(note, 'a') FROM t",
        "SELECT AI_CLASSIFY(note, ARRAY_CONSTRUCT()) FROM t",
        "SELECT AI_CLASSIFY(note, ARRAY_CONSTRUCT('a', 1)) FROM t",
        "SELECT AI_CLASSIFY(note, [NULL, NULL]) FROM t",
    ] {
        assert_eq!(err(bad), ErrorCode::SyntaxError, "{bad}");
    }
}

#[test]
fn no_from_empty_string_and_null_inputs() {
    let empty = plan("SELECT AI_SUMMARIZE('')");
    let stmt = parse_plan(&empty);
    let proj = projection(&stmt);
    let SelectItem::ExprWithAlias { expr, alias } = &proj[0] else {
        panic!("expected alias");
    };
    assert_eq!(alias.value, "__SHIROKUMA_ARG_0");
    assert_eq!(string_value(expr).as_deref(), Some(""));
    assert_eq!(empty["columns"][0]["args"], json!([0]));

    let null = plan("SELECT AI_SUMMARIZE(NULL)");
    let stmt = parse_plan(&null);
    let proj = projection(&stmt);
    let SelectItem::ExprWithAlias { expr, .. } = &proj[0] else {
        panic!("expected alias");
    };
    assert!(matches!(expr, Expr::Value(v) if matches!(v.value, AstValue::Null)));
}

#[test]
fn string_literals_roundtrip_safely_including_malicious_input() {
    let p = plan(
        "SELECT 'a''b\\\\c\\n; DROP TABLE x; --' AS \"W\"\"Alias\", \
                AI_EXTRACT('it''s \\\\ path\\n', 'Q?') AS ex FROM t",
    );
    let stmt = parse_plan(&p);
    assert_no_ai(&stmt);
    let proj = projection(&stmt);
    let SelectItem::ExprWithAlias { expr, alias } = &proj[0] else {
        panic!("expected aliased pass column");
    };
    assert_eq!(alias.value, "W\"Alias");
    assert_eq!(alias.quote_style, Some('"'));
    assert_eq!(
        string_value(expr).as_deref(),
        Some("a'b\\c\n; DROP TABLE x; --")
    );
    let SelectItem::ExprWithAlias { expr, .. } = &proj[1] else {
        panic!("expected arg column");
    };
    assert_eq!(string_value(expr).as_deref(), Some("it's \\ path\n"));

    let labels = plan("SELECT AI_CLASSIFY(note, ['a''b', 'x\\\\y\\n; --']) AS c FROM t");
    assert_eq!(labels["columns"][0]["labels"], json!(["a'b", "x\\y\n; --"]));
    assert_no_ai(&parse_plan(&labels));
    assert_eq!(labels["sql"].as_str().unwrap().matches(';').count(), 0);
}

#[test]
fn nested_and_unsupported_contexts_are_rejected() {
    let feature = ErrorCode::FeatureNotSupported;
    for sql in [
        "SELECT upper(AI_SUMMARIZE(note)) FROM t",
        "SELECT AI_EXTRACT(AI_SUMMARIZE(note), 'q') FROM t",
        "SELECT id FROM t WHERE AI_SENTIMENT(note) > 0",
        "SELECT id FROM t WHERE EXISTS (SELECT 1 FROM u WHERE AI_SUMMARIZE(u.note) IS NOT NULL)",
        "SELECT id FROM t GROUP BY AI_SUMMARIZE(note)",
        "SELECT id FROM t ORDER BY AI_SUMMARIZE(note)",
        "SELECT id FROM (SELECT AI_SUMMARIZE(note) FROM t) s",
        "WITH x AS (SELECT AI_SUMMARIZE(note) AS s FROM t) SELECT s FROM x",
        "SELECT AI_SUMMARIZE(note) FROM t UNION ALL SELECT 'x'",
        "SELECT DISTINCT AI_SUMMARIZE(note) FROM t",
        "SELECT *, AI_SUMMARIZE(note) FROM t",
        "SELECT t.*, AI_SUMMARIZE(note) FROM t",
        "INSERT INTO u SELECT AI_SUMMARIZE(note) FROM t",
        "UPDATE t SET a = AI_SUMMARIZE(b)",
        "DELETE FROM t WHERE AI_SENTIMENT(note) > 0",
        "EXPLAIN SELECT AI_SUMMARIZE(note) FROM t",
        "SELECT AI_SUMMARIZE(note) FROM t FETCH FIRST 1 ROWS ONLY",
        "SELECT AI_SUMMARIZE(note) FROM t GROUP BY ALL",
        "SELECT AI_SUMMARIZE(note) FROM t ORDER BY 1",
        "SELECT AI_SUMMARIZE(note) FROM t ORDER BY (1)",
        "SELECT AI_SUMMARIZE(note) FROM t GROUP BY (1)",
        "SELECT AI_SUMMARIZE(note), id FROM t ORDER BY (2)",
        "SELECT id AS x, AI_SUMMARIZE(note) FROM t ORDER BY x",
        "SELECT AI_SUMMARIZE(note) AS summary FROM t ORDER BY summary",
        "SELECT AI_SUMMARIZE(note), id FROM t ORDER BY 2",
        "SELECT AI_SUMMARIZE(note), id FROM t ORDER BY 1",
        "SELECT AI_SUMMARIZE(note) AS summary FROM t WHERE summary = 'x'",
        "SELECT AI_CLASSIFY(note, ['a']) AS c FROM t WHERE c = 'a'",
        "SELECT AI_SUMMARIZE(note) AS note, note FROM t",
        "SELECT note AS other, AI_SUMMARIZE(other) FROM t",
        "SELECT id, AI_SUMMARIZE(note) AS s FROM t HAVING s IS NOT NULL",
        "SELECT AI_SUMMARIZE(note), AI_FILTER(note) FROM t",
    ] {
        assert_eq!(err(sql), feature, "{sql}");
    }
    assert!(
        plan_sql("SELECT id, AI_SUMMARIZE(note) FROM t ORDER BY 1")
            .unwrap()
            .is_some()
    );
    assert!(
        plan_sql("SELECT id, AI_SUMMARIZE(note) FROM t ORDER BY (1)")
            .unwrap()
            .is_some()
    );
    assert!(
        plan_sql("SELECT AI_SUMMARIZE(note) FROM t ORDER BY id")
            .unwrap()
            .is_some()
    );
    assert!(
        plan_sql("SELECT AI_SUMMARIZE(note) AS note FROM t")
            .unwrap()
            .is_some()
    );
    assert!(
        plan_sql("SELECT id AS x, AI_SUMMARIZE(note) FROM t WHERE x > 0")
            .unwrap()
            .is_some()
    );
}

#[test]
fn ordinary_ai_prefix_udf_is_preserved_for_normal_binding() {
    let p = plan("SELECT AI_SUMMARIZE(AI_SQL_IDENTITY(secret)) FROM pt_view");
    assert_eq!(
        p["columns"],
        json!([{"kind":"ai","name":"AI_SUMMARIZE","purpose":"SUMMARIZE","model":null,"args":[0]}])
    );
    let stmt = parse_plan(&p);
    assert_no_ai(&stmt);
    let proj = projection(&stmt);
    let SelectItem::ExprWithAlias { expr, alias } = &proj[0] else {
        panic!("expected arg alias");
    };
    assert_eq!(alias.value, "__SHIROKUMA_ARG_0");
    let Expr::Function(function) = expr else {
        panic!("expected preserved UDF call");
    };
    assert_eq!(function.name.to_string(), "AI_SQL_IDENTITY");
    let sql = p["sql"].as_str().unwrap();
    assert!(sql.contains("AI_SQL_IDENTITY(secret)"), "{sql}");
    assert!(!sql.contains("AI_SUMMARIZE"), "{sql}");

    let pass = plan("SELECT AI_SQL_IDENTITY(secret), AI_SUMMARIZE(note) FROM t");
    assert_eq!(
        pass["columns"],
        json!([
            {"kind":"pass","index":0},
            {"kind":"ai","name":"AI_SUMMARIZE","purpose":"SUMMARIZE","model":null,"args":[1]}
        ])
    );
    assert_no_ai(&parse_plan(&pass));
    assert!(
        pass["sql"]
            .as_str()
            .unwrap()
            .contains("AI_SQL_IDENTITY(secret)")
    );

    let unknown = plan("SELECT AI_SUMMARIZE(AI_UNKNOWN_UDF(secret)) FROM t");
    assert!(
        unknown["sql"]
            .as_str()
            .unwrap()
            .contains("AI_UNKNOWN_UDF(secret)")
    );
}

#[test]
fn ai_embed_plans_like_complete() {
    let p = plan(
        "SELECT id, AI_EMBED('my_model', note) AS embedding, \
                ai_embed('\"Mixed_Case\"', note) FROM t",
    );
    assert_eq!(
        p["columns"],
        json!([
            {"kind":"pass","index":0},
            {"kind":"ai","name":"EMBEDDING","purpose":"EMBED","model":"MY_MODEL","args":[1]},
            {"kind":"ai","name":"AI_EMBED","purpose":"EMBED","model":"Mixed_Case","args":[2]}
        ])
    );
    let stmt = parse_plan(&p);
    assert_no_ai(&stmt);
    let proj = projection(&stmt);
    assert_eq!(proj.len(), 3);
    let sql = p["sql"].as_str().unwrap();
    assert!(sql.contains(" AS \"__SHIROKUMA_ARG_0\""), "{sql}");
    assert!(sql.contains(" AS \"__SHIROKUMA_ARG_1\""), "{sql}");
    assert!(!sql.to_uppercase().contains("AI_EMBED"), "{sql}");

    assert_eq!(
        plan("SELECT AI_EMBED('lowercase', 'x')")["columns"][0]["model"],
        "LOWERCASE"
    );
    assert_eq!(
        plan("SELECT AI_EMBED('\"A\"\"B\"', note) FROM t")["columns"][0]["model"],
        "A\"B"
    );
    let null = plan("SELECT AI_EMBED('m', NULL)");
    let stmt = parse_plan(&null);
    let proj = projection(&stmt);
    let SelectItem::ExprWithAlias { expr, .. } = &proj[0] else {
        panic!("expected arg alias");
    };
    assert!(matches!(expr, Expr::Value(v) if matches!(v.value, AstValue::Null)));
}

#[test]
fn ai_embed_rejects_nested_non_select_and_malformed_calls() {
    let feature = ErrorCode::FeatureNotSupported;
    for sql in [
        "SELECT upper(AI_EMBED('m', note)) FROM t",
        "SELECT AI_EXTRACT(AI_EMBED('m', note), 'q') FROM t",
        "SELECT AI_EMBED('m', AI_SUMMARIZE(note)) FROM t",
        "SELECT AI_EMBED('m', AI_EMBED('m', note)) FROM t",
        "SELECT id FROM t WHERE AI_EMBED('m', note) IS NOT NULL",
        "SELECT id FROM t WHERE EXISTS (SELECT 1 FROM u WHERE AI_EMBED('m', u.note) IS NOT NULL)",
        "SELECT id FROM t GROUP BY AI_EMBED('m', note)",
        "SELECT id FROM t ORDER BY AI_EMBED('m', note)",
        "SELECT id FROM (SELECT AI_EMBED('m', note) FROM t) s",
        "WITH x AS (SELECT AI_EMBED('m', note) AS e FROM t) SELECT e FROM x",
        "SELECT AI_EMBED('m', note) FROM t UNION ALL SELECT 'x'",
        "SELECT DISTINCT AI_EMBED('m', note) FROM t",
        "SELECT *, AI_EMBED('m', note) FROM t",
        "INSERT INTO u SELECT AI_EMBED('m', note) FROM t",
        "INSERT INTO u VALUES (AI_EMBED('m', note))",
        "UPDATE t SET a = AI_EMBED('m', b)",
        "DELETE FROM t WHERE AI_EMBED('m', note) IS NOT NULL",
        "EXPLAIN SELECT AI_EMBED('m', note) FROM t",
    ] {
        assert_eq!(err(sql), feature, "{sql}");
    }
    let syntax = ErrorCode::SyntaxError;
    for sql in [
        "SELECT AI_COMPLETE('m')",
        "SELECT AI_COMPLETE(NULL, 'p')",
        "SELECT AI_COMPLETE(123, 'p')",
        "SELECT AI_COMPLETE('bad-name', 'p')",
        "SELECT AI_COMPLETE('a.b', 'p')",
        "SELECT AI_EMBED(note) FROM t",
        "SELECT AI_EMBED('m', note, 'x') FROM t",
        "SELECT AI_EMBED(NULL, note) FROM t",
        "SELECT AI_EMBED(123, note) FROM t",
        "SELECT AI_EMBED('bad-name', note) FROM t",
        "SELECT AI_EMBED('a.b', note) FROM t",
        "SELECT AI_EMBED(model => 'm', text => note) FROM t",
        "SELECT AI_SUMMARIZE()",
        "SELECT AI_TRANSLATE(note, 'en')",
        "SELECT AI_COMPLETE(model => 'm', prompt => 'p')",
    ] {
        assert_eq!(err(sql), syntax, "{sql}");
    }
    for sql in [
        "SELECT AI_CLASSIFY(DISTINCT note, ['a']) FROM t",
        "SELECT AI_SUMMARIZE(note) OVER () FROM t",
        "SELECT AI_EMBED(DISTINCT 'm', note) FROM t",
        "SELECT AI_EMBED('m', note) OVER () FROM t",
    ] {
        assert_eq!(err(sql), feature, "{sql}");
    }
    assert_eq!(
        err("SELECT AI_SUMMARIZE(note) FROM t; SELECT 1"),
        ErrorCode::SyntaxError
    );
}

#[test]
fn normal_path_capabilities_still_include_read_and_egress() {
    let scope = NameScope::default();
    let caps = parse("SELECT AI_SUMMARIZE(note) FROM t")
        .unwrap()
        .capabilities(&NoDefinitions, &scope)
        .unwrap();
    assert!(caps.contains(Capability::Read));
    assert!(caps.contains(Capability::Egress));
    assert_eq!(caps, Capabilities::READ.union(Capabilities::EGRESS));
}
