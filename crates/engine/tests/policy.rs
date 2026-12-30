//! エンジン内のポリシー強制の契約テスト（段階0の計画04）。カタログを使わず、メモリ上の表で確かめる。
//!
//! fixture（仕様書 §8.2 の正本のテスト例に合わせる）:
//! - SALES.CORE.ORDERS(ID, REGION, EMAIL, SALARY): JAPAN と APAC の行が混ざる
//! - SALES.SEC.REGION_MAP(ROLE_NAME, REGION): ANALYST には JAPAN だけを許す（APAC は許さない）
//! - 行アクセスポリシー: OWNER_ROLE は全行、それ以外は REGION_MAP にある地域だけ
//! - マスク: EMAIL は PII_READER 以外 '***'、SALARY は PII_READER 以外 NULL

use std::sync::Arc;

use datafusion::arrow::array::{Array, AsArray, Int64Array, RecordBatch, StringArray};
use datafusion::arrow::datatypes::{DataType, Field, Int64Type, Schema};
use datafusion::datasource::MemTable;
use datafusion::logical_expr::LogicalPlan;
use datafusion::prelude::SessionContext;
use shirokuma_engine::SecurityContext;
use shirokuma_engine::barrier::Barrier;
use shirokuma_engine::error::{EngineError, ErrorCode};
use shirokuma_engine::explain::explain;
use shirokuma_engine::policy::{
    MaskSpec, Origin, PolicyArg, ResolvedPolicies, ResolvedTable, ResolvedView, RowAccessSpec,
    Scope, build_session,
};

fn orders_provider() -> Arc<MemTable> {
    let schema = Arc::new(Schema::new(vec![
        Field::new("ID", DataType::Int64, false),
        Field::new("REGION", DataType::Utf8, false),
        Field::new("EMAIL", DataType::Utf8, true),
        Field::new("SALARY", DataType::Int64, true),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(vec![1, 2, 3, 4])),
            Arc::new(StringArray::from(vec!["JAPAN", "APAC", "JAPAN", "APAC"])),
            Arc::new(StringArray::from(vec!["a@x", "b@x", "c@x", "d@x"])),
            Arc::new(Int64Array::from(vec![100, 200, 300, 0])),
        ],
    )
    .unwrap();
    Arc::new(MemTable::try_new(schema, vec![vec![batch]]).unwrap())
}

