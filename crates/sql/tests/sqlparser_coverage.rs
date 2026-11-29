//! sqlparserに任せる段階1までの文のパースの可否（計画11。出口の条件にはしない）。
//!
//! 固定した版（`shirokuma_sql::query::SQLPARSER_VERSION`）での結果を記録する。結果が変わったら
//! docs/measurements/11-sql-surface.md の表も直す。

use shirokuma_sql::query::{SQLPARSER_VERSION, parse_expr, parse_statement};

/// (段階, 内容, 文, パースできるか)
const STATEMENTS: &[(&str, &str, &str, bool)] = &[
    (
        "0",
        "SELECT（WITH・QUALIFY）",
        "WITH x AS (SELECT a, b FROM t) SELECT a FROM x QUALIFY ROW_NUMBER() OVER (PARTITION BY a ORDER BY b) = 1",
        true,
    ),
    ("0", "SELECT（SAMPLE）", "SELECT * FROM t SAMPLE (10)", true),
    (
        "0",
        "SELECT（TABLESAMPLE BERNOULLI）",
        "SELECT * FROM t TABLESAMPLE BERNOULLI (10 ROWS)",
        true,
    ),
    (
        "0",
        "INSERT ... VALUES",
        "INSERT INTO t (a, b) VALUES (1, 'x'), (2, 'y')",
        true,
    ),
    (
        "0",
        "INSERT ... SELECT",
        "INSERT INTO t SELECT * FROM u WHERE a > 1",
        true,
    ),
    (
        "0",
        "UPDATE ... FROM ... WHERE",
        "UPDATE t SET a = u.a FROM u WHERE t.id = u.id",
        true,
    ),
    (
        "0",
        "DELETE ... USING ... WHERE",
        "DELETE FROM t USING u WHERE t.id = u.id",
        true,
    ),
    (
        "0",
        "ビューの本体（JOIN・集約）",
        "SELECT r.region, COUNT(*) AS n FROM orders o JOIN regions r ON o.rid = r.id GROUP BY r.region HAVING COUNT(*) > 1",
        true,
    ),
    ("1A", "EXPLAIN", "EXPLAIN SELECT * FROM t", true),
    (
        "1A",
        "EXPLAIN USING TEXT",
        "EXPLAIN USING TEXT SELECT * FROM t",
        false,
    ),
    (
        "1A",
        "EXPLAIN USING JSON",
        "EXPLAIN USING JSON SELECT * FROM t",
        false,
    ),
    (
        "1A",
        "INFORMATION_SCHEMA のビュー",
        "SELECT table_name FROM db.INFORMATION_SCHEMA.TABLES WHERE table_schema = 'S'",
        true,
    ),
    (
        "1A",
        "QUERY_HISTORY()",
        "SELECT * FROM TABLE(INFORMATION_SCHEMA.QUERY_HISTORY(RESULT_LIMIT => 10))",
        true,
    ),
    (
        "1A",
        "SYSTEM$CANCEL_QUERY",
        "SELECT SYSTEM$CANCEL_QUERY('01a2b3c4')",
        true,
    ),
    (
        "1B",
        "AT（TIMESTAMP）",
        "SELECT * FROM t AT(TIMESTAMP => '2026-01-01 00:00:00'::TIMESTAMP_LTZ)",
        true,
    ),
    (
        "1B",
        "AT（OFFSET）",
        "SELECT * FROM t AT(OFFSET => -60)",
        true,
    ),
    (
        "1B",
        "BEFORE（STATEMENT）",
        "SELECT * FROM t BEFORE(STATEMENT => '01a2b3c4')",
        true,
    ),
    (
        "1B",
        "INSERT OVERWRITE",
        "INSERT OVERWRITE INTO t SELECT * FROM u",
        true,
    ),
    (
        "1B",
        "MERGE",
        "MERGE INTO t USING u ON t.id = u.id WHEN MATCHED AND u.del THEN DELETE WHEN MATCHED THEN UPDATE SET t.a = u.a WHEN NOT MATCHED THEN INSERT (id, a) VALUES (u.id, u.a)",
        true,
    ),
    ("1B", "NEXTVAL", "SELECT seq1.NEXTVAL, a FROM t", true),
    (
        "1B",
        "RESULT_SCAN",
        "SELECT * FROM TABLE(RESULT_SCAN(LAST_QUERY_ID()))",
        true,
    ),
    (
        "1B",
        "GET_QUERY_OPERATOR_STATS",
        "SELECT * FROM TABLE(GET_QUERY_OPERATOR_STATS('01a2b3c4'))",
        true,
    ),
    ("1B", "GET_DDL", "SELECT GET_DDL('TABLE', 'db.s.t')", true),
    (
        "1B",
        "POLICY_REFERENCES",
        "SELECT * FROM TABLE(db.INFORMATION_SCHEMA.POLICY_REFERENCES(POLICY_NAME => 'p'))",
        true,
    ),
    (
        "1B",
        "LATERAL FLATTEN",
        "SELECT f.value FROM t, LATERAL FLATTEN(input => t.arr) f",
        true,
    ),
    (
        "2",
        "ステージの直接参照",
        "SELECT $1 FROM @st (FILE_FORMAT => 'ff')",
        true,
    ),
];

/// (段階, 内容, 式, パースできるか) ポリシーの本体と列の既定値。
const EXPRESSIONS: &[(&str, &str, &str, bool)] = &[
    (
        "0",
        "マスキングの本体",
        "CASE WHEN CURRENT_ROLE() IN ('ADMIN', 'HR') THEN val ELSE '***' END",
        true,
    ),
    (
        "0",
        "行アクセスの本体（マッピング）",
        "EXISTS (SELECT 1 FROM mapping m WHERE m.role_name = CURRENT_ROLE() AND m.region = r)",
        true,
    ),
    (
        "0",
        "IS_ROLE_IN_SESSION",
        "IS_ROLE_IN_SESSION('ANALYST') OR region = 'PUBLIC'",
        true,
    ),
    (
        "0",
        "IFF・SHA2",
        "IFF(IS_ROLE_IN_SESSION('HR'), val, SHA2(val))",
        true,
    ),
    ("1A", "列の既定値（時刻）", "CURRENT_TIMESTAMP()", true),
    ("1B", "列の既定値（シーケンス）", "seq1.NEXTVAL", true),
];

#[test]
fn record_sqlparser_coverage() {
    println!("sqlparser {SQLPARSER_VERSION}");
    let mut mismatches = Vec::new();
    for (stage, what, sql, expected) in STATEMENTS {
        let r = parse_statement(sql);
        println!(
            "| {stage} | {what} | {} |",
            if r.is_ok() { "可" } else { "不可" }
        );
        if r.is_ok() != *expected {
            mismatches.push(format!("{what}: {sql} => {r:?}"));
        }
    }
    for (stage, what, expr, expected) in EXPRESSIONS {
        let r = parse_expr(expr);
        println!(
            "| {stage} | {what} | {} |",
            if r.is_ok() { "可" } else { "不可" }
        );
        if r.is_ok() != *expected {
            mismatches.push(format!("{what}: {expr} => {r:?}"));
        }
    }
    assert!(mismatches.is_empty(), "{mismatches:#?}");
}
