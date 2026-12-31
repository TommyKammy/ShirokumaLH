//! 数値演算の規則（仕様書 §10.2）の契約テスト。カタログを使わず、メモリ上の表で確かめる。

use std::sync::Arc;

use datafusion::arrow::array::{Array, Decimal128Array, Int64Array, RecordBatch};
use datafusion::arrow::datatypes::{DataType, Field, Schema};
use datafusion::datasource::MemTable;
use shirokuma_engine::engine::session;
use shirokuma_engine::error::{EngineError, ErrorCode};

async fn ctx() -> datafusion::prelude::SessionContext {
    let ctx = session(&[]).unwrap();
    let schema = Arc::new(Schema::new(vec![Field::new("N", DataType::Int64, false)]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![Arc::new(Int64Array::from(vec![i64::MAX, i64::MAX, 7]))],
    )
    .unwrap();
    ctx.register_table(
        datafusion::sql::TableReference::bare("T"),
        Arc::new(MemTable::try_new(schema, vec![vec![batch]]).unwrap()),
    )
    .unwrap();
    ctx
}

async fn run(sql: &str) -> Result<Vec<RecordBatch>, EngineError> {
    let ctx = ctx().await;
    let df = ctx.sql(sql).await.map_err(EngineError::from)?;
    df.collect().await.map_err(EngineError::from)
}

#[tokio::test]
async fn integer_overflow_is_an_error_not_a_wraparound() {
    let err = run("SELECT N + 1 FROM T").await.unwrap_err();
    assert_eq!(err.code, ErrorCode::NumericValueOutOfRange, "{err}");
    let err = run("SELECT N * 2 FROM T").await.unwrap_err();
    assert_eq!(err.code, ErrorCode::NumericValueOutOfRange, "{err}");
    let err = run("SELECT 9223372036854775807 + 1").await.unwrap_err();
    assert_eq!(err.code, ErrorCode::NumericValueOutOfRange, "{err}");
}

#[tokio::test]
async fn sum_of_integers_is_decimal_38_0_and_does_not_overflow() {
    let batches = run("SELECT SUM(N) AS S FROM T").await.unwrap();
    let col = batches[0].column(0);
    assert_eq!(col.data_type(), &DataType::Decimal128(38, 0));
    let v = col
        .as_any()
        .downcast_ref::<Decimal128Array>()
        .unwrap()
        .value(0);
    assert_eq!(v, 2 * i64::MAX as i128 + 7);
    // 別名なしでも、列名は元の式の名前のまま。
    let batches = run("SELECT SUM(N) FROM T").await.unwrap();
    assert_eq!(batches[0].schema().field(0).name(), "sum(T.N)");
    assert_eq!(
        batches[0].column(0).data_type(),
        &DataType::Decimal128(38, 0)
    );
}

#[tokio::test]
async fn avg_of_integers_and_integer_division_are_decimal_38_6() {
    let batches = run("SELECT AVG(N) FROM T WHERE N = 7").await.unwrap();
    let col = batches[0].column(0);
    assert_eq!(col.data_type(), &DataType::Decimal128(38, 6));
    assert_eq!(
        col.as_any()
            .downcast_ref::<Decimal128Array>()
            .unwrap()
            .value(0),
        7_000_000
    );

    let batches = run("SELECT N / 2 AS Q FROM T WHERE N = 7").await.unwrap();
    let col = batches[0].column(0);
    assert_eq!(col.data_type(), &DataType::Decimal128(38, 6));
    assert_eq!(
        col.as_any()
            .downcast_ref::<Decimal128Array>()
            .unwrap()
            .value(0),
        3_500_000
    );

    let batches = run("SELECT 1 / 3").await.unwrap();
    let col = batches[0].column(0);
    assert_eq!(col.data_type(), &DataType::Decimal128(38, 6));
    assert_eq!(
        col.as_any()
            .downcast_ref::<Decimal128Array>()
            .unwrap()
            .value(0),
        333_333
    );
}

#[tokio::test]
async fn sum_inside_an_expression_keeps_working() {
    let batches = run("SELECT SUM(N) - SUM(N) + 1 AS X FROM T").await.unwrap();
    let col = batches[0].column(0);
    assert!(
        matches!(col.data_type(), DataType::Decimal128(_, 0)),
        "{:?}",
        col.data_type()
    );
    assert_eq!(col.len(), 1);
}

#[tokio::test]
async fn sum_with_group_by_is_decimal_38_0() {
    let ctx = ctx().await;
    let df = ctx
        .sql("SELECT N, SUM(N) AS S FROM T GROUP BY N ORDER BY N")
        .await
        .unwrap();
    let batches = df.collect().await.unwrap();
    assert_eq!(
        batches[0].schema().field(1).data_type(),
        &DataType::Decimal128(38, 0)
    );
}

#[tokio::test]
async fn sum_with_group_by_on_a_nullable_column_with_field_ids() {
    let ctx = session(&[]).unwrap();
    let field = Field::new("ID", DataType::Int64, true).with_metadata(
        std::collections::HashMap::from([("PARQUET:field_id".to_string(), "1".to_string())]),
    );
    let schema = Arc::new(Schema::new(vec![field]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![Arc::new(Int64Array::from(vec![1, 2]))],
    )
    .unwrap();
    ctx.register_table(
        datafusion::sql::TableReference::bare("T"),
        Arc::new(MemTable::try_new(schema, vec![vec![batch]]).unwrap()),
    )
    .unwrap();
    let df = ctx
        .sql("SELECT ID, SUM(ID) AS S FROM T GROUP BY ID ORDER BY ID")
        .await
        .unwrap();
    let batches = df.collect().await.unwrap();
    assert_eq!(
        batches[0].schema().field(1).data_type(),
        &DataType::Decimal128(38, 0)
    );
}

#[tokio::test]
async fn group_by_expressions_follow_the_numeric_rules() {
    let ctx = session(&[]).unwrap();
    let schema = Arc::new(Schema::new(vec![Field::new("N", DataType::Int64, false)]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![Arc::new(Int64Array::from(vec![2, 3, i64::MAX]))],
    )
    .unwrap();
    ctx.register_table(
        datafusion::sql::TableReference::bare("T"),
        Arc::new(MemTable::try_new(schema, vec![vec![batch]]).unwrap()),
    )
    .unwrap();
    // 2/2 と 3/2 は、decimal の除算では別のグループ（1.000000 と 1.500000）。
    let batches = ctx
        .sql("SELECT N / 2 AS K, COUNT(*) AS C FROM T WHERE N < 10 GROUP BY N / 2 ORDER BY K")
        .await
        .unwrap()
        .collect()
        .await
        .unwrap();
    let rows: usize = batches.iter().map(|b| b.num_rows()).sum();
    assert_eq!(rows, 2);
    assert_eq!(
        batches[0].schema().field(0).data_type(),
        &DataType::Decimal128(38, 6)
    );
    // グループ化の式の整数のあふれもエラー。
    let err = ctx
        .sql("SELECT COUNT(*) FROM T GROUP BY N + 1")
        .await
        .map_err(EngineError::from)
        .unwrap()
        .collect()
        .await
        .map_err(EngineError::from)
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::NumericValueOutOfRange, "{err}");
}

fn single_decimal(batches: &[RecordBatch]) -> (DataType, Vec<Option<i128>>) {
    let column = batches[0].column(0);
    let data_type = column.data_type().clone();
    let values = column
        .as_any()
        .downcast_ref::<Decimal128Array>()
        .unwrap_or_else(|| panic!("expected Decimal128, got {data_type}"));
    (
        data_type,
        (0..values.len())
            .map(|i| (!values.is_null(i)).then(|| values.value(i)))
            .collect(),
    )
}

async fn decimal_value(sql: &str) -> (DataType, i128) {
    let batches = run(sql).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
    let (data_type, values) = single_decimal(&batches);
    assert_eq!(values.len(), 1, "{sql}");
    (
        data_type,
        values[0].unwrap_or_else(|| panic!("{sql}: NULL")),
    )
}

#[tokio::test]
async fn decimal_literals_and_string_casts_preserve_all_digits() {
    let positive = 123_456_789_012_345_678_901_234_567_890_i128;
    let cases = [
        (
            "SELECT 12345678901234567890.1234567890 AS V",
            DataType::Decimal128(30, 10),
            positive,
        ),
        (
            "SELECT -12345678901234567890.1234567890 AS V",
            DataType::Decimal128(30, 10),
            -positive,
        ),
        (
            "SELECT CAST('12345678901234567890.1234567890' AS NUMBER(38,10)) AS V",
            DataType::Decimal128(38, 10),
            positive,
        ),
        (
            "SELECT CAST('-12345678901234567890.1234567890' AS NUMBER(38,10)) AS V",
            DataType::Decimal128(38, 10),
            -positive,
        ),
        (
            "SELECT CAST('12345678901234567890.1234567890' AS DECIMAL(38,10)) AS V",
            DataType::Decimal128(38, 10),
            positive,
        ),
        (
            "SELECT CAST('12345678901234567890.1234567890' AS NUMERIC(38,10)) AS V",
            DataType::Decimal128(38, 10),
            positive,
        ),
    ];
    for (sql, expected_type, expected) in cases {
        let (data_type, value) = decimal_value(sql).await;
        assert_eq!(data_type, expected_type, "{sql}");
        assert_eq!(value, expected, "{sql}");
    }
    // NUMBER / DEC の既定は NUMBER(38,0)。
    for sql in [
        "SELECT CAST('42' AS NUMBER) AS V",
        "SELECT CAST('42' AS DEC) AS V",
        "SELECT CAST('42' AS DECIMAL) AS V",
        "SELECT CAST('42' AS NUMERIC) AS V",
    ] {
        let (data_type, value) = decimal_value(sql).await;
        assert_eq!(data_type, DataType::Decimal128(38, 0), "{sql}");
        assert_eq!(value, 42, "{sql}");
    }
}

#[tokio::test]
async fn decimal_boundaries_and_overflow_are_exact_and_checked() {
    let max = "9999999999999999999999999999.9999999999";
    let max_value = 99_999_999_999_999_999_999_999_999_999_999_999_999_i128;
    assert_eq!(max_value.to_string().len(), 38);
    for (sql, expected_type, expected) in [
        (
            format!("SELECT {max} AS V"),
            DataType::Decimal128(38, 10),
            max_value,
        ),
        (
            format!("SELECT -{max} AS V"),
            DataType::Decimal128(38, 10),
            -max_value,
        ),
        (
            format!("SELECT CAST('{max}' AS NUMBER(38,10)) AS V"),
            DataType::Decimal128(38, 10),
            max_value,
        ),
        (
            format!("SELECT CAST('-{max}' AS NUMBER(38,10)) AS V"),
            DataType::Decimal128(38, 10),
            -max_value,
        ),
        (
            "SELECT 0.0000000001 AS V".to_string(),
            DataType::Decimal128(10, 10),
            1,
        ),
        (
            "SELECT -0.0000000001 AS V".to_string(),
            DataType::Decimal128(10, 10),
            -1,
        ),
        (
            "SELECT CAST('0.0000000001' AS NUMBER(38,10)) AS V".to_string(),
            DataType::Decimal128(38, 10),
            1,
        ),
        (
            "SELECT CAST('-0.0000000001' AS NUMBER(38,10)) AS V".to_string(),
            DataType::Decimal128(38, 10),
            -1,
        ),
    ] {
        let (data_type, value) = decimal_value(&sql).await;
        assert_eq!(data_type, expected_type, "{sql}");
        assert_eq!(value, expected, "{sql}");
    }

    for sql in [
        "SELECT CAST('99999999999999999999999999999999999999' AS NUMBER)+CAST('0.0' AS NUMBER(2,1))",
        "SELECT CAST('10000000000000000000000000000.0000000000' AS NUMBER(38,10)) AS V",
        "SELECT CAST('-10000000000000000000000000000.0000000000' AS NUMBER(38,10)) AS V",
        "SELECT CAST(10000000000000000000000000000.0000000000 AS NUMBER(38,10)) AS V",
        "SELECT CAST(-10000000000000000000000000000.0000000000 AS NUMBER(38,10)) AS V",
    ] {
        let err = run(sql).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::NumericValueOutOfRange, "{sql}: {err}");
    }
    for sql in [
        "SELECT CAST('1' AS NUMBER(39,10)) AS V",
        "SELECT CAST('1' AS NUMBER(10,11)) AS V",
        "SELECT CAST('1' AS NUMBER(0,0)) AS V",
    ] {
        let err = run(sql).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::SyntaxError, "{sql}: {err}");
    }
}

