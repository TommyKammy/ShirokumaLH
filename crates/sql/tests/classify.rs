//! 必要な能力の分類（計画11、仕様書 §9「必要な能力」）。
//!
//! 文の先頭の語ではなく、パースした結果（呼び出す関数を含む）で決まる。ビュー・SQL UDF・ポリシーの
//! 本体を展開した後の依存先まで合成する。分類のない関数は拒否する。

use std::collections::BTreeMap;

use shirokuma_contracts::capability::{Capabilities, Capability};
use shirokuma_core::error::ErrorCode;
use shirokuma_sql::classify::{Definition, Definitions, NameScope, NoDefinitions, Relation};
use shirokuma_sql::parse;

const R: Capabilities = Capabilities::READ;
const W: Capabilities = Capabilities::WRITE;
const A: Capabilities = Capabilities::ADMIN;
const E: Capabilities = Capabilities::EGRESS;

fn caps_with(sql: &str, defs: &dyn Definitions) -> Capabilities {
    parse(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"))
        .capabilities(defs, &scope())
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"))
}

fn caps(sql: &str) -> Capabilities {
    caps_with(sql, &NoDefinitions)
}

fn rejected(sql: &str, defs: &dyn Definitions) -> ErrorCode {
    match parse(sql) {
        Err(e) => e.code,
        Ok(a) => a.capabilities(defs, &scope()).expect_err(sql).code,
    }
}

fn scope() -> NameScope {
    NameScope {
        database: Some("DB".into()),
        schema: Some("S".into()),
    }
}

fn def(key: &str, text: &str) -> Definition {
    Definition {
        key: key.into(),
        text: text.into(),
        scope: scope(),
        redact: false,
    }
}

/// 名前（`DB.S.NAME` に補ったもの）で定義を引くテスト用の表。
#[derive(Default)]
struct Defs {
    views: BTreeMap<String, String>,
    tables: BTreeMap<String, Vec<String>>,
    functions: BTreeMap<String, String>,
}

fn full(scope: &NameScope, name: &[String]) -> String {
    match name {
        [o] => format!(
            "{}.{}.{o}",
            scope.database.clone().unwrap_or_default(),
            scope.schema.clone().unwrap_or_default()
        ),
        [s, o] => format!("{}.{s}.{o}", scope.database.clone().unwrap_or_default()),
        _ => name.join("."),
    }
}

impl Definitions for Defs {
    fn relation(&self, scope: &NameScope, name: &[String]) -> Relation {
        let key = full(scope, name);
        if let Some(v) = self.views.get(&key) {
            return Relation::View {
                definition: def(&key, v),
                policies: vec![],
            };
        }
        if let Some(p) = self.tables.get(&key) {
            return Relation::Table {
                policies: p
                    .iter()
                    .enumerate()
                    .map(|(i, b)| def(&format!("{key}#{i}"), b))
                    .collect(),
            };
        }
        Relation::Unknown
    }

    fn function(&self, scope: &NameScope, name: &[String]) -> Option<Definition> {
        let key = full(scope, name);
        self.functions.get(&key).map(|b| def(&key, b))
    }
}

#[test]
fn statements_by_parse_result() {
    assert_eq!(caps("SELECT 1"), R);
    assert_eq!(caps("SELECT a FROM t WHERE b > 1"), R);
    assert_eq!(caps("INSERT INTO t VALUES (1)"), W);
    assert_eq!(caps("INSERT INTO t SELECT * FROM u"), W.union(R));
    // 対象と同じテーブルを読む場合も読取を数える。
    assert_eq!(caps("INSERT INTO t SELECT * FROM t"), W.union(R));
    assert_eq!(caps("UPDATE t SET a = 1"), W.union(R));
    assert_eq!(caps("DELETE FROM t WHERE a = 1"), W.union(R));
    assert_eq!(caps("TRUNCATE TABLE t"), W);
    assert_eq!(caps("EXPLAIN SELECT 1"), R);
    assert_eq!(caps("EXPLAIN DELETE FROM t"), W.union(R));
    assert_eq!(caps("SHOW TABLES"), R);
    assert_eq!(caps("DESCRIBE TABLE t"), R);
    assert_eq!(caps("USE ROLE r"), R);
    assert_eq!(caps("SHOW GRANTS TO ROLE r"), R);
    assert_eq!(caps("SHOW REGISTRATIONS"), R);
    assert_eq!(caps("SHOW OPERATIONS"), R);
    assert_eq!(caps("SHOW PARAMETERS IN ACCOUNT"), R);
    assert_eq!(caps("ALTER SESSION SET TIMEZONE = 'UTC'"), R);
    assert_eq!(caps("CREATE USER u FROM REGISTRATION 'r'"), A);
    assert_eq!(caps("ALTER ACCOUNT SET TIMEZONE = 'UTC'"), A);
    assert_eq!(caps("CREATE TABLE t (a INT)"), A);
    assert_eq!(caps("GRANT SELECT ON TABLE t TO ROLE r"), A);
    assert_eq!(caps("DROP TABLE t"), A);
    assert_eq!(caps("CREATE VIEW v AS SELECT s.nextval"), A);
    assert_eq!(caps("COMMIT"), Capabilities::NONE);
}

#[test]
fn functions_decide_capabilities() {
    // `SELECT` でも、`NEXTVAL`（書込）・`SYSTEM$CANCEL_QUERY`（管理）・AIの関数（外部送信）を含めばその能力が要る。
    assert_eq!(caps("SELECT seq.NEXTVAL"), R.union(W));
    assert_eq!(caps("SELECT db.s.seq.nextval FROM t"), R.union(W));
    assert_eq!(caps("SELECT SYSTEM$CANCEL_QUERY('01a')"), R.union(A));
    assert_eq!(caps("SELECT AI_COMPLETE('model', note) FROM t"), R.union(E));
    assert_eq!(
        caps("SELECT snowflake.cortex.complete('m', 'p')"),
        R.union(E)
    );
    assert_eq!(
        caps("SELECT x FROM t WHERE x IN (SELECT ai_classify(y, ['a']) FROM u)"),
        R.union(E)
    );
    assert_eq!(caps("INSERT INTO t VALUES (s.nextval)"), W);
    // `a[0].nextval` はVARIANTのパス（JSONの参照）で、シーケンスではない。
    assert_eq!(caps("SELECT a[0].nextval FROM t"), R);
    assert_eq!(
        caps("SELECT COUNT(*), upper(a), CURRENT_ROLE() FROM t GROUP BY a"),
        R
    );
    assert_eq!(caps("SELECT * FROM TABLE(FLATTEN(input => x))"), R);
    // 分類のない関数は拒否する。
    assert_eq!(
        rejected("SELECT not_a_function(1)", &NoDefinitions),
        ErrorCode::ObjectNotFound
    );
    assert_eq!(
        rejected("SELECT SYSTEM$WHATEVER()", &NoDefinitions),
        ErrorCode::ObjectNotFound
    );
    assert_eq!(
        rejected("SELECT a.b.c.d()", &NoDefinitions),
        ErrorCode::ObjectNotFound
    );
    assert_eq!(
        rejected("UPDATE t SET a = mystery(a)", &NoDefinitions),
        ErrorCode::ObjectNotFound
    );
}

#[test]
fn ai_classify_array_construct_is_array_syntax() {
    assert_eq!(
        caps("SELECT AI_CLASSIFY(note, ARRAY_CONSTRUCT('a', 'b')) FROM t"),
        R.union(E)
    );
    assert_eq!(
        caps("SELECT AI_CLASSIFY(note, ARRAY_CONSTRUCT('a', NULL)) FROM t"),
        R.union(E)
    );
    assert_eq!(
        caps("SELECT AI_CLASSIFY(note, ARRAY_CONSTRUCT(NULL)) FROM t"),
        R.union(E)
    );
    // 子要素の能力・拒否は失わない。
    assert_eq!(
        caps("SELECT AI_CLASSIFY(note, ARRAY_CONSTRUCT('a', s.nextval)) FROM t"),
        R.union(E).union(W)
    );
    assert_eq!(
        rejected(
            "SELECT AI_CLASSIFY(note, ARRAY_CONSTRUCT('a', mystery(x))) FROM t",
            &NoDefinitions
        ),
        ErrorCode::ObjectNotFound
    );
    // AI_CLASSIFY の第2引数以外では通常の UDF のまま。
    assert_eq!(
        rejected("SELECT ARRAY_CONSTRUCT('a')", &NoDefinitions),
        ErrorCode::ObjectNotFound
    );
    assert_eq!(
        rejected(
            "SELECT AI_CLASSIFY(ARRAY_CONSTRUCT('a'), ARRAY_CONSTRUCT('b')) FROM t",
            &NoDefinitions
        ),
        ErrorCode::ObjectNotFound
    );
    assert_eq!(
        rejected(
            "SELECT AI_CLASSIFY(note, upper(ARRAY_CONSTRUCT('a'))) FROM t",
            &NoDefinitions
        ),
        ErrorCode::ObjectNotFound
    );
    assert_eq!(
        rejected(
            "SELECT AI_CLASSIFY(note, db.s.ARRAY_CONSTRUCT('a')) FROM t",
            &NoDefinitions
        ),
        ErrorCode::ObjectNotFound
    );
    let mut d = Defs::default();
    d.functions
        .insert("DB.S.ARRAY_CONSTRUCT".into(), "s.nextval".into());
    assert_eq!(caps_with("SELECT ARRAY_CONSTRUCT('a')", &d), R.union(W));
    assert_eq!(
        caps_with("SELECT AI_CLASSIFY(note, ARRAY_CONSTRUCT('a')) FROM t", &d),
        R.union(E)
    );
}

#[test]
fn views_udfs_and_policies_are_expanded() {
    let mut d = Defs::default();
    d.views
        .insert("DB.S.V_SEQ".into(), "SELECT seq.NEXTVAL AS id".into());
    d.views
        .insert("DB.S.V_OUTER".into(), "SELECT * FROM v_seq".into());
    d.views.insert(
        "DB.S.V_AI".into(),
        "SELECT AI_SENTIMENT(note) FROM db.s.notes".into(),
    );
    d.views
        .insert("DB.S.V_PLAIN".into(), "SELECT a FROM t".into());
    d.views
        .insert("DB.S.LOOP_A".into(), "SELECT * FROM loop_b".into());
    d.views
        .insert("DB.S.LOOP_B".into(), "SELECT * FROM loop_a".into());
    d.functions
        .insert("DB.S.NEXT_ID".into(), "seq.nextval + 0".into());
    d.functions.insert("DB.S.SHOUT".into(), "UPPER(x)".into());
    d.tables.insert(
        "DB.S.GUARDED".into(),
        vec!["EXISTS (SELECT 1 FROM mapping WHERE AI_FILTER(region))".into()],
    );
    d.tables.insert(
        "DB.S.PLAIN_POLICY".into(),
        vec!["CURRENT_ROLE() = 'ADMIN'".into()],
    );

    // 直接の呼び出しと、ビュー・UDF越しの呼び出しに、同じ分類が効く。
    assert_eq!(caps_with("SELECT * FROM v_seq", &d), R.union(W));
    assert_eq!(caps_with("SELECT * FROM v_outer", &d), R.union(W));
    assert_eq!(caps_with("SELECT * FROM DB.S.V_AI", &d), R.union(E));
    assert_eq!(caps_with("SELECT * FROM s.v_plain", &d), R);
    assert_eq!(caps_with("SELECT next_id()", &d), R.union(W));
    assert_eq!(caps_with("SELECT db.s.shout(a) FROM t", &d), R);
    // テーブルに掛かったポリシーの本体も合成する（書き込みの対象でも）。
    assert_eq!(caps_with("SELECT * FROM guarded", &d), R.union(E));
    assert_eq!(
        caps_with("INSERT INTO guarded VALUES (1)", &d),
        W.union(R).union(E)
    );
    assert_eq!(caps_with("SELECT * FROM plain_policy", &d), R);
    // 書き込み先のビューも展開する（実行は束縛で拒否する）。
    assert_eq!(
        caps_with("DELETE FROM t WHERE a IN (SELECT id FROM v_seq)", &d),
        R.union(W)
    );
    // 循環する定義は拒否する。
    assert_eq!(rejected("SELECT * FROM loop_a", &d), ErrorCode::SyntaxError);
}

#[test]
fn ai_and_vector_functions_are_classified_conservatively() {
    use shirokuma_core::ai::AiFunction;
    use shirokuma_core::vector::VectorFunction;

    // 仕様書 §9.14.2 の AI 関数はすべて外部送信。AI_SUMMARIZE も含む。
    assert_eq!(caps("SELECT AI_SUMMARIZE(note) FROM t"), R.union(E));
    for f in AiFunction::ALL {
        assert_eq!(
            caps(&format!("SELECT {}(x) FROM t", f.name())),
            R.union(E),
            "{}",
            f.name()
        );
    }
    // 分類のない AI_ 関数を読み取り扱いにしない（拒否する）。
    assert_eq!(
        rejected("SELECT AI_UNKNOWN_FUNCTION(x) FROM t", &NoDefinitions),
        ErrorCode::ObjectNotFound
    );
    // 純粋なベクトル演算は外部送信を伴わない読み取り。
    for f in VectorFunction::ALL {
        assert_eq!(
            caps(&format!("SELECT {}(a, b) FROM t", f.name())),
            R,
            "{}",
            f.name()
        );
    }
    // 推論の表関数は読み取り。スカラー呼び出しや不正な分類の引数は拒否する。
    assert_eq!(caps("SELECT * FROM TABLE(FORECAST(db.s.f, 14))"), R);
    assert_eq!(
        caps("SELECT * FROM TABLE(ANOMALY_DETECTION(db.s.a, 70, 123.5))"),
        R
    );
    assert_eq!(
        caps("SELECT * FROM TABLE(CLASSIFICATION(db.s.c, '[1.25,-0.5]'))"),
        R
    );
    assert_eq!(
        rejected(
            "SELECT * FROM TABLE(CLASSIFICATION(db.s.c, 1))",
            &NoDefinitions
        ),
        ErrorCode::InvalidParameterValue
    );
    for f in ["FORECAST", "ANOMALY_DETECTION", "CLASSIFICATION"] {
        assert_eq!(
            rejected(&format!("SELECT {f}(m, x) FROM t"), &NoDefinitions),
            ErrorCode::ObjectNotFound,
            "{f}"
        );
    }
}

#[test]
fn capability_sets() {
    let read_only = R;
    assert!(caps("SELECT 1").is_subset_of(read_only));
    assert!(!caps("SELECT s.nextval").is_subset_of(read_only));
    assert_eq!(caps("SELECT s.nextval").missing(read_only), W);
    assert_eq!(
        R.union(E).to_vec(),
        vec![Capability::Read, Capability::Egress]
    );
    assert_eq!(R.union(W).to_string(), "read,write");
    let json = serde_json::to_string(&R.union(A)).unwrap();
    assert_eq!(json, r#"["read","admin"]"#);
    let back: Capabilities = serde_json::from_str(&json).unwrap();
    assert_eq!(back, R.union(A));
}

#[test]
fn repeated_expansions_are_memoized() {
    // 各段が前の段のビューを2回参照する30段の鎖。展開を覚えなければ2^30回になる。
    let mut d = Defs::default();
    d.views
        .insert("DB.S.V0".into(), "SELECT s.nextval AS id".into());
    for i in 1..=30 {
        d.views.insert(
            format!("DB.S.V{i}"),
            format!(
                "SELECT a.id FROM v{p} a JOIN v{p} b ON a.id = b.id",
                p = i - 1
            ),
        );
    }
    let start = std::time::Instant::now();
    assert_eq!(caps_with("SELECT * FROM v30", &d), R.union(W));
    assert!(start.elapsed() < std::time::Duration::from_secs(2));
}

#[test]
fn later_ctes_do_not_hide_views_from_earlier_ctes() {
    let mut d = Defs::default();
    d.views
        .insert("DB.S.V".into(), "SELECT s.nextval AS id".into());
    // 先のCTEの本体の `v` はビュー（後のCTEの `v` はまだ見えない）。
    assert_eq!(
        caps_with(
            "WITH x AS (SELECT * FROM v), v AS (SELECT 1 AS id) SELECT * FROM x",
            &d
        ),
        R.union(W)
    );
    // 主の本体の `v` はCTE。
    assert_eq!(
        caps_with("WITH v AS (SELECT 1 AS id) SELECT * FROM v", &d),
        R
    );
}

#[test]
fn analytics_functions_keep_the_capabilities_of_their_arguments() {
    assert_eq!(
        caps("SELECT TRY_BASE64_DECODE_STRING(BASE64_ENCODE(v)) FROM t"),
        R
    );
    assert_eq!(
        caps("SELECT BASE64_DECODE_STRING(AI_COMPLETE('model', note)) FROM t"),
        R.union(E)
    );
    assert_eq!(
        caps(
            "SELECT COUNT_IF(TRY_TO_NUMBER(v, 10, 2) > 0), LAST_DAY(MAX(d)), SPLIT(MAX(s), ',') FROM t"
        ),
        R
    );
    assert_eq!(
        caps("SELECT COUNT_IF(x) OVER (ORDER BY y), TRY_TO_DECIMAL(s) FROM t"),
        R
    );
    assert_eq!(
        caps("SELECT SPLIT(AI_COMPLETE('model', note), ',') FROM t"),
        R.union(E)
    );
}