fn region_map_provider() -> Arc<MemTable> {
    let schema = Arc::new(Schema::new(vec![
        Field::new("ROLE_NAME", DataType::Utf8, false),
        Field::new("REGION", DataType::Utf8, false),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(StringArray::from(vec!["ANALYST", "OTHER"])),
            Arc::new(StringArray::from(vec!["JAPAN", "APAC"])),
        ],
    )
    .unwrap();
    Arc::new(MemTable::try_new(schema, vec![vec![batch]]).unwrap())
}

fn region_policy(visible: bool) -> RowAccessSpec {
    RowAccessSpec {
        policy: "SALES.SEC.REGION_POLICY".into(),
        body: "IS_ROLE_IN_SESSION('OWNER_ROLE') OR EXISTS (SELECT 1 FROM SALES.SEC.REGION_MAP m WHERE m.ROLE_NAME = CURRENT_ROLE() AND m.REGION = row_region)".into(),
        args: vec![PolicyArg {
            name: "row_region".into(),
            column: "REGION".into(),
        }],
        visible,
    }
}

fn masks(visible: bool) -> Vec<MaskSpec> {
    vec![
        MaskSpec {
            policy: "SALES.SEC.EMAIL_MASK".into(),
            column: "EMAIL".into(),
            body: "CASE WHEN IS_ROLE_IN_SESSION('PII_READER') THEN val ELSE '***' END".into(),
            args: vec![PolicyArg {
                name: "val".into(),
                column: "EMAIL".into(),
            }],
            visible,
        },
        MaskSpec {
            policy: "SALES.SEC.SALARY_MASK".into(),
            column: "SALARY".into(),
            body: "CASE WHEN IS_ROLE_IN_SESSION('PII_READER') THEN val ELSE NULL END".into(),
            args: vec![PolicyArg {
                name: "val".into(),
                column: "SALARY".into(),
            }],
            visible,
        },
    ]
}

fn region_map_table() -> ResolvedTable {
    ResolvedTable {
        name: "SALES.SEC.REGION_MAP".into(),
        provider: region_map_provider(),
        policies: ResolvedPolicies::none(),
        origin: Origin::Managed,
    }
}

fn orders_table(visible: bool) -> ResolvedTable {
    ResolvedTable {
        name: "SALES.CORE.ORDERS".into(),
        provider: orders_provider(),
        policies: ResolvedPolicies {
            row_access: Some(region_policy(visible)),
            masks: masks(visible),
            mapping: vec![region_map_table()],
            column_types: Vec::new(),
        },
        origin: Origin::Managed,
    }
}

fn analyst() -> SecurityContext {
    SecurityContext {
        ranges: Default::default(),
        sequences: Default::default(),
        functions: Default::default(),
        protected_function: false,
        formats: Default::default(),
        user: "ANALYST_U".into(),
        role: "ANALYST".into(),
        roles: vec!["ANALYST".into(), "PUBLIC".into()],
    }
}

fn owner() -> SecurityContext {
    SecurityContext {
        ranges: Default::default(),
        sequences: Default::default(),
        functions: Default::default(),
        protected_function: false,
        formats: Default::default(),
        user: "OWNER".into(),
        role: "OWNER_ROLE".into(),
        roles: vec!["OWNER_ROLE".into(), "PII_READER".into(), "PUBLIC".into()],
    }
}

async fn ctx_for(
    security: SecurityContext,
    visible: bool,
    views: Vec<ResolvedView>,
) -> SessionContext {
    build_session(
        security,
        Scope {
            tables: vec![orders_table(visible)],
            views,
        },
    )
    .await
    .unwrap()
}

async fn run(ctx: &SessionContext, sql: &str) -> Result<Vec<RecordBatch>, EngineError> {
    let df = ctx.sql(sql).await.map_err(EngineError::from)?;
    df.collect().await.map_err(EngineError::from)
}

fn ids(batches: &[RecordBatch]) -> Vec<i64> {
    let mut v: Vec<i64> = batches
        .iter()
        .flat_map(|b| b.column(0).as_primitive::<Int64Type>().values().to_vec())
        .collect();
    v.sort();
    v
}

fn strings(batches: &[RecordBatch], col: usize) -> Vec<Option<String>> {
    batches
        .iter()
        .flat_map(|b| {
            let a = datafusion::arrow::compute::cast(b.column(col), &DataType::Utf8).unwrap();
            let a = a.as_string::<i32>().clone();
            (0..a.len())
                .map(|i| (!a.is_null(i)).then(|| a.value(i).to_string()))
                .collect::<Vec<_>>()
        })
        .collect()
}

// ---- 行アクセス ----

#[tokio::test]
async fn only_allowed_regions_are_returned_from_a_mixed_table() {
    let ctx = ctx_for(analyst(), false, vec![]).await;
    let b = run(&ctx, "SELECT ID FROM SALES.CORE.ORDERS").await.unwrap();
    assert_eq!(ids(&b), vec![1, 3], "JAPAN の行だけ（APAC は許さない）");
    let ctx = ctx_for(owner(), true, vec![]).await;
    let b = run(&ctx, "SELECT ID FROM SALES.CORE.ORDERS").await.unwrap();
    assert_eq!(ids(&b), vec![1, 2, 3, 4]);
}

// ---- マスキング ----

#[tokio::test]
async fn masked_columns_return_masked_values_and_keep_their_types() {
    let ctx = ctx_for(analyst(), false, vec![]).await;
    let b = run(&ctx, "SELECT EMAIL, SALARY FROM SALES.CORE.ORDERS")
        .await
        .unwrap();
    assert_eq!(strings(&b, 0), vec![Some("***".into()), Some("***".into())]);
    assert_eq!(strings(&b, 1), vec![None, None]);
    assert_eq!(
        b[0].schema().field(1).data_type(),
        &DataType::Int64,
        "NULLを返すマスクでも列の型は変えない"
    );
    let ctx = ctx_for(owner(), true, vec![]).await;
    let b = run(&ctx, "SELECT EMAIL FROM SALES.CORE.ORDERS ORDER BY ID")
        .await
        .unwrap();
    assert_eq!(strings(&b, 0)[0], Some("a@x".into()));
}

#[tokio::test]
async fn where_and_group_by_on_masked_columns_see_masked_values() {
    let ctx = ctx_for(analyst(), false, vec![]).await;
    let b = run(&ctx, "SELECT ID FROM SALES.CORE.ORDERS WHERE EMAIL = 'a@x'")
        .await
        .unwrap();
    assert!(ids(&b).is_empty(), "生の値で比べられない");
    let b = run(&ctx, "SELECT ID FROM SALES.CORE.ORDERS WHERE SALARY > 150")
        .await
        .unwrap();
    assert!(ids(&b).is_empty());
    let b = run(
        &ctx,
        "SELECT EMAIL, COUNT(*) FROM SALES.CORE.ORDERS GROUP BY EMAIL",
    )
    .await
    .unwrap();
    assert_eq!(strings(&b, 0), vec![Some("***".into())]);
    let b = run(
        &ctx,
        "SELECT a.ID FROM SALES.CORE.ORDERS a JOIN SALES.CORE.ORDERS b ON a.EMAIL = b.EMAIL AND a.ID <> b.ID",
    )
    .await
    .unwrap();
    assert_eq!(
        ids(&b),
        vec![1, 3],
        "結合もマスク後の値（'***' 同士）で行う"
    );
}

// ---- 迂回 ----

fn plain_view(name: &str, sql: &str, secure: bool) -> ResolvedView {
    ResolvedView {
        name: name.into(),
        sql: sql.into(),
        secure,
        visible: false,
        tables: vec![orders_table(false)],
        views: vec![],
        row_access: None,
        column_types: Vec::new(),
        origin: Origin::Managed,
    }
}

#[tokio::test]
async fn views_ctes_and_subqueries_cannot_bypass_policies() {
    let views = vec![
        plain_view("SALES.CORE.V_ALL", "SELECT * FROM SALES.CORE.ORDERS", false),
        plain_view("SALES.CORE.SV_ALL", "SELECT * FROM SALES.CORE.ORDERS", true),
    ];
    let ctx = ctx_for(analyst(), false, views).await;
    for sql in [
        "SELECT ID, EMAIL FROM SALES.CORE.V_ALL",
        "SELECT ID, EMAIL FROM SALES.CORE.SV_ALL",
        "WITH c AS (SELECT * FROM SALES.CORE.ORDERS) SELECT ID, EMAIL FROM c",
        "SELECT ID, EMAIL FROM (SELECT * FROM (SELECT * FROM SALES.CORE.ORDERS) x) y",
        "SELECT ID, EMAIL FROM SALES.CORE.ORDERS WHERE ID IN (SELECT ID FROM SALES.CORE.V_ALL)",
    ] {
        let b = run(&ctx, sql).await.unwrap();
        assert_eq!(ids(&b), vec![1, 3], "{sql}");
        assert!(
            strings(&b, 1).iter().all(|e| e.as_deref() == Some("***")),
            "{sql}"
        );
    }
    // 生の表とマッピングテーブルは、利用者のSQLから名前で読めない。
    for sql in [
        "SELECT * FROM __shirokuma_raw",
        "SELECT * FROM SALES.SEC.REGION_MAP",
        "SELECT * FROM information_schema.tables",
    ] {
        assert!(run(&ctx, sql).await.is_err(), "{sql}");
    }
}

#[tokio::test]
async fn errors_cannot_be_used_to_probe_hidden_rows() {
    let views = vec![plain_view(
        "SALES.CORE.SV_ALL",
        "SELECT * FROM SALES.CORE.ORDERS",
        true,
    )];
    let ctx = ctx_for(analyst(), false, views).await;
    for sql in [
        // ゼロ除算: 見えない APAC の行で評価されれば、エラーで存在が分かってしまう。
        "SELECT ID FROM SALES.CORE.ORDERS WHERE 1 / (CASE WHEN REGION = 'APAC' THEN 0 ELSE 1 END) = 1",
        "SELECT ID FROM SALES.CORE.SV_ALL WHERE 1 / (CASE WHEN REGION = 'APAC' THEN 0 ELSE 1 END) = 1",
        // キャストのエラー。
        "SELECT ID FROM SALES.CORE.ORDERS WHERE CAST(CASE WHEN REGION = 'APAC' THEN 'x' ELSE '1' END AS BIGINT) = 1",
    ] {
        let b = run(&ctx, sql)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
        assert_eq!(ids(&b), vec![1, 3], "{sql}");
    }
    // 生の値に対するエラーも起きない: マスク前の SALARY = 0 の行（APAC、見えない）で割らない。
    let b = run(
        &ctx,
        "SELECT ID FROM SALES.CORE.ORDERS WHERE SALARY IS NULL OR 100 / SALARY > 0",
    )
    .await
    .unwrap();
    assert_eq!(ids(&b), vec![1, 3]);
}

// ---- Optimizer を通した後のプラン ----

fn below_barrier<'a>(plan: &'a LogicalPlan, out: &mut Vec<&'a LogicalPlan>, inside: bool) {
    let now_inside = inside || Barrier::of(plan).is_some();
    if inside {
        out.push(plan);
    }
    for i in plan.inputs() {
        below_barrier(i, out, now_inside);
    }
}