#[tokio::test]
async fn values_follow_the_numeric_rules() {
    let batches = run("SELECT * FROM (VALUES (1 / 2))").await.unwrap();
    let col = batches[0].column(0);
    assert_eq!(col.data_type(), &DataType::Decimal128(38, 6));
    assert_eq!(
        col.as_any()
            .downcast_ref::<Decimal128Array>()
            .unwrap()
            .value(0),
        500_000
    );
    let err = run("SELECT * FROM (VALUES (9223372036854775807 + 1))")
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::NumericValueOutOfRange, "{err}");
}

#[test]
fn idempotency_keys_differ_for_every_operation_child_pair() {
    use shirokuma_core::id::OperationId;
    use shirokuma_engine::Evidence;
    let a = Evidence {
        operation: OperationId(0x0190_0000_0000_7000_8000_0000_0000_0000),
        child: 1,
    };
    let b = Evidence {
        operation: OperationId(0x0190_0000_0000_7000_8000_0000_0000_0001),
        child: 0,
    };
    assert_ne!(a.idempotency_key(), b.idempotency_key());
    assert_eq!(
        a.idempotency_key(),
        a.idempotency_key(),
        "同じ組からは同じキー"
    );
    assert!(uuid::Uuid::parse_str(&a.idempotency_key()).is_ok());
}

