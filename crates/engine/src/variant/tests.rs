use super::rewrite::parse_expr_sql;
use super::*;

use crate::engine::{StreamBinding as EngineStreamBinding, ViewBinding as EngineViewBinding};
use datafusion::sql::sqlparser::ast;
use datafusion::sql::sqlparser::dialect::SnowflakeDialect;

#[test]
fn variant_json_preserves_numbers_and_rejects_duplicates() {
    let text = r#"{"n":9007199254740993,"d":12345678901234567890.123456789012345678901234567890,"s":"a\n\u0041"}"#;
    let out = canonicalize("VARIANT", text).unwrap();
    assert!(out.contains("9007199254740993"));
    assert!(out.contains("12345678901234567890.123456789012345678901234567890"));
    assert!(out.contains(r#""s":"a\nA""#));
    assert!(canonicalize("VARIANT", r#"{"a":1,"a":2}"#).is_err());
    assert!(canonicalize("VARIANT", r#"{"a":{"b":1,"b":2}}"#).is_err());
    assert!(canonicalize("OBJECT", "null").is_err());
    assert!(canonicalize("ARRAY", "[1,2]").is_ok());
    assert_eq!(canonicalize("VARIANT", "null").unwrap(), "null");
    assert!(canonicalize("VARIANT", "1e3").is_ok());
    assert!(canonicalize("VARIANT", ".5").is_err());
}

#[test]
fn paths_are_case_sensitive_and_flatten_handles_both_shapes() {
    let text = r#"{"user":{"name":"Ada"},"items":[10,20],"Mixed":1,"mixed":2}"#;
    let get = |p: &str| variant_get(text, p);
    assert_eq!(get(r#"["user","name"]"#), Some(r#""Ada""#.into()));
    assert_eq!(get(r#"["Mixed"]"#), Some("1".into()));
    assert_eq!(get(r#"["mixed"]"#), Some("2".into()));
    assert_eq!(get(r#"["MIXED"]"#), None);
    assert_eq!(get(r#"["items",5]"#), None);
    assert_eq!(get(r#"["user","name",0]"#), None);
    let rows = flatten_rows(r#"[10,20]"#, 0, false, false).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].index, Some(1));
    assert_eq!(rows[1].key, None);
    assert_eq!(rows[1].value, "20");
    let rows = flatten_rows(r#"{"a":1}"#, 3, false, false).unwrap();
    assert_eq!(rows[0].key.as_deref(), Some("a"));
    assert_eq!(rows[0].path, "['a']");
    assert_eq!(rows[0].index, None);
    assert_eq!(rows[0].seq, 3);
    for scalar in ["1", "\"x\"", "null", "[]", "{}"] {
        assert!(flatten_rows(scalar, 0, false, false).unwrap().is_empty());
    }
}

#[test]
fn casts_distinguish_json_null_from_sql_null() {
    assert_eq!(variant_as_varchar(r#""Ada""#), Some("Ada".into()));
    assert_eq!(variant_as_varchar("null"), None);
    assert_eq!(variant_as_bigint("10").unwrap(), Some(10));
    assert_eq!(variant_as_bigint("null").unwrap(), None);
    assert!(variant_as_bigint("\"10\"").is_err());
    assert_eq!(is_null_value("null"), Some(true));
    assert_eq!(is_null_value("0"), Some(false));
}

#[tokio::test]
async fn variant_sql_spec_examples_execute() {
    use datafusion::arrow::array::{Int64Array, RecordBatch, StringArray};
    use datafusion::arrow::datatypes::{DataType, Field, Schema};
    use datafusion::datasource::MemTable;

    let ctx = SessionContext::new();
    crate::variant::register(&ctx);
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("payload", DataType::Utf8, true),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(vec![1])),
            Arc::new(StringArray::from(vec![
                r#"{"user":{"name":"Ada"},"items":[10,20]}"#,
            ])),
        ],
    )
    .unwrap();
    ctx.register_table(
        "events",
        Arc::new(MemTable::try_new(schema, vec![vec![batch]]).unwrap()),
    )
    .unwrap();

    let run = |sql: &str| {
        let ctx = ctx.clone();
        let sql = sql.to_string();
        async move {
            let mut stmts = datafusion::sql::parser::DFParser::parse_sql_with_dialect(
                &sql,
                &SnowflakeDialect {},
            )
            .unwrap();
            let mut stmt = stmts.pop_front().unwrap();
            rewrite_statement(&mut stmt, &TypeCatalog::empty()).unwrap();
            let rewritten = match stmt {
                DFStatement::Statement(s) => s.to_string(),
                other => other.to_string(),
            };
            let batches = ctx.sql(&rewritten).await.unwrap().collect().await.unwrap();
            let out: Vec<Vec<Option<String>>> = batches
                .iter()
                .flat_map(|b| {
                    (0..b.num_rows()).map(|i| {
                        (0..b.num_columns())
                            .map(|c| {
                                if b.column(c).is_null(i) {
                                    None
                                } else if let Some(a) =
                                    b.column(c).as_any().downcast_ref::<StringArray>()
                                {
                                    Some(a.value(i).to_string())
                                } else if let Some(a) =
                                    b.column(c).as_any().downcast_ref::<Int64Array>()
                                {
                                    Some(a.value(i).to_string())
                                } else {
                                    Some("?".into())
                                }
                            })
                            .collect()
                    })
                })
                .collect();
            (rewritten, out)
        }
    };

    let (sql, rows) = run(
        "SELECT payload:user.name::VARCHAR AS name, payload:items[0]::BIGINT AS first FROM events",
    )
    .await;
    assert!(sql.contains("__lh_variant_get"), "{sql}");
    assert_eq!(rows, vec![vec![Some("Ada".into()), Some("10".into())]]);

    let (sql, rows) = run(
        "SELECT e.id, f.index, f.value FROM events e, LATERAL FLATTEN(INPUT => e.payload:items) f ORDER BY f.index",
    )
    .await;
    assert!(sql.contains("__lh_flatten_rows"), "{sql}");
    assert_eq!(
        rows,
        vec![
            vec![Some("1".into()), Some("0".into()), Some("10".into())],
            vec![Some("1".into()), Some("1".into()), Some("20".into())],
        ]
    );

    let (sql, rows) = run(
        "SELECT \"F\".\"SEQ\", \"F\".\"KEY\", \"F\".\"PATH\", \"F\".\"INDEX\", \"F\".\"VALUE\", \"F\".\"THIS\" FROM TABLE(FLATTEN(INPUT => PARSE_JSON('{\"a\":1}'))) AS \"F\"",
    )
    .await;
    assert!(sql.contains("UNNEST"), "{sql}");
    assert_eq!(
        rows,
        vec![vec![
            Some("0".into()),
            Some("a".into()),
            Some("['a']".into()),
            None,
            Some("1".into()),
            Some("{\"a\":1}".into()),
        ]]
    );
    for empty in ["[]", "{}", "1", "\"x\"", "null"] {
        let sql = format!(
            "SELECT \"F\".\"VALUE\" FROM TABLE(FLATTEN(INPUT => PARSE_JSON('{empty}'))) AS \"F\""
        );
        let (_, rows) = run(&sql).await;
        assert!(rows.is_empty(), "{empty}: {rows:?}");
    }
}

async fn run_rewritten(ctx: &SessionContext, sql: &str) -> Vec<Vec<Option<String>>> {
    use datafusion::arrow::array::{Int64Array, StringArray};
    let mut stmts =
        datafusion::sql::parser::DFParser::parse_sql_with_dialect(sql, &SnowflakeDialect {})
            .unwrap();
    let mut stmt = stmts.pop_front().unwrap();
    rewrite_statement(&mut stmt, &TypeCatalog::empty()).unwrap();
    let rewritten = match stmt {
        DFStatement::Statement(s) => s.to_string(),
        other => other.to_string(),
    };
    let batches = ctx.sql(&rewritten).await.unwrap().collect().await.unwrap();
    batches
        .iter()
        .flat_map(|b| {
            (0..b.num_rows()).map(|i| {
                (0..b.num_columns())
                    .map(|c| {
                        if b.column(c).is_null(i) {
                            None
                        } else if let Some(a) = b.column(c).as_any().downcast_ref::<StringArray>() {
                            Some(a.value(i).to_string())
                        } else if let Some(a) = b.column(c).as_any().downcast_ref::<Int64Array>() {
                            Some(a.value(i).to_string())
                        } else {
                            Some("?".into())
                        }
                    })
                    .collect()
            })
        })
        .collect()
}

#[tokio::test]
async fn variant_parse_json_and_casts_handle_null_precision_and_errors() {
    let ctx = SessionContext::new();
    register(&ctx);
    let q = |sql: &str| {
        let ctx = ctx.clone();
        let sql = sql.to_string();
        async move {
            let mut stmts = datafusion::sql::parser::DFParser::parse_sql_with_dialect(
                &sql,
                &SnowflakeDialect {},
            )
            .unwrap();
            let mut stmt = stmts.pop_front().unwrap();
            rewrite_statement(&mut stmt, &TypeCatalog::empty()).map_err(|e| e.to_string())?;
            let rewritten = match stmt {
                DFStatement::Statement(s) => s.to_string(),
                other => other.to_string(),
            };
            ctx.sql(&rewritten)
                .await
                .map_err(|e| e.to_string())?
                .collect()
                .await
                .map_err(|e| e.to_string())
        }
    };
    let text_hex = q("SELECT __lh_text_from_hex('6162') AS x").await.unwrap();
    let value = datafusion::arrow::compute::cast(text_hex[0].column(0), &DataType::Utf8)
        .unwrap()
        .as_any()
        .downcast_ref::<StringArray>()
        .unwrap()
        .value(0)
        .to_string();
    assert_eq!(value, "ab");
    for sql in [
        "SELECT PARSE_JSON(NULL) AS x",
        "SELECT PARSE_JSON('') AS x",
        "SELECT PARSE_JSON('   ') AS x",
        "SELECT PARSE_JSON('null') AS x",
        "SELECT PARSE_JSON('\"x\"') AS x",
        "SELECT PARSE_JSON('9007199254740993') AS x",
        "SELECT PARSE_JSON('12345678901234567890.123456789012345678901234567890') AS x",
        "SELECT PARSE_JSON('{\"big\":9007199254740993,\"dec\":12345678901234567890.123456789012345678901234567890}') AS x",
        "SELECT PARSE_JSON('{\"nil\":null,\"arr\":[10,20],\"Mixed\":1,\"mixed\":2,\"a b\":{\"c\":3},\"str\":\"a\\\\nb\"}') AS x",
    ] {
        q(sql).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    let combined = r#"VALUES (2, PARSE_JSON(NULL)), (3, PARSE_JSON('')), (4, PARSE_JSON('   ')), (5, PARSE_JSON('null')), (6, PARSE_JSON('"x"')), (7, PARSE_JSON('9007199254740993')), (8, PARSE_JSON('12345678901234567890.123456789012345678901234567890')), (9, PARSE_JSON('{"big":9007199254740993,"dec":12345678901234567890.123456789012345678901234567890}')), (10, PARSE_JSON('{"nil":null,"arr":[10,20],"Mixed":1,"mixed":2,"a b":{"c":3},"str":"a\\nb"}'))"#;
    q(combined)
        .await
        .unwrap_or_else(|e| panic!("combined values failed: {e}"));
    let cast = q("SELECT '{\"a\":1}'::VARIANT AS v")
        .await
        .unwrap_or_else(|e| panic!("variant cast: {e}"));
    let value = datafusion::arrow::compute::cast(cast[0].column(0), &DataType::Utf8)
        .unwrap()
        .as_any()
        .downcast_ref::<StringArray>()
        .unwrap()
        .value(0)
        .to_string();
    assert_eq!(value, r#"{"a":1}"#);
    assert!(q("SELECT 'null'::OBJECT AS v").await.is_err());
    assert!(q("SELECT PARSE_JSON('[1]'):[-1] AS v").await.is_err());
    assert!(q("SELECT PARSE_JSON('{bad') AS x").await.is_err());
    assert!(
        q("SELECT PARSE_JSON('{\"a\":1,\"a\":2}') AS x")
            .await
            .is_err()
    );
    let b = q("SELECT TRY_PARSE_JSON('{bad') AS x").await.unwrap();
    assert_eq!(b[0].column(0).null_count(), 1);
}

#[tokio::test]
async fn variant_masking_applies_to_paths_flatten_rows_and_this() {
    use crate::context::SecurityContext;
    use crate::policy::{
        MaskSpec, PolicyArg, ResolvedPolicies, ResolvedTable, RowAccessSpec, Scope, build_session,
    };
    use datafusion::arrow::array::{Int64Array, RecordBatch, StringArray};
    use datafusion::arrow::datatypes::{DataType, Field, Schema};
    use datafusion::datasource::MemTable;

    let schema = Arc::new(Schema::new(vec![
        Field::new("ID", DataType::Int64, false),
        Field::new("REGION", DataType::Utf8, false),
        Field::new("PAYLOAD", DataType::Utf8, true),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(vec![1, 2])),
            Arc::new(StringArray::from(vec!["JAPAN", "APAC"])),
            Arc::new(StringArray::from(vec![
                r#"{"user":{"name":"Ada"},"items":[10,20]}"#,
                r#"{"user":{"name":"Other"},"items":[30]}"#,
            ])),
        ],
    )
    .unwrap();
    let table = ResolvedTable {
        name: "DB.S.T".into(),
        provider: Arc::new(MemTable::try_new(schema, vec![vec![batch]]).unwrap()),
        policies: ResolvedPolicies {
            row_access: Some(RowAccessSpec {
                policy: "RAP".into(),
                body: "row_region = 'JAPAN'".into(),
                args: vec![PolicyArg {
                    name: "row_region".into(),
                    column: "REGION".into(),
                }],
                visible: false,
            }),
            masks: vec![MaskSpec {
                policy: "VM".into(),
                column: "PAYLOAD".into(),
                body: "CASE WHEN IS_ROLE_IN_SESSION('PII_READER') THEN val ELSE PARSE_JSON('{\"masked\":true,\"items\":[9]}') END".into(),
                args: vec![PolicyArg {
                    name: "val".into(),
                    column: "PAYLOAD".into(),
                }],
                visible: false,
            }],
            mapping: vec![],
            column_types: vec![
                ("ID".into(), "BIGINT".into()),
                ("REGION".into(), "VARCHAR".into()),
                ("PAYLOAD".into(), "VARIANT".into()),
            ],
        },
        origin: crate::policy::Origin::Managed,
    };
    let session = |role: &str, roles: Vec<&str>| SecurityContext {
        role: role.into(),
        roles: roles.into_iter().map(str::to_string).collect(),
        ..Default::default()
    };
    let restricted = build_session(
        session("ANALYST", vec!["ANALYST", "PUBLIC"]),
        Scope {
            tables: vec![table.clone()],
            views: vec![],
        },
    )
    .await
    .unwrap();
    let privileged = build_session(
        session("PII_READER", vec!["PII_READER", "PUBLIC"]),
        Scope {
            tables: vec![table],
            views: vec![],
        },
    )
    .await
    .unwrap();

    let rows = run_rewritten(
        &restricted,
        "SELECT \"P\".\"INDEX\", \"P\".\"VALUE\", \"P\".\"THIS\" FROM \"DB\".\"S\".\"T\" AS \"E\", LATERAL FLATTEN(INPUT => \"E\".\"PAYLOAD\":items) AS \"P\" ORDER BY \"P\".\"INDEX\"",
    )
    .await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][0].as_deref(), Some("0"));
    assert_eq!(rows[0][1].as_deref(), Some("9"));
    assert_eq!(rows[0][2].as_deref(), Some("[9]"));
    assert!(
        run_rewritten(
            &restricted,
            "SELECT \"E\".\"PAYLOAD\":user.name::VARCHAR AS \"N\" FROM \"DB\".\"S\".\"T\" AS \"E\"",
        )
        .await[0][0]
            .is_none()
    );
    let rows = run_rewritten(
        &privileged,
        "SELECT \"E\".\"PAYLOAD\":user.name::VARCHAR AS \"N\", \"E\".\"PAYLOAD\":items[0]::BIGINT AS \"I\" FROM \"DB\".\"S\".\"T\" AS \"E\"",
    )
    .await;
    assert_eq!(rows, vec![vec![Some("Ada".into()), Some("10".into())]]);
    let rows = run_rewritten(
        &privileged,
        "SELECT \"P\".\"INDEX\", \"P\".\"VALUE\" FROM \"DB\".\"S\".\"T\" AS \"E\", LATERAL FLATTEN(INPUT => \"E\".\"PAYLOAD\":items) AS \"P\" ORDER BY \"P\".\"INDEX\"",
    )
    .await;
    assert_eq!(
        rows,
        vec![
            vec![Some("0".into()), Some("10".into())],
            vec![Some("1".into()), Some("20".into())],
        ]
    );
}

fn column(name: &str, ty: &str) -> ColumnInfo {
    ColumnInfo {
        name: name.into(),
        logical_type: ty.into(),
    }
}

fn typed_catalog() -> TypeCatalog {
    let mut catalog = TypeCatalog::empty();
    catalog.tables.insert(
        "D.S.A".into(),
        vec![
            column("ID", "BIGINT"),
            column("N", "BIGINT"),
            column("V", "VARIANT"),
        ],
    );
    catalog.tables.insert(
        "D.S.B".into(),
        vec![
            column("N", "BIGINT"),
            column("V", "VARCHAR"),
            column("TXT", "VARCHAR"),
        ],
    );
    catalog
        .views
        .insert("D.S.VV".into(), vec![column("TXT", "VARCHAR")]);
    catalog
        .views
        .insert("D.S.VV2".into(), vec![column("V", "VARIANT")]);
    catalog
}

#[test]
fn casts_resolve_relations_derived_tables_ctes_views_and_to_json() {
    let catalog = typed_catalog();
    let rewrite =
        |sql: &str| rewrite_sql_typed(sql, &catalog).unwrap_or_else(|e| panic!("{sql}: {e}"));

    let sql = rewrite(
        "SELECT a.\"V\"::VARCHAR AS av, b.\"V\"::VARCHAR AS bv FROM \"D\".\"S\".\"A\" AS a JOIN \"D\".\"S\".\"B\" AS b ON a.\"N\" = b.\"N\"",
    );
    assert_eq!(sql.matches("__lh_variant_cast_varchar").count(), 1, "{sql}");

    let sql =
        rewrite("SELECT k::VARCHAR AS t FROM (SELECT \"V\":key AS k FROM \"D\".\"S\".\"A\") AS x");
    assert!(sql.contains("__lh_variant_cast_varchar"), "{sql}");
    let sql =
        rewrite("SELECT k::VARCHAR AS t FROM (SELECT \"V\" AS k FROM \"D\".\"S\".\"B\") AS x");
    assert!(!sql.contains("__lh_variant_cast_varchar"), "{sql}");
    let sql =
        rewrite("SELECT s::VARCHAR AS t FROM (SELECT 'null' AS s FROM \"D\".\"S\".\"A\") AS x");
    assert!(!sql.contains("__lh_variant_cast_varchar"), "{sql}");

    let sql = rewrite(
        "WITH c AS (SELECT \"V\":key AS k FROM \"D\".\"S\".\"A\") SELECT k::VARCHAR AS t FROM c",
    );
    assert!(sql.contains("__lh_variant_cast_varchar"), "{sql}");

    let sql = rewrite("SELECT TO_JSON(\"V\")::VARCHAR AS t FROM \"D\".\"S\".\"A\"");
    assert!(!sql.contains("__lh_variant_cast_varchar"), "{sql}");
    let sql = rewrite("SELECT \"TXT\"::VARCHAR AS t FROM \"D\".\"S\".\"VV\"");
    assert!(!sql.contains("__lh_variant_cast_varchar"), "{sql}");
    let sql = rewrite("SELECT \"V\"::VARCHAR AS t FROM \"D\".\"S\".\"VV2\"");
    assert!(sql.contains("__lh_variant_cast_varchar"), "{sql}");
    let sql = rewrite("SELECT \"V\"::VARCHAR AS t FROM \"D\".\"S\".\"A\"");
    assert!(sql.contains("__lh_variant_cast_varchar"), "{sql}");
    let sql = rewrite("SELECT CAST('[1,2]' AS ARRAY) AS a");
    assert!(sql.contains("__lh_variant_cast_array"), "{sql}");

    for sql in [
        "SELECT CAST(1 AS VARIANT(1))",
        "SELECT CAST(1 AS OBJECT(1))",
    ] {
        let error = rewrite_sql_typed(sql, &catalog).unwrap_err();
        assert!(
            error.message.contains("invalid type"),
            "{sql}: {}",
            error.message
        );
    }
    assert!(rewrite_sql_typed("SELECT CAST(1 AS ARRAY(3))", &catalog).is_err());
}

#[test]
fn query_columns_propagates_variant_types_through_derived_tables_and_ctes() {
    let catalog = typed_catalog();
    let columns = |sql: &str| {
        let mut stmt = crate::engine::parse_one(sql).unwrap();
        let DFStatement::Statement(s) = &mut stmt else {
            panic!("expected statement");
        };
        let ast::Statement::Query(q) = s.as_mut() else {
            panic!("expected query");
        };
        query_columns(q, &catalog).unwrap()
    };
    let cols = columns(
        "WITH c AS (SELECT \"V\" AS k, TO_JSON(\"V\") AS t FROM \"D\".\"S\".\"A\") \
         SELECT k, k AS k2, t FROM c",
    );
    assert_eq!(
        cols.iter()
            .map(|c| (c.name.as_str(), c.logical_type.as_str()))
            .collect::<Vec<_>>(),
        [("k", "VARIANT"), ("k2", "VARIANT"), ("t", "VARCHAR")]
    );
    let cols = columns("SELECT k FROM (SELECT \"V\"::VARCHAR AS k FROM \"D\".\"S\".\"A\") AS x");
    assert_eq!(cols.len(), 1);
    assert_eq!(cols[0].logical_type, "VARCHAR");
}

async fn run_catalog(
    ctx: &SessionContext,
    catalog: &TypeCatalog,
    sql: &str,
) -> (String, Vec<String>, Vec<Vec<Option<String>>>) {
    run_catalog_result(ctx, catalog, sql).await.unwrap()
}

#[tokio::test]
async fn flatten_hides_internal_columns_and_computes_this_only_when_referenced() {
    use crate::context::SecurityContext;
    use datafusion::arrow::array::{Int64Array, RecordBatch, StringArray};
    use datafusion::arrow::datatypes::{DataType, Field, Schema as ArrowSchema};
    use datafusion::datasource::MemTable;

    let schema = Arc::new(ArrowSchema::new(vec![
        Field::new("ID", DataType::Int64, false),
        Field::new("PAYLOAD", DataType::Utf8, true),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(vec![1])),
            Arc::new(StringArray::from(vec![
                r#"{"user":{"name":"Ada"},"items":[10,20]}"#,
            ])),
        ],
    )
    .unwrap();
    let ctx = crate::engine::base_session(&SecurityContext::default());
    crate::engine::register_provider(
        &ctx,
        "D.S.A",
        Arc::new(MemTable::try_new(schema, vec![vec![batch]]).unwrap()),
    )
    .unwrap();
    let catalog = TypeCatalog::empty();
    let catalog = {
        let mut c = catalog;
        c.tables.insert(
            "D.S.A".into(),
            vec![column("ID", "BIGINT"), column("PAYLOAD", "VARIANT")],
        );
        c
    };
    let payload = r#"{"user":{"name":"Ada"},"items":[10,20]}"#;
    let expected_star = vec![
        vec![
            Some("1".into()),
            Some(payload.into()),
            Some("0".into()),
            None,
            Some("[0]".into()),
            Some("0".into()),
            Some("10".into()),
            Some("[10,20]".into()),
        ],
        vec![
            Some("1".into()),
            Some(payload.into()),
            Some("0".into()),
            None,
            Some("[1]".into()),
            Some("1".into()),
            Some("20".into()),
            Some("[10,20]".into()),
        ],
    ];
    let query = "SELECT * FROM \"D\".\"S\".\"A\" AS \"E\", LATERAL FLATTEN(INPUT => \"E\".\"PAYLOAD\":items) AS \"F\" ORDER BY \"F\".\"INDEX\"";
    let (_, fields, rows) = run_catalog(&ctx, &catalog, query).await;
    assert_eq!(
        fields,
        [
            "ID", "PAYLOAD", "SEQ", "KEY", "PATH", "INDEX", "VALUE", "THIS"
        ]
    );
    assert_eq!(rows, expected_star);

    let (_, fields, rows) = run_catalog(
        &ctx,
        &catalog,
        "SELECT \"E\".* FROM \"D\".\"S\".\"A\" AS \"E\", LATERAL FLATTEN(INPUT => \"E\".\"PAYLOAD\":items) AS \"F\" ORDER BY \"F\".\"INDEX\"",
    )
    .await;
    assert_eq!(fields, ["ID", "PAYLOAD"]);
    assert_eq!(
        rows,
        vec![
            vec![Some("1".into()), Some(payload.into())],
            vec![Some("1".into()), Some(payload.into())],
        ]
    );
    let (_, fields, rows) = run_catalog(
        &ctx,
        &catalog,
        "SELECT \"F\".* FROM \"D\".\"S\".\"A\" AS \"E\", LATERAL FLATTEN(INPUT => \"E\".\"PAYLOAD\":items) AS \"F\" ORDER BY \"F\".\"INDEX\"",
    )
    .await;
    assert_eq!(fields, ["SEQ", "KEY", "PATH", "INDEX", "VALUE", "THIS"]);
    assert_eq!(
        rows,
        vec![
            vec![
                Some("0".into()),
                None,
                Some("[0]".into()),
                Some("0".into()),
                Some("10".into()),
                Some("[10,20]".into()),
            ],
            vec![
                Some("0".into()),
                None,
                Some("[1]".into()),
                Some("1".into()),
                Some("20".into()),
                Some("[10,20]".into()),
            ],
        ]
    );

    let (_, fields, rows) = run_catalog(
        &ctx,
        &catalog,
        "WITH c AS (SELECT \"ID\", \"PAYLOAD\" FROM \"D\".\"S\".\"A\") \
         SELECT * FROM c, LATERAL FLATTEN(INPUT => c.\"PAYLOAD\":items) AS \"F\" ORDER BY \"F\".\"INDEX\"",
    )
    .await;
    assert_eq!(
        fields,
        [
            "ID", "PAYLOAD", "SEQ", "KEY", "PATH", "INDEX", "VALUE", "THIS"
        ]
    );
    assert_eq!(rows, expected_star);
    let (_, fields, rows) = run_catalog(
        &ctx,
        &catalog,
        "SELECT * FROM (SELECT \"ID\", \"PAYLOAD\" FROM \"D\".\"S\".\"A\") AS d, \
         LATERAL FLATTEN(INPUT => d.\"PAYLOAD\":items) AS \"F\" ORDER BY \"F\".\"INDEX\"",
    )
    .await;
    assert_eq!(
        fields,
        [
            "ID", "PAYLOAD", "SEQ", "KEY", "PATH", "INDEX", "VALUE", "THIS"
        ]
    );
    assert_eq!(rows, expected_star);

    let (sql, _, _) = run_catalog(
        &ctx,
        &catalog,
        "SELECT \"F\".\"KEY\", \"F\".\"VALUE\" FROM \"D\".\"S\".\"A\" AS \"E\", LATERAL FLATTEN(INPUT => \"E\".\"PAYLOAD\":items) AS \"F\"",
    )
    .await;
    assert!(!sql.contains("__lh_flat_this"), "{sql}");
    let (sql, _, _) = run_catalog(
        &ctx,
        &catalog,
        "SELECT \"F\".\"THIS\" FROM \"D\".\"S\".\"A\" AS \"E\", LATERAL FLATTEN(INPUT => \"E\".\"PAYLOAD\":items) AS \"F\"",
    )
    .await;
    assert!(sql.contains("__lh_flat_this"), "{sql}");
}

#[tokio::test]
async fn flatten_rejects_joined_base_and_preserves_normal_and_derived_joins() {
    let rows = vec![
        (1, Some(r#"{"items":[10,20]}"#)),
        (2, Some(r#"{"items":[30]}"#)),
    ];
    let (ctx, catalog) = session_with_payload_rows(rows);
    for sql in [
        r#"SELECT *
           FROM "D"."S"."T" AS "E"
           JOIN "D"."S"."T" AS "G" ON "E"."ID" = "G"."ID",
                LATERAL FLATTEN(INPUT => "E"."PAYLOAD":items) AS "F""#,
        r#"SELECT "E"."ID", "G"."ID" AS "GID"
           FROM "D"."S"."T" AS "E"
           JOIN "D"."S"."T" AS "G" ON "E"."ID" = "G"."ID",
                LATERAL FLATTEN(INPUT => "E"."PAYLOAD":items) AS "F""#,
        r#"SELECT *
           FROM ("D"."S"."T" AS "E"
                 JOIN "D"."S"."T" AS "G" ON "E"."ID" = "G"."ID") AS "J",
                LATERAL FLATTEN(INPUT => "J"."PAYLOAD":items) AS "F""#,
    ] {
        let err = catalog_error(&ctx, &catalog, sql).await;
        assert!(
            err.contains("Joined LATERAL FLATTEN is not supported")
                && err.contains("FEATURE_NOT_SUPPORTED"),
            "{sql}: {err}"
        );
    }

    let (_, fields, actual) = run_catalog_result(
        &ctx,
        &catalog,
        r#"SELECT "E"."ID", "G"."PAYLOAD"
           FROM "D"."S"."T" AS "E"
           JOIN "D"."S"."T" AS "G" ON "E"."ID" = "G"."ID"
           ORDER BY "E"."ID""#,
    )
    .await
    .unwrap();
    assert_eq!(fields, ["ID", "PAYLOAD"]);
    assert_eq!(
        actual,
        vec![
            expected_row(&[Some("1"), Some(r#"{"items":[10,20]}"#)]),
            expected_row(&[Some("2"), Some(r#"{"items":[30]}"#)]),
        ]
    );

    let (_, fields, actual) = run_catalog_result(
        &ctx,
        &catalog,
        r#"SELECT "D"."ID", "F"."INDEX" AS "INDEX", "F"."VALUE" AS "VALUE"
           FROM (SELECT "E"."ID", "E"."PAYLOAD"
                 FROM "D"."S"."T" AS "E"
                 JOIN "D"."S"."T" AS "G" ON "E"."ID" = "G"."ID") AS "D",
                LATERAL FLATTEN(INPUT => "D"."PAYLOAD":items) AS "F"
           ORDER BY "D"."ID", "F"."INDEX""#,
    )
    .await
    .unwrap();
    assert_eq!(fields, ["ID", "INDEX", "VALUE"]);
    assert_eq!(
        actual,
        vec![
            expected_row(&[Some("1"), Some("0"), Some("10")]),
            expected_row(&[Some("1"), Some("1"), Some("20")]),
            expected_row(&[Some("2"), Some("0"), Some("30")]),
        ]
    );
}

fn test_binding(name: &str, columns: &[(&str, &str)]) -> EngineBinding {
    let mut binding = EngineBinding::table(name, "NS", "T");
    binding.column_types = columns
        .iter()
        .map(|(name, ty)| (name.to_string(), ty.to_string()))
        .collect();
    binding
}

fn test_view(name: &str, sql: &str, columns: &[(&str, &str)]) -> EngineViewBinding {
    EngineViewBinding {
        saved: None,
        metadata: None,
        name: name.into(),
        sql: sql.into(),
        secure: false,
        visible: true,
        bindings: Vec::new(),
        views: Vec::new(),
        column_types: columns
            .iter()
            .map(|(name, ty)| (name.to_string(), ty.to_string()))
            .collect(),
        row_access: None,
        row_access_mapping: Vec::new(),
    }
}

fn test_stream(name: &str, source: EngineBinding) -> EngineStreamBinding {
    EngineStreamBinding {
        name: name.into(),
        stream_id: "00000000000000000000000000000001".into(),
        source: Box::new(source),
        source_table_uuid: "00000000-0000-0000-0000-000000000001".into(),
        start_snapshot: None,
        end_fixed: false,
        end_snapshot: None,
        append_only: false,
        from: true,
    }
}

#[tokio::test]
async fn stream_type_catalog_casts_source_columns_and_reads_metadata_types() {
    use crate::context::SecurityContext;
    use datafusion::arrow::array::{Int64Array, RecordBatch, StringArray};
    use datafusion::arrow::datatypes::{DataType, Field, Schema};
    use datafusion::datasource::MemTable;

    let source = test_binding(
        "D.S.SRC",
        &[("ID", "BIGINT"), ("P", "VARIANT"), ("TXT", "VARCHAR")],
    );
    let catalog = TypeCatalog::from_scope_with_streams(&[], &[], &[test_stream("D.S.S", source)]);
    let columns = catalog
        .lookup(&["D".into(), "S".into(), "S".into()])
        .unwrap();
    assert_eq!(
        columns
            .iter()
            .map(|c| (c.name.as_str(), c.logical_type.as_str()))
            .collect::<Vec<_>>(),
        [
            ("ID", "BIGINT"),
            ("P", "VARIANT"),
            ("TXT", "VARCHAR"),
            ("METADATA$ACTION", "VARCHAR"),
            ("METADATA$ISUPDATE", "BOOLEAN"),
            ("METADATA$ROW_ID", "VARCHAR"),
        ]
    );
    let sql = rewrite_sql_typed(
        "INSERT INTO \"D\".\"S\".\"DST\" SELECT \"P\"::VARCHAR FROM \"D\".\"S\".\"S\"",
        &catalog,
    )
    .unwrap();
    assert!(
        sql.contains("__lh_variant_cast_varchar"),
        "stream source cast was not typed: {sql}"
    );

    let schema = Arc::new(Schema::new(vec![
        Field::new("ID", DataType::Int64, false),
        Field::new("P", DataType::Utf8, true),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(vec![1, 2, 3])),
            Arc::new(StringArray::from(vec![
                Some("\"abc\""),
                Some("null"),
                Some("123"),
            ])),
        ],
    )
    .unwrap();
    let ctx = crate::engine::base_session(&SecurityContext::default());
    crate::engine::register_provider(
        &ctx,
        "D.S.S",
        Arc::new(MemTable::try_new(schema, vec![vec![batch]]).unwrap()),
    )
    .unwrap();
    let (rewritten, _, rows) = run_catalog(
        &ctx,
        &catalog,
        "SELECT \"ID\", \"P\"::VARCHAR FROM \"D\".\"S\".\"S\" ORDER BY \"ID\"",
    )
    .await;
    assert!(
        rewritten.contains("__lh_variant_cast_varchar"),
        "{rewritten}"
    );
    assert_eq!(
        rows,
        vec![
            vec![Some("1".into()), Some("abc".into())],
            vec![Some("2".into()), None],
            vec![Some("3".into()), Some("123".into())],
        ]
    );
}

#[test]
fn case_and_coalesce_common_semistructured_type_drives_casts() {
    let catalog = typed_catalog();
    let rewrite =
        |sql: &str| rewrite_sql_typed(sql, &catalog).unwrap_or_else(|e| panic!("{sql}: {e}"));

    for sql in [
        "SELECT CASE WHEN \"ID\" = 1 THEN \"V\" ELSE \"V\" END::VARCHAR FROM \"D\".\"S\".\"A\"",
        "SELECT COALESCE(\"V\", \"V\")::VARCHAR FROM \"D\".\"S\".\"A\"",
        "SELECT CASE WHEN \"ID\" = 1 THEN \"V\" ELSE NULL END::VARCHAR FROM \"D\".\"S\".\"A\"",
        "SELECT COALESCE(\"V\", NULL)::VARCHAR FROM \"D\".\"S\".\"A\"",
        "SELECT COALESCE(CASE WHEN \"ID\" = 1 THEN \"V\" ELSE NULL END, NULL)::VARCHAR FROM \"D\".\"S\".\"A\"",
    ] {
        let out = rewrite(sql);
        assert!(out.contains("__lh_variant_cast_varchar"), "{sql}: {out}");
    }
    for sql in [
        "SELECT CASE WHEN \"ID\" = 1 THEN \"V\" ELSE \"V\" END::BIGINT FROM \"D\".\"S\".\"A\"",
        "SELECT COALESCE(\"V\", NULL)::BIGINT FROM \"D\".\"S\".\"A\"",
        "SELECT CASE WHEN \"ID\" = 1 THEN COALESCE(\"V\", NULL) ELSE NULL END::BIGINT FROM \"D\".\"S\".\"A\"",
        "SELECT k::BIGINT FROM (SELECT COALESCE(\"V\", \"V\") AS k FROM \"D\".\"S\".\"A\") x",
    ] {
        let out = rewrite(sql);
        assert!(out.contains("__lh_variant_cast_bigint"), "{sql}: {out}");
    }

    // Ordinary VARCHAR and mixed VARCHAR/VARIANT branches keep ordinary casts.
    let ordinary = rewrite(
        "SELECT CASE WHEN \"N\" = 1 THEN \"V\" ELSE \"V\" END::VARCHAR, COALESCE(\"V\", \"TXT\")::VARCHAR FROM \"D\".\"S\".\"B\"",
    );
    assert!(
        !ordinary.contains("__lh_variant_cast_varchar"),
        "{ordinary}"
    );
    for sql in [
        "SELECT CASE WHEN a.\"ID\" = 1 THEN a.\"V\" ELSE b.\"V\" END::VARCHAR FROM \"D\".\"S\".\"A\" a JOIN \"D\".\"S\".\"B\" b ON a.\"N\" = b.\"N\"",
        "SELECT COALESCE(a.\"V\", b.\"V\")::VARCHAR FROM \"D\".\"S\".\"A\" a JOIN \"D\".\"S\".\"B\" b ON a.\"N\" = b.\"N\"",
    ] {
        let out = rewrite(sql);
        assert!(!out.contains("__lh_variant_cast_varchar"), "{sql}: {out}");
    }

    let mut expr = parse_expr_sql("\"VAL\"::VARCHAR <> 'abc'").unwrap();
    rewrite_expr_typed(&mut expr, &[("VAL".into(), "VARIANT".into())]).unwrap();
    assert!(expr.to_string().contains("__lh_variant_cast_varchar"));
    let mut ordinary = parse_expr_sql("\"VAL\"::VARCHAR <> 'abc'").unwrap();
    rewrite_expr_typed(&mut ordinary, &[("VAL".into(), "VARCHAR".into())]).unwrap();
    assert!(!ordinary.to_string().contains("__lh_variant_cast_varchar"));
}

#[tokio::test]
async fn case_and_coalesce_variant_casts_execute_with_sql_null_branches() {
    use crate::context::SecurityContext;
    use datafusion::arrow::array::{Int64Array, RecordBatch, StringArray};
    use datafusion::arrow::datatypes::{DataType, Field, Schema};
    use datafusion::datasource::MemTable;

    let mut catalog = TypeCatalog::empty();
    catalog.tables.insert(
        "D.S.A".into(),
        vec![column("ID", "BIGINT"), column("V", "VARIANT")],
    );
    let schema = Arc::new(Schema::new(vec![
        Field::new("ID", DataType::Int64, false),
        Field::new("V", DataType::Utf8, true),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(vec![1, 2, 3, 4, 5])),
            Arc::new(StringArray::from(vec![
                Some("\"abc\""),
                Some("null"),
                None,
                Some("10"),
                Some("\"keep\""),
            ])),
        ],
    )
    .unwrap();
    let ctx = crate::engine::base_session(&SecurityContext::default());
    crate::engine::register_provider(
        &ctx,
        "D.S.A",
        Arc::new(MemTable::try_new(schema, vec![vec![batch]]).unwrap()),
    )
    .unwrap();
    let rows = |batches: Vec<RecordBatch>| {
        batches
            .iter()
            .flat_map(|b| {
                (0..b.num_rows()).map(|i| {
                    (0..b.num_columns())
                        .map(|c| {
                            if b.column(c).is_null(i) {
                                None
                            } else {
                                Some(
                                    datafusion::arrow::util::display::array_value_to_string(
                                        b.column(c),
                                        i,
                                    )
                                    .unwrap(),
                                )
                            }
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect::<Vec<_>>()
    };
    for expr in [
        "CASE WHEN \"ID\" = 1 THEN \"V\" ELSE \"V\" END",
        "COALESCE(\"V\", \"V\")",
        "COALESCE(CASE WHEN \"ID\" = 1 THEN \"V\" ELSE NULL END, \"V\")",
    ] {
        let mut stmt = crate::engine::parse_one(&format!(
            "SELECT \"ID\", {expr}::VARCHAR AS X FROM \"D\".\"S\".\"A\" ORDER BY \"ID\""
        ))
        .unwrap();
        rewrite_statement(&mut stmt, &catalog).unwrap();
        let DFStatement::Statement(s) = stmt else {
            panic!("expected statement");
        };
        let batches = ctx
            .sql(&s.to_string())
            .await
            .unwrap()
            .collect()
            .await
            .unwrap();
        assert_eq!(
            rows(batches),
            vec![
                vec![Some("1".into()), Some("abc".into())],
                vec![Some("2".into()), None],
                vec![Some("3".into()), None],
                vec![Some("4".into()), Some("10".into())],
                vec![Some("5".into()), Some("keep".into())],
            ],
            "{expr}"
        );
    }
    let mut stmt = crate::engine::parse_one(
        "SELECT \"ID\", CASE WHEN \"ID\" = 4 THEN \"V\" ELSE \"V\" END::BIGINT AS X \
         FROM \"D\".\"S\".\"A\" WHERE \"ID\" IN (2, 3, 4) ORDER BY \"ID\"",
    )
    .unwrap();
    rewrite_statement(&mut stmt, &catalog).unwrap();
    let DFStatement::Statement(s) = stmt else {
        panic!("expected statement");
    };
    let batches = ctx
        .sql(&s.to_string())
        .await
        .unwrap()
        .collect()
        .await
        .unwrap();
    assert_eq!(
        rows(batches),
        vec![
            vec![Some("2".into()), None],
            vec![Some("3".into()), None],
            vec![Some("4".into()), Some("10".into())],
        ]
    );
}

#[test]
fn query_columns_and_view_outputs_keep_common_semistructured_type() {
    let catalog = typed_catalog();
    let columns = |sql: &str| {
        let mut stmt = crate::engine::parse_one(sql).unwrap();
        let DFStatement::Statement(s) = &mut stmt else {
            panic!("expected statement");
        };
        let ast::Statement::Query(q) = s.as_mut() else {
            panic!("expected query");
        };
        query_columns(q, &catalog).unwrap()
    };
    let cols = columns(
        "SELECT CASE WHEN \"V\" IS NULL THEN \"V\" ELSE NULL END AS c, \
         COALESCE(\"V\", \"V\") AS k FROM \"D\".\"S\".\"A\"",
    );
    assert_eq!(
        cols.iter()
            .map(|c| (c.name.as_str(), c.logical_type.as_str()))
            .collect::<Vec<_>>(),
        [("c", "VARIANT"), ("k", "VARIANT")]
    );
    let cols = columns(
        "SELECT CASE WHEN a.\"ID\" = 1 THEN a.\"V\" ELSE b.\"V\" END AS mixed \
         FROM \"D\".\"S\".\"A\" a JOIN \"D\".\"S\".\"B\" b ON a.\"N\" = b.\"N\"",
    );
    assert_eq!(
        cols.iter()
            .map(|c| (c.name.as_str(), c.logical_type.as_str()))
            .collect::<Vec<_>>(),
        [("mixed", "UNKNOWN")]
    );

    let base = test_binding(
        "D.S.A",
        &[("ID", "BIGINT"), ("N", "BIGINT"), ("V", "VARIANT")],
    );
    let view = test_view(
        "D.S.VC",
        "SELECT \"ID\", CASE WHEN \"ID\" = 1 THEN \"V\" ELSE NULL END AS \"C\", \
         COALESCE(\"V\", \"V\") AS \"K\" FROM \"D\".\"S\".\"A\"",
        &[("ID", "BIGINT"), ("C", "UNKNOWN"), ("K", "UNKNOWN")],
    );
    let view_catalog = TypeCatalog::from_scope(&[base], &[view]);
    let view_cols = view_catalog
        .lookup(&["D".into(), "S".into(), "VC".into()])
        .unwrap();
    assert_eq!(
        view_cols
            .iter()
            .map(|c| (c.name.as_str(), c.logical_type.as_str()))
            .collect::<Vec<_>>(),
        [("ID", "BIGINT"), ("C", "VARIANT"), ("K", "VARIANT")]
    );
    let sql = rewrite_sql_typed(
        "SELECT \"C\"::VARCHAR, \"K\"::VARCHAR FROM \"D\".\"S\".\"VC\"",
        &view_catalog,
    )
    .unwrap();
    assert_eq!(sql.matches("__lh_variant_cast_varchar").count(), 2, "{sql}");
}

fn expected_row(cells: &[Option<&str>]) -> Vec<Option<String>> {
    cells.iter().map(|c| c.map(str::to_string)).collect()
}

fn session_with_payload_rows(rows: Vec<(i64, Option<&str>)>) -> (SessionContext, TypeCatalog) {
    use crate::context::SecurityContext;
    use datafusion::arrow::array::RecordBatch;
    use datafusion::arrow::datatypes::{DataType, Field, Schema as ArrowSchema};
    use datafusion::datasource::MemTable;

    let schema = Arc::new(ArrowSchema::new(vec![
        Field::new("ID", DataType::Int64, false),
        Field::new("PAYLOAD", DataType::Utf8, true),
    ]));
    let ids: Vec<i64> = rows.iter().map(|(id, _)| *id).collect();
    let payloads: Vec<Option<&str>> = rows.iter().map(|(_, payload)| *payload).collect();
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(ids)),
            Arc::new(StringArray::from(payloads)),
        ],
    )
    .unwrap();
    let ctx = crate::engine::base_session(&SecurityContext::default());
    crate::engine::register_provider(
        &ctx,
        "D.S.T",
        Arc::new(MemTable::try_new(schema, vec![vec![batch]]).unwrap()),
    )
    .unwrap();
    let mut catalog = TypeCatalog::empty();
    catalog.tables.insert(
        "D.S.T".into(),
        vec![column("ID", "BIGINT"), column("PAYLOAD", "VARIANT")],
    );
    (ctx, catalog)
}

fn session_with_to_json_fixture() -> (SessionContext, TypeCatalog) {
    use crate::context::SecurityContext;
    use datafusion::arrow::array::RecordBatch;
    use datafusion::arrow::datatypes::{DataType, Field, Schema as ArrowSchema};
    use datafusion::datasource::MemTable;

    let schema = Arc::new(ArrowSchema::new(vec![
        Field::new("ID", DataType::Int64, false),
        Field::new("V", DataType::Utf8, true),
        Field::new("TXT", DataType::Utf8, true),
        Field::new("N", DataType::Int64, true),
        Field::new("B", DataType::Boolean, true),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(vec![1, 2])),
            Arc::new(StringArray::from(vec![Some("null"), Some(r#"{"a":1}"#)])),
            Arc::new(StringArray::from(vec![Some("null"), Some(r#"{"a":1}"#)])),
            Arc::new(Int64Array::from(vec![Some(7), None])),
            Arc::new(BooleanArray::from(vec![Some(true), None])),
        ],
    )
    .unwrap();
    let ctx = crate::engine::base_session(&SecurityContext::default());
    crate::engine::register_provider(
        &ctx,
        "D.S.J",
        Arc::new(MemTable::try_new(schema, vec![vec![batch]]).unwrap()),
    )
    .unwrap();
    let mut catalog = TypeCatalog::empty();
    catalog.tables.insert(
        "D.S.J".into(),
        vec![
            column("ID", "BIGINT"),
            column("V", "VARIANT"),
            column("TXT", "VARCHAR"),
            column("N", "BIGINT"),
            column("B", "BOOLEAN"),
        ],
    );
    (ctx, catalog)
}

async fn run_catalog_result(
    ctx: &SessionContext,
    catalog: &TypeCatalog,
    sql: &str,
) -> std::result::Result<(String, Vec<String>, Vec<Vec<Option<String>>>), String> {
    use datafusion::arrow::array::{Int64Array, StringArray};

    let mut stmts =
        datafusion::sql::parser::DFParser::parse_sql_with_dialect(sql, &SnowflakeDialect {})
            .map_err(|e| e.to_string())?;
    let mut stmt = stmts.pop_front().ok_or_else(|| "empty SQL".to_string())?;
    rewrite_statement(&mut stmt, catalog).map_err(|e| e.to_string())?;
    let rewritten = match stmt {
        DFStatement::Statement(s) => s.to_string(),
        other => other.to_string(),
    };
    let batches = ctx
        .sql(&rewritten)
        .await
        .map_err(|e| e.to_string())?
        .collect()
        .await
        .map_err(|e| e.to_string())?;
    let fields = batches
        .first()
        .map(|batch| {
            batch
                .schema()
                .fields()
                .iter()
                .map(|field| field.name().clone())
                .collect()
        })
        .unwrap_or_default();
    let rows = batches
        .iter()
        .flat_map(|batch| {
            (0..batch.num_rows()).map(|i| {
                (0..batch.num_columns())
                    .map(|c| {
                        if batch.column(c).is_null(i) {
                            None
                        } else if let Some(a) =
                            batch.column(c).as_any().downcast_ref::<StringArray>()
                        {
                            Some(a.value(i).to_string())
                        } else if let Some(a) =
                            batch.column(c).as_any().downcast_ref::<Int64Array>()
                        {
                            Some(a.value(i).to_string())
                        } else {
                            Some(
                                datafusion::arrow::util::display::array_value_to_string(
                                    batch.column(c),
                                    i,
                                )
                                .unwrap(),
                            )
                        }
                    })
                    .collect()
            })
        })
        .collect();
    Ok((rewritten, fields, rows))
}

async fn catalog_error(ctx: &SessionContext, catalog: &TypeCatalog, sql: &str) -> String {
    match run_catalog_result(ctx, catalog, sql).await {
        Ok((_, _, rows)) => panic!("query should fail: {sql} -> {rows:?}"),
        Err(err) => err,
    }
}

#[tokio::test]
async fn try_cast_semi_structured_conversions_are_per_row_and_strict_casts_fail() {
    let rows = vec![
        (1, Some("10")),
        (2, Some("9223372036854775808")),
        (3, Some(r#""abc""#)),
        (4, Some("null")),
        (5, Some("[1,2]")),
        (6, Some(r#"{"a":1}"#)),
        (7, None),
    ];
    let (ctx, catalog) = session_with_payload_rows(rows);
    let (_, fields, actual) = run_catalog_result(
        &ctx,
        &catalog,
        r#"SELECT "ID",
                  TRY_CAST("PAYLOAD" AS BIGINT) AS "N",
                  TRY_CAST("PAYLOAD" AS OBJECT) AS "O",
                  TRY_CAST("PAYLOAD" AS ARRAY) AS "A"
           FROM "D"."S"."T" ORDER BY "ID""#,
    )
    .await
    .unwrap();
    assert_eq!(fields, ["ID", "N", "O", "A"]);
    assert_eq!(
        actual,
        vec![
            expected_row(&[Some("1"), Some("10"), None, None]),
            expected_row(&[Some("2"), None, None, None]),
            expected_row(&[Some("3"), None, None, None]),
            expected_row(&[Some("4"), None, None, None]),
            expected_row(&[Some("5"), None, None, Some("[1,2]")]),
            expected_row(&[Some("6"), None, Some(r#"{"a":1}"#), None]),
            expected_row(&[Some("7"), None, None, None]),
        ]
    );

    let (_, fields, actual) = run_catalog_result(
        &ctx,
        &catalog,
        r#"SELECT TRY_CAST(PARSE_JSON('9223372036854775808') AS BIGINT) AS "N",
                  TRY_CAST(PARSE_JSON('[1,2]') AS OBJECT) AS "O",
                  TRY_CAST(PARSE_JSON('[1,2]') AS ARRAY) AS "A",
                  TRY_CAST('{bad' AS VARIANT) AS "V""#,
    )
    .await
    .unwrap();
    assert_eq!(fields, ["N", "O", "A", "V"]);
    assert_eq!(
        actual,
        vec![expected_row(&[None, None, Some("[1,2]"), None])]
    );

    for sql in [
        r#"SELECT CAST("PAYLOAD" AS BIGINT) AS "N" FROM "D"."S"."T""#,
        r#"SELECT "PAYLOAD"::BIGINT AS "N" FROM "D"."S"."T""#,
        r#"SELECT CAST(PARSE_JSON('9223372036854775808') AS BIGINT) AS "N""#,
        r#"SELECT PARSE_JSON('9223372036854775808')::BIGINT AS "N""#,
        r#"SELECT CAST(PARSE_JSON('[1,2]') AS OBJECT) AS "O""#,
        r#"SELECT CAST('{bad' AS VARIANT) AS "V""#,
    ] {
        let err = catalog_error(&ctx, &catalog, sql).await;
        assert!(err.contains("Invalid JSON value"), "{sql}: {err}");
    }

    // Errors raised while evaluating the input expression are not swallowed.
    for sql in [
        r#"SELECT TRY_CAST(PARSE_JSON('{bad') AS BIGINT) AS "N""#,
        r#"SELECT TRY_CAST(PARSE_JSON('{bad') AS OBJECT) AS "O""#,
        r#"SELECT TRY_CAST(PARSE_JSON('{"a":1}') AS OBJECT(1)) AS "O""#,
    ] {
        let err = catalog_error(&ctx, &catalog, sql).await;
        assert!(
            err.contains("Invalid JSON value") || err.contains("invalid type"),
            "{sql}: {err}"
        );
    }
}

#[tokio::test]
async fn try_cast_preserves_paths_and_flatten_casts() {
    let rows = vec![
        (
            1,
            Some(r#"{"big":10,"items":[10,9223372036854775808,"x"],"obj":{"a":1}}"#),
        ),
        (
            2,
            Some(r#"{"big":9223372036854775808,"items":[20],"obj":[1]}"#),
        ),
        (3, Some(r#"{"big":"nope","items":[],"obj":null}"#)),
        (4, Some(r#"{"big":null,"items":[30],"obj":{}}"#)),
    ];
    let (ctx, catalog) = session_with_payload_rows(rows);
    let (_, fields, actual) = run_catalog_result(
        &ctx,
        &catalog,
        r#"SELECT "ID",
                  TRY_CAST("PAYLOAD":big AS BIGINT) AS "B",
                  TRY_CAST("PAYLOAD":obj AS OBJECT) AS "O",
                  TRY_CAST("PAYLOAD":items AS ARRAY) AS "A"
           FROM "D"."S"."T" ORDER BY "ID""#,
    )
    .await
    .unwrap();
    assert_eq!(fields, ["ID", "B", "O", "A"]);
    assert_eq!(
        actual,
        vec![
            expected_row(&[
                Some("1"),
                Some("10"),
                Some(r#"{"a":1}"#),
                Some(r#"[10,9223372036854775808,"x"]"#)
            ]),
            expected_row(&[Some("2"), None, None, Some("[20]")]),
            expected_row(&[Some("3"), None, None, Some("[]")]),
            expected_row(&[Some("4"), None, Some("{}"), Some("[30]")]),
        ]
    );

    let (_, fields, actual) = run_catalog_result(
        &ctx,
        &catalog,
        r#"SELECT "E"."ID" AS "ID",
                  "F"."INDEX" AS "INDEX",
                  TRY_CAST("F"."VALUE" AS BIGINT) AS "N"
           FROM "D"."S"."T" AS "E",
                LATERAL FLATTEN(INPUT => "E"."PAYLOAD":items) AS "F"
           ORDER BY "E"."ID", "F"."INDEX""#,
    )
    .await
    .unwrap();
    assert_eq!(fields, ["ID", "INDEX", "N"]);
    assert_eq!(
        actual,
        vec![
            expected_row(&[Some("1"), Some("0"), Some("10")]),
            expected_row(&[Some("1"), Some("1"), None]),
            expected_row(&[Some("1"), Some("2"), None]),
            expected_row(&[Some("2"), Some("0"), Some("20")]),
            expected_row(&[Some("4"), Some("0"), Some("30")]),
        ]
    );

    for sql in [
        r#"SELECT CAST("PAYLOAD":big AS BIGINT) AS "B" FROM "D"."S"."T""#,
        r#"SELECT "F"."VALUE"::BIGINT AS "N"
           FROM "D"."S"."T" AS "E",
                LATERAL FLATTEN(INPUT => "E"."PAYLOAD":items) AS "F""#,
    ] {
        let err = catalog_error(&ctx, &catalog, sql).await;
        assert!(err.contains("Invalid JSON value"), "{sql}: {err}");
    }
}

#[tokio::test]
async fn flatten_wildcards_apply_exclude_and_rename_and_reject_other_modifiers() {
    let (ctx, catalog) = session_with_payload_rows(vec![(1, Some(r#"{"items":[10,20]}"#))]);
    let (_, fields, actual) = run_catalog_result(
        &ctx,
        &catalog,
        r#"SELECT * FROM "D"."S"."T" AS "E",
                  LATERAL FLATTEN(INPUT => "E"."PAYLOAD":items) AS "F"
           ORDER BY "F"."INDEX""#,
    )
    .await
    .unwrap();
    assert_eq!(
        fields,
        [
            "ID", "PAYLOAD", "SEQ", "KEY", "PATH", "INDEX", "VALUE", "THIS"
        ]
    );
    assert_eq!(
        actual,
        vec![
            expected_row(&[
                Some("1"),
                Some(r#"{"items":[10,20]}"#),
                Some("0"),
                None,
                Some("[0]"),
                Some("0"),
                Some("10"),
                Some("[10,20]"),
            ]),
            expected_row(&[
                Some("1"),
                Some(r#"{"items":[10,20]}"#),
                Some("0"),
                None,
                Some("[1]"),
                Some("1"),
                Some("20"),
                Some("[10,20]"),
            ]),
        ]
    );

    let (_, fields, actual) = run_catalog_result(
        &ctx,
        &catalog,
        r#"SELECT * EXCLUDE ("KEY", "PATH", "THIS")
           FROM "D"."S"."T" AS "E",
                LATERAL FLATTEN(INPUT => "E"."PAYLOAD":items) AS "F"
           ORDER BY "F"."INDEX""#,
    )
    .await
    .unwrap();
    assert_eq!(fields, ["ID", "PAYLOAD", "SEQ", "INDEX", "VALUE"]);
    assert_eq!(
        actual,
        vec![
            expected_row(&[
                Some("1"),
                Some(r#"{"items":[10,20]}"#),
                Some("0"),
                Some("0"),
                Some("10")
            ]),
            expected_row(&[
                Some("1"),
                Some(r#"{"items":[10,20]}"#),
                Some("0"),
                Some("1"),
                Some("20")
            ]),
        ]
    );

    let (_, fields, actual) = run_catalog_result(
        &ctx,
        &catalog,
        r#"SELECT "E".* EXCLUDE "PAYLOAD"
           FROM "D"."S"."T" AS "E",
                LATERAL FLATTEN(INPUT => "E"."PAYLOAD":items) AS "F"
           ORDER BY "F"."INDEX""#,
    )
    .await
    .unwrap();
    assert_eq!(fields, ["ID"]);
    assert_eq!(
        actual,
        vec![expected_row(&[Some("1")]), expected_row(&[Some("1")])]
    );

    let (_, fields, actual) = run_catalog_result(
        &ctx,
        &catalog,
        r#"SELECT "F".* EXCLUDE ("SEQ", "KEY", "PATH", "THIS")
           FROM "D"."S"."T" AS "E",
                LATERAL FLATTEN(INPUT => "E"."PAYLOAD":items) AS "F"
           ORDER BY "F"."INDEX""#,
    )
    .await
    .unwrap();
    assert_eq!(fields, ["INDEX", "VALUE"]);
    assert_eq!(
        actual,
        vec![
            expected_row(&[Some("0"), Some("10")]),
            expected_row(&[Some("1"), Some("20")]),
        ]
    );

    let (_, fields, actual) = run_catalog_result(
        &ctx,
        &catalog,
        r#"SELECT "F".* EXCLUDE ("SEQ", "KEY", "PATH", "INDEX", "THIS")
                          RENAME ("VALUE" AS "V")
           FROM "D"."S"."T" AS "E",
                LATERAL FLATTEN(INPUT => "E"."PAYLOAD":items) AS "F"
           ORDER BY "F"."INDEX""#,
    )
    .await
    .unwrap();
    assert_eq!(fields, ["V"]);
    assert_eq!(
        actual,
        vec![expected_row(&[Some("10")]), expected_row(&[Some("20")]),]
    );

    let (_, fields, actual) = run_catalog_result(
        &ctx,
        &catalog,
        r#"SELECT "E".* RENAME ("ID" AS "IDENT")
           FROM "D"."S"."T" AS "E",
                LATERAL FLATTEN(INPUT => "E"."PAYLOAD":items) AS "F"
           ORDER BY "F"."INDEX""#,
    )
    .await
    .unwrap();
    assert_eq!(fields, ["IDENT", "PAYLOAD"]);
    assert_eq!(
        actual,
        vec![
            expected_row(&[Some("1"), Some(r#"{"items":[10,20]}"#)]),
            expected_row(&[Some("1"), Some(r#"{"items":[10,20]}"#)]),
        ]
    );

    for sql in [
        r#"SELECT * REPLACE (99 AS "ID")
           FROM "D"."S"."T" AS "E",
                LATERAL FLATTEN(INPUT => "E"."PAYLOAD":items) AS "F""#,
        r#"SELECT "E".* REPLACE (99 AS "ID")
           FROM "D"."S"."T" AS "E",
                LATERAL FLATTEN(INPUT => "E"."PAYLOAD":items) AS "F""#,
        r#"SELECT "F".* REPLACE (99 AS "VALUE")
           FROM "D"."S"."T" AS "E",
                LATERAL FLATTEN(INPUT => "E"."PAYLOAD":items) AS "F""#,
        r#"SELECT * ILIKE 'ID%'
           FROM "D"."S"."T" AS "E",
                LATERAL FLATTEN(INPUT => "E"."PAYLOAD":items) AS "F""#,
    ] {
        let err = catalog_error(&ctx, &catalog, sql).await;
        assert!(
            err.contains("not supported") || err.contains("FEATURE_NOT_SUPPORTED"),
            "{sql}: {err}"
        );
    }

    let (_, fields, actual) = run_catalog_result(
        &ctx,
        &catalog,
        r#"SELECT * REPLACE (99 AS "ID") FROM "D"."S"."T""#,
    )
    .await
    .unwrap();
    assert_eq!(fields, ["ID", "PAYLOAD"]);
    assert_eq!(
        actual,
        vec![expected_row(&[Some("99"), Some(r#"{"items":[10,20]}"#)])]
    );

    for (sql, target) in [
        (
            r#"SELECT "F".* EXCLUDE "MISSING"
               FROM "D"."S"."T" AS "E",
                    LATERAL FLATTEN(INPUT => "E"."PAYLOAD":items) AS "F""#,
            "MISSING",
        ),
        (
            r#"SELECT "E".* EXCLUDE "KEY"
               FROM "D"."S"."T" AS "E",
                    LATERAL FLATTEN(INPUT => "E"."PAYLOAD":items) AS "F""#,
            "KEY",
        ),
        (
            r#"SELECT "F".* RENAME ("MISSING" AS "X")
               FROM "D"."S"."T" AS "E",
                    LATERAL FLATTEN(INPUT => "E"."PAYLOAD":items) AS "F""#,
            "MISSING",
        ),
    ] {
        let err = catalog_error(&ctx, &catalog, sql).await;
        assert!(
            err.contains("not found") && err.contains(target),
            "{sql}: {err}"
        );
    }

    let err = catalog_error(
        &ctx,
        &catalog,
        r#"SELECT * EXCLUDE ("E"."ID")
           FROM "D"."S"."T" AS "E",
                LATERAL FLATTEN(INPUT => "E"."PAYLOAD":items) AS "F""#,
    )
    .await;
    assert!(err.contains("Qualified EXCLUDE"), "{err}");

    let err = catalog_error(
        &ctx,
        &catalog,
        r#"SELECT "F".* EXCLUDE ("SEQ", "KEY", "PATH", "INDEX", "VALUE", "THIS")
           FROM "D"."S"."T" AS "E",
                LATERAL FLATTEN(INPUT => "E"."PAYLOAD":items) AS "F""#,
    )
    .await;
    assert!(err.contains("empty"), "{err}");

    let sql = rewrite_sql_typed(
        r#"SELECT "X".* EXCLUDE ("ID") REPLACE (1 AS "ID")
           FROM "D"."S"."A" AS "E",
                LATERAL FLATTEN(INPUT => "E"."V":items) AS "F""#,
        &typed_catalog(),
    )
    .unwrap();
    assert!(sql.contains("EXCLUDE"), "{sql}");
    assert!(sql.contains("REPLACE"), "{sql}");
    assert!(sql.contains(r#""X".*"#), "{sql}");
}

#[tokio::test]
async fn to_json_uses_logical_types_and_keeps_nested_layers() {
    let (ctx, catalog) = session_with_to_json_fixture();
    let js = |s: &str| Some(serde_json::to_string(s).unwrap());

    let (_, fields, actual) = run_catalog_result(
        &ctx,
        &catalog,
        r#"SELECT TO_JSON('null') AS "A",
                  TO_JSON('123') AS "B",
                  TO_JSON('true') AS "C",
                  TO_JSON('[1]') AS "D",
                  TO_JSON('"abc"') AS "E",
                  TO_JSON(123) AS "F",
                  TO_JSON(1.5) AS "I",
                  TO_JSON(TRUE) AS "G",
                  TO_JSON(NULL) AS "H"
           FROM "D"."S"."J" WHERE "ID" = 1"#,
    )
    .await
    .unwrap();
    assert_eq!(fields, ["A", "B", "C", "D", "E", "F", "I", "G", "H"]);
    assert_eq!(
        actual,
        vec![vec![
            js("null"),
            js("123"),
            js("true"),
            js("[1]"),
            js("\"abc\""),
            Some("123".into()),
            Some("1.5".into()),
            Some("true".into()),
            None,
        ]]
    );

    let (_, fields, actual) = run_catalog_result(
        &ctx,
        &catalog,
        r#"SELECT "ID", TO_JSON("V") AS "JV", TO_JSON("TXT") AS "JT",
                  TO_JSON("N") AS "JN", TO_JSON("B") AS "JB"
           FROM "D"."S"."J" ORDER BY "ID""#,
    )
    .await
    .unwrap();
    assert_eq!(fields, ["ID", "JV", "JT", "JN", "JB"]);
    assert_eq!(
        actual,
        vec![
            vec![
                Some("1".into()),
                Some("null".into()),
                js("null"),
                Some("7".into()),
                Some("true".into()),
            ],
            vec![
                Some("2".into()),
                Some(r#"{"a":1}"#.into()),
                js(r#"{"a":1}"#),
                None,
                None,
            ],
        ]
    );

    let (_, fields, actual) = run_catalog_result(
        &ctx,
        &catalog,
        r#"SELECT TO_JSON(PARSE_JSON('null')) AS "P1",
                  TO_JSON(PARSE_JSON('{"a":1}')) AS "P2",
                  TO_JSON(PARSE_JSON('"abc"')) AS "P3",
                  TO_JSON(CAST(NULL AS VARIANT)) AS "P4",
                  TO_JSON(PARSE_JSON('{"a":"x"}'):a) AS "PATH",
                  TO_JSON(TO_JSON(PARSE_JSON('null'))) AS "NEST1",
                  TO_JSON(TO_JSON(PARSE_JSON('{"a":1}'))) AS "NEST2",
                  TO_JSON(TO_JSON('null')) AS "NEST3"
           FROM "D"."S"."J" WHERE "ID" = 1"#,
    )
    .await
    .unwrap();
    assert_eq!(
        fields,
        ["P1", "P2", "P3", "P4", "PATH", "NEST1", "NEST2", "NEST3"]
    );
    assert_eq!(
        actual,
        vec![vec![
            Some("null".into()),
            Some(r#"{"a":1}"#.into()),
            js("abc"),
            None,
            js("x"),
            js("null"),
            js(r#"{"a":1}"#),
            js("\"null\""),
        ]]
    );

    let (_, fields, actual) = run_catalog_result(
        &ctx,
        &catalog,
        r#"SELECT "F"."INDEX" AS "I", TO_JSON("F"."VALUE") AS "J"
           FROM TABLE(FLATTEN(INPUT => PARSE_JSON('["x",1,null]'))) AS "F"
           ORDER BY "F"."INDEX""#,
    )
    .await
    .unwrap();
    assert_eq!(fields, ["I", "J"]);
    assert_eq!(
        actual,
        vec![
            vec![Some("0".into()), js("x")],
            vec![Some("1".into()), Some("1".into())],
            vec![Some("2".into()), Some("null".into())],
        ]
    );

    let mut variant_expr = parse_expr_sql("TO_JSON(\"VAL\")").unwrap();
    rewrite_expr_typed(&mut variant_expr, &[("VAL".into(), "VARIANT".into())]).unwrap();
    assert!(
        variant_expr.to_string().contains("__lh_variant_to_json"),
        "{variant_expr}"
    );
    let mut varchar_expr = parse_expr_sql("TO_JSON(\"VAL\")").unwrap();
    rewrite_expr_typed(&mut varchar_expr, &[("VAL".into(), "VARCHAR".into())]).unwrap();
    assert!(
        !varchar_expr.to_string().contains("__lh_variant_to_json"),
        "{varchar_expr}"
    );
}

#[tokio::test]
async fn type_preserving_aggregates_and_windows_keep_variant_logical_type() {
    let (ctx, catalog) =
        session_with_payload_rows(vec![(1, Some(r#""abc""#)), (2, Some(r#""xyz""#))]);
    let (_, fields, actual) = run_catalog_result(
        &ctx,
        &catalog,
        r#"SELECT MIN(PARSE_JSON('"abc"'))::VARCHAR AS "MIN_TEXT""#,
    )
    .await
    .unwrap();
    assert_eq!(fields, ["MIN_TEXT"]);
    assert_eq!(actual, vec![expected_row(&[Some("abc")])]);

    let (_, fields, actual) = run_catalog_result(
        &ctx,
        &catalog,
        r#"SELECT MIN(PARSE_JSON('"abc"'))::VARCHAR AS "MIN_TEXT",
                  TO_JSON(MAX("PAYLOAD")) AS "MAX_JSON",
                  MIN("PAYLOAD")::VARCHAR AS "COL_MIN",
                  MIN('"abc"')::VARCHAR AS "PLAIN_MIN",
                  TO_JSON(MAX('"abc"')) AS "PLAIN_JSON"
           FROM "D"."S"."T""#,
    )
    .await
    .unwrap();
    assert_eq!(
        fields,
        ["MIN_TEXT", "MAX_JSON", "COL_MIN", "PLAIN_MIN", "PLAIN_JSON"]
    );
    assert_eq!(
        actual,
        vec![vec![
            Some("abc".into()),
            Some(r#""xyz""#.into()),
            Some("abc".into()),
            Some(r#""abc""#.into()),
            Some(serde_json::to_string(r#""abc""#).unwrap()),
        ]]
    );

    let (_, fields, actual) = run_catalog_result(
        &ctx,
        &catalog,
        r#"SELECT "ID",
                  TO_JSON(FIRST_VALUE("PAYLOAD") OVER (ORDER BY "ID")) AS "FIRST_JSON",
                  CAST(FIRST_VALUE("PAYLOAD") OVER (ORDER BY "ID") AS VARCHAR) AS "FIRST_TEXT",
                  TO_JSON(LAST_VALUE("PAYLOAD") OVER (
                      ORDER BY "ID"
                      ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING
                  )) AS "LAST_JSON"
           FROM "D"."S"."T" ORDER BY "ID""#,
    )
    .await
    .unwrap();
    assert_eq!(fields, ["ID", "FIRST_JSON", "FIRST_TEXT", "LAST_JSON"]);
    assert_eq!(
        actual,
        vec![
            vec![
                Some("1".into()),
                Some(r#""abc""#.into()),
                Some("abc".into()),
                Some(r#""xyz""#.into()),
            ],
            vec![
                Some("2".into()),
                Some(r#""abc""#.into()),
                Some("abc".into()),
                Some(r#""xyz""#.into()),
            ],
        ]
    );

    let sql = rewrite_sql_typed(
        r#"SELECT CAST(FIRST_VALUE("PAYLOAD") IGNORE NULLS OVER (ORDER BY "ID") AS VARCHAR) AS "A",
                  TO_JSON(LAST_VALUE("PAYLOAD") OVER (ORDER BY "ID")) AS "B",
                  CAST(NTH_VALUE("PAYLOAD", 1) OVER (ORDER BY "ID") AS VARCHAR) AS "C",
                  CAST(LAG("PAYLOAD") OVER (ORDER BY "ID") AS VARCHAR) AS "D",
                  CAST(LEAD("PAYLOAD", 1, NULL) OVER (ORDER BY "ID") AS VARCHAR) AS "E",
                  CAST(FIRST_VALUE('"abc"') IGNORE NULLS OVER () AS VARCHAR) AS "PLAIN"
           FROM "D"."S"."T""#,
        &catalog,
    )
    .unwrap();
    assert_eq!(sql.matches("__lh_variant_cast_varchar").count(), 4, "{sql}");
    assert_eq!(sql.matches("__lh_variant_to_json").count(), 1, "{sql}");
}

#[test]
fn lag_lead_default_types_merge_only_for_ai_inference() {
    let catalog = typed_catalog();
    let column_types = |sql: &str, ai: bool| {
        let mut stmt = crate::engine::parse_one(sql).unwrap();
        let DFStatement::Statement(s) = &mut stmt else {
            panic!("expected statement");
        };
        let ast::Statement::Query(query) = s.as_mut() else {
            panic!("expected query");
        };
        let cols = if ai {
            query_columns_for_ai(query, &catalog).unwrap()
        } else {
            query_columns(query, &catalog).unwrap()
        };
        cols.into_iter().map(|c| c.logical_type).collect::<Vec<_>>()
    };

    for func in ["LAG", "LEAD"] {
        let default_semi = format!(
            r#"SELECT {func}('safe', 1, PARSE_JSON('{{"x":1}}')) OVER (ORDER BY "ID") AS "T"
               FROM "D"."S"."A""#
        );
        assert_eq!(column_types(&default_semi, true), ["VARIANT"], "{func}");
        assert_eq!(column_types(&default_semi, false), ["VARCHAR"], "{func}");

        let value_semi = format!(
            r#"SELECT {func}(PARSE_JSON('"safe"'), 1, 'fallback') OVER (ORDER BY "ID") AS "T"
               FROM "D"."S"."A""#
        );
        assert_eq!(column_types(&value_semi, true), ["VARIANT"], "{func}");
        assert_eq!(column_types(&value_semi, false), ["VARIANT"], "{func}");

        let null_value = format!(
            r#"SELECT {func}(NULL, 1, PARSE_JSON('{{"x":1}}')) OVER (ORDER BY "ID") AS "T"
               FROM "D"."S"."A""#
        );
        assert_eq!(column_types(&null_value, true), ["VARIANT"], "{func}");
        assert_eq!(column_types(&null_value, false), ["VARIANT"], "{func}");

        let null_default = format!(
            r#"SELECT {func}('safe', 1, NULL) OVER (ORDER BY "ID") AS "T"
               FROM "D"."S"."A""#
        );
        assert_eq!(column_types(&null_default, true), ["VARCHAR"], "{func}");
        assert_eq!(column_types(&null_default, false), ["VARCHAR"], "{func}");

        let all_null = format!(
            r#"SELECT {func}(NULL, 1, NULL) OVER (ORDER BY "ID") AS "T"
               FROM "D"."S"."A""#
        );
        assert_eq!(column_types(&all_null, true), ["NULL"], "{func}");
        assert_eq!(column_types(&all_null, false), ["NULL"], "{func}");

        let explicit_default = format!(
            r#"SELECT {func}('safe', 1, PARSE_JSON('{{"x":1}}')::VARCHAR) OVER (ORDER BY "ID") AS "T"
               FROM "D"."S"."A""#
        );
        assert_eq!(column_types(&explicit_default, true), ["VARCHAR"], "{func}");
        assert_eq!(
            column_types(&explicit_default, false),
            ["VARCHAR"],
            "{func}"
        );

        let explicit_value = format!(
            r#"SELECT {func}(PARSE_JSON('"safe"')::VARCHAR, 1, 'fallback') OVER (ORDER BY "ID") AS "T"
               FROM "D"."S"."A""#
        );
        assert_eq!(column_types(&explicit_value, true), ["VARCHAR"], "{func}");
        assert_eq!(column_types(&explicit_value, false), ["VARCHAR"], "{func}");

        let explicit_outer = format!(
            r#"SELECT CAST({func}('safe', 1, PARSE_JSON('{{"x":1}}')) OVER (ORDER BY "ID") AS VARCHAR) AS "T"
               FROM "D"."S"."A""#
        );
        assert_eq!(column_types(&explicit_outer, true), ["VARCHAR"], "{func}");
        assert_eq!(column_types(&explicit_outer, false), ["VARCHAR"], "{func}");
    }
}

#[tokio::test]
async fn having_and_qualify_aliases_use_post_projection_types() {
    let (ctx, catalog) =
        session_with_payload_rows(vec![(1, Some(r#""abc""#)), (2, Some(r#""xyz""#))]);
    let (rewritten, fields, actual) = run_catalog_result(
        &ctx,
        &catalog,
        r#"SELECT MIN("PAYLOAD") AS "M"
           FROM "D"."S"."T"
           HAVING "M"::VARCHAR = 'abc'"#,
    )
    .await
    .unwrap();
    assert_eq!(fields, ["M"]);
    assert!(
        rewritten.contains("__lh_variant_cast_varchar"),
        "{rewritten}"
    );
    assert_eq!(actual, vec![expected_row(&[Some(r#""abc""#)])]);

    let (rewritten, fields, actual) = run_catalog_result(
        &ctx,
        &catalog,
        r#"SELECT "ID", FIRST_VALUE("PAYLOAD") OVER (ORDER BY "ID") AS "FV"
           FROM "D"."S"."T"
           QUALIFY "FV"::VARCHAR = 'abc'
           ORDER BY "ID""#,
    )
    .await
    .unwrap();
    assert_eq!(fields, ["ID", "FV"]);
    assert!(
        rewritten.contains("__lh_variant_cast_varchar"),
        "{rewritten}"
    );
    assert_eq!(
        actual,
        vec![
            expected_row(&[Some("1"), Some(r#""abc""#)]),
            expected_row(&[Some("2"), Some(r#""abc""#)]),
        ]
    );

    let (ctx, catalog) = session_with_typed_tables();
    let (rewritten, fields, actual) = run_catalog_result(
        &ctx,
        &catalog,
        r#"SELECT MIN("TXT") AS "M"
           FROM "D"."S"."B"
           HAVING "M"::VARCHAR = 'x'"#,
    )
    .await
    .unwrap();
    assert_eq!(fields, ["M"]);
    assert!(
        !rewritten.contains("__lh_variant_cast_varchar"),
        "{rewritten}"
    );
    assert_eq!(actual, vec![expected_row(&[Some("x")])]);

    let (rewritten, fields, actual) = run_catalog_result(
        &ctx,
        &catalog,
        r#"SELECT "N", FIRST_VALUE("TXT") OVER (ORDER BY "N") AS "FV"
           FROM "D"."S"."B"
           QUALIFY "FV"::VARCHAR = 'x'"#,
    )
    .await
    .unwrap();
    assert_eq!(fields, ["N", "FV"]);
    assert!(
        !rewritten.contains("__lh_variant_cast_varchar"),
        "{rewritten}"
    );
    assert_eq!(actual, vec![expected_row(&[Some("1"), Some("x")])]);
}

#[test]
fn projection_alias_scope_precedence_and_isolation() {
    let catalog = typed_catalog();
    let rewrite =
        |sql: &str| rewrite_sql_typed(sql, &catalog).unwrap_or_else(|e| panic!("{sql}: {e}"));

    let sql = rewrite(
        r#"SELECT TO_JSON("V") AS "V"
           FROM "D"."S"."A"
           HAVING "V"::VARCHAR = 'abc'"#,
    );
    assert!(sql.contains("__lh_variant_cast_varchar"), "{sql}");

    for sql in [
        r#"SELECT MIN("V") AS "M" FROM "D"."S"."A" WHERE "M"::VARCHAR = 'abc'"#,
        r#"SELECT MIN("A"."V") AS "M"
           FROM "D"."S"."A" AS "A"
           JOIN "D"."S"."B" AS "B" ON "A"."N" = "B"."N" AND "M"::VARCHAR = 'abc'"#,
        r#"SELECT "V" AS "M", "M"::VARCHAR AS "X" FROM "D"."S"."A""#,
    ] {
        let out = rewrite(sql);
        assert!(!out.contains("__lh_variant_cast_varchar"), "{sql}: {out}");
    }
}

#[tokio::test]
async fn to_json_rejects_non_finite_floats_and_keeps_finite_and_null() {
    use crate::context::SecurityContext;
    use datafusion::arrow::array::{Float32Array, Float64Array, Int64Array, RecordBatch};
    use datafusion::arrow::datatypes::{DataType, Field, Schema as ArrowSchema};
    use datafusion::datasource::MemTable;

    let schema = Arc::new(ArrowSchema::new(vec![
        Field::new("ID", DataType::Int64, false),
        Field::new("F32", DataType::Float32, true),
        Field::new("F64", DataType::Float64, true),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(vec![1, 2, 3, 4, 5])),
            Arc::new(Float32Array::from(vec![
                Some(f32::NAN),
                Some(f32::INFINITY),
                Some(f32::NEG_INFINITY),
                Some(1.5),
                None,
            ])),
            Arc::new(Float64Array::from(vec![
                Some(f64::NAN),
                Some(f64::INFINITY),
                Some(f64::NEG_INFINITY),
                Some(-2.5),
                None,
            ])),
        ],
    )
    .unwrap();
    let ctx = crate::engine::base_session(&SecurityContext::default());
    crate::engine::register_provider(
        &ctx,
        "D.S.F",
        Arc::new(MemTable::try_new(schema, vec![vec![batch]]).unwrap()),
    )
    .unwrap();
    let mut catalog = TypeCatalog::empty();
    catalog.tables.insert(
        "D.S.F".into(),
        vec![
            column("ID", "BIGINT"),
            column("F32", "FLOAT"),
            column("F64", "DOUBLE"),
        ],
    );

    let (_, fields, actual) = run_catalog_result(
        &ctx,
        &catalog,
        r#"SELECT "ID", TO_JSON("F32") AS "J32", TO_JSON("F64") AS "J64"
           FROM "D"."S"."F" WHERE "ID" = 4"#,
    )
    .await
    .unwrap();
    assert_eq!(fields, ["ID", "J32", "J64"]);
    assert_eq!(
        actual,
        vec![expected_row(&[Some("4"), Some("1.5"), Some("-2.5")])]
    );

    let (_, fields, actual) = run_catalog_result(
        &ctx,
        &catalog,
        r#"SELECT "ID", TO_JSON("F32") AS "J32", TO_JSON("F64") AS "J64"
           FROM "D"."S"."F" WHERE "ID" = 5"#,
    )
    .await
    .unwrap();
    assert_eq!(fields, ["ID", "J32", "J64"]);
    assert_eq!(actual, vec![expected_row(&[Some("5"), None, None])]);

    for (id, column) in [
        (1, "F32"),
        (1, "F64"),
        (2, "F32"),
        (2, "F64"),
        (3, "F32"),
        (3, "F64"),
    ] {
        let sql = format!(r#"SELECT TO_JSON("{column}") FROM "D"."S"."F" WHERE "ID" = {id}"#);
        let err = catalog_error(&ctx, &catalog, &sql).await;
        assert!(
            err.contains("Invalid JSON value")
                && err.contains("TO_JSON")
                && err.contains("non-finite"),
            "{sql}: {err}"
        );
    }
}

#[tokio::test]
async fn wildcard_replace_rewrites_expressions_and_updates_logical_types() {
    let (ctx, catalog) = session_with_typed_tables();

    let (rewritten, fields, actual) = run_catalog_result(
        &ctx,
        &catalog,
        r#"SELECT TO_JSON("V") AS "J"
           FROM (SELECT * REPLACE ('123' AS "V")
                 FROM "D"."S"."A" WHERE "ID" = 1) AS "X""#,
    )
    .await
    .unwrap();
    assert_eq!(fields, ["J"]);
    assert_eq!(actual, vec![expected_row(&[Some(r#""123""#)])]);
    assert!(!rewritten.contains("__lh_variant_to_json"), "{rewritten}");

    let (rewritten, fields, actual) = run_catalog_result(
        &ctx,
        &catalog,
        r#"SELECT "V"::VARCHAR AS "T"
           FROM (SELECT "B".* REPLACE (PARSE_JSON('"abc"') AS "V")
                 FROM "D"."S"."B" AS "B" WHERE "N" = 1) AS "Y""#,
    )
    .await
    .unwrap();
    assert_eq!(fields, ["T"]);
    assert_eq!(actual, vec![expected_row(&[Some("abc")])]);
    assert!(
        rewritten.contains("__lh_variant_cast_varchar"),
        "{rewritten}"
    );

    let (rewritten, fields, actual) = run_catalog_result(
        &ctx,
        &catalog,
        r#"SELECT "ID", "V"
           FROM (SELECT * EXCLUDE "N"
                        REPLACE (TO_JSON("V") AS "V")
                 FROM "D"."S"."A" WHERE "ID" = 1) AS "Z""#,
    )
    .await
    .unwrap();
    assert_eq!(fields, ["ID", "V"]);
    assert_eq!(actual, vec![expected_row(&[Some("1"), Some(r#""abc""#)])]);
    assert!(rewritten.contains("__lh_variant_to_json"), "{rewritten}");

    let (rewritten, fields, actual) = run_catalog_result(
        &ctx,
        &catalog,
        r#"SELECT "V"
           FROM (SELECT * REPLACE ("V"::VARCHAR AS "V")
                 FROM "D"."S"."A" WHERE "ID" = 1) AS "C""#,
    )
    .await
    .unwrap();
    assert_eq!(fields, ["V"]);
    assert_eq!(actual, vec![expected_row(&[Some("abc")])]);
    assert!(
        rewritten.contains("__lh_variant_cast_varchar"),
        "{rewritten}"
    );

    let columns = |sql: &str| {
        let mut stmt = crate::engine::parse_one(sql).unwrap();
        let DFStatement::Statement(s) = &mut stmt else {
            panic!("expected statement");
        };
        let ast::Statement::Query(q) = s.as_mut() else {
            panic!("expected query");
        };
        query_columns(q, &catalog).unwrap()
    };
    let cols = columns(r#"SELECT * REPLACE ('123' AS "V") FROM "D"."S"."A""#);
    assert_eq!(
        cols.iter()
            .map(|c| (c.name.as_str(), c.logical_type.as_str()))
            .collect::<Vec<_>>(),
        [("ID", "BIGINT"), ("N", "BIGINT"), ("V", "VARCHAR")]
    );
    let cols = columns(
        r#"SELECT "B".* EXCLUDE "TXT" REPLACE (PARSE_JSON('"abc"') AS "V")
           FROM "D"."S"."B" AS "B""#,
    );
    assert_eq!(
        cols.iter()
            .map(|c| (c.name.as_str(), c.logical_type.as_str()))
            .collect::<Vec<_>>(),
        [("N", "BIGINT"), ("V", "VARIANT")]
    );
    let cols = columns(
        r#"SELECT "A".* EXCLUDE "N" REPLACE (TO_JSON("A"."V") AS "V")
                  RENAME ("ID" AS "KEY")
           FROM "D"."S"."A" AS "A""#,
    );
    assert_eq!(
        cols.iter()
            .map(|c| (c.name.as_str(), c.logical_type.as_str()))
            .collect::<Vec<_>>(),
        [("KEY", "BIGINT"), ("V", "VARCHAR")]
    );
}

#[tokio::test]
async fn nested_join_resolves_qualifiers_rewrites_onn_and_combines_alias() {
    let (ctx, catalog) = session_with_typed_tables();

    let (rewritten, fields, actual) = run_catalog_result(
        &ctx,
        &catalog,
        r#"SELECT "A"."V"::VARCHAR AS "AV",
                  "B"."V"::VARCHAR AS "BV",
                  TO_JSON("A"."V") AS "AJ"
           FROM ("D"."S"."A" AS "A"
                 JOIN "D"."S"."B" AS "B" ON "A"."N" > "B"."N")
           WHERE "A"."ID" = 1"#,
    )
    .await
    .unwrap();
    assert_eq!(fields, ["AV", "BV", "AJ"]);
    assert_eq!(
        actual,
        vec![expected_row(
            &[Some("abc"), Some("null"), Some(r#""abc""#),]
        )]
    );
    assert_eq!(
        rewritten.matches("__lh_variant_cast_varchar").count(),
        1,
        "{rewritten}"
    );
    assert_eq!(
        rewritten.matches("__lh_variant_to_json").count(),
        1,
        "{rewritten}"
    );

    let (rewritten, fields, actual) = run_catalog_result(
        &ctx,
        &catalog,
        r#"WITH "C" AS (SELECT "ID", "N", "V" FROM "D"."S"."A")
           SELECT "A"."ID"
           FROM ("C" AS "A" JOIN "D"."S"."B" AS "B"
                 ON "A"."V"::VARCHAR = 'abc'
                    AND TO_JSON("A"."V") = '"abc"'
                    AND "A"."N" > "B"."N")"#,
    )
    .await
    .unwrap();
    assert_eq!(fields, ["ID"]);
    assert_eq!(actual, vec![expected_row(&[Some("1")])]);
    assert_eq!(
        rewritten.matches("__lh_variant_cast_varchar").count(),
        1,
        "{rewritten}"
    );
    assert_eq!(
        rewritten.matches("__lh_variant_to_json").count(),
        1,
        "{rewritten}"
    );

    let (rewritten, fields, actual) = run_catalog_result(
        &ctx,
        &catalog,
        r#"WITH "B2" AS (
               SELECT "N" AS "BN", "V" AS "BV", "TXT" AS "BT"
               FROM "D"."S"."B"
           )
           SELECT "J"."V"::VARCHAR AS "JV_TEXT",
                  "J"."BV"::VARCHAR AS "BV_TEXT",
                  TO_JSON("J"."V") AS "J_JSON"
           FROM ("D"."S"."A" AS "A"
                 JOIN "B2" AS "B" ON "A"."N" > "B"."BN")
                AS "J"
           WHERE "J"."ID" = 1"#,
    )
    .await
    .unwrap();
    assert_eq!(fields, ["JV_TEXT", "BV_TEXT", "J_JSON"]);
    assert_eq!(
        actual,
        vec![expected_row(
            &[Some("abc"), Some("null"), Some(r#""abc""#),]
        )]
    );
    assert_eq!(
        rewritten.matches("__lh_variant_cast_varchar").count(),
        1,
        "{rewritten}"
    );
    assert_eq!(
        rewritten.matches("__lh_variant_to_json").count(),
        1,
        "{rewritten}"
    );

    let columns = |sql: &str| {
        let mut stmt = crate::engine::parse_one(sql).unwrap();
        let DFStatement::Statement(s) = &mut stmt else {
            panic!("expected statement");
        };
        let ast::Statement::Query(q) = s.as_mut() else {
            panic!("expected query");
        };
        query_columns(q, &catalog).unwrap()
    };
    let cols = columns(
        r#"SELECT "A"."V" AS "AV", "B"."V" AS "BV", "B"."TXT" AS "BT"
           FROM ("D"."S"."A" AS "A"
                 JOIN "D"."S"."B" AS "B" ON "A"."N" > "B"."N")"#,
    );
    assert_eq!(
        cols.iter()
            .map(|c| (c.name.as_str(), c.logical_type.as_str()))
            .collect::<Vec<_>>(),
        [("AV", "VARIANT"), ("BV", "VARCHAR"), ("BT", "VARCHAR")]
    );
    let cols = columns(
        r#"SELECT * FROM ("D"."S"."A" AS "A"
                          JOIN "D"."S"."B" AS "B" ON "A"."N" > "B"."N")
                         AS "J" ("JID", "JN", "JV", "BN", "BV", "BTXT")"#,
    );
    assert_eq!(
        cols.iter()
            .map(|c| (c.name.as_str(), c.logical_type.as_str()))
            .collect::<Vec<_>>(),
        [
            ("JID", "BIGINT"),
            ("JN", "BIGINT"),
            ("JV", "VARIANT"),
            ("BN", "BIGINT"),
            ("BV", "VARCHAR"),
            ("BTXT", "VARCHAR"),
        ]
    );
    let cols = columns(
        r#"SELECT "J"."JV"::VARCHAR AS "JV_TEXT", TO_JSON("J"."JV") AS "J_JSON"
           FROM ("D"."S"."A" AS "A"
                 JOIN "D"."S"."B" AS "B" ON "A"."N" > "B"."N")
                AS "J" ("JID", "JN", "JV", "BN", "BV", "BTXT")"#,
    );
    assert_eq!(
        cols.iter()
            .map(|c| (c.name.as_str(), c.logical_type.as_str()))
            .collect::<Vec<_>>(),
        [("JV_TEXT", "VARCHAR"), ("J_JSON", "VARCHAR")]
    );
}

#[tokio::test]
async fn join_wildcard_merges_using_and_natural_and_matches_datafusion_order() {
    use crate::context::SecurityContext;
    use datafusion::arrow::array::{Int64Array, RecordBatch, StringArray};
    use datafusion::arrow::datatypes::{DataType, Field, Schema as ArrowSchema};
    use datafusion::datasource::MemTable;

    let ctx = crate::engine::base_session(&SecurityContext::default());
    let left_schema = Arc::new(ArrowSchema::new(vec![
        Field::new("TXT", DataType::Utf8, true),
        Field::new("ID", DataType::Int64, false),
        Field::new("PAYLOAD", DataType::Utf8, true),
        Field::new("K", DataType::Utf8, true),
    ]));
    let left_batch = RecordBatch::try_new(
        Arc::clone(&left_schema),
        vec![
            Arc::new(StringArray::from(vec![Some("left")])),
            Arc::new(Int64Array::from(vec![1])),
            Arc::new(StringArray::from(vec![Some(r#""abc""#)])),
            Arc::new(StringArray::from(vec![Some(r#""xyz""#)])),
        ],
    )
    .unwrap();
    crate::engine::register_provider(
        &ctx,
        "D.S.L",
        Arc::new(MemTable::try_new(left_schema, vec![vec![left_batch]]).unwrap()),
    )
    .unwrap();
    let right_schema = Arc::new(ArrowSchema::new(vec![
        Field::new("NOTE", DataType::Utf8, true),
        Field::new("ID", DataType::Int64, false),
    ]));
    let right_batch = RecordBatch::try_new(
        Arc::clone(&right_schema),
        vec![
            Arc::new(StringArray::from(vec![Some("right")])),
            Arc::new(Int64Array::from(vec![1])),
        ],
    )
    .unwrap();
    crate::engine::register_provider(
        &ctx,
        "D.S.R",
        Arc::new(MemTable::try_new(right_schema, vec![vec![right_batch]]).unwrap()),
    )
    .unwrap();
    let mut catalog = TypeCatalog::empty();
    catalog.tables.insert(
        "D.S.L".into(),
        vec![
            column("TXT", "VARCHAR"),
            column("ID", "BIGINT"),
            column("PAYLOAD", "VARIANT"),
            column("K", "VARIANT"),
        ],
    );
    catalog.tables.insert(
        "D.S.R".into(),
        vec![column("NOTE", "VARCHAR"), column("ID", "BIGINT")],
    );

    let columns = |sql: &str| {
        let mut stmt = crate::engine::parse_one(sql).unwrap();
        let DFStatement::Statement(s) = &mut stmt else {
            panic!("expected statement");
        };
        let ast::Statement::Query(q) = s.as_mut() else {
            panic!("expected query");
        };
        query_columns(q, &catalog).unwrap()
    };
    let names_types = |sql: &str| {
        columns(sql)
            .into_iter()
            .map(|c| (c.name, c.logical_type))
            .collect::<Vec<_>>()
    };
    let pair = |items: &[(&str, &str)]| {
        items
            .iter()
            .map(|(name, ty)| (name.to_string(), ty.to_string()))
            .collect::<Vec<_>>()
    };

    let using_sql = r#"SELECT * FROM "D"."S"."L" AS "Z"
                       JOIN "D"."S"."R" AS "A" USING ("ID")"#;
    let using_expected = pair(&[
        ("TXT", "VARCHAR"),
        ("PAYLOAD", "VARIANT"),
        ("K", "VARIANT"),
        ("NOTE", "VARCHAR"),
        ("ID", "BIGINT"),
    ]);
    assert_eq!(names_types(using_sql), using_expected);

    let (_, fields, rows) = run_catalog_result(
        &ctx,
        &catalog,
        r#"SELECT TO_JSON("PAYLOAD") AS "PJ", TO_JSON("K") AS "KJ"
           FROM (SELECT * FROM "D"."S"."L" AS "Z"
                 JOIN "D"."S"."R" AS "A" USING ("ID")) AS "D""#,
    )
    .await
    .unwrap();
    assert_eq!(fields, ["PJ", "KJ"]);
    assert_eq!(
        rows,
        vec![expected_row(&[Some(r#""abc""#), Some(r#""xyz""#)])]
    );
    let (_, actual_fields, _) = run_catalog_result(
        &ctx,
        &catalog,
        r#"SELECT * FROM "D"."S"."L" AS "Z"
           JOIN "D"."S"."R" AS "A" USING ("ID")"#,
    )
    .await
    .unwrap();
    assert_eq!(
        actual_fields,
        columns(using_sql)
            .into_iter()
            .map(|c| c.name)
            .collect::<Vec<_>>()
    );

    let natural_sql = r#"SELECT * FROM "D"."S"."L" AS "Z"
                         NATURAL JOIN "D"."S"."R" AS "A""#;
    assert_eq!(names_types(natural_sql), using_expected);
    let (rewritten, fields, rows) = run_catalog_result(
        &ctx,
        &catalog,
        r#"SELECT TO_JSON("PAYLOAD") AS "PJ"
           FROM (SELECT * FROM "D"."S"."L" AS "Z"
                 NATURAL JOIN "D"."S"."R" AS "A") AS "D""#,
    )
    .await
    .unwrap();
    assert_eq!(fields, ["PJ"]);
    assert_eq!(rows, vec![expected_row(&[Some(r#""abc""#)])]);
    assert!(rewritten.contains("__lh_variant_to_json"), "{rewritten}");
    let natural_reverse = r#"SELECT * FROM "D"."S"."L" AS "A"
                            NATURAL JOIN "D"."S"."R" AS "Z""#;
    assert_eq!(
        names_types(natural_reverse),
        pair(&[
            ("TXT", "VARCHAR"),
            ("ID", "BIGINT"),
            ("PAYLOAD", "VARIANT"),
            ("K", "VARIANT"),
            ("NOTE", "VARCHAR"),
        ])
    );

    let right_sql = r#"SELECT * FROM "D"."S"."L" AS "Z"
                       RIGHT JOIN "D"."S"."R" AS "A" USING ("ID")"#;
    assert_eq!(names_types(right_sql), using_expected);
    let (_, right_fields, _) = run_catalog_result(&ctx, &catalog, right_sql).await.unwrap();
    assert_eq!(
        right_fields,
        columns(right_sql)
            .into_iter()
            .map(|c| c.name)
            .collect::<Vec<_>>()
    );

    assert_eq!(
        names_types(
            r#"SELECT "Z".* FROM "D"."S"."L" AS "Z"
               JOIN "D"."S"."R" AS "A" USING ("ID")"#,
        ),
        pair(&[
            ("TXT", "VARCHAR"),
            ("ID", "BIGINT"),
            ("PAYLOAD", "VARIANT"),
            ("K", "VARIANT"),
        ])
    );
    assert_eq!(
        names_types(
            r#"SELECT "A".* FROM "D"."S"."L" AS "Z"
               JOIN "D"."S"."R" AS "A" USING ("ID")"#,
        ),
        pair(&[("NOTE", "VARCHAR"), ("ID", "BIGINT")])
    );

    assert_eq!(
        names_types(
            r#"SELECT * FROM "D"."S"."L" AS "Z"
               JOIN "D"."S"."R" AS "A" ON "Z"."ID" = "A"."ID""#,
        ),
        pair(&[
            ("TXT", "VARCHAR"),
            ("ID", "BIGINT"),
            ("PAYLOAD", "VARIANT"),
            ("K", "VARIANT"),
            ("NOTE", "VARCHAR"),
            ("ID", "BIGINT"),
        ])
    );
    let comma_sql = r#"SELECT * FROM "D"."S"."L" AS "Z", "D"."S"."R" AS "A""#;
    assert_eq!(
        names_types(comma_sql),
        pair(&[
            ("TXT", "VARCHAR"),
            ("ID", "BIGINT"),
            ("PAYLOAD", "VARIANT"),
            ("K", "VARIANT"),
            ("NOTE", "VARCHAR"),
            ("ID", "BIGINT"),
        ])
    );
    assert_eq!(
        names_types(
            r#"SELECT * FROM ("D"."S"."L" AS "Z"
                              JOIN "D"."S"."R" AS "A" USING ("ID"))"#,
        ),
        using_expected
    );
    let nested_alias_sql =
        r#"SELECT * FROM ("D"."S"."L" AS "Z" JOIN "D"."S"."R" AS "A" USING ("ID")) AS "J""#;
    assert_eq!(
        names_types(nested_alias_sql),
        pair(&[
            ("TXT", "VARCHAR"),
            ("ID", "BIGINT"),
            ("PAYLOAD", "VARIANT"),
            ("K", "VARIANT"),
            ("NOTE", "VARCHAR"),
            ("ID", "BIGINT"),
        ])
    );
    let (_, nested_fields, _) = run_catalog_result(&ctx, &catalog, nested_alias_sql)
        .await
        .unwrap();
    assert_eq!(nested_fields.len(), 6);
    assert_eq!(&nested_fields[..5], ["TXT", "ID", "PAYLOAD", "K", "NOTE"]);
    assert!(nested_fields[5].starts_with("ID"));
    assert_eq!(
        names_types(
            r#"SELECT * FROM ("D"."S"."L" AS "Z"
                              JOIN "D"."S"."R" AS "A" ON "Z"."ID" = "A"."ID") AS "J""#,
        ),
        pair(&[
            ("TXT", "VARCHAR"),
            ("ID", "BIGINT"),
            ("PAYLOAD", "VARIANT"),
            ("K", "VARIANT"),
            ("NOTE", "VARCHAR"),
            ("ID", "BIGINT"),
        ])
    );
    assert_eq!(
        names_types(
            r#"SELECT * FROM "D"."S"."L" AS "Z"
               LEFT SEMI JOIN "D"."S"."R" AS "A" USING ("ID")"#,
        ),
        pair(&[
            ("TXT", "VARCHAR"),
            ("ID", "BIGINT"),
            ("PAYLOAD", "VARIANT"),
            ("K", "VARIANT"),
        ])
    );
    assert_eq!(
        names_types(
            r#"SELECT * FROM "D"."S"."L" AS "Z"
               RIGHT ANTI JOIN "D"."S"."R" AS "A" USING ("ID")"#,
        ),
        pair(&[("NOTE", "VARCHAR"), ("ID", "BIGINT")])
    );
}

fn session_with_typed_tables() -> (SessionContext, TypeCatalog) {
    use crate::context::SecurityContext;
    use datafusion::arrow::array::RecordBatch;
    use datafusion::arrow::datatypes::{DataType, Field, Schema as ArrowSchema};
    use datafusion::datasource::MemTable;

    let a_schema = Arc::new(ArrowSchema::new(vec![
        Field::new("ID", DataType::Int64, false),
        Field::new("N", DataType::Int64, true),
        Field::new("V", DataType::Utf8, true),
    ]));
    let a_batch = RecordBatch::try_new(
        Arc::clone(&a_schema),
        vec![
            Arc::new(Int64Array::from(vec![1, 2])),
            Arc::new(Int64Array::from(vec![Some(10), Some(20)])),
            Arc::new(StringArray::from(vec![Some("\"abc\""), Some("null")])),
        ],
    )
    .unwrap();
    let b_schema = Arc::new(ArrowSchema::new(vec![
        Field::new("N", DataType::Int64, false),
        Field::new("V", DataType::Utf8, true),
        Field::new("TXT", DataType::Utf8, true),
    ]));
    let b_batch = RecordBatch::try_new(
        Arc::clone(&b_schema),
        vec![
            Arc::new(Int64Array::from(vec![1])),
            Arc::new(StringArray::from(vec![Some("null")])),
            Arc::new(StringArray::from(vec![Some("x")])),
        ],
    )
    .unwrap();
    let ctx = crate::engine::base_session(&SecurityContext::default());
    crate::engine::register_provider(
        &ctx,
        "D.S.A",
        Arc::new(MemTable::try_new(a_schema, vec![vec![a_batch]]).unwrap()),
    )
    .unwrap();
    crate::engine::register_provider(
        &ctx,
        "D.S.B",
        Arc::new(MemTable::try_new(b_schema, vec![vec![b_batch]]).unwrap()),
    )
    .unwrap();
    (ctx, typed_catalog())
}

#[tokio::test]
async fn subqueries_analyze_with_inner_scopes_and_correlated_fallbacks() {
    let (ctx, catalog) = session_with_typed_tables();
    let (_, _, rows) = run_catalog(
        &ctx,
        &catalog,
        r#"SELECT (SELECT "V"::VARCHAR FROM "D"."S"."A" WHERE "ID" = 1) AS "J",
                  (SELECT "V" FROM "D"."S"."A" WHERE "ID" = 1)::VARCHAR AS "SCALAR_CAST",
                  (SELECT "V"::BIGINT FROM "D"."S"."A" WHERE "ID" = 2) AS "N",
                  (SELECT "TXT"::VARCHAR FROM "D"."S"."B" WHERE "N" = 1) AS "PLAIN",
                  (SELECT "V"::VARCHAR FROM "D"."S"."B" WHERE "N" = 1) AS "SHADOW_U",
                  (SELECT "E"."V"::VARCHAR FROM "D"."S"."B" AS "E" WHERE "E"."N" = 1) AS "SHADOW_Q",
                  (WITH c AS (SELECT "V" FROM "D"."S"."A" WHERE "ID" = 1)
                   SELECT "V"::VARCHAR FROM c) AS "CTE"
           FROM "D"."S"."A" AS "E" WHERE "E"."ID" = 1"#,
    )
    .await;
    assert_eq!(
        rows,
        vec![expected_row(&[
            Some("abc"),
            Some("abc"),
            None,
            Some("x"),
            Some("null"),
            Some("null"),
            Some("abc"),
        ])]
    );
    let (_, _, rows) = run_catalog(
        &ctx,
        &catalog,
        r#"SELECT "E"."ID"
           FROM "D"."S"."A" AS "E"
           WHERE EXISTS (
               SELECT 1 FROM "D"."S"."B"
               WHERE "N" = 1 AND "E"."V"::VARCHAR = 'abc'
           )"#,
    )
    .await;
    assert_eq!(rows, vec![expected_row(&[Some("1")])]);
    let (_, _, rows) = run_catalog(
        &ctx,
        &catalog,
        r#"SELECT (SELECT (SELECT "V" FROM "D"."S"."A" WHERE "ID" = 1)::VARCHAR) AS "NESTED""#,
    )
    .await;
    assert_eq!(rows, vec![expected_row(&[Some("abc")])]);
    let (_, _, rows) = run_catalog(
        &ctx,
        &catalog,
        r#"WITH "TXT_C" AS (SELECT "TXT" FROM "D"."S"."B" WHERE "N" = 1),
                  "V_C" AS (SELECT "V" FROM "D"."S"."A" WHERE "ID" = 1)
           SELECT (SELECT * FROM "TXT_C") AS "STAR",
                  (SELECT "V"::VARCHAR FROM "V_C") AS "CTE_OUT"
           FROM "D"."S"."A" WHERE "ID" = 1"#,
    )
    .await;
    assert_eq!(rows, vec![expected_row(&[Some("x"), Some("abc")])]);
}

#[tokio::test]
async fn values_rewrites_every_row_for_to_json_and_try_cast() {
    let (ctx, catalog) = session_with_payload_rows(vec![(1, Some(r#"{"items":[10]}"#))]);
    let (_, _, rows) = run_catalog(
        &ctx,
        &catalog,
        r#"VALUES (TO_JSON(PARSE_JSON('1'))), (TO_JSON(PARSE_JSON('2')))"#,
    )
    .await;
    assert_eq!(rows, vec![vec![Some("1".into())], vec![Some("2".into())]]);
    let (_, _, rows) = run_catalog(
        &ctx,
        &catalog,
        r#"VALUES (TO_JSON(PARSE_JSON('1'))), (TO_JSON(PARSE_JSON('2')))
           UNION ALL
           VALUES (TO_JSON(PARSE_JSON('3'))), (TO_JSON(PARSE_JSON('4')))"#,
    )
    .await;
    let mut got: Vec<_> = rows
        .iter()
        .map(|row| row[0].clone().expect("non-null JSON text"))
        .collect();
    got.sort();
    assert_eq!(got, ["1", "2", "3", "4"]);
    let (_, _, rows) = run_catalog(
        &ctx,
        &catalog,
        r#"VALUES (TRY_CAST(PARSE_JSON('[1]') AS ARRAY)),
                  (TRY_CAST(PARSE_JSON('{"a":1}') AS OBJECT))"#,
    )
    .await;
    assert_eq!(
        rows,
        vec![vec![Some("[1]".into())], vec![Some(r#"{"a":1}"#.into())]]
    );
    let sql = rewrite_sql_typed(
        r#"INSERT INTO "D"."S"."A"
           VALUES (1, 2, TO_JSON(PARSE_JSON('1'))), (3, 4, TO_JSON(PARSE_JSON('2')))"#,
        &typed_catalog(),
    )
    .unwrap();
    assert_eq!(sql.matches("__lh_variant_to_json").count(), 2, "{sql}");
}

#[tokio::test]
async fn values_logical_types_consider_all_rows_and_sql_null() {
    let (ctx, catalog) = session_with_typed_tables();
    for (sql, value) in [
        (
            r#"WITH v(p) AS (VALUES (NULL), (PARSE_JSON('"abc"')))
               SELECT p::VARCHAR AS "T" FROM v"#,
            "abc",
        ),
        (
            r#"WITH v(p) AS (VALUES (PARSE_JSON('"xyz"')), (NULL))
               SELECT p::VARCHAR AS "T" FROM v"#,
            "xyz",
        ),
    ] {
        let (rewritten, fields, mut rows) = run_catalog_result(&ctx, &catalog, sql).await.unwrap();
        assert_eq!(fields, ["T"]);
        rows.sort();
        assert_eq!(
            rows,
            vec![expected_row(&[None]), expected_row(&[Some(value)])],
            "{sql}"
        );
        assert!(
            rewritten.contains("__lh_variant_cast_varchar"),
            "{sql}: {rewritten}"
        );
    }

    let (rewritten, fields, mut rows) = run_catalog_result(
        &ctx,
        &catalog,
        r#"WITH v(a, b, c) AS (
               VALUES (NULL, PARSE_JSON('"abc"'), 1),
                      (PARSE_JSON('"xyz"'), NULL, NULL)
           )
           SELECT a::VARCHAR AS "A", b::VARCHAR AS "B", c AS "C" FROM v"#,
    )
    .await
    .unwrap();
    assert_eq!(fields, ["A", "B", "C"]);
    rows.sort();
    assert_eq!(
        rows,
        vec![
            expected_row(&[None, Some("abc"), Some("1")]),
            expected_row(&[Some("xyz"), None, None]),
        ]
    );
    assert_eq!(
        rewritten.matches("__lh_variant_cast_varchar").count(),
        2,
        "{rewritten}"
    );

    let columns = |sql: &str| {
        let mut stmt = crate::engine::parse_one(sql).unwrap();
        let DFStatement::Statement(s) = &mut stmt else {
            panic!("expected statement");
        };
        let ast::Statement::Query(q) = s.as_mut() else {
            panic!("expected query");
        };
        query_columns(q, &catalog).unwrap()
    };
    let cols = columns(
        r#"WITH v(a, b) AS (VALUES (NULL, 1), (PARSE_JSON('"abc"'), NULL))
           SELECT a AS "A", b AS "B", a::VARCHAR AS "T" FROM v"#,
    );
    assert_eq!(
        cols.iter()
            .map(|c| (c.name.as_str(), c.logical_type.as_str()))
            .collect::<Vec<_>>(),
        [("A", "VARIANT"), ("B", "BIGINT"), ("T", "VARCHAR")]
    );
    let cols = columns(
        r#"WITH v(p, q) AS (
               VALUES (PARSE_JSON('1'), NULL),
                      ('plain', PARSE_JSON('"abc"'))
           )
           SELECT p AS "P", q AS "Q" FROM v"#,
    );
    assert_eq!(
        cols.iter()
            .map(|c| (c.name.as_str(), c.logical_type.as_str()))
            .collect::<Vec<_>>(),
        [("P", "UNKNOWN"), ("Q", "VARIANT")]
    );
    let cols = columns(
        r#"WITH v(p) AS (VALUES (NULL), (PARSE_JSON('"abc"')))
           SELECT * FROM v"#,
    );
    assert_eq!(cols.len(), 1);
    assert_eq!(cols[0].logical_type, "VARIANT");

    let mut stmt = crate::engine::parse_one("VALUES (1, 2), (3)").unwrap();
    let DFStatement::Statement(s) = &mut stmt else {
        panic!("expected statement");
    };
    let ast::Statement::Query(q) = s.as_mut() else {
        panic!("expected query");
    };
    let cols = query_columns(q, &catalog).unwrap();
    assert_eq!(
        cols.iter()
            .map(|c| c.logical_type.as_str())
            .collect::<Vec<_>>(),
        ["BIGINT", "BIGINT"]
    );
}

#[tokio::test]
async fn nested_lateral_flatten_resolves_prior_alias_inputs() {
    let (ctx, catalog) = session_with_payload_rows(vec![(
        1,
        Some(r#"{"items":[{"children":[1,2]},{"children":[3]}]}"#),
    )]);
    let (_, _, rows) = run_catalog(
        &ctx,
        &catalog,
        r#"SELECT "E"."ID", "F"."INDEX" AS "F_INDEX", "G"."INDEX" AS "G_INDEX",
                  "G"."VALUE"::VARCHAR, "G"."THIS"
           FROM "D"."S"."T" AS "E",
                LATERAL FLATTEN(INPUT => "E"."PAYLOAD":items) AS "F",
                LATERAL FLATTEN(INPUT => "F"."VALUE":children) AS "G"
           ORDER BY "F"."INDEX", "G"."INDEX""#,
    )
    .await;
    assert_eq!(
        rows,
        vec![
            expected_row(&[Some("1"), Some("0"), Some("0"), Some("1"), Some("[1,2]")]),
            expected_row(&[Some("1"), Some("0"), Some("1"), Some("2"), Some("[1,2]")]),
            expected_row(&[Some("1"), Some("1"), Some("0"), Some("3"), Some("[3]")]),
        ]
    );
}

#[tokio::test]
async fn flatten_table_and_lateral_evaluate_input_once_per_row_and_match_this() {
    let ctx = SessionContext::new();
    register(&ctx);
    let table_sql = r#"SELECT "F"."VALUE", "F"."THIS" FROM TABLE(FLATTEN(INPUT => PARSE_JSON(CONCAT('[', random()::VARCHAR, ',1]')))) AS "F""#;
    let rewritten = rewrite_sql_typed(table_sql, &TypeCatalog::empty()).unwrap();
    assert_eq!(rewritten.matches("random()").count(), 1, "{rewritten}");
    let rows = run_rewritten(&ctx, table_sql).await;
    assert_eq!(rows.len(), 2, "{rewritten}");
    let this = rows[0][1].clone().expect("THIS");
    assert_eq!(rows[1][1].as_deref(), Some(this.as_str()), "{rewritten}");
    let Json::Array(items) = parse(&this).unwrap() else {
        panic!("THIS is not an array: {this}");
    };
    assert_eq!(items.len(), 2);
    assert_eq!(items[1].to_text(), "1");
    let mut values: Vec<String> = rows.iter().map(|row| row[0].clone().unwrap()).collect();
    values.sort();
    let mut expected: Vec<String> = items.iter().map(Json::to_text).collect();
    expected.sort();
    assert_eq!(values, expected);

    let (ctx, catalog) = session_with_payload_rows(vec![(1, Some("[0]")), (2, Some("[0]"))]);
    let lateral_sql = r#"SELECT "E"."ID", "F"."INDEX", "F"."VALUE", "F"."THIS"
               FROM "D"."S"."T" AS "E",
                    LATERAL FLATTEN(INPUT => PARSE_JSON(CONCAT('[', "E"."ID"::VARCHAR, ',', random()::VARCHAR, ',1]'))) AS "F"
               ORDER BY "E"."ID", "F"."INDEX""#;
    let (rewritten, _, rows) = run_catalog(&ctx, &catalog, lateral_sql).await;
    assert_eq!(rewritten.matches("random()").count(), 1, "{rewritten}");
    assert_eq!(rows.len(), 6);
    for chunk in rows.chunks(3) {
        let id = chunk[0][0].clone().expect("ID");
        let this = chunk[0][3].clone().expect("THIS");
        assert_eq!(chunk[1][3].as_deref(), Some(this.as_str()));
        assert_eq!(chunk[2][3].as_deref(), Some(this.as_str()));
        let Json::Array(items) = parse(&this).unwrap() else {
            panic!("THIS is not an array: {this}");
        };
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].to_text(), id);
        assert_eq!(items[2].to_text(), "1");
        for (index, row) in chunk.iter().enumerate() {
            assert_eq!(row[1].as_deref(), Some(index.to_string().as_str()));
            assert_eq!(row[2].as_deref(), Some(items[index].to_text().as_str()));
        }
    }

    let (ctx, catalog) = session_with_payload_rows(vec![(1, Some(r#"{"items":[10,20]}"#))]);
    let (_, _, rows) = run_catalog(
        &ctx,
        &catalog,
        r#"SELECT "E"."ID", "F"."INDEX" AS "F_INDEX", "F"."THIS",
                  "G"."INDEX" AS "G_INDEX", "G"."VALUE"
           FROM "D"."S"."T" AS "E",
                LATERAL FLATTEN(INPUT => "E"."PAYLOAD":items) AS "F",
                LATERAL FLATTEN(INPUT => "F"."THIS") AS "G"
           ORDER BY "F"."INDEX", "G"."INDEX""#,
    )
    .await;
    assert_eq!(rows.len(), 4);
    for row in rows {
        assert_eq!(row[0].as_deref(), Some("1"));
        assert_eq!(row[2].as_deref(), Some("[10,20]"));
    }
}

#[tokio::test]
async fn is_null_value_uses_logical_type_for_rows_paths_views_and_flatten() {
    let rows = vec![
        (1, Some("null")),
        (2, Some("\"null\"")),
        (3, Some(r#"{"a":null,"b":"null","c":1}"#)),
        (4, None),
        (5, Some(r#"[null,"null",1]"#)),
    ];
    let (ctx, catalog) = session_with_payload_rows(rows);
    let (_, fields, actual) = run_catalog_result(
        &ctx,
        &catalog,
        r#"SELECT
               IS_NULL_VALUE('null') AS "VARCHAR_NULL",
               IS_NULL_VALUE(PARSE_JSON('"null"')::VARCHAR) AS "CAST_STRING_NULL",
               IS_NULL_VALUE(PARSE_JSON('null')) AS "JSON_NULL",
               IS_NULL_VALUE(PARSE_JSON('"null"')) AS "JSON_STRING",
               IS_NULL_VALUE(TO_JSON(PARSE_JSON('null'))) AS "TO_JSON_NULL",
               IS_NULL_VALUE(TO_JSON(PARSE_JSON('"null"'))) AS "TO_JSON_STRING",
               IS_NULL_VALUE(NULL) AS "SQL_NULL",
               IS_NULL_VALUE(NULLIF(PARSE_JSON('null'),'x')) AS "NULLIF_JSON_NULL",
               IS_NULL_VALUE(NULLIF(PARSE_JSON('"null"'),'x')) AS "NULLIF_JSON_STRING",
               IS_NULL_VALUE(NULLIF('null','x')) AS "NULLIF_VARCHAR",
               IS_NULL_VALUE(CASE WHEN TRUE THEN PARSE_JSON('null') ELSE NULL END) AS "CASE_JSON_NULL",
               IS_NULL_VALUE(CASE WHEN TRUE THEN 'null' ELSE NULL END) AS "CASE_VARCHAR_NULL"
           FROM "D"."S"."T" WHERE "ID" = 1"#,
    )
    .await
    .unwrap();
    assert_eq!(
        fields,
        [
            "VARCHAR_NULL",
            "CAST_STRING_NULL",
            "JSON_NULL",
            "JSON_STRING",
            "TO_JSON_NULL",
            "TO_JSON_STRING",
            "SQL_NULL",
            "NULLIF_JSON_NULL",
            "NULLIF_JSON_STRING",
            "NULLIF_VARCHAR",
            "CASE_JSON_NULL",
            "CASE_VARCHAR_NULL",
        ]
    );
    assert_eq!(
        actual,
        vec![expected_row(&[
            Some("false"),
            Some("false"),
            Some("true"),
            Some("false"),
            Some("false"),
            Some("false"),
            None,
            Some("true"),
            Some("false"),
            Some("false"),
            Some("true"),
            Some("false"),
        ])]
    );

    let (_, fields, actual) = run_catalog_result(
        &ctx,
        &catalog,
        r#"SELECT IS_NULL_VALUE("V") AS "N"
           FROM (VALUES (NULL), (NULL)) AS "A"("V")"#,
    )
    .await
    .unwrap();
    assert_eq!(fields, ["N"]);
    assert_eq!(actual, vec![expected_row(&[None]), expected_row(&[None])]);

    let (_, _, actual) = run_catalog_result(
        &ctx,
        &catalog,
        r#"SELECT "ID",
                  IS_NULL_VALUE("PAYLOAD") AS "COL",
                  IS_NULL_VALUE("PAYLOAD":a) AS "PATH_A",
                  IS_NULL_VALUE("PAYLOAD":b) AS "PATH_B",
                  IS_NULL_VALUE("PAYLOAD":c) AS "PATH_C"
           FROM "D"."S"."T" ORDER BY "ID""#,
    )
    .await
    .unwrap();
    assert_eq!(
        actual,
        vec![
            expected_row(&[Some("1"), Some("true"), None, None, None]),
            expected_row(&[Some("2"), Some("false"), None, None, None]),
            expected_row(&[
                Some("3"),
                Some("false"),
                Some("true"),
                Some("false"),
                Some("false")
            ]),
            expected_row(&[Some("4"), None, None, None, None]),
            expected_row(&[Some("5"), Some("false"), None, None, None]),
        ]
    );

    let (_, _, actual) = run_catalog_result(
        &ctx,
        &catalog,
        r#"SELECT "F"."INDEX",
                  IS_NULL_VALUE("F"."VALUE") AS "VAL",
                  IS_NULL_VALUE("F"."THIS") AS "THIS"
           FROM TABLE(FLATTEN(INPUT => PARSE_JSON('["null",null,1]'))) AS "F"
           ORDER BY "F"."INDEX""#,
    )
    .await
    .unwrap();
    assert_eq!(
        actual,
        vec![
            expected_row(&[Some("0"), Some("false"), Some("false")]),
            expected_row(&[Some("1"), Some("true"), Some("false")]),
            expected_row(&[Some("2"), Some("false"), Some("false")]),
        ]
    );
    let (_, _, actual) = run_catalog_result(
        &ctx,
        &catalog,
        r#"SELECT "F"."INDEX",
                  IS_NULL_VALUE("F"."VALUE") AS "VAL",
                  IS_NULL_VALUE("F"."THIS") AS "THIS"
           FROM "D"."S"."T" AS "E",
                LATERAL FLATTEN(INPUT => "E"."PAYLOAD") AS "F"
           WHERE "E"."ID" = 5 ORDER BY "F"."INDEX""#,
    )
    .await
    .unwrap();
    assert_eq!(
        actual,
        vec![
            expected_row(&[Some("0"), Some("true"), Some("false")]),
            expected_row(&[Some("1"), Some("false"), Some("false")]),
            expected_row(&[Some("2"), Some("false"), Some("false")]),
        ]
    );

    let (ctx, catalog) = session_with_to_json_fixture();
    let (_, _, actual) = run_catalog_result(
        &ctx,
        &catalog,
        r#"SELECT "ID", IS_NULL_VALUE("V") AS "V", IS_NULL_VALUE("TXT") AS "TXT"
           FROM "D"."S"."J" ORDER BY "ID""#,
    )
    .await
    .unwrap();
    assert_eq!(
        actual,
        vec![
            expected_row(&[Some("1"), Some("true"), Some("false")]),
            expected_row(&[Some("2"), Some("false"), Some("false")]),
        ]
    );

    let base = test_binding(
        "D.S.T",
        &[("ID", "BIGINT"), ("PAYLOAD", "VARIANT"), ("TXT", "VARCHAR")],
    );
    let view = test_view(
        "D.S.VW",
        r#"SELECT "PAYLOAD" AS "P", "TXT" AS "T" FROM "D"."S"."T""#,
        &[("P", "UNKNOWN"), ("T", "UNKNOWN")],
    );
    let view_catalog = TypeCatalog::from_scope(&[base], &[view]);
    let sql = rewrite_sql_typed(
        r#"SELECT IS_NULL_VALUE("P") AS "P", IS_NULL_VALUE("T") AS "T" FROM "D"."S"."VW""#,
        &view_catalog,
    )
    .unwrap();
    assert!(sql.contains(r#"IS_NULL_VALUE("P")"#), "{sql}");
    assert!(sql.contains(r#"__lh_value_is_null_value("T")"#), "{sql}");
}

#[tokio::test]
async fn flatten_this_reference_counts_repeated_input_size_against_limit() {
    let input = format!("[{}]", vec!["0"; 5800].join(","));
    assert_eq!(input.len(), 11601);
    assert!(flatten_rows(&input, 0, false, false).is_ok());
    let error = flatten_rows(&input, 0, true, false).unwrap_err();
    assert_eq!(error.code, ErrorCode::ResourceLimitExceeded);
    assert!(error.message.contains("FLATTEN result exceeds"));

    let (ctx, catalog) = session_with_payload_rows(vec![(1, Some(input.as_str()))]);
    let lateral = |projection: &str| {
        format!(
            r#"SELECT {projection}
               FROM "D"."S"."T" AS "E",
                    LATERAL FLATTEN(INPUT => "E"."PAYLOAD") AS "F""#
        )
    };
    for sql in [
        lateral(r#"COUNT(*)"#),
        lateral(r#"COUNT("F"."VALUE")"#),
        lateral(r#"COUNT("E"."ID")"#),
    ] {
        let (_, _, rows) = run_catalog(&ctx, &catalog, &sql).await;
        assert_eq!(rows, vec![vec![Some("5800".into())]], "{sql}");
    }
    for sql in [
        lateral(r#"COUNT("F"."THIS")"#),
        lateral("*"),
        lateral(r#""F".*"#),
    ] {
        let err = catalog_error(&ctx, &catalog, &sql).await;
        assert!(err.contains("FLATTEN result exceeds"), "{sql}: {err}");
    }
    for sql in [
        r#"SELECT COUNT(*) FROM (
               SELECT "E".* FROM "D"."S"."T" AS "E",
               LATERAL FLATTEN(INPUT => "E"."PAYLOAD") AS "F"
           ) AS "X""#,
        r#"SELECT COUNT(*) FROM (
               SELECT "F".* EXCLUDE ("THIS") FROM "D"."S"."T" AS "E",
               LATERAL FLATTEN(INPUT => "E"."PAYLOAD") AS "F"
           ) AS "X""#,
    ] {
        let (_, _, rows) = run_catalog(&ctx, &catalog, sql).await;
        assert_eq!(rows, vec![vec![Some("5800".into())]], "{sql}");
    }

    let table = |projection: &str| {
        format!(
            r#"SELECT {projection}
               FROM TABLE(FLATTEN(INPUT => PARSE_JSON('{input}'))) AS "F""#
        )
    };
    for sql in [table(r#"COUNT(*)"#), table(r#"COUNT("F"."VALUE")"#)] {
        let (_, _, rows) = run_catalog(&ctx, &catalog, &sql).await;
        assert_eq!(rows, vec![vec![Some("5800".into())]], "{sql}");
    }
    for sql in [table(r#"COUNT("F"."THIS")"#), table("*"), table(r#""F".*"#)] {
        let err = catalog_error(&ctx, &catalog, &sql).await;
        assert!(err.contains("FLATTEN result exceeds"), "{sql}: {err}");
    }
    let sql = format!(
        r#"SELECT COUNT(*) FROM (
               SELECT "F".* EXCLUDE ("THIS")
               FROM TABLE(FLATTEN(INPUT => PARSE_JSON('{input}'))) AS "F"
           ) AS "X""#
    );
    let (_, _, rows) = run_catalog(&ctx, &catalog, &sql).await;
    assert_eq!(rows, vec![vec![Some("5800".into())]], "{sql}");

    let join_on_this = format!(
        r#"SELECT COUNT(*) FROM TABLE(FLATTEN(INPUT => PARSE_JSON('{input}'))) AS "F"
           JOIN (SELECT 1 AS "K") AS "X" ON LENGTH("F"."THIS") > "X"."K""#
    );
    let err = catalog_error(&ctx, &catalog, &join_on_this).await;
    assert!(
        err.contains("FLATTEN result exceeds"),
        "{join_on_this}: {err}"
    );
    let join_on_value = format!(
        r#"SELECT COUNT(*) FROM TABLE(FLATTEN(INPUT => PARSE_JSON('{input}'))) AS "F"
           JOIN (SELECT 1 AS "K") AS "X" ON LENGTH("F"."VALUE") >= "X"."K""#
    );
    let (_, _, rows) = run_catalog(&ctx, &catalog, &join_on_value).await;
    assert_eq!(rows, vec![vec![Some("5800".into())]], "{join_on_value}");
    let using_this = format!(
        r#"SELECT COUNT(*) FROM TABLE(FLATTEN(INPUT => PARSE_JSON('{input}'))) AS "F"
           JOIN (SELECT 'x' AS "THIS") AS "X" USING ("THIS")"#
    );
    let err = catalog_error(&ctx, &catalog, &using_this).await;
    assert!(
        err.contains("FLATTEN result exceeds"),
        "{using_this}: {err}"
    );
    let using_seq = format!(
        r#"SELECT COUNT(*) FROM TABLE(FLATTEN(INPUT => PARSE_JSON('{input}'))) AS "F"
           JOIN (SELECT CAST(0 AS BIGINT) AS "SEQ") AS "X" USING ("SEQ")"#
    );
    let (_, _, rows) = run_catalog(&ctx, &catalog, &using_seq).await;
    assert_eq!(rows, vec![vec![Some("5800".into())]], "{using_seq}");
    let natural_this = format!(
        r#"SELECT COUNT(*) FROM TABLE(FLATTEN(INPUT => PARSE_JSON('{input}'))) AS "F"
           NATURAL JOIN (SELECT 'x' AS "THIS") AS "X""#
    );
    let err = catalog_error(&ctx, &catalog, &natural_this).await;
    assert!(
        err.contains("FLATTEN result exceeds"),
        "{natural_this}: {err}"
    );
    let natural_seq = format!(
        r#"SELECT COUNT(*) FROM TABLE(FLATTEN(INPUT => PARSE_JSON('{input}'))) AS "F"
           NATURAL JOIN (SELECT CAST(0 AS BIGINT) AS "SEQ") AS "X""#
    );
    let (_, _, rows) = run_catalog(&ctx, &catalog, &natural_seq).await;
    assert_eq!(rows, vec![vec![Some("5800".into())]], "{natural_seq}");
}

#[tokio::test]
async fn flatten_natural_join_uses_known_table_schema_for_this() {
    use datafusion::arrow::array::{Int64Array, RecordBatch, StringArray};
    use datafusion::arrow::datatypes::{DataType, Field, Schema as ArrowSchema};
    use datafusion::datasource::MemTable;

    let input = format!("[{}]", vec!["0"; 5800].join(","));
    let (ctx, mut catalog) = session_with_payload_rows(vec![(1, Some(input.as_str()))]);

    let seq_schema = Arc::new(ArrowSchema::new(vec![Field::new(
        "SEQ",
        DataType::Int64,
        false,
    )]));
    let seq_batch = RecordBatch::try_new(
        Arc::clone(&seq_schema),
        vec![Arc::new(Int64Array::from(vec![0]))],
    )
    .unwrap();
    crate::engine::register_provider(
        &ctx,
        "D.S.JOIN_SEQ",
        Arc::new(MemTable::try_new(seq_schema, vec![vec![seq_batch]]).unwrap()),
    )
    .unwrap();
    catalog
        .tables
        .insert("D.S.JOIN_SEQ".into(), vec![column("SEQ", "BIGINT")]);

    let this_schema = Arc::new(ArrowSchema::new(vec![Field::new(
        "THIS",
        DataType::Utf8,
        true,
    )]));
    let this_batch = RecordBatch::try_new(
        Arc::clone(&this_schema),
        vec![Arc::new(StringArray::from(vec![Some("0")]))],
    )
    .unwrap();
    crate::engine::register_provider(
        &ctx,
        "D.S.JOIN_THIS",
        Arc::new(MemTable::try_new(this_schema, vec![vec![this_batch]]).unwrap()),
    )
    .unwrap();
    catalog
        .tables
        .insert("D.S.JOIN_THIS".into(), vec![column("THIS", "VARCHAR")]);

    let alias_schema = Arc::new(ArrowSchema::new(vec![Field::new(
        "K",
        DataType::Utf8,
        false,
    )]));
    let alias_batch = RecordBatch::try_new(
        Arc::clone(&alias_schema),
        vec![Arc::new(StringArray::from(vec![Some("x")]))],
    )
    .unwrap();
    crate::engine::register_provider(
        &ctx,
        "D.S.JOIN_ALIAS",
        Arc::new(MemTable::try_new(alias_schema, vec![vec![alias_batch]]).unwrap()),
    )
    .unwrap();
    catalog
        .tables
        .insert("D.S.JOIN_ALIAS".into(), vec![column("K", "VARCHAR")]);

    let flatten = |join: &str| {
        format!(
            r#"SELECT COUNT(*) FROM TABLE(FLATTEN(INPUT => PARSE_JSON('{input}'))) AS "F" {join}"#
        )
    };

    let sql = flatten(r#"NATURAL JOIN "D"."S"."JOIN_SEQ" AS "J""#);
    let (_, _, rows) = run_catalog_result(&ctx, &catalog, &sql)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
    assert_eq!(rows, vec![vec![Some("5800".into())]], "{sql}");

    let sql = flatten(r#"JOIN "D"."S"."JOIN_SEQ" AS "J" USING ("SEQ")"#);
    let (_, _, rows) = run_catalog_result(&ctx, &catalog, &sql)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
    assert_eq!(rows, vec![vec![Some("5800".into())]], "{sql}");

    let sql = flatten(r#"NATURAL JOIN "D"."S"."JOIN_THIS" AS "J""#);
    let err = catalog_error(&ctx, &catalog, &sql).await;
    assert!(err.contains("FLATTEN result exceeds"), "{sql}: {err}");

    let sql = flatten(r#"NATURAL JOIN "D"."S"."JOIN_THIS" AS "J" ("VALUE")"#);
    let rewritten = rewrite_sql_typed(&sql, &catalog).unwrap();
    assert!(
        rewritten.contains("__lh_flatten_rows(\"__SHIROKUMA_FLAT_INPUT\", 1, false, '', 'BOTH')"),
        "{sql}: {rewritten}"
    );

    let sql = flatten(r#"NATURAL JOIN "D"."S"."JOIN_ALIAS" AS "J" ("THIS")"#);
    let rewritten = rewrite_sql_typed(&sql, &catalog).unwrap();
    assert!(
        rewritten.contains("__lh_flatten_rows(\"__SHIROKUMA_FLAT_INPUT\", 1, true, '', 'BOTH')"),
        "{sql}: {rewritten}"
    );

    let cte_seq = format!(
        r#"WITH "J" AS (SELECT CAST(0 AS BIGINT) AS "SEQ")
           SELECT COUNT(*) FROM TABLE(FLATTEN(INPUT => PARSE_JSON('{input}'))) AS "F"
           NATURAL JOIN "J""#
    );
    let (_, _, rows) = run_catalog_result(&ctx, &catalog, &cte_seq)
        .await
        .unwrap_or_else(|e| panic!("{cte_seq}: {e}"));
    assert_eq!(rows, vec![vec![Some("5800".into())]], "{cte_seq}");

    let cte_this = format!(
        r#"WITH "J" AS (SELECT 'x' AS "THIS")
           SELECT COUNT(*) FROM TABLE(FLATTEN(INPUT => PARSE_JSON('{input}'))) AS "F"
           NATURAL JOIN "J""#
    );
    let err = catalog_error(&ctx, &catalog, &cte_this).await;
    assert!(err.contains("FLATTEN result exceeds"), "{cte_this}: {err}");
}

#[tokio::test]
async fn cte_and_derived_aliases_keep_having_qualify_scope_types() {
    let (ctx, catalog) = session_with_typed_tables();

    let (rewritten, fields, actual) = run_catalog_result(
        &ctx,
        &catalog,
        r#"WITH "C" AS (
               SELECT "N", "V" AS "X"
               FROM "D"."S"."A"
           )
           SELECT MIN("X") AS "M"
           FROM "C"
           HAVING "M"::VARCHAR = 'abc'"#,
    )
    .await
    .unwrap();
    assert_eq!(fields, ["M"]);
    assert!(
        rewritten.contains("__lh_variant_cast_varchar"),
        "{rewritten}"
    );
    assert_eq!(actual, vec![expected_row(&[Some(r#""abc""#)])]);

    let (rewritten, fields, actual) = run_catalog_result(
        &ctx,
        &catalog,
        r#"WITH "C" AS (
               SELECT "N", "TXT" AS "X"
               FROM "D"."S"."B"
           )
           SELECT MIN("X") AS "M"
           FROM "C"
           HAVING "M"::VARCHAR = 'x'"#,
    )
    .await
    .unwrap();
    assert_eq!(fields, ["M"]);
    assert!(
        !rewritten.contains("__lh_variant_cast_varchar"),
        "{rewritten}"
    );
    assert_eq!(actual, vec![expected_row(&[Some("x")])]);

    let (rewritten, fields, actual) = run_catalog_result(
        &ctx,
        &catalog,
        r#"SELECT "N", FIRST_VALUE("V") OVER (ORDER BY "N") AS "FV"
           FROM (
               SELECT "N", TO_JSON("V") AS "V"
               FROM "D"."S"."A"
           ) AS "C"
           QUALIFY "FV"::VARCHAR = '"abc"'
           ORDER BY "N""#,
    )
    .await
    .unwrap();
    assert_eq!(fields, ["N", "FV"]);
    assert!(rewritten.contains("__lh_variant_to_json"), "{rewritten}");
    assert!(
        !rewritten.contains("__lh_variant_cast_varchar"),
        "{rewritten}"
    );
    assert_eq!(
        actual,
        vec![
            expected_row(&[Some("10"), Some(r#""abc""#)]),
            expected_row(&[Some("20"), Some(r#""abc""#)]),
        ]
    );
}

#[tokio::test]
async fn lateral_flatten_aliases_casts_keep_json_null_and_this() {
    let rows = vec![
        (
            1,
            Some(r#"{"obj":{"nullval":null,"text":"null","nested":[1]},"arr":[null,"null",7]}"#),
        ),
        (2, None),
        (3, Some("null")),
        (4, Some(r#"{"arr":[]}"#)),
    ];
    let (ctx, catalog) = session_with_payload_rows(rows);
    let object = r#"{"nullval":null,"text":"null","nested":[1]}"#;

    let (rewritten, fields, actual) = run_catalog_result(
        &ctx,
        &catalog,
        r#"WITH "C" AS (
               SELECT "ID", "PAYLOAD":obj AS "O"
               FROM "D"."S"."T"
           )
           SELECT "C"."ID", "F"."KEY", "F"."PATH",
                  "F"."VALUE"::VARCHAR AS "VT",
                  TO_JSON("F"."VALUE") AS "VJ",
                  "F"."THIS"::VARCHAR AS "TT",
                  TO_JSON("F"."THIS") AS "TJ"
           FROM "C",
                LATERAL FLATTEN(INPUT => "C"."O") AS "F"
           ORDER BY "C"."ID", "F"."KEY""#,
    )
    .await
    .unwrap();
    assert_eq!(fields, ["ID", "KEY", "PATH", "VT", "VJ", "TT", "TJ"]);
    assert!(rewritten.contains("__lh_flatten_rows"), "{rewritten}");
    assert!(rewritten.contains("__lh_flat_this"), "{rewritten}");
    assert!(
        rewritten.contains("__lh_variant_cast_varchar"),
        "{rewritten}"
    );
    assert_eq!(
        actual,
        vec![
            expected_row(&[
                Some("1"),
                Some("nested"),
                Some("['nested']"),
                Some("[1]"),
                Some("[1]"),
                Some(object),
                Some(object),
            ]),
            expected_row(&[
                Some("1"),
                Some("nullval"),
                Some("['nullval']"),
                None,
                Some("null"),
                Some(object),
                Some(object),
            ]),
            expected_row(&[
                Some("1"),
                Some("text"),
                Some("['text']"),
                Some("null"),
                Some(r#""null""#),
                Some(object),
                Some(object),
            ]),
        ]
    );

    let (rewritten, fields, actual) = run_catalog_result(
        &ctx,
        &catalog,
        r#"WITH "C" AS (
               SELECT "ID", "PAYLOAD":arr AS "A"
               FROM "D"."S"."T"
           )
           SELECT "C"."ID", "F"."INDEX",
                  "F"."VALUE"::VARCHAR AS "VT",
                  IS_NULL_VALUE("F"."VALUE") AS "VN",
                  TO_JSON("F"."VALUE") AS "VJ",
                  "F"."THIS"::VARCHAR AS "TT"
           FROM "C",
                LATERAL FLATTEN(INPUT => "C"."A") AS "F"
           ORDER BY "C"."ID", "F"."INDEX""#,
    )
    .await
    .unwrap();
    assert_eq!(fields, ["ID", "INDEX", "VT", "VN", "VJ", "TT"]);
    assert!(rewritten.contains("__lh_flatten_rows"), "{rewritten}");
    assert!(rewritten.contains("__lh_flat_this"), "{rewritten}");
    assert_eq!(
        actual,
        vec![
            expected_row(&[
                Some("1"),
                Some("0"),
                None,
                Some("true"),
                Some("null"),
                Some(r#"[null,"null",7]"#),
            ]),
            expected_row(&[
                Some("1"),
                Some("1"),
                Some("null"),
                Some("false"),
                Some(r#""null""#),
                Some(r#"[null,"null",7]"#),
            ]),
            expected_row(&[
                Some("1"),
                Some("2"),
                Some("7"),
                Some("false"),
                Some("7"),
                Some(r#"[null,"null",7]"#),
            ]),
        ]
    );
}

#[tokio::test]
async fn policy_row_access_on_variant_path_filters_before_masked_flatten() {
    use crate::context::SecurityContext;
    use crate::policy::{
        MaskSpec, Origin, PolicyArg, ResolvedPolicies, ResolvedTable, RowAccessSpec, Scope,
        build_session,
    };
    use datafusion::arrow::array::{Int64Array, RecordBatch, StringArray};
    use datafusion::arrow::datatypes::{DataType, Field, Schema};
    use datafusion::datasource::MemTable;

    let schema = Arc::new(Schema::new(vec![
        Field::new("ID", DataType::Int64, false),
        Field::new("TAG", DataType::Utf8, true),
        Field::new("PAYLOAD", DataType::Utf8, true),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(vec![1, 2, 3, 4, 5])),
            Arc::new(StringArray::from(vec![
                Some(r#"{"kind":"keep","n":1}"#),
                Some(r#"{"kind":"drop","n":2}"#),
                Some(r#"{"kind":"keep","n":3}"#),
                Some(r#"{"kind":"keep","n":4}"#),
                None,
            ])),
            Arc::new(StringArray::from(vec![
                Some(r#"{"items":[10,20]}"#),
                Some(r#"{"items":[30]}"#),
                Some(r#"{"items":[null,"x"]}"#),
                None,
                Some(r#"{"items":[99]}"#),
            ])),
        ],
    )
    .unwrap();
    let table = ResolvedTable {
        name: "DB.S.T".into(),
        provider: Arc::new(MemTable::try_new(schema, vec![vec![batch]]).unwrap()),
        policies: ResolvedPolicies {
            row_access: Some(RowAccessSpec {
                policy: "RAP".into(),
                body: "tag:kind::VARCHAR = 'keep'".into(),
                args: vec![PolicyArg {
                    name: "tag".into(),
                    column: "TAG".into(),
                }],
                visible: false,
            }),
            masks: vec![MaskSpec {
                policy: "VM".into(),
                column: "PAYLOAD".into(),
                body: "CASE WHEN IS_ROLE_IN_SESSION('PII_READER') THEN val ELSE PARSE_JSON('{\"items\":[null,\"masked\"]}') END".into(),
                args: vec![PolicyArg {
                    name: "val".into(),
                    column: "PAYLOAD".into(),
                }],
                visible: false,
            }],
            mapping: vec![],
            column_types: vec![
                ("ID".into(), "BIGINT".into()),
                ("TAG".into(), "VARIANT".into()),
                ("PAYLOAD".into(), "VARIANT".into()),
            ],
        },
        origin: Origin::Managed,
    };
    let session = |role: &str, roles: Vec<&str>| SecurityContext {
        role: role.into(),
        roles: roles.into_iter().map(str::to_string).collect(),
        ..Default::default()
    };
    let restricted = build_session(
        session("ANALYST", vec!["ANALYST", "PUBLIC"]),
        Scope {
            tables: vec![table.clone()],
            views: vec![],
        },
    )
    .await
    .unwrap();
    let privileged = build_session(
        session("PII_READER", vec!["PII_READER", "PUBLIC"]),
        Scope {
            tables: vec![table],
            views: vec![],
        },
    )
    .await
    .unwrap();

    let sql = r#"WITH "C" AS (
        SELECT "ID", "PAYLOAD":items AS "ITEMS"
        FROM "DB"."S"."T"
    )
    SELECT "C"."ID", "F"."INDEX" AS "IDX",
           "F"."VALUE"::VARCHAR AS "VT",
           IS_NULL_VALUE("F"."VALUE") AS "VN",
           "F"."THIS"::VARCHAR AS "TT"
    FROM "C",
         LATERAL FLATTEN(INPUT => "C"."ITEMS") AS "F"
    ORDER BY "C"."ID", "F"."INDEX""#;
    let rewritten = run_catalog_result(&restricted, &TypeCatalog::empty(), sql)
        .await
        .unwrap();
    assert_eq!(rewritten.1, ["ID", "IDX", "VT", "VN", "TT"]);
    assert!(rewritten.0.contains("__lh_flatten_rows"), "{}", rewritten.0);
    assert!(rewritten.0.contains("__lh_flat_this"), "{}", rewritten.0);
    let masked = r#"[null,"masked"]"#;
    let masked_row = |id: &str, index: &str| {
        expected_row(&[Some(id), Some(index), None, Some("true"), Some(masked)])
    };
    let masked_value_row = |id: &str| {
        expected_row(&[
            Some(id),
            Some("1"),
            Some("masked"),
            Some("false"),
            Some(masked),
        ])
    };
    assert_eq!(
        rewritten.2,
        vec![
            masked_row("1", "0"),
            masked_value_row("1"),
            masked_row("3", "0"),
            masked_value_row("3"),
            masked_row("4", "0"),
            masked_value_row("4"),
        ]
    );

    let (_, fields, actual) = run_catalog_result(&privileged, &TypeCatalog::empty(), sql)
        .await
        .unwrap();
    assert_eq!(fields, ["ID", "IDX", "VT", "VN", "TT"]);
    assert_eq!(
        actual,
        vec![
            expected_row(&[
                Some("1"),
                Some("0"),
                Some("10"),
                Some("false"),
                Some("[10,20]"),
            ]),
            expected_row(&[
                Some("1"),
                Some("1"),
                Some("20"),
                Some("false"),
                Some("[10,20]"),
            ]),
            expected_row(&[
                Some("3"),
                Some("0"),
                None,
                Some("true"),
                Some(r#"[null,"x"]"#),
            ]),
            expected_row(&[
                Some("3"),
                Some("1"),
                Some("x"),
                Some("false"),
                Some(r#"[null,"x"]"#),
            ]),
        ]
    );
}

#[tokio::test]
async fn normal_secure_views_and_explain_keep_variant_types() {
    use crate::context::SecurityContext;
    use crate::policy::{
        Origin, ResolvedPolicies, ResolvedTable, ResolvedView, Scope, build_session,
    };
    use datafusion::arrow::array::RecordBatch;
    use datafusion::arrow::datatypes::{DataType, Field, Schema as ArrowSchema};
    use datafusion::datasource::MemTable;

    let schema = Arc::new(ArrowSchema::new(vec![
        Field::new("N", DataType::Int64, false),
        Field::new("V", DataType::Utf8, true),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(vec![1, 2, 3, 4])),
            Arc::new(StringArray::from(vec![
                Some("null"),
                Some("\"null\""),
                None,
                Some("1"),
            ])),
        ],
    )
    .unwrap();
    let table = ResolvedTable {
        name: "D.S.T".into(),
        provider: Arc::new(MemTable::try_new(schema, vec![vec![batch]]).unwrap()),
        policies: ResolvedPolicies {
            column_types: vec![
                ("N".into(), "BIGINT".into()),
                ("V".into(), "VARIANT".into()),
            ],
            ..ResolvedPolicies::none()
        },
        origin: Origin::Managed,
    };
    let sql = r#"SELECT "N", IS_NULL_VALUE("V") AS "JSON_NULL",
                         CAST("V" AS VARCHAR) AS "TEXT",
                         IS_NULL_VALUE(CAST("V" AS VARCHAR)) AS "TEXT_NULL"
                  FROM "D"."S"."T" ORDER BY "N""#;
    let expected = vec![
        expected_row(&[Some("1"), Some("true"), None, None]),
        expected_row(&[Some("2"), Some("false"), Some("null"), Some("false")]),
        expected_row(&[Some("3"), None, None, None]),
        expected_row(&[Some("4"), Some("false"), Some("1"), Some("false")]),
    ];
    for secure in [false, true] {
        let view = ResolvedView {
            name: "D.S.V".into(),
            sql: sql.into(),
            secure,
            visible: true,
            tables: vec![table.clone()],
            views: vec![],
            row_access: None,
            column_types: vec![],
            origin: Origin::Managed,
        };
        let ctx = build_session(
            SecurityContext::default(),
            Scope {
                tables: vec![],
                views: vec![view],
            },
        )
        .await
        .unwrap();
        let batches = ctx
            .sql(r#"SELECT * FROM "D"."S"."V" ORDER BY "N""#)
            .await
            .unwrap()
            .collect()
            .await
            .unwrap();
        let actual: Vec<Vec<Option<String>>> = batches
            .iter()
            .flat_map(|batch| {
                (0..batch.num_rows()).map(move |i| {
                    (0..batch.num_columns())
                        .map(|c| {
                            if batch.column(c).is_null(i) {
                                None
                            } else {
                                Some(
                                    datafusion::arrow::util::display::array_value_to_string(
                                        batch.column(c),
                                        i,
                                    )
                                    .unwrap(),
                                )
                            }
                        })
                        .collect()
                })
            })
            .collect();
        assert_eq!(actual, expected, "secure={secure}");
    }

    let ctx = build_session(
        SecurityContext::default(),
        Scope {
            tables: vec![table.clone()],
            views: vec![],
        },
    )
    .await
    .unwrap();
    let catalog = TypeCatalog::from_resolved(&[table], &[]);
    let rewritten = rewrite_sql_typed(
        r#"SELECT IS_NULL_VALUE("V") AS "C" FROM "D"."S"."T" WHERE "N" = 1"#,
        &catalog,
    )
    .unwrap();
    let (_, batches) = crate::explain::explain_prepared(&ctx, &rewritten, false, None)
        .await
        .unwrap();
    let text = batches
        .iter()
        .flat_map(|batch| {
            (0..batch.num_rows()).map(|i| {
                datafusion::arrow::util::display::array_value_to_string(batch.column(0), i).unwrap()
            })
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("is_null_value"), "{text}");
    assert!(!text.contains("__lh_value_is_null_value"), "{text}");
}

#[tokio::test]
async fn collection_constructors_distinguish_sql_and_json_nulls() {
    let ctx = SessionContext::new();
    register(&ctx);
    let rows=run_rewritten(&ctx,r#"SELECT
        TO_JSON(OBJECT_CONSTRUCT_KEEP_NULL('a', NULL)) AS a,
        TO_JSON(OBJECT_CONSTRUCT('a', NULL)) AS b,
        TO_JSON(ARRAY_CONSTRUCT_COMPACT(NULL,PARSE_JSON('null'),'null')) AS c,
        TO_JSON(OBJECT_DELETE(PARSE_JSON('{"x":12345678901234567890123456789012345678,"y":null}'),'y')) AS d,
        TO_JSON(ARRAY_CAT(PARSE_JSON('[null]'),PARSE_JSON('[3]'))) AS e,
        STRIP_NULL_VALUE(PARSE_JSON('null')) AS f"#).await;
    assert_eq!(
        rows[0],
        [
            Some(r#"{"a":null}"#.into()),
            Some("{}".into()),
            Some(r#"[null,"null"]"#.into()),
            Some(r#"{"x":12345678901234567890123456789012345678}"#.into()),
            Some("[null,3]".into()),
            None
        ]
    );
}

#[tokio::test]
async fn outer_flatten_keeps_empty_parents_and_distinguishes_json_null() {
    let (ctx, catalog) = session_with_payload_rows(vec![(1, Some(r#"{"a":[[],[null],[1]]}"#))]);
    let (_, _, rows) = run_catalog(
        &ctx,
        &catalog,
        r#"SELECT "F"."INDEX" AS "I","G"."INDEX" AS "J","G"."VALUE","G"."THIS"
    FROM "D"."S"."T" AS "E", LATERAL FLATTEN(INPUT=>"E"."PAYLOAD":a) AS "F",
    LATERAL FLATTEN(INPUT=>"F"."VALUE", OUTER=>TRUE) AS "G" ORDER BY "F"."INDEX""#,
    )
    .await;
    assert_eq!(
        rows,
        vec![
            expected_row(&[Some("0"), None, None, None]),
            expected_row(&[Some("1"), Some("0"), Some("null"), Some("[null]")]),
            expected_row(&[Some("2"), Some("0"), Some("1"), Some("[1]")])
        ]
    );
    let standalone=run_rewritten(&ctx,"SELECT f.\"INDEX\", f.\"VALUE\", f.\"THIS\" FROM TABLE(FLATTEN(INPUT=>PARSE_JSON('{}'),OUTER=>TRUE)) f").await;
    assert_eq!(standalone, vec![expected_row(&[None, None, None])]);
}

#[tokio::test]
async fn path_mode_outer_and_special_keys() {
    let (ctx, catalog) = session_with_payload_rows(vec![(1, Some(r#"{"a.b":[{"雪":[3]}]}"#))]);
    let (_,_,rows)=run_catalog(&ctx,&catalog,r#"SELECT "F"."PATH","F"."VALUE","F"."THIS"
      FROM "D"."S"."T" AS "E", LATERAL FLATTEN(INPUT=>"E"."PAYLOAD",PATH=>'["a.b"][0].雪',MODE=>'array') AS "F""#).await;
    assert_eq!(
        rows,
        vec![expected_row(&[
            Some(r#"["a.b"][0].雪[0]"#),
            Some("3"),
            Some("[3]")
        ])]
    );
    for option in [
        "MODE=>'BAD'",
        "PATH=>'a..b'",
        "PATH=>3",
        "MODE=>'ARRAY',MODE=>'BOTH'",
    ] {
        let sql = format!("SELECT * FROM TABLE(FLATTEN(INPUT=>PARSE_JSON('[]'),{option})) f");
        assert!(rewrite_sql_typed(&sql, &catalog).is_err(), "{option}");
    }
}