#[tokio::test]
async fn pushed_down_predicates_never_reference_raw_masked_columns() {
    let ctx = ctx_for(analyst(), false, vec![]).await;
    for sql in [
        "SELECT ID FROM SALES.CORE.ORDERS WHERE EMAIL = 'a@x'",
        "SELECT ID FROM SALES.CORE.ORDERS WHERE SALARY > 150 AND ID > 0",
        "SELECT ID FROM SALES.CORE.ORDERS WHERE EMAIL LIKE 'a%' ORDER BY ID LIMIT 1",
    ] {
        let df = ctx.sql(sql).await.unwrap();
        let optimized = ctx.state().optimize(df.logical_plan()).unwrap();
        let mut inside = Vec::new();
        below_barrier(&optimized, &mut inside, false);
        assert!(
            !inside.is_empty(),
            "{sql}: barrier がない\n{}",
            optimized.display_indent()
        );
        let text = format!("{}", optimized.display_indent());
        for node in inside {
            let line = format!("{}", node.display());
            // 利用者の条件（リテラル）は barrier より下へ行かない。
            for literal in ["a@x", "150", "a%"] {
                assert!(
                    !line.contains(literal),
                    "{sql}: 利用者の条件が barrier の下にある\n{text}"
                );
            }
            // 生のマスク列を参照する条件・スキャンのフィルタ（統計によるプルーニングの元）がない。
            match node {
                LogicalPlan::Filter(f) => {
                    let cols: Vec<String> = f
                        .predicate
                        .column_refs()
                        .iter()
                        .map(|c| c.name.clone())
                        .collect();
                    assert!(
                        !cols.iter().any(|c| c == "EMAIL" || c == "SALARY"),
                        "{sql}: barrier の下の条件がマスク列を参照する\n{text}"
                    );
                }
                LogicalPlan::TableScan(s) => {
                    assert!(
                        s.filters.is_empty(),
                        "{sql}: スキャンへ押し下げた条件がある\n{text}"
                    );
                }
                _ => {}
            }
        }
    }
}