#[tokio::test]
async fn window_aggregates_follow_the_numeric_rules() {
    let batches = run("SELECT N, SUM(N) OVER () AS S, AVG(N) OVER () AS A FROM T ORDER BY N")
        .await
        .unwrap();
    let schema = batches[0].schema();
    assert_eq!(schema.field(1).data_type(), &DataType::Decimal128(38, 0));
    assert_eq!(schema.field(2).data_type(), &DataType::Decimal128(38, 6));
    let s = batches[0]
        .column(1)
        .as_any()
        .downcast_ref::<Decimal128Array>()
        .unwrap()
        .value(0);
    assert_eq!(s, 2 * i64::MAX as i128 + 7, "64ビットを超える合計");
    // 別名なしでも、列名は元の式の名前のまま。
    let batches = run("SELECT SUM(N) OVER () FROM T").await.unwrap();
    assert!(
        batches[0].schema().field(0).name().starts_with("sum(T.N)"),
        "{}",
        batches[0].schema().field(0).name()
    );
}

#[tokio::test]
async fn sort_join_and_filter_expressions_follow_the_numeric_rules() {
    // ORDER BY だけにある式のあふれもエラー（折り返した値で並べない）。
    let err = run("SELECT N FROM T ORDER BY N + 1 LIMIT 1")
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::NumericValueOutOfRange, "{err}");
    // ORDER BY の除算は decimal: 7/2 = 3.5 と 3 を区別して並べる。
    let batches = run("SELECT N FROM T WHERE N < 10 ORDER BY N / 2 DESC")
        .await
        .unwrap();
    assert_eq!(
        batches[0]
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .unwrap()
            .value(0),
        7
    );
    // 結合の条件の式も同じ（あふれはエラー）。
    let err = run("SELECT A.N FROM T A JOIN T B ON A.N + 1 = B.N")
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::NumericValueOutOfRange, "{err}");
    // WHERE の除算も decimal: 7 / 2 = 3.5 は 3 ではない。
    let batches = run("SELECT N FROM T WHERE N / 2 = 3").await.unwrap();
    assert_eq!(batches.iter().map(|b| b.num_rows()).sum::<usize>(), 0);
}

