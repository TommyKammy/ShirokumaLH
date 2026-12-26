use std::sync::Arc;

use datafusion::arrow::array::{Int64Array, RecordBatch, StringArray};
use datafusion::arrow::datatypes::{DataType, Field, Schema};
use datafusion::arrow::util::display::array_value_to_string;
use datafusion::datasource::MemTable;
use shirokuma_engine::SecurityContext;
use shirokuma_engine::policy::{
    MaskSpec, Origin, PolicyArg, ResolvedPolicies, ResolvedTable, RowAccessSpec, Scope,
    build_session,
};
use shirokuma_engine::types::iceberg_type;
use shirokuma_engine::variant::{canonicalize, is_variant_type};

#[test]
fn variant_logical_types_map_to_iceberg_string_and_validate_json() {
    for logical in ["VARIANT", "OBJECT", "ARRAY"] {
        assert!(is_variant_type(logical));
        assert!(iceberg_type(logical).is_ok());
        let parameterized = format!("{logical}(1)");
        assert!(!is_variant_type(&parameterized));
        assert!(iceberg_type(&parameterized).is_err());
    }
    assert_eq!(canonicalize("VARIANT", "null").unwrap(), "null");
    assert!(canonicalize("OBJECT", "null").is_err());
    assert!(canonicalize("ARRAY", "{}").is_err());
    let precise = r#"{"id":9007199254740993,"amount":12345678901234567890.12345678901234567890}"#;
    assert_eq!(canonicalize("VARIANT", precise).unwrap(), precise);
    assert!(canonicalize("VARIANT", r#"{"a":1,"a":2}"#).is_err());
}

fn policy_fixture() -> Arc<dyn datafusion::catalog::TableProvider> {
    let schema = Arc::new(Schema::new(vec![
        Field::new("ID", DataType::Int64, false),
        Field::new("VAL", DataType::Utf8, true),
        Field::new("PLAIN", DataType::Utf8, true),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(vec![1, 2, 3])),
            Arc::new(StringArray::from(vec![
                Some("\"abc\""),
                Some("null"),
                Some("\"keep\""),
            ])),
            Arc::new(StringArray::from(vec![
                Some("abc"),
                Some("null"),
                Some("keep"),
            ])),
        ],
    )
    .unwrap();
    let provider: Arc<dyn datafusion::catalog::TableProvider> =
        Arc::new(MemTable::try_new(schema, vec![vec![batch]]).unwrap());
    provider
}

fn fixture_column_types() -> Vec<(String, String)> {
    vec![
        ("ID".into(), "BIGINT".into()),
        ("VAL".into(), "VARIANT".into()),
        ("PLAIN".into(), "VARCHAR".into()),
    ]
}

async fn policy_rows(sql: &str, policies: ResolvedPolicies) -> Vec<Vec<Option<String>>> {
    let ctx = build_session(
        SecurityContext {
            role: "ANALYST".into(),
            roles: vec!["ANALYST".into(), "PUBLIC".into()],
            ..Default::default()
        },
        Scope {
            tables: vec![ResolvedTable {
                name: "D.S.T".into(),
                provider: policy_fixture(),
                policies,
                origin: Origin::Managed,
            }],
            views: Vec::new(),
        },
    )
    .await
    .unwrap();
    let batches = ctx.sql(sql).await.unwrap().collect().await.unwrap();
    batches
        .iter()
        .flat_map(|batch| {
            (0..batch.num_rows()).map(|i| {
                (0..batch.num_columns())
                    .map(|c| {
                        if batch.column(c).is_null(i) {
                            None
                        } else {
                            Some(array_value_to_string(batch.column(c), i).unwrap())
                        }
                    })
                    .collect()
            })
        })
        .collect()
}

#[tokio::test]
async fn policy_casts_use_declared_logical_types_and_preserve_plain_varchar() {
    let row_access = ResolvedPolicies {
        row_access: Some(RowAccessSpec {
            policy: "RAP".into(),
            body: "val::VARCHAR <> 'abc'".into(),
            args: vec![PolicyArg {
                name: "val".into(),
                column: "VAL".into(),
            }],
            visible: false,
        }),
        masks: Vec::new(),
        mapping: Vec::new(),
        column_types: fixture_column_types(),
    };
    // JSON "abc" casts to abc and is hidden; JSON null casts to SQL NULL and is hidden.
    assert_eq!(
        policy_rows(
            "SELECT \"ID\" FROM \"D\".\"S\".\"T\" ORDER BY \"ID\"",
            row_access
        )
        .await,
        vec![vec![Some("3".into())]]
    );

    let plain_access = ResolvedPolicies {
        row_access: Some(RowAccessSpec {
            policy: "RAP_PLAIN".into(),
            body: "val::VARCHAR <> 'abc'".into(),
            args: vec![PolicyArg {
                name: "val".into(),
                column: "PLAIN".into(),
            }],
            visible: false,
        }),
        masks: Vec::new(),
        mapping: Vec::new(),
        column_types: fixture_column_types(),
    };
    // Ordinary VARCHAR 'null' stays a string, not SQL NULL.
    assert_eq!(
        policy_rows(
            "SELECT \"ID\" FROM \"D\".\"S\".\"T\" ORDER BY \"ID\"",
            plain_access
        )
        .await,
        vec![vec![Some("2".into())], vec![Some("3".into())]]
    );

    let mask = ResolvedPolicies {
        row_access: None,
        masks: vec![MaskSpec {
            policy: "MASK".into(),
            column: "VAL".into(),
            body: "CASE WHEN val::VARCHAR = 'abc' THEN PARSE_JSON('\"masked\"') ELSE val END"
                .into(),
            args: vec![PolicyArg {
                name: "val".into(),
                column: "VAL".into(),
            }],
            visible: false,
        }],
        mapping: Vec::new(),
        column_types: fixture_column_types(),
    };
    assert_eq!(
        policy_rows(
            "SELECT \"ID\", \"VAL\" FROM \"D\".\"S\".\"T\" ORDER BY \"ID\"",
            mask
        )
        .await,
        vec![
            vec![Some("1".into()), Some("\"masked\"".into())],
            vec![Some("2".into()), Some("null".into())],
            vec![Some("3".into()), Some("\"keep\"".into())],
        ]
    );
}

#[test]
fn type_aliases_map_to_expected_iceberg_types() {
    use iceberg::spec::{PrimitiveType, Type};
    assert!(matches!(
        iceberg_type("DEC").unwrap(),
        Type::Primitive(PrimitiveType::Decimal {
            precision: 38,
            scale: 0
        })
    ));
    for text in [
        "CHAR VARYING",
        "CHARACTER VARYING(4)",
        "VARCHAR(4)",
        "DATETIME",
        "TIMESTAMP",
        "TIMESTAMP_NTZ(9)",
        "TIMESTAMP_LTZ",
        "TIMESTAMP_TZ",
        "DOUBLE PRECISION",
        "REAL",
        "NUMERIC(10,2)",
    ] {
        assert!(iceberg_type(text).is_ok(), "{text}");
    }
    assert!(matches!(
        iceberg_type("CHARACTER VARYING").unwrap(),
        Type::Primitive(PrimitiveType::String)
    ));
    assert!(matches!(
        iceberg_type("DATETIME").unwrap(),
        Type::Primitive(PrimitiveType::Timestamp)
    ));
}