// ---- EXPLAIN とプロファイル ----

async fn explain_lines(ctx: &SessionContext, sql: &str, analyze: bool) -> Vec<String> {
    let (_, batches) = explain(ctx, sql, analyze, None).await.unwrap();
    strings(&batches, 0).into_iter().flatten().collect()
}

#[tokio::test]
async fn explain_hides_the_inside_of_policies_from_non_owners() {
    let ctx = ctx_for(analyst(), false, vec![]).await;
    let lines = explain_lines(&ctx, "SELECT ID FROM SALES.CORE.ORDERS WHERE ID > 0", false).await;
    let text = lines.join("\n");
    assert!(text.contains("policy applied"), "{text}");
    for secret in [
        "REGION_MAP",
        "IS_ROLE_IN_SESSION",
        "__shirokuma_raw",
        "REGION_POLICY",
        "***",
    ] {
        assert!(!text.contains(secret), "{secret} が見える:\n{text}");
    }
    // 所有者には内側が見える（所有者は IS_ROLE_IN_SESSION('OWNER_ROLE') が定数の真なので、
    // 行アクセスの条件そのものはOptimizerが取り除く）。
    let ctx = ctx_for(owner(), true, vec![]).await;
    let text = explain_lines(&ctx, "SELECT ID FROM SALES.CORE.ORDERS", false)
        .await
        .join("\n");
    assert!(
        text.contains("REGION_POLICY") && text.contains("TableScan"),
        "{text}"
    );
}