#[tokio::test]
async fn mixed_decimal_precision_and_wide_intermediate() {
    for (expr, p, s, n) in [
        (
            "CAST('0.99999999999999999999' AS NUMBER(20,20))*CAST('0.99999999999999999999' AS NUMBER(20,20))",
            20,
            20,
            99999999999999999998_i128,
        ),
        (
            "CAST('12.34' AS NUMBER(8,2))+CAST('0.005' AS NUMBER(6,3))",
            10,
            3,
            12345,
        ),
        ("CAST('1.00' AS NUMBER(6,2))/3", 12, 8, 33333333),
        ("CAST('1.00' AS NUMBER(6,2))*3", 25, 2, 300),
    ] {
        assert_eq!(
            decimal_value(&format!("SELECT {expr}")).await,
            (DataType::Decimal128(p, s), n)
        );
    }
}

#[tokio::test]
async fn wide_product_uses_analyzed_avg_scale() {
    let (ty,value)=decimal_value("SELECT AVG(CAST('0.5' AS NUMBER(38,20))) * CAST('0.5' AS NUMBER(38,20)) FROM (VALUES(1)) t(x)").await;
    assert_eq!(
        (ty, value),
        (DataType::Decimal128(38, 20), 25000000000000000000_i128)
    );
}

#[tokio::test]
async fn distinct_decimals_retract_only_the_last_copy() {
    for (name, scale, expected) in [
        (
            "SUM",
            2,
            vec![Some(100), Some(100), Some(300), Some(200), None],
        ),
        (
            "AVG",
            6,
            vec![
                Some(1000000),
                Some(1000000),
                Some(1500000),
                Some(2000000),
                None,
            ],
        ),
    ] {
        let batches=run(&format!("SELECT {name}(DISTINCT CAST(v AS NUMBER(20,2))) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) AS n FROM (VALUES(1,1),(2,1),(3,2),(4,NULL),(5,NULL)) t(id,v) ORDER BY id")).await.unwrap();
        assert_eq!(
            single_decimal(&batches),
            (DataType::Decimal128(38, scale), expected)
        );
    }
}

#[tokio::test]
async fn distinct_decimal_union_and_signed_half() {
    let source = "(SELECT '1.00' AS v UNION ALL SELECT '1.00' UNION ALL SELECT '2.00' UNION ALL SELECT NULL) t";
    assert_eq!(
        decimal_value(&format!(
            "SELECT SUM(DISTINCT CAST(v AS NUMBER(38,2))) FROM {source}"
        ))
        .await,
        (DataType::Decimal128(38, 2), 300)
    );
    assert_eq!(decimal_value("SELECT AVG(DISTINCT CAST(v AS NUMBER(38,8))) FROM (VALUES ('-1.00000001'),('-2.00000002'),('-1.00000001')) t(v)").await,(DataType::Decimal128(38,8),-150000002));
}