#[tokio::test]
async fn profiles_do_not_show_row_counts_inside_the_barrier_to_non_owners() {
    let ctx = ctx_for(analyst(), false, vec![]).await;
    let lines = explain_lines(&ctx, "SELECT ID FROM SALES.CORE.ORDERS", true).await;
    let text = lines.join("\n");
    let barrier = lines
        .iter()
        .position(|l| l.contains("PolicyBarrierExec"))
        .expect(&text);
    assert!(lines[barrier].contains("policy applied"), "{text}");
    // barrier より下の行（スキャンした4行など）は出ない。
    let depth = lines[barrier].len() - lines[barrier].trim_start().len();
    for l in &lines[barrier + 1..] {
        let d = l.len() - l.trim_start().len();
        assert!(d <= depth, "barrier の内側が見える:\n{text}");
    }
    assert!(
        !text.contains("DataSourceExec"),
        "スキャンの演算子と行数が見える:\n{text}"
    );
    // 所有者のプロファイルには、内側の演算子が出る。
    let ctx = ctx_for(owner(), true, vec![]).await;
    let text = explain_lines(&ctx, "SELECT ID FROM SALES.CORE.ORDERS", true)
        .await
        .join("\n");
    assert!(text.contains("DataSourceExec"), "{text}");
}

// ---- ビュー ----

#[tokio::test]
async fn views_use_owner_access_but_invoker_policies() {
    // ビューの所有者向けの束縛にだけ ORDERS がある（利用者は ORDERS を直接読めない）。
    let views = vec![plain_view(
        "SALES.CORE.V_JAPAN",
        "SELECT ID, EMAIL FROM SALES.CORE.ORDERS",
        false,
    )];
    let ctx = build_session(
        analyst(),
        Scope {
            tables: vec![],
            views,
        },
    )
    .await
    .unwrap();
    let b = run(&ctx, "SELECT ID, EMAIL FROM SALES.CORE.V_JAPAN")
        .await
        .unwrap();
    assert_eq!(ids(&b), vec![1, 3], "ポリシーは実行者（ANALYST）で評価する");
    assert!(strings(&b, 1).iter().all(|e| e.as_deref() == Some("***")));
    assert!(
        run(&ctx, "SELECT * FROM SALES.CORE.ORDERS").await.is_err(),
        "definer の束縛は利用者に見えない"
    );
}