#[tokio::test]
async fn distinct_fusion_preserves_names_groups_and_filter_boundaries() {
    let ctx = ctx().await;
    let data = "FROM (SELECT k,CAST(v AS NUMBER(20,2)) AS x FROM (VALUES (1,3),(1,5),(1,3),(2,NULL)) t(k,v)) s";
    let df=ctx.sql(&format!("SELECT k,AVG(DISTINCT x) AS av,COUNT(*) AS c,SUM(DISTINCT x) AS s {data} GROUP BY k ORDER BY k")).await.unwrap();
    let plan = df
        .clone()
        .into_optimized_plan()
        .unwrap()
        .display_indent()
        .to_string();
    assert_eq!(plan.matches("lh_unique_pair(").count(), 1, "{plan}");
    let result = df.collect().await.unwrap();
    let b = &result[0];
    assert_eq!(
        b.schema()
            .fields()
            .iter()
            .map(|f| f.name().as_str())
            .collect::<Vec<_>>(),
        ["k", "av", "c", "s"]
    );
    for (i, value, s) in [(1, 4000000, 6), (3, 800, 2)] {
        let a = b
            .column(i)
            .as_any()
            .downcast_ref::<Decimal128Array>()
            .unwrap();
        assert_eq!((a.value(0), a.scale()), (value, s));
        assert!(a.is_null(1));
    }
    for measures in [
        "SUM(DISTINCT x),AVG(DISTINCT x+1)",
        "SUM(DISTINCT CASE WHEN k=1 THEN x END),AVG(DISTINCT CASE WHEN k=2 THEN x END)",
    ] {
        let df = ctx.sql(&format!("SELECT {measures} {data}")).await.unwrap();
        let plan = df
            .into_optimized_plan()
            .unwrap()
            .display_indent()
            .to_string();
        assert_eq!(plan.matches("lh_unique_pair(").count(), 2, "{plan}");
    }
}

#[tokio::test]
async fn fused_distinct_only_checks_selected_result_range() {
    let max = "9".repeat(38);
    let sql = format!(
        "SELECT SUM(DISTINCT x) AS total, AVG(DISTINCT x) AS mean FROM (SELECT CAST('{max}' AS NUMBER(38,0)) AS x) t"
    );
    assert_eq!(
        decimal_value(&format!("SELECT total FROM ({sql}) s")).await,
        (DataType::Decimal128(38, 0), 10i128.pow(38) - 1)
    );
    assert_eq!(
        run(&sql).await.unwrap_err().code,
        ErrorCode::NumericValueOutOfRange
    );
}

#[tokio::test]
async fn shared_distinct_signed_and_wide_keys() {
    let sql = "SELECT SUM(DISTINCT x),AVG(DISTINCT x) FROM (SELECT CAST(v AS NUMBER(38,0)) AS x FROM (VALUES ('-2147483648'),('2147483647'),('-1'),('0'),('1'),('2147483648'),('4294967295'),('4294967295'),('-4294967295'),('-2147483648'),(NULL)) t(v)) s";
    let rows = run(sql).await.unwrap();
    for (i, expected) in [(0, 2147483647i128), (1, 268435455875000)] {
        assert_eq!(
            rows[0]
                .column(i)
                .as_any()
                .downcast_ref::<Decimal128Array>()
                .unwrap()
                .value(0),
            expected
        );
    }
}

#[tokio::test]
async fn decimal_count_fuses_in_any_position_and_preserves_empty_count() {
    let ctx = ctx().await;
    let data = "FROM (SELECT CAST(v AS NUMBER(38,2)) AS x FROM (VALUES (3),(5),(3),(NULL)) t(v)) s";
    for cols in [
        "COUNT(DISTINCT x),SUM(DISTINCT x)",
        "AVG(DISTINCT x),COUNT(DISTINCT x)",
        "SUM(DISTINCT x),COUNT(DISTINCT x),AVG(DISTINCT x)",
    ] {
        let df = ctx.sql(&format!("SELECT {cols} {data}")).await.unwrap();
        let plan = df
            .clone()
            .into_optimized_plan()
            .unwrap()
            .display_indent()
            .to_string();
        assert_eq!(plan.matches("lh_unique_pair(").count(), 1, "{plan}");
        assert!(plan.contains("lh_finish_unique_count"), "{plan}");
        let rows = df.collect().await.unwrap();
        let idx = usize::from(!cols.starts_with("COUNT"));
        assert!(!rows[0].schema().field(idx).is_nullable());
        assert_eq!(
            rows[0]
                .column(idx)
                .as_any()
                .downcast_ref::<Int64Array>()
                .unwrap()
                .value(0),
            2
        );
    }
    for suffix in ["WHERE x IS NULL", "WHERE 1=0"] {
        let rows = run(&format!(
            "SELECT COUNT(DISTINCT x),AVG(DISTINCT x) {data} {suffix}"
        ))
        .await
        .unwrap();
        assert_eq!(
            rows[0]
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .unwrap()
                .iter()
                .next(),
            Some(Some(0))
        );
        assert!(rows[0].column(1).is_null(0));
    }
}

#[tokio::test]
async fn unsigned_rank_arithmetic_and_signed_rounding() {
    for (expr, value) in [
        ("1 / ROW_NUMBER() OVER ()", 1000000),
        ("ROW_NUMBER() OVER () / 3", 333333),
        ("-1/2000000", -1),
        ("1/2000001", 0),
    ] {
        assert_eq!(
            decimal_value(&format!("SELECT {expr} FROM (VALUES(1)) t(v)")).await,
            (DataType::Decimal128(38, 6), value)
        );
    }
    assert_eq!(
        decimal_value("SELECT ROW_NUMBER() OVER () * 9223372036854775807 FROM (VALUES(1)) t(v)")
            .await,
        (DataType::Decimal128(38, 0), 9223372036854775807)
    );
}

#[tokio::test]
async fn mixed_full_width_add_preserves_fraction() {
    for (op, raw) in [("+", 125), ("-", 75)] {
        assert_eq!(
            decimal_value(&format!(
                "SELECT CAST(1 AS NUMBER(38,0)) {op} CAST('0.25' AS NUMBER(12,2))"
            ))
            .await,
            (DataType::Decimal128(38, 2), raw)
        );
    }
}

#[tokio::test]
async fn multi_column_count_uses_typed_keys_and_excludes_partial_nulls() {
    let batches=run("SELECT COUNT(DISTINCT a,b) AS pairs, COUNT(DISTINCT a,b,NULL) AS none FROM (VALUES ('a','bc'),('ab','c'),('a','bc'),(NULL,'bc'),('a',NULL)) t(a,b)").await.unwrap();
    for (i, expected) in [2, 0].into_iter().enumerate() {
        assert_eq!(
            batches[0]
                .column(i)
                .as_any()
                .downcast_ref::<Int64Array>()
                .unwrap()
                .value(0),
            expected
        );
    }
}

#[tokio::test]
async fn try_cast_timestamp_only_nulls_invalid_offsets() {
    use datafusion::arrow::array::{
        ArrayRef, Date32Array, Int32Array, StructArray, TimestampMicrosecondArray,
    };
    let ctx = ctx().await;
    let utc = TimestampMicrosecondArray::from(vec![0, 0, 0]).with_timezone("UTC");
    let offsets = Int32Array::from(vec![330, 1440, -210]);
    let pair = StructArray::from(vec![
        (
            Arc::new(Field::new("__lh_utc_us", utc.data_type().clone(), true)),
            Arc::new(utc) as ArrayRef,
        ),
        (
            Arc::new(Field::new("__lh_offset_minutes", DataType::Int32, true)),
            Arc::new(offsets) as ArrayRef,
        ),
    ]);
    let batch = RecordBatch::try_from_iter([("Z", Arc::new(pair) as ArrayRef)]).unwrap();
    ctx.register_batch("tz_bad", batch).unwrap();
    let rows = ctx
        .sql("SELECT TRY_CAST(Z AS DATE) FROM tz_bad")
        .await
        .unwrap()
        .collect()
        .await
        .unwrap();
    let days = rows[0]
        .column(0)
        .as_any()
        .downcast_ref::<Date32Array>()
        .unwrap();
    assert_eq!(
        days.iter().collect::<Vec<_>>(),
        vec![Some(0), None, Some(-1)]
    );
    assert!(
        ctx.sql("SELECT CAST(Z AS DATE) FROM tz_bad")
            .await
            .unwrap()
            .collect()
            .await
            .is_err()
    );
}