#[tokio::test]
async fn row_access_policies_on_views_wrap_the_whole_view_output() {
    let mut v = plain_view(
        "SALES.CORE.V_ALL",
        "SELECT ID, REGION FROM SALES.CORE.ORDERS",
        false,
    );
    // ビューの所有者は全行を見られるが、ビューに付けた行アクセスポリシーは ID >= 3 だけを通す。
    v.tables = vec![orders_table(false)];
    v.row_access = Some((
        RowAccessSpec {
            policy: "SALES.SEC.HIGH_ONLY".into(),
            body: "v_id >= 3".into(),
            args: vec![PolicyArg {
                name: "v_id".into(),
                column: "ID".into(),
            }],
            visible: false,
        },
        vec![],
    ));
    let ctx = build_session(
        analyst(),
        Scope {
            tables: vec![],
            views: vec![v],
        },
    )
    .await
    .unwrap();
    let b = run(&ctx, "SELECT ID FROM SALES.CORE.V_ALL").await.unwrap();
    assert_eq!(
        ids(&b),
        vec![3],
        "表のポリシー（JAPAN）とビューのポリシー（ID >= 3）の両方"
    );
}

#[tokio::test]
async fn policy_bodies_must_be_a_single_expression() {
    let mut t = orders_table(false);
    t.policies.row_access.as_mut().unwrap().body = "TRUE) OR (1 = 1".into();
    let r = build_session(
        analyst(),
        Scope {
            tables: vec![t],
            views: vec![],
        },
    )
    .await;
    assert_eq!(r.err().map(|e| e.code), Some(ErrorCode::SyntaxError));
}

#[tokio::test]
async fn policies_on_mapping_tables_are_also_evaluated_as_the_invoker() {
    // マッピングテーブル自身にも行アクセスポリシー（自分のロールの行だけ）があり、同じ実行者の文脈で評価される。
    let mut map = region_map_table();
    map.policies = ResolvedPolicies {
        row_access: Some(RowAccessSpec {
            policy: "SALES.SEC.MAP_SELF".into(),
            body: "m_role = CURRENT_ROLE()".into(),
            args: vec![PolicyArg {
                name: "m_role".into(),
                column: "ROLE_NAME".into(),
            }],
            visible: false,
        }),
        masks: vec![],
        mapping: vec![],
        column_types: Vec::new(),
    };
    let mut orders = orders_table(false);
    orders.policies.mapping = vec![map];
    let ctx = build_session(
        analyst(),
        Scope {
            tables: vec![orders],
            views: vec![],
        },
    )
    .await
    .unwrap();
    let b = run(&ctx, "SELECT ID FROM SALES.CORE.ORDERS").await.unwrap();
    assert_eq!(ids(&b), vec![1, 3]);
}

#[tokio::test]
async fn explain_hides_the_inside_of_secure_views_from_non_owners() {
    let mut v = plain_view(
        "SALES.CORE.SV_JAPAN",
        "SELECT ID FROM SALES.CORE.ORDERS WHERE REGION = 'JAPAN' AND ID < 100",
        true,
    );
    v.visible = false;
    let ctx = build_session(
        analyst(),
        Scope {
            tables: vec![],
            views: vec![v.clone()],
        },
    )
    .await
    .unwrap();
    let text = explain_lines(&ctx, "SELECT ID FROM SALES.CORE.SV_JAPAN", false)
        .await
        .join("\n");
    assert!(text.contains("policy applied"), "{text}");
    // 利用者が書いた参照名（SubqueryAlias）は出るが、ビューの中の条件と元の表は出ない。
    assert!(
        !text.contains("100") && !text.contains("ORDERS") && !text.contains("secure view"),
        "{text}"
    );
    // ビューの所有者には、ビューの内側（条件）が見える。
    v.visible = true;
    let ctx = build_session(
        analyst(),
        Scope {
            tables: vec![],
            views: vec![v],
        },
    )
    .await
    .unwrap();
    let text = explain_lines(&ctx, "SELECT ID FROM SALES.CORE.SV_JAPAN", false)
        .await
        .join("\n");
    assert!(text.contains("SV_JAPAN") && text.contains("100"), "{text}");
}