#[tokio::test]
async fn stored_timestamp_interval_preserves_offset_and_nulls() {
    use datafusion::arrow::array::{
        ArrayRef, Int32Array, IntervalMonthDayNanoArray, StructArray, TimestampMicrosecondArray,
    };
    let ctx = ctx().await;
    let utc = TimestampMicrosecondArray::from(vec![0, 0, 0]).with_timezone("UTC");
    let offsets = Int32Array::from(vec![330, -210, 0]);
    let pair = StructArray::from(vec![
        (
            Arc::new(Field::new("__lh_utc_us", utc.data_type().clone(), true)),
            Arc::new(utc) as ArrayRef,
        ),
        (
            Arc::new(Field::new("__lh_offset_minutes", DataType::Int32, true)),
            Arc::new(offsets) as ArrayRef,
        ),
    ]);
    use datafusion::arrow::datatypes::IntervalMonthDayNanoType;
    let month = IntervalMonthDayNanoType::make_value(1, 0, 0);
    let delta = IntervalMonthDayNanoArray::from(vec![Some(month), Some(month), None]);
    let batch = RecordBatch::try_from_iter([
        ("Z", Arc::new(pair) as ArrayRef),
        ("D", Arc::new(delta) as ArrayRef),
    ])
    .unwrap();
    ctx.register_batch("tz_delta", batch).unwrap();
    let rows = ctx
        .sql("SELECT Z + D AS a, D + Z AS b, Z - D AS c FROM tz_delta")
        .await
        .unwrap()
        .collect()
        .await
        .unwrap();
    let day = 86_400_000_000_i64;
    // UTC midnight is Dec 31 at -03:30. Subtracting a month clamps to Nov 30.
    for (i, days) in [[31, 31], [31, 31], [-31, -31]].into_iter().enumerate() {
        let pair = rows[0]
            .column(i)
            .as_any()
            .downcast_ref::<StructArray>()
            .unwrap();
        assert!(pair.is_null(2));
        let utc = pair
            .column(0)
            .as_any()
            .downcast_ref::<TimestampMicrosecondArray>()
            .unwrap();
        assert_eq!(
            utc.iter().collect::<Vec<_>>(),
            vec![Some(days[0] * day), Some(days[1] * day), None]
        );
        let offsets = pair
            .column(1)
            .as_any()
            .downcast_ref::<Int32Array>()
            .unwrap();
        assert_eq!(&offsets.values()[..2], &[330, -210]);
    }
}

#[tokio::test]
async fn extrema_null_policy_is_per_row() {
    let b=run("SELECT greatest(a,b), least(a,b), greatest_ignore_nulls(a,b),least_ignore_nulls(a,b),greatest(a,NULL) FROM (VALUES (1,NULL),(NULL,2),(NULL,NULL),(5,3)) AS x(a,b)").await.unwrap();
    for (i, expected) in [
        [None, None, None, Some(5)],
        [None, None, None, Some(3)],
        [Some(1), Some(2), None, Some(5)],
        [Some(1), Some(2), None, Some(3)],
        [None; 4],
    ]
    .into_iter()
    .enumerate()
    {
        let a = b[0]
            .column(i)
            .as_any()
            .downcast_ref::<Int64Array>()
            .unwrap();
        assert_eq!(a.iter().collect::<Vec<_>>(), expected);
    }
}

#[tokio::test]
async fn decimal_text_and_date_keep_fraction_and_calendar_type() {
    let b = run(
        "SELECT coalesce('12.375',cast(2 as decimal(8,2))),date_trunc('month',date '2024-02-29')",
    )
    .await
    .unwrap();
    assert_eq!(
        b[0].column(0)
            .as_any()
            .downcast_ref::<Decimal128Array>()
            .unwrap()
            .value(0),
        1237500
    );
    assert_eq!(b[0].column(1).data_type(), &DataType::Date32);
    assert!(
        run("SELECT coalesce('bad',cast(2 as decimal(8,2)))")
            .await
            .is_err()
    );
}

#[tokio::test]
async fn trunc_date_promotes_for_subday_interval() {
    let b=run("SELECT date_trunc('month',date '2024-02-29') + interval '1 hour' = timestamp '2024-02-01 01:00:00'").await.unwrap();
    assert!(
        b[0].column(0)
            .as_any()
            .downcast_ref::<datafusion::arrow::array::BooleanArray>()
            .unwrap()
            .value(0)
    );
}