// ---- PR #5 のレビューで見つかった穴 ----

fn region_dependent_masks(region_first: bool) -> Vec<MaskSpec> {
    let region = MaskSpec {
        policy: "REGION_MASK".into(),
        column: "REGION".into(),
        body: "'PUBLIC'".into(),
        args: vec![PolicyArg {
            name: "val".into(),
            column: "REGION".into(),
        }],
        visible: false,
    };
    // 地域が 'PUBLIC' の行だけメールを見せる条件付きマスク（USING で REGION を受け取る）。
    let email = MaskSpec {
        policy: "EMAIL_BY_REGION".into(),
        column: "EMAIL".into(),
        body: "CASE WHEN r = 'PUBLIC' THEN val ELSE '***' END".into(),
        args: vec![
            PolicyArg {
                name: "val".into(),
                column: "EMAIL".into(),
            },
            PolicyArg {
                name: "r".into(),
                column: "REGION".into(),
            },
        ],
        visible: false,
    };
    if region_first {
        vec![region, email]
    } else {
        vec![email, region]
    }
}

#[tokio::test]
async fn every_mask_sees_the_original_values_regardless_of_order() {
    for region_first in [true, false] {
        let mut t = orders_table(false);
        t.policies.masks = region_dependent_masks(region_first);
        let ctx = build_session(
            analyst(),
            Scope {
                tables: vec![t],
                views: vec![],
            },
        )
        .await
        .unwrap();
        let b = run(&ctx, "SELECT ID, EMAIL, REGION FROM SALES.CORE.ORDERS")
            .await
            .unwrap();
        assert!(
            strings(&b, 1).iter().all(|e| e.as_deref() == Some("***")),
            "マスクの順序に関係なく、元の REGION（JAPAN）で判定する: region_first={region_first}"
        );
        assert!(
            strings(&b, 2)
                .iter()
                .all(|r| r.as_deref() == Some("PUBLIC"))
        );
    }
}

#[tokio::test]
async fn errors_inside_protected_objects_do_not_reveal_values() {
    let mut v = plain_view(
        "SALES.CORE.SV_CAST",
        "SELECT CAST(EMAIL AS BIGINT) AS X FROM SALES.CORE.ORDERS",
        true,
    );
    // ビューの所有者の束縛では、EMAIL をマスクしない（所有者は生の値を読める）。
    let mut t = orders_table(false);
    t.policies.masks.clear();
    v.tables = vec![t];
    let ctx = build_session(
        analyst(),
        Scope {
            tables: vec![],
            views: vec![v.clone()],
        },
    )
    .await
    .unwrap();
    let err = run(&ctx, "SELECT X FROM SALES.CORE.SV_CAST")
        .await
        .unwrap_err();
    assert!(
        err.message
            .contains(shirokuma_engine::barrier::REDACTED_ERROR),
        "{err}"
    );
    assert!(!err.message.contains("a@x") && !err.message.contains("c@x"));
    // ビューの所有者には詳しいエラーを返す。
    v.visible = true;
    let ctx = build_session(
        analyst(),
        Scope {
            tables: vec![],
            views: vec![v],
        },
    )
    .await
    .unwrap();
    let err = run(&ctx, "SELECT X FROM SALES.CORE.SV_CAST")
        .await
        .unwrap_err();
    assert!(
        !err.message
            .contains(shirokuma_engine::barrier::REDACTED_ERROR),
        "{err}"
    );
}

#[tokio::test]
async fn arithmetic_masks_keep_the_column_type_after_numeric_rules() {
    let mut t = orders_table(false);
    t.policies.masks = vec![MaskSpec {
        policy: "HALF".into(),
        column: "SALARY".into(),
        body: "val / 2".into(),
        args: vec![PolicyArg {
            name: "val".into(),
            column: "SALARY".into(),
        }],
        visible: false,
    }];
    let ctx = build_session(
        analyst(),
        Scope {
            tables: vec![t],
            views: vec![],
        },
    )
    .await
    .unwrap();
    let b = run(&ctx, "SELECT SALARY FROM SALES.CORE.ORDERS ORDER BY ID")
        .await
        .unwrap();
    assert_eq!(
        b[0].schema().field(0).data_type(),
        &DataType::Int64,
        "公開する列の型は変えない"
    );
    assert_eq!(b[0].column(0).as_primitive::<Int64Type>().value(0), 50);
}

#[tokio::test]
async fn planning_errors_of_secure_views_are_redacted_for_non_owners() {
    // 下の表の列が改名されて、ビューの定義が計画できなくなった状態。
    let mut v = plain_view(
        "SALES.CORE.SV_BROKEN",
        "SELECT SECRET_COLUMN FROM SALES.CORE.ORDERS",
        true,
    );
    let err = build_session(
        analyst(),
        Scope {
            tables: vec![],
            views: vec![v.clone()],
        },
    )
    .await
    .err()
    .unwrap();
    assert!(
        err.message
            .contains(shirokuma_engine::barrier::REDACTED_ERROR),
        "{err}"
    );
    assert!(
        !err.message.contains("SECRET_COLUMN") && !err.message.contains("ORDERS"),
        "{err}"
    );
    v.visible = true;
    let err = build_session(
        analyst(),
        Scope {
            tables: vec![],
            views: vec![v],
        },
    )
    .await
    .err()
    .unwrap();
    assert!(
        err.message.contains("SECRET_COLUMN"),
        "所有者には詳しいエラー: {err}"
    );
}

#[tokio::test]
async fn internal_mask_aliases_do_not_collide_with_real_columns() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("ID", DataType::Int64, false),
        Field::new("EMAIL", DataType::Utf8, true),
        Field::new("__shirokuma_mask_0", DataType::Utf8, true),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(vec![1])),
            Arc::new(StringArray::from(vec!["a@x"])),
            Arc::new(StringArray::from(vec!["real"])),
        ],
    )
    .unwrap();
    let t = ResolvedTable {
        name: "S.T".into(),
        provider: Arc::new(MemTable::try_new(schema, vec![vec![batch]]).unwrap()),
        policies: ResolvedPolicies {
            row_access: None,
            masks: vec![MaskSpec {
                policy: "M".into(),
                column: "EMAIL".into(),
                body: "'***'".into(),
                args: vec![PolicyArg {
                    name: "val".into(),
                    column: "EMAIL".into(),
                }],
                visible: false,
            }],
            mapping: vec![],
            column_types: Vec::new(),
        },
        origin: Origin::Managed,
    };
    let ctx = build_session(
        analyst(),
        Scope {
            tables: vec![t],
            views: vec![],
        },
    )
    .await
    .unwrap();
    let b = run(&ctx, "SELECT EMAIL, \"__shirokuma_mask_0\" FROM S.T")
        .await
        .unwrap();
    assert_eq!(strings(&b, 0), vec![Some("***".into())]);
    assert_eq!(strings(&b, 1), vec![Some("real".into())]);
}

#[tokio::test]
async fn analyze_reports_compute_for_visible_operators() {
    let ctx = ctx_for(owner(), true, vec![]).await;
    let text = explain_lines(
        &ctx,
        "SELECT ID, COUNT(*) FROM SALES.CORE.ORDERS GROUP BY ID",
        true,
    )
    .await
    .join("\n");
    assert!(
        text.contains("output_rows=") && text.contains("elapsed_compute_ns="),
        "{text}"
    );
}