#[tokio::test]
async fn dynamic_interval_preserves_time_in_both_orders() {
    let batches=run("SELECT d+i = timestamp '2024-02-01 01:00:00',
        i+d = timestamp '2024-02-01 01:00:00' AS reversed,
        d-i = timestamp '2024-01-31 23:00:00',
        d+interval '1 day'
        FROM (SELECT date_trunc('month',date '2024-02-29') AS d,i FROM (VALUES (interval '1 hour'),(NULL)) AS v(i)) AS x").await.unwrap();
    for col in &batches[0].columns()[..3] {
        assert_eq!(
            col.as_any()
                .downcast_ref::<datafusion::arrow::array::BooleanArray>()
                .unwrap()
                .iter()
                .collect::<Vec<_>>(),
            [Some(true), None]
        );
    }
    assert_eq!(batches[0].column(3).data_type(), &DataType::Date32);
}

#[tokio::test]
async fn coalesce_text_and_wide_fixed_point_keep_scale_or_error() {
    let b=run("SELECT coalesce(s,1) AS simple,coalesce(s,cast(1 as decimal(38,0))) FROM (VALUES ('12.375'),('-0.0625'),(NULL)) AS x(s)").await.unwrap();
    for a in b[0].columns() {
        let a = a.as_any().downcast_ref::<Decimal128Array>().unwrap();
        assert_eq!(a.scale(), 5);
        assert_eq!(
            a.iter().collect::<Vec<_>>(),
            [Some(1237500), Some(-6250), Some(100000)]
        );
    }
    assert_eq!(b[0].column(0).data_type(), &DataType::Decimal128(24, 5));
    assert_eq!(b[0].column(1).data_type(), &DataType::Decimal128(38, 5));
    for text in ["invalid", "", "-", "+", " . "] {
        let err = run(&format!("SELECT coalesce('{text}',1)"))
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidValueForType, "{err}");
    }
    for text in [
        "100000000000000000000000000000000000000.0",
        "3618502788666131106986593281521497120414687020801267626233049500247285301248.000000",
    ] {
        let err = run(&format!(
            "SELECT coalesce('{text}',cast(1 as decimal(38,0)))"
        ))
        .await
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::NumericValueOutOfRange, "{err}");
    }
    let max =
        run("SELECT coalesce('999999999999999999999999999999999.99999',cast(1 as decimal(38,0)))")
            .await
            .unwrap();
    assert_eq!(
        max[0]
            .column(0)
            .as_any()
            .downcast_ref::<Decimal128Array>()
            .unwrap()
            .value(0),
        10i128.pow(38) - 1
    );
    // Exact integer literals above i64 now widen rather than failing.
    for text in [
        "9223372036854775808",
        "-9223372036854775809",
        "99999999999999999999999999999999999999",
    ] {
        let b = run(&format!("SELECT coalesce('{text}',1)")).await.unwrap();
        let a = b[0]
            .column(0)
            .as_any()
            .downcast_ref::<Decimal128Array>()
            .unwrap();
        assert_eq!(
            a.value(0),
            text.parse::<i128>().unwrap() * 10i128.pow(a.scale() as u32)
        );
    }
    for text in ["1e-38", "1e400", "100000000000000000000000000000000000000"] {
        let err = run(&format!("SELECT coalesce('{text}',1)"))
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::NumericValueOutOfRange, "{err}");
    }
    for sql in [
        "SELECT coalesce('9223372036854775808','0.5',1)",
        "SELECT coalesce('9223372036854775808',s,1) FROM (VALUES ('1')) AS x(s)",
    ] {
        let b = run(sql).await.unwrap();
        let a = b[0]
            .column(0)
            .as_any()
            .downcast_ref::<Decimal128Array>()
            .unwrap();
        assert_eq!(a.data_type(), &DataType::Decimal128(24, 5));
        assert_eq!(a.value(0), 9223372036854775808i128 * 100000);
    }
    for n in [i64::MAX, i64::MIN] {
        let b = run(&format!("SELECT coalesce('{n}',1)")).await.unwrap();
        assert_eq!(
            b[0].column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .unwrap()
                .value(0),
            n
        );
    }
    let err=run("SELECT coalesce(cast(NULL as varchar),cast('99999999999999999999999999999999999999' as decimal(38,0)))").await.unwrap_err();
    assert_eq!(err.code, ErrorCode::NumericValueOutOfRange, "{err}");
}

#[tokio::test]
async fn unselected_oversized_text_does_not_fail_coalesce() {
    for text in [
        "1e400",
        "1e-38",
        "100000000000000000000000000000000000000.0",
    ] {
        let b = run(&format!("SELECT COALESCE(1,'{text}')")).await.unwrap();
        let a = b[0]
            .column(0)
            .as_any()
            .downcast_ref::<Decimal128Array>()
            .unwrap();
        assert_eq!(a.value(0), 10i128.pow(a.scale() as u32));
        let b = run(&format!(
            "SELECT COALESCE(N,'{text}') FROM T WHERE N IS NOT NULL"
        ))
        .await
        .unwrap();
        assert_eq!(b.iter().map(RecordBatch::num_rows).sum::<usize>(), 3);
        let b = run(&format!("SELECT COALESCE(N,'{text}') FROM T WHERE FALSE"))
            .await
            .unwrap();
        assert_eq!(b.iter().map(RecordBatch::num_rows).sum::<usize>(), 0);
    }
}
