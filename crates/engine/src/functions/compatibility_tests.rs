use super::*;
use datafusion::arrow::array::RecordBatch;
use datafusion::arrow::util::display::array_value_to_string;

async fn query(sql: &str) -> Result<Vec<RecordBatch>> {
    let sql = crate::variant::rewrite_sql_typed(sql, &crate::variant::TypeCatalog::empty())?;
    let ctx = crate::engine::session(&[])?;
    Ok(ctx.sql(&sql).await?.collect().await?)
}

async fn check(sql: &str, expected: &[Option<&str>]) {
    let rows = query(sql).await.unwrap();
    let actual = rows
        .iter()
        .flat_map(|batch| {
            (0..batch.num_rows()).flat_map(|i| {
                batch
                    .columns()
                    .iter()
                    .map(move |a| (!a.is_null(i)).then(|| array_value_to_string(a, i).unwrap()))
            })
        })
        .collect::<Vec<_>>();
    assert_eq!(
        actual.iter().map(|s| s.as_deref()).collect::<Vec<_>>(),
        expected,
        "{sql}"
    );
}

#[tokio::test]
async fn count_if_aggregate_and_window() {
    check(
        "SELECT COUNT_IF(x > 1), COUNT_IF(x < 0) FROM (VALUES (1), (2), (NULL), (3)) t(x)",
        &[Some("2"), None],
    )
    .await;
    check(
        "SELECT COUNT_IF(x > 1) OVER (ORDER BY x) FROM (VALUES (1), (2), (3)) t(x) ORDER BY x",
        &[None, Some("1"), Some("2")],
    )
    .await;
    check(
        "SELECT COUNT_IF(TRUE) FROM (SELECT 1) t WHERE FALSE",
        &[None],
    )
    .await;
}

#[tokio::test]
async fn decimal_conversion() {
    check("SELECT TRY_TO_NUMBER('0.12', 2, 2)", &[Some("0.12")]).await;
    check("SELECT TRY_TO_NUMBER('12.6', 5)", &[Some("13")]).await;
    check("SELECT TRY_TO_NUMBER('12.6'), TRY_TO_DECIMAL(' -1.235 ', 5, 2), TRY_TO_NUMBER('99.995', 4, 2),
                  TRY_TO_NUMBER(NULL), TRY_TO_NUMBER('bad'), TRY_TO_NUMBER('99999999999999999999999999999999999999')",
        &[Some("13"), Some("-1.24"), None, None, None, Some("99999999999999999999999999999999999999")]).await;
    let rows = query(
        "SELECT TRY_TO_NUMBER(s, 5, 2) AS v FROM (VALUES ('1.25'), ('1000'), ('e'), (NULL)) t(s)",
    )
    .await
    .unwrap();
    assert_eq!(rows[0].column(0).data_type(), &DataType::Decimal128(5, 2));
    assert_eq!(
        rows.iter().map(|b| b.column(0).null_count()).sum::<usize>(),
        3
    );
}

#[tokio::test]
async fn split_preserves_empty_fields() {
    check(
        "SELECT SPLIT('::a::::b::', '::'), SPLIT('東京', ''), SPLIT('a', NULL), SPLIT(NULL, ',')",
        &[
            Some(r#"["","a","","b",""]"#),
            Some(r#"["東京"]"#),
            None,
            None,
        ],
    )
    .await;
}

#[tokio::test]
async fn last_day_calendar() {
    check("SELECT LAST_DAY(DATE '2024-02-05'), LAST_DAY(TIMESTAMP '2023-02-02 09:20:00'),
                  LAST_DAY(DATE '2024-02-10', quarter), LAST_DAY(DATE '2024-01-31','year'), LAST_DAY(NULL)",
        &[Some("2024-02-29"), Some("2023-02-28"), Some("2024-03-31"), Some("2024-12-31"), None]).await;
}

#[tokio::test]
async fn decimal_conversion_boundaries() {
    check(
        "SELECT TRY_TO_NUMBER('-.005', 3, 2), TRY_TO_NUMBER('1.234e2', 4, 1),
        TRY_TO_NUMBER('1e500'), TRY_TO_NUMBER('9.999',3,2), TRY_TO_NUMBER('+'),
        TRY_TO_NUMBER('1.2.3'), TRY_TO_NUMBER('1.23a'), TRY_TO_NUMBER('1e-99999'),
        TRY_TO_NUMBER('100000000000000000000000000000000000000')",
        &[
            Some("-0.01"),
            Some("123.4"),
            None,
            None,
            None,
            None,
            None,
            Some("0"),
            None,
        ],
    )
    .await;
}

#[tokio::test]
async fn invalid_forms_are_not_successes() {
    for sql in [
        "SELECT TRY_TO_NUMBER('12', 'XX')",
        "SELECT TRY_TO_NUMBER('12.3', '99.9', 4, 1)",
        "SELECT TRY_TO_DECIMAL('12.3', $$99.9$$)",
        "SELECT TRY_TO_NUMBER('12', fmt) FROM (VALUES ('99')) t(fmt)",
        "SELECT LAST_DAY(DATE '2024-01-01', hour)",
    ] {
        let error = query(sql).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::FeatureNotSupported, "{sql}: {error}");
    }
    for sql in [
        "SELECT TRY_TO_NUMBER('12', 0)",
        "SELECT TRY_TO_NUMBER('12', 39)",
        "SELECT TRY_TO_NUMBER('0.12', 38, 38)",
        "SELECT TRY_TO_NUMBER('12', 3, 4)",
        "SELECT TRY_TO_NUMBER('12', p) FROM (VALUES (2),(3)) t(p)",
        "SELECT TRY_TO_NUMBER(123)",
        "SELECT LAST_DAY(1)",
        "SELECT SPLIT('a')",
        "SELECT SPLIT(123, ',')",
        "SELECT COUNT_IF()",
        "SELECT COUNT_IF(DISTINCT TRUE)",
        "SELECT COUNT_IF(1)",
    ] {
        assert!(query(sql).await.is_err(), "{sql}");
    }
}

#[tokio::test]
async fn split_nested_json_and_real_delimiters() {
    check(
        "SELECT SPLIT('foo,bar', ',')[0]::VARCHAR, SPLIT('foo,bar', ',')[2]::VARCHAR",
        &[Some("foo"), None],
    )
    .await;
    check(
        r#"SELECT SPLIT('a"b,c',','), SPLIT('',','), SPLIT('雪・森','・')"#,
        &[
            Some(r#"["a\"b","c"]"#),
            Some(r#"[""]"#),
            Some(r#"["雪","森"]"#),
        ],
    )
    .await;
}

#[tokio::test]
async fn grouped_mart() {
    check(
        "SELECT LAST_DAY(d) AS end_date, COUNT_IF(TRY_TO_NUMBER(v, 5, 2) > 0) AS n
           FROM (VALUES (DATE '2024-02-27', '9.99'), (DATE '2024-02-29', 'oops'),
                        (DATE '2024-03-01','-0.50')) t(d,v) GROUP BY LAST_DAY(d) ORDER BY end_date",
        &[Some("2024-02-29"), Some("1"), Some("2024-03-31"), None],
    )
    .await;
}

#[tokio::test]
async fn same_window_peers_and_null_boolean() {
    check(
        "SELECT COUNT_IF(TRUE) OVER (ORDER BY TRY_TO_NUMBER(s) ROWS BETWEEN 1 PRECEDING AND CURRENT ROW)
         FROM (VALUES ('10'),('2'),('3')) t(s) ORDER BY s",
        &[Some("2"), Some("1"), Some("2")],
    )
    .await;
    check(
        "SELECT COUNT_IF(x > 0) OVER (ORDER BY x) FROM (VALUES (1),(1),(2)) t(x) ORDER BY x",
        &[Some("2"), Some("2"), Some("3")],
    )
    .await;
    check("SELECT COUNT_IF(NULL)", &[None]).await;
}

#[tokio::test]
async fn month_end_uses_local_calendar_at_dst_boundary() {
    use datafusion::arrow::array::TimestampMicrosecondArray;
    let ctx = crate::engine::session(&[]).unwrap();
    // UTC April 1, 03:30 is still March 31 in New York after the DST change.
    let times = [
        "2024-03-10T06:59:59Z",
        "2024-03-10T07:00:00Z",
        "2024-04-01T03:30:00Z",
        "2024-04-01T04:00:00Z",
    ]
    .map(|s| {
        chrono::DateTime::parse_from_rfc3339(s)
            .unwrap()
            .timestamp_micros()
    });
    let ts = TimestampMicrosecondArray::from(times.to_vec()).with_timezone("America/New_York");
    ctx.register_batch(
        "stamps",
        RecordBatch::try_from_iter([("ts", Arc::new(ts) as ArrayRef)]).unwrap(),
    )
    .unwrap();
    let sql = crate::variant::rewrite_sql_typed(
        "SELECT LAST_DAY(ts), DAYOFWEEKISO(ts), WEEKISO(ts), QUARTER(ts),
                HOUR(ts), MINUTE(ts), SECOND(ts) FROM stamps ORDER BY ts",
        &crate::variant::TypeCatalog::empty(),
    )
    .unwrap();
    let batches = ctx.sql(&sql).await.unwrap().collect().await.unwrap();
    let days = batches
        .iter()
        .flat_map(|b| (0..b.num_rows()).map(|i| array_value_to_string(b.column(0), i).unwrap()))
        .collect::<Vec<_>>();
    assert_eq!(
        days,
        ["2024-03-31", "2024-03-31", "2024-03-31", "2024-04-30"]
    );
    // Midnight local time changes Sunday to Monday, the ISO week and the quarter.
    let parts = batches
        .iter()
        .flat_map(|b| {
            (0..b.num_rows()).map(|i| {
                [1, 2, 3, 4, 5, 6].map(|col| array_value_to_string(b.column(col), i).unwrap())
            })
        })
        .collect::<Vec<_>>();
    assert_eq!(
        parts,
        [
            ["7", "10", "1", "1", "59", "59"],
            ["7", "10", "1", "3", "0", "0"],
            ["7", "13", "1", "23", "30", "0"],
            ["1", "14", "2", "0", "0", "0"]
        ]
    );
}

#[tokio::test]
async fn calendar_names_and_try_date() {
    check(
        "SELECT TRY_TO_DATE('01-02-24'), TRY_TO_DATE('24-02-29'), TRY_TO_DATE('+2024-02-29'),
        TRY_TO_DATE('2024-1-1'), TRY_TO_DATE('2024- 1-01'), TRY_TO_DATE('0000-01-01'),
        TRY_TO_DATE('0001-01-01'), TRY_TO_DATE('9999-12-31')",
        &[
            None,
            None,
            None,
            None,
            None,
            None,
            Some("0001-01-01"),
            Some("9999-12-31"),
        ],
    )
    .await;
    check("SELECT DAYNAME(TRY_TO_DATE('2024-02-29')), MONTHNAME(TIMESTAMP '1969-12-31 20:00:00'),
        TRY_TO_DATE('2023-02-29'), TRY_TO_DATE('bad'), TRY_TO_DATE(NULL), DAYNAME(NULL), MONTHNAME(NULL)",
        &[Some("Thu"),Some("Dec"),None,None,None,None,None]).await;
    check(
        "SELECT TRY_TO_DATE(s) FROM (VALUES (0,'-1'), (1,'0'), (2,'31536000000'),
        (3,'31536000000000'), (4,'31536000000000000'), (5,'999999999999999999999999999999'))
        v(i,s) ORDER BY i",
        &[
            Some("1969-12-31"),
            Some("1970-01-01"),
            Some("1971-01-01"),
            Some("1971-01-01"),
            Some("1971-01-01"),
            None,
        ],
    )
    .await;
    assert_eq!(
        query("SELECT TRY_TO_DATE('01022025','DDMMYYYY')")
            .await
            .unwrap_err()
            .code,
        ErrorCode::FeatureNotSupported
    );
}

#[tokio::test]
async fn part_numbers_are_one_based_in_both_directions() {
    check(
        "SELECT SPLIT_PART('abc', '', n) FROM (VALUES (-2),(-1),(0),(1),(2)) t(n) ORDER BY n",
        &[Some(""), Some("abc"), Some("abc"), Some("abc"), Some("")],
    )
    .await;
    check(
        "SELECT SPLIT_PART('foo.bar', '.', 0), SPLIT_PART('a::::b','::',2),
        SPLIT_PART('a・雪・b','・',-2), SPLIT_PART('aaaaa','aa',-1), SPLIT_PART('abc','',3),
        SPLIT_PART('abc',',',-9), SPLIT_PART('abc',',',NULL), SPLIT_PART(NULL,',',1),
        SPLIT_PART('abc',NULL,1), SPLIT_PART('a,b',',',9223372036854775807)",
        &[
            Some("foo"),
            Some(""),
            Some("雪"),
            Some("a"),
            Some(""),
            Some(""),
            None,
            None,
            None,
            Some(""),
        ],
    )
    .await;
    check(
        "SELECT SPLIT_PART(s, d, n) FROM (VALUES (1,'a,b',',',-1),(2,'a/b','/',1)) t(i,s,d,n)
           ORDER BY i",
        &[Some("b"), Some("a")],
    )
    .await;
}

#[tokio::test]
async fn null_and_zero_keep_decimal_scale() {
    let sql = "SELECT NULLIFZERO(x), ZEROIFNULL(x) FROM
        (SELECT i, TRY_TO_NUMBER(s,5,2) x FROM (VALUES (1, '0'), (2, 'bad'), (3, '-2.75')) t(i,s))
        ORDER BY i";
    check(
        sql,
        &[
            None,
            Some("0.00"),
            None,
            Some("0.00"),
            Some("-2.75"),
            Some("-2.75"),
        ],
    )
    .await;
    let rows = query(sql).await.unwrap();
    for col in rows[0].columns() {
        assert_eq!(col.data_type(), &DataType::Decimal128(5, 2));
    }
    check("SELECT NULLIFZERO(NULL), ZEROIFNULL(NULL), NULLIFZERO(CAST('-0' AS DOUBLE)), NULLIFZERO(8)",
        &[None, Some("0"), None, Some("8")]).await;
    for q in [
        "SELECT ZEROIFNULL('0')",
        "SELECT NULLIFZERO(FALSE)",
        "SELECT DAYNAME(1)",
        "SELECT SPLIT_PART('a',',',1.5)",
        "SELECT TRY_TO_DATE(1)",
    ] {
        assert!(query(q).await.is_err(), "{q}");
    }
}

#[tokio::test]
async fn zero_safe_division() {
    check(
        "SELECT DIV0(2,3),DIV0(-1,128),DIV0(4,0),DIV0(1,NULL),DIV0(NULL,2),DIV0NULL(1,NULL),
           DIV0NULL(7,0), DIV0NULL(NULL,3), DIV0(CAST(1 AS DOUBLE),CAST('-0' AS DOUBLE))",
        &[
            Some("0.666667"),
            Some("-0.007813"),
            Some("0.000000"),
            None,
            None,
            Some("0.000000"),
            Some("0.000000"),
            None,
            Some("0.0"),
        ],
    )
    .await;
    let sql="SELECT DIV0(TRY_TO_NUMBER(s, 18, 2), TRY_TO_NUMBER(d,5,2))
             FROM (VALUES (0,'10.25','3'),(1,'bad','2'),(2,'3','0'),(3,'-1','0.01')) t(i,s,d) ORDER BY i";
    check(
        sql,
        &[
            Some("3.41666667"),
            None,
            Some("0.00000000"),
            Some("-100.00000000"),
        ],
    )
    .await;
    assert_eq!(
        query(sql).await.unwrap()[0].column(0).data_type(),
        &DataType::Decimal128(38, 8)
    );
    check(
        "SELECT DIV0(TRY_TO_NUMBER('9007199254740993'),1)",
        &[Some("9007199254740993.000000")],
    )
    .await;
    assert_eq!(
        query("SELECT DIV0(TRY_TO_NUMBER('99999999999999999999999999999999999999'),1)")
            .await
            .unwrap_err()
            .code,
        ErrorCode::NumericValueOutOfRange
    );
    assert!(query("SELECT DIV0('4',2)").await.is_err());
}

#[tokio::test]
async fn explicit_date_and_timestamp_models() {
    check(
        "SELECT TRY_TO_DATE('20240229','YYYYMMDD'), TRY_TO_DATE('20230229','YYYYMMDD'),
             TRY_TO_DATE('12/31/2025','mm/dd/yyyy'), TRY_TO_DATE('01/02/24','MM/DD/YYYY'),
             TRY_TO_DATE('2024-03-04','AUTO'), TRY_TO_DATE('2024/03/04','YYYY/MM/DD')",
        &[
            Some("2024-02-29"),
            None,
            Some("2025-12-31"),
            None,
            Some("2024-03-04"),
            Some("2024-03-04"),
        ],
    )
    .await;
    check(
        "SELECT TRY_TO_TIMESTAMP('1969-12-31 23:59:59.999999'),TRY_TO_TIMESTAMP('2024-02-30'),
        TRY_TO_TIMESTAMP('2024-02-29 14:23:45','YYYY-MM-DD HH24:MI:SS'),TRY_TO_TIMESTAMP(NULL),
        TRY_TO_TIMESTAMP('2024-02-29 14:23:45.1234567'),TRY_TO_TIMESTAMP('24-01-01'),
        TRY_TO_TIMESTAMP('2024-01-01 12:30:40.012','YYYY-MM-DD HH24:MI:SS.FF3')",
        &[
            Some("1969-12-31T23:59:59.999999"),
            None,
            Some("2024-02-29T14:23:45"),
            None,
            None,
            None,
            Some("2024-01-01T12:30:40.012"),
        ],
    )
    .await;
}

#[tokio::test]
async fn tokenize_and_match_unicode() {
    check(
        "SELECT STRTOK('  one  two'), STRTOK('a..b@c','.@',2), STRTOK('a','','1'::BIGINT),
        STRTOK('', ''), STRTOK('x/y','/',0), STRTOK('x/y','/',-1), STRTOK('x',NULL),
        STRTOK('x','.',NULL), STRTOK('x', '.', 2), STRTOK('日・英／仏','・／',3),
        STARTSWITH('日用品','日'), ENDSWITH('abc','C'), STARTSWITH(NULL,'x'), ENDSWITH('a','')",
        &[
            Some("one"),
            Some("b"),
            Some("a"),
            None,
            None,
            None,
            None,
            None,
            None,
            Some("仏"),
            Some("true"),
            Some("false"),
            None,
            Some("true"),
        ],
    )
    .await;
    check("SELECT STRTOK(s,d,n) FROM (VALUES (1,'x..z','.',2),(2,'a,b',',',1),(3,NULL,',',1)) v(i,s,d,n) ORDER BY i",
          &[Some("z"),Some("a"),None]).await;
}

#[tokio::test]
async fn try_boolean_and_double() {
    check("SELECT TRY_TO_BOOLEAN(s),TRY_TO_DOUBLE(s) FROM
        (VALUES (1,'YeS'),(2,'ofF'),(3,'0'),(4,'-3.5e1'),(5,'2'),(6,NULL),(7,'1e500'),(8,'bad')) v(i,s) ORDER BY i",
        &[Some("true"),None, Some("false"),None,Some("false"),Some("0.0"),None,Some("-35.0"),
          None,Some("2.0"),None,None,None,None,None,None]).await;
    check(
        "SELECT TRY_TO_DOUBLE('nan'),TRY_TO_DOUBLE('INF'),TRY_TO_DOUBLE('-Infinity')",
        &[Some("NaN"), Some("inf"), Some("-inf")],
    )
    .await;
    check(
        "SELECT TRY_TO_DOUBLE('-nan'),TRY_TO_DOUBLE('+NaN'),TRY_TO_DOUBLE('　1　'),
                TRY_TO_DOUBLE(' 1.25 '), TRY_TO_DOUBLE(' NaN ')",
        &[None, None, None, Some("1.25"), Some("NaN")],
    )
    .await;
    for sql in [
        "SELECT TRY_TO_BOOLEAN(1)",
        "SELECT TRY_TO_DOUBLE('1','99')",
        "SELECT STRTOK('a','a','1')",
    ] {
        assert!(query(sql).await.is_err(), "{sql}");
    }
}

#[tokio::test]
async fn parts_normalize_before_applying_day_offset() {
    check("SELECT DATE_FROM_PARTS(NULL,1,1), DATE_FROM_PARTS(2024,NULL,1), DATE_FROM_PARTS(2024,1,NULL)", &[None,None,None]).await;
    check(
        "SELECT DATE_FROM_PARTS(y,m,d) FROM (VALUES
        (1,2024,3,0),(2,2024,0,1),(3,2023,14,29),(4,2024,-1,-1),(5,NULL,1,1)
        ) t(i,y,m,d) ORDER BY i",
        &[
            Some("2024-02-29"),
            Some("2023-12-01"),
            Some("2024-02-29"),
            Some("2023-10-30"),
            None,
        ],
    )
    .await;
    for sql in [
        "SELECT DATE_FROM_PARTS(9999,13,1)",
        "SELECT DATE_FROM_PARTS(2024,9223372036854775807,1)",
        "SELECT DATE_FROM_PARTS('2024',1,1)",
    ] {
        assert!(query(sql).await.is_err(), "{sql}");
    }
}

#[tokio::test]
async fn inspect_and_reverse_semi_structured_values() {
    check(
        r#"SELECT ARRAY_SIZE(PARSE_JSON('[]')), ARRAY_SIZE(PARSE_JSON('[1,null,3]')),
          ARRAY_SIZE(PARSE_JSON('null')), IS_ARRAY(NULL), IS_OBJECT(PARSE_JSON('null')),
          IS_ARRAY(SPLIT('a,b',',')), IS_OBJECT(PARSE_JSON('{}')),
          ARRAY_SIZE(OBJECT_KEYS(PARSE_JSON('{"x":1,"y":{"z":2}}'))),
          TO_JSON(ARRAY_REVERSE(PARSE_JSON('[9007199254740993,null,"日本"]'))),
          ARRAY_REVERSE(NULL), OBJECT_KEYS(NULL)"#,
        &[
            Some("0"),
            Some("3"),
            None,
            None,
            Some("false"),
            Some("true"),
            Some("true"),
            Some("2"),
            Some(r#"["日本",null,9007199254740993]"#),
            None,
            None,
        ],
    )
    .await;
    check("SELECT IS_ARRAY(v), IS_OBJECT(v), ARRAY_SIZE(v) FROM
        (SELECT i, TRY_PARSE_JSON(s) AS v FROM (VALUES (1,'[1]'),(2,'{}'),(3,'bad')) a(i,s)) t ORDER BY i",
        &[Some("true"),Some("false"),Some("1"),Some("false"),Some("true"),None,None,None,None]).await;
    for sql in [
        "SELECT ARRAY_SIZE('[1]')",
        "SELECT OBJECT_KEYS(PARSE_JSON('[]'))",
        "SELECT ARRAY_REVERSE(PARSE_JSON('true'))",
        "SELECT IS_ARRAY('[]')",
    ] {
        assert!(query(sql).await.is_err(), "{sql}");
    }
}

#[tokio::test]
async fn business_calendar_month_ends_and_strict_weekdays() {
    check("SELECT ADD_MONTHS(DATE '2024-02-29',1), ADD_MONTHS(DATE '2024-02-29',-1),
       ADD_MONTHS(DATE '2024-01-30',1), DATEADD(month,1,DATE '2024-02-29'),
       ADD_MONTHS(TIMESTAMP '2024-02-29 12:34:56',1), ADD_MONTHS(NULL,1), ADD_MONTHS(CURRENT_DATE,NULL)",
       &[Some("2024-03-31"),Some("2024-01-31"),Some("2024-02-29"),Some("2024-03-29"),
         Some("2024-03-31T12:34:56"),None,None]).await;
    check(
        "SELECT NEXT_DAY(d,n), PREVIOUS_DAY(d,n) FROM (VALUES
       (1,DATE '2024-03-01','FrIday'),(2,DATE '2024-03-01','  th'),
       (3,NULL,'mo'),(4,DATE '2024-02-29',NULL)) t(i,d,n) ORDER BY i",
        &[
            Some("2024-03-08"),
            Some("2024-02-23"),
            Some("2024-03-07"),
            Some("2024-02-29"),
            None,
            None,
            None,
            None,
        ],
    )
    .await;
    for sql in [
        "SELECT NEXT_DAY(CURRENT_DATE,'月')",
        "SELECT PREVIOUS_DAY(CURRENT_DATE,'F')",
        "SELECT ADD_MONTHS(CURRENT_DATE,1.5)",
        "SELECT ADD_MONTHS(CURRENT_DATE,9223372036854775807)",
    ] {
        assert!(query(sql).await.is_err(), "{sql}");
    }
}

#[tokio::test]
async fn boolean_groups_distinguish_zero_false_and_all_null() {
    check(
        "SELECT BOOLAND_AGG(v), BOOLOR_AGG(v) FROM
        (VALUES (1,1),(1,NULL),(2,-1),(2,0),(3,NULL)) t(k,v) GROUP BY k ORDER BY k",
        &[
            Some("true"),
            Some("true"),
            Some("false"),
            Some("true"),
            None,
            None,
        ],
    )
    .await;
    check(
        "SELECT BOOLAND_AGG(v) OVER (PARTITION BY k), BOOLOR_AGG(v) OVER ()
        FROM (VALUES (1,FALSE),(1,NULL),(2,TRUE)) t(k,v) ORDER BY k",
        &[
            Some("false"),
            Some("true"),
            Some("false"),
            Some("true"),
            Some("true"),
            Some("true"),
        ],
    )
    .await;
    check(
        "SELECT BOOLAND_AGG(NULL), BOOLOR_AGG(TRUE) FROM (SELECT 1) t WHERE FALSE",
        &[None, None],
    )
    .await;
    check(
        "SELECT BOOLAND_AGG(CAST('0' AS NUMBER(5,2))),BOOLOR_AGG(CAST('-0' AS DOUBLE))",
        &[Some("false"), Some("false")],
    )
    .await;
    for sql in [
        "SELECT BOOLAND_AGG('1')",
        "SELECT BOOLOR_AGG(FALSE) OVER (ORDER BY 1)",
        "SELECT BOOLAND_AGG(TRUE) OVER (ROWS BETWEEN 1 PRECEDING AND CURRENT ROW)",
    ] {
        assert!(query(sql).await.is_err(), "{sql}");
    }
}

#[tokio::test]
async fn array_compact_removes_only_top_level_json_nulls() {
    check(r#"SELECT TO_JSON(ARRAY_COMPACT(PARSE_JSON('[null,[null],false,"null",0,9007199254740993,null]'))),
        ARRAY_SIZE(ARRAY_COMPACT(PARSE_JSON('[null,null]'))),
        TO_JSON(ARRAY_COMPACT(SPLIT('a,,b',','))), ARRAY_COMPACT(NULL)"#,
        &[Some(r#"[[null],false,"null",0,9007199254740993]"#),Some("0"),Some(r#"["a","","b"]"#),None]).await;
    for sql in [
        "SELECT ARRAY_COMPACT('[1]')",
        "SELECT ARRAY_COMPACT(PARSE_JSON('{}'))",
    ] {
        assert!(query(sql).await.is_err(), "{sql}");
    }
}

#[tokio::test]
async fn calendar_fields_use_default_week_policy_and_local_date() {
    check("SELECT YEAR(d), QUARTER(d), MONTH(d), DAY(d), DAYOFMONTH(d), DAYOFYEAR(d),
        DAYOFWEEK(d), DAYOFWEEKISO(d), WEEK(d), WEEKOFYEAR(d), WEEKISO(d), YEAROFWEEK(d), YEAROFWEEKISO(d)
        FROM (VALUES (DATE '2021-01-03')) t(d)",
        &[Some("2021"),Some("1"),Some("1"),Some("3"),Some("3"),Some("3"),Some("0"),Some("7"),
          Some("53"),Some("53"),Some("53"),Some("2020"),Some("2020")]).await;
    check("SELECT DAYOFYEAR(DATE '2024-12-31'), QUARTER(DATE '2024-12-31'),
        WEEKISO(TIMESTAMP '2019-12-30 00:01:00'), YEAROFWEEK(DATE '2019-12-30'),
        DAYOFWEEK(DATE '2019-12-30'), DAYOFWEEKISO(DATE '2019-12-30'), MONTH(NULL), YEAR(CAST(NULL AS DATE))",
        &[Some("366"),Some("4"),Some("1"),Some("2020"),Some("1"),Some("1"),None,None]).await;
    for sql in [
        "SELECT YEAR(1)",
        "SELECT MONTH()",
        "SELECT DAY(NULL,NULL)",
        "SELECT WEEK('2024-01-01')",
    ] {
        assert!(query(sql).await.is_err(), "{sql}");
    }
}

#[tokio::test]
async fn clock_parts_normalize_at_midnight_and_keep_microseconds() {
    check(
        "SELECT HOUR(TIME '23:59:59'), MINUTE(TIMESTAMP '1969-12-31 23:58:59.999999'),
        SECOND(TIME '00:00:07.999999'), HOUR(NULL), TIME_FROM_PARTS(0,100,0),
        TIME_FROM_PARTS(0,0,-1,123456000), TIME_FROM_PARTS(NULL,0,0),
        TIMESTAMP_FROM_PARTS(2024,3,1,0,0,-1), TIMESTAMP_FROM_PARTS(2024,2,29,24,0,0,1000),
        TIMESTAMP_FROM_PARTS(2024,1,1,0,NULL,0)",
        &[
            Some("23"),
            Some("58"),
            Some("7"),
            None,
            Some("01:40:00"),
            Some("23:59:59.123456"),
            None,
            Some("2024-02-29T23:59:59"),
            Some("2024-03-01T00:00:00.000001"),
            None,
        ],
    )
    .await;
    for sql in [
        "SELECT SECOND(1)",
        "SELECT TIME_FROM_PARTS(0,1,2,1)",
        "SELECT TIMESTAMP_FROM_PARTS(9999,12,31,24,0,0)",
        "SELECT TIMESTAMP_FROM_PARTS(1,1,1,0,0,-1)",
        "SELECT TIME_FROM_PARTS(1.1,0,0)",
        "SELECT TIMESTAMP_FROM_PARTS(1,2)",
    ] {
        assert!(query(sql).await.is_err(), "{sql}");
    }
}

#[tokio::test]
async fn character_positions_spaces_and_numeric_square() {
    check("SELECT CHARINDEX('猫','犬猫猫',3),CHARINDEX('🍵','朝🍵'),CHARINDEX('a','a',3),CHARINDEX('',''),
        INSERT('あ🍵z',2,1,'猫'), INSERT('あ',2,0,'!'),INSERT('abc',2,1,''),
        SPACE(0), SPACE(3), SQUARE(-1.5), CHARINDEX(NULL,'a'),INSERT('x',1,0,NULL),SPACE(NULL),SQUARE(NULL)",
        &[Some("3"),Some("2"),Some("0"),Some("1"),Some("あ猫z"),Some("あ!"),Some("ac"),
          Some(""),Some("   "),Some("2.25"),None,None,None,None]).await;
    check("SELECT CHARINDEX('猫',s,n),INSERT(s,n,0,'!'),SPACE(n),SQUARE(n) FROM (VALUES ('犬猫',2), ('猫',1)) a(s,n) ORDER BY n",
        &[Some("1"),Some("!猫"),Some(" "),Some("1.0"),Some("2"),Some("犬!猫"),Some("  "),Some("4.0")]).await;
    for sql in [
        "SELECT SPACE(-1)",
        "SELECT SPACE(16777217)",
        "SELECT INSERT('a',0,1,'x')",
        "SELECT INSERT('a',2,1,'x')",
        "SELECT SQUARE('a')",
        "SELECT CHARINDEX('a','b',0)",
    ] {
        assert!(query(sql).await.is_err(), "{sql}");
    }
}

#[tokio::test]
async fn base64_strings_binary_wrapping_and_errors() {
    check(
        "SELECT BASE64_ENCODE('雪'), BASE64_ENCODE('abcde',4),
            BASE64_DECODE_STRING(BASE64_ENCODE('🚀',3,'-_%'),'-_%'),
            BASE64_ENCODE('f',0,'+/%'),TRY_BASE64_DECODE_STRING('Zg%%','+/%'),
            BASE64_ENCODE(''),BASE64_DECODE_STRING(''),BASE64_ENCODE(NULL),
            TRY_BASE64_DECODE_STRING('/w=='),TRY_BASE64_DECODE_STRING('bad!'),
            TRY_BASE64_DECODE_STRING('Zg==','+/%'),BASE64_DECODE_STRING(NULL)",
        &[
            Some("6Zuq"),
            Some("YWJj\nZGU="),
            Some("🚀"),
            Some("Zg%%"),
            Some("f"),
            Some(""),
            Some(""),
            None,
            None,
            None,
            None,
            None,
        ],
    )
    .await;
    check("SELECT BASE64_ENCODE(x'fbff',0,'-_%')", &[Some("-_8%")]).await;
    for sql in [
        "SELECT BASE64_DECODE_STRING('!')",
        "SELECT BASE64_DECODE_STRING('/w==')",
        "SELECT BASE64_ENCODE('x',-1)",
        "SELECT BASE64_ENCODE('x',0,'+++')",
        "SELECT BASE64_DECODE_STRING('Zg==','1234')",
        "SELECT BASE64_ENCODE(1)",
    ] {
        assert!(query(sql).await.is_err(), "{sql}");
    }
}

#[tokio::test]
async fn cleaning_unicode_labels_and_bounded_distance() {
    check("SELECT INITCAP('a_B-X hi!foo+Z'), INITCAP('a_b-X hi!foo','_'), INITCAP('aB cD',''),
        INITCAP('éTÉ雪hI','雪'), EDITDISTANCE('東京','京都'), EDITDISTANCE('abc','acb'),
        EDITDISTANCE('kitten','sitting',2), EDITDISTANCE('snow','雪',-5),
        EDITDISTANCE('🐻',''), TRANSLATE('x雪山y','雪山','熊'), TRANSLATE('aaba','aab','xyz'),
        INITCAP('a',NULL), EDITDISTANCE(NULL,'x'), EDITDISTANCE('a','b',NULL), TRANSLATE('s',NULL,'')",
        &[Some("A_B-X Hi!Foo+Z"),Some("A_B-x hi!foo"),Some("Ab cd"),Some("Été雪Hi"),
          Some("2"),Some("2"),Some("2"),Some("0"),Some("1"),Some("x熊y"),Some("xxzx"),
          None,None,None,None]).await;
    for sql in [
        "SELECT TRANSLATE('a','a','ab')",
        "SELECT EDITDISTANCE('s','z',1.5)",
        "SELECT INITCAP('a','b','c')",
    ] {
        assert!(query(sql).await.is_err(), "{sql}");
    }
}

#[tokio::test]
async fn number38_checked_arithmetic() {
    let max = "9".repeat(38);
    let m = format!("CAST('{max}' AS NUMBER(38,0))");
    for expr in [
        format!("{m}+1"),
        format!("(-{m})-1"),
        format!("{m}*2"),
        format!("{m}/1"),
        format!("ROUND({m},-1)"),
    ] {
        let error = query(&format!("SELECT {expr}")).await.unwrap_err();
        assert_eq!(
            error.code,
            ErrorCode::NumericValueOutOfRange,
            "{expr}: {error}"
        );
    }
    check(&format!("SELECT {m}-1 AS a, {m}/{m} AS b, CAST(-2 AS NUMBER)/3 AS c, CAST(NULL AS NUMBER)+1 AS d"),
        &[Some("99999999999999999999999999999999999998"),Some("1.000000"),Some("-0.666667"),None]).await;
    check("SELECT ROUND(CAST('-12345678901234567890123456789012345675' AS NUMBER),-1) AS a, TO_NUMBER('12.5',38,0) AS b,ROUND(CAST('-1.5' AS NUMBER(38,1))) AS c",
        &[Some("-12345678901234567890123456789012345680"),Some("13"),Some("-2")]).await;
}

#[tokio::test]
async fn timestamp_offset_survives_model_cast_and_calendar_math() {
    check("SELECT TO_CHAR(CAST('2024-02-29T23:30:00-03:30' AS TIMESTAMP_TZ),'YYYY-MM-DD HH24:MI TZH:TZM') AS a,
        TO_CHAR(DATEADD(month,1,TO_TIMESTAMP_TZ('2024-01-31 00:30:00 +0545','YYYY-MM-DD HH24:MI:SS TZHTZM')),'YYYY-MM-DD HH24:MI TZH:TZM') AS b",
        &[Some("2024-02-29 23:30 -03:30"),Some("2024-02-29 00:30 +05:45")]).await;
}

#[tokio::test]
async fn configurable_weeks_keep_iso_fields_stable() {
    let sql=crate::variant::rewrite_sql_typed("SELECT WEEK(d),YEAROFWEEK(d),DAYOFWEEK(d),WEEKISO(d),YEAROFWEEKISO(d),DAYOFWEEKISO(d),DATE_TRUNC('week',d),LAST_DAY(d,'week'),DATEDIFF(week,DATE '2021-01-02',d) FROM (VALUES(DATE '2021-01-03')) t(d)",&crate::variant::TypeCatalog::empty()).unwrap();
    for (start, policy, week, year, weekday, first, last, diff) in [
        ("0", "0", "53", "2020", "0", "2020-12-28", "2021-01-03", "0"),
        ("1", "1", "1", "2021", "7", "2020-12-28", "2021-01-03", "0"),
        ("7", "0", "1", "2021", "1", "2021-01-03", "2021-01-09", "1"),
        ("7", "1", "2", "2021", "1", "2021-01-03", "2021-01-09", "1"),
    ] {
        let mut security = crate::SecurityContext::default();
        security.formats.insert("WEEK_START".into(), start.into());
        security
            .formats
            .insert("WEEK_OF_YEAR_POLICY".into(), policy.into());
        let ctx = crate::engine::base_session(&security);
        let rows = ctx.sql(&sql).await.unwrap().collect().await.unwrap();
        let values = rows[0]
            .columns()
            .iter()
            .map(|c| array_value_to_string(c, 0).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            values,
            [week, year, weekday, "53", "2020", "7", first, last, diff]
        );
    }
}

#[tokio::test]
async fn wednesday_week_boundary_and_extract() {
    let mut security = crate::SecurityContext::default();
    security.formats.insert("WEEK_START".into(), "3".into());
    let ctx = crate::engine::base_session(&security);
    let query=crate::variant::rewrite_sql_typed(
        "SELECT EXTRACT(WEEK FROM d) AS w,EXTRACT(DOW FROM d) AS dow,DATE_PART('yearofweek',d) AS y, DATE_PART('WEEKISO',d) AS iso, DATE_TRUNC('week',d) AS first FROM (VALUES(DATE '2021-01-01')) t(d)",
        &crate::variant::TypeCatalog::empty()).unwrap();
    let rows = ctx.sql(&query).await.unwrap().collect().await.unwrap();
    let values = rows[0]
        .columns()
        .iter()
        .map(|c| array_value_to_string(c, 0).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(values, ["1", "3", "2021", "53", "2020-12-30"]);
}

#[tokio::test]
async fn bitwise_and_exactly_one_truth() {
    assert!(
        query("SELECT BITOR_AGG(CAST('9223372036854775808' AS NUMBER(38,0)))")
            .await
            .is_err()
    );
    check("SELECT BITAND_AGG(n),BITOR_AGG(n),BITXOR_AGG(DISTINCT n),BOOLXOR_AGG(n) FROM (VALUES (1),(1),(1),(0),(NULL)) t(n)",&[Some("0"),Some("1"),Some("1"),Some("false")]).await;
    check(
        "SELECT BITOR_AGG(x) FROM (VALUES ('bad'),('2.5'),('4')) t(x)",
        &[Some("7")],
    )
    .await;
    check(
        "SELECT BITAND_AGG(CAST('-2.5' AS NUMBER(3,1))),BOOLXOR_AGG(NULL)",
        &[Some("-3"), None],
    )
    .await;
    assert!(
        query("SELECT BITOR_AGG(x) OVER (ORDER BY x) FROM (VALUES(1)) t(x)")
            .await
            .is_err()
    );
}

#[tokio::test]
async fn scalar_bit_functions_keep_signed_bits_and_nulls() {
    check(
        "SELECT BITAND('9007199254740993.0',1), BITAND('9007199254740992.5',1)",
        &[Some("1"), Some("1")],
    )
    .await;
    check("SELECT BITAND(-1,7),BITOR(4,3),BITXOR(5,3),BITNOT(0),BITNOT(NULL),BITAND('9007199254740993',1)",&[Some("7"),Some("7"),Some("6"),Some("-1"),None,Some("1")]).await;
    check("SELECT BITAND('-9223372036854775809',1),BITAND(CAST('9223372036854775808' AS NUMBER(38,0)),1),BITOR('bad',1)",
        &[Some("1"), Some("0"), None]).await;
    assert!(query("SELECT BITNOT(1,2)").await.is_err());
    for sql in [
        "SELECT BITAND('1e38',1)",
        "SELECT BITXOR('99999999999999999999999999999999999999.5',1)",
        "SELECT SPACE(BITSHIFTLEFT(1,80))",
        "SELECT UNIFORM(1,9,BITSHIFTLEFT(1,80))",
        "SELECT REGEXP_SUBSTR('ab','a',BITSHIFTLEFT(1,80))",
        "SELECT SPLIT_PART('a,b',',',BITSHIFTLEFT(1,80))",
        "SELECT BITNOT('99999999999999999999999999999999999999')",
        "SELECT BITOR(BITSHIFTLEFT(1,126),BITSHIFTLEFT(1,125))",
    ] {
        assert_eq!(
            query(sql).await.unwrap_err().code,
            ErrorCode::NumericValueOutOfRange
        );
    }
}

#[tokio::test]
async fn scalar_bits_can_feed_integer_arguments() {
    check("SELECT BITNOT('1e-2147483649'),BITNOT('0e2147483648'),UNIFORM(1,9,BITAND(3,1))=UNIFORM(1,9,1),REGEXP_SUBSTR('abc','b',BITOR(1,0))",
        &[Some("-1"),Some("-1"),Some("true"),Some("b")]).await;
    check("SELECT SPLIT_PART('a,b',',',BITAND(3,1)),STRTOK('a b',' ',BITOR(2,0)),SPACE(BITXOR(3,1)),BITNOT('oops')",
          &[Some("a"),Some("b"),Some("  "),None]).await;
}

#[tokio::test]
async fn unicode_character_alias_checks_decimal_bounds() {
    check(
        "SELECT CHR(CAST(n AS BIGINT)) FROM (VALUES (1,26085),(2,NULL),(3,129482)) t(i,n) ORDER BY i",
        &[Some("日"), None, Some("🧊")],
    ).await;
    check(
        "SELECT CHAR(26085),CHR(CAST(129482 AS DECIMAL(38,0))),CHAR(NULL),CHAR(UNICODE('本'))",
        &[Some("日"), Some("🧊"), None, Some("本")],
    )
    .await;
    for code in [
        "-1",
        "55296",
        "1114112",
        "4294967361",
        "CAST('9223372036854775808' AS DECIMAL(38,0))",
    ] {
        assert!(
            query(&format!("SELECT CHAR({code})")).await.is_err(),
            "{code}"
        );
    }
}

#[tokio::test]
async fn customer_matching_and_padded_names() {
    check("SELECT SOUNDEX(name), SOUNDEX_P123(name), RTRIMMED_LENGTH(name) FROM (VALUES (1,'Pfister '),(2,'Ashcraft'),(3,'A'),(4,NULL)) t(id,name) ORDER BY id",
        &[Some("P236"),Some("P123"),Some("7"), Some("A261"),Some("A261"),Some("8"),Some("A000"),Some("A000"),Some("1"),None,None,None]).await;
}

#[tokio::test]
async fn fixed_round_modes_and_null_conversions() {
    check(
        "SELECT ROUND(n,0,'HALF_TO_EVEN') AS a,ROUND(n,0,'HALF_AWAY_FROM_ZERO') AS b
         FROM (SELECT CAST('-2.5' AS NUMBER(38,1)) AS n) t",
        &[Some("-2"), Some("-3")],
    )
    .await;
    check(
        "SELECT ROUND(1.25::NUMBER(4,2),NULL) AS a,
         CONVERT_TIMEZONE('UTC','America/New_York',NULL::TIMESTAMP_NTZ) AS b,
         TRY_CAST('invalid' AS TIMESTAMP_NTZ) AS c",
        &[None, None, None],
    )
    .await;
    check(
        "SELECT ROUND(1.25::NUMBER(4,2),NULL::INT,'HALF_TO_EVEN') AS a",
        &[None],
    )
    .await;
    for (expr, code) in [
        (
            "ROUND(2.51::DOUBLE,0,'HALF_TO_EVEN')",
            ErrorCode::FeatureNotSupported,
        ),
        (
            "ROUND(1.25::NUMBER(4,2),NULL::DATE)",
            ErrorCode::InvalidValueForType,
        ),
        (
            "ROUND(1::NUMBER(5,2)/0,NULL)",
            ErrorCode::NumericValueOutOfRange,
        ),
        (
            "ROUND(1.25::NUMBER(4,2),39)",
            ErrorCode::NumericValueOutOfRange,
        ),
        (
            "ROUND(1.25::NUMBER(4,2),1,'bad')",
            ErrorCode::InvalidValueForType,
        ),
        (
            "COALESCE(NULL,'1e2147483648',1)",
            ErrorCode::NumericValueOutOfRange,
        ),
        (
            "CAST('invalid' AS TIMESTAMP_NTZ)",
            ErrorCode::InvalidValueForType,
        ),
    ] {
        assert_eq!(
            query(&format!("SELECT {expr}")).await.unwrap_err().code,
            code,
            "{expr}"
        );
    }
}

#[tokio::test]
async fn haversine_in_kilometres_and_invalid_signatures() {
    check(
        "SELECT ROUND(HAVERSINE(40.7127,-74.0059,34.05,-118.25),3),
                HAVERSINE(0,NULL,1,2), ROUND(HAVERSINE(0,179,0,-179),3)",
        &[Some("3936.385"), None, Some("222.39")],
    )
    .await;
    check(
        "SELECT ROUND(HAVERSINE(45,0,-45,180),3)",
        &[Some("20015.087")],
    )
    .await;
    for sql in [
        "SELECT HAVERSINE(1,2,3)",
        "SELECT HAVERSINE(1,2,3,4,5)",
        "SELECT HAVERSINE(1,2,true,4)",
        "SELECT HAVERSINE('40.7','-74.0','34.0','-118.2')",
    ] {
        assert!(query(sql).await.is_err(), "{sql}");
    }
}

#[tokio::test]
async fn integer_round_keeps_exact_ties_and_widens_carry() {
    check(
        "SELECT ROUND(n,k,'HALF_TO_EVEN') AS e,ROUND(n,k) AS a
         FROM (VALUES (1,90071992547409925,-1),(2,9223372036854775807,-1),
                      (3,-25,-1),(4,1,NULL),(5,NULL,2)) t(id,n,k) ORDER BY id",
        &[
            Some("90071992547409920"),
            Some("90071992547409930"),
            Some("9223372036854775810"),
            Some("9223372036854775810"),
            Some("-20"),
            Some("-30"),
            None,
            None,
            None,
            None,
        ],
    )
    .await;
}

#[tokio::test]
async fn round_by_row_preserves_scale_and_detects_overflow() {
    check(
        "SELECT ROUND(n::NUMBER(38,2),k,'HALF_TO_EVEN') AS e,ROUND(n::NUMBER(38,2),k) AS a
         FROM (VALUES (1,'2.50',0),(2,'-2.50',0),(3,'125.00',-1),(4,'1.23',4),
                      (5,'1.00',NULL),(6,'9007199254740993.15',1)) t(id,n,k) ORDER BY id",
        &[
            Some("2.00"),
            Some("3.00"),
            Some("-2.00"),
            Some("-3.00"),
            Some("120.00"),
            Some("130.00"),
            Some("1.23"),
            Some("1.23"),
            None,
            None,
            Some("9007199254740993.20"),
            Some("9007199254740993.20"),
        ],
    )
    .await;
    let bad = query("SELECT ROUND('999999999999999999999999999999999999.99'::NUMBER(38,2),k,'HALF_TO_EVEN') FROM (VALUES(0),(1)) t(k)").await.unwrap_err();
    assert!(bad.to_string().contains("overflow"), "{bad}");
}

#[tokio::test]
async fn dynamic_round_scale_limits_and_untyped_null() {
    check(
        "SELECT ROUND(1.23::NUMBER(4,2),k,'HALF_TO_EVEN') FROM (VALUES (-38),(38)) t(k) ORDER BY k",
        &[Some("0.00"), Some("1.23")],
    )
    .await;
    check(
        "SELECT ROUND(1.23::NUMBER(4,2),k,'HALF_TO_EVEN') FROM (SELECT NULL AS k) t",
        &[None],
    )
    .await;
    for n in [-39, 39] {
        let err = query(&format!(
            "SELECT ROUND(1.23::NUMBER(4,2),k,'HALF_TO_EVEN') FROM (VALUES (0),({n})) t(k)"
        ))
        .await
        .unwrap_err();
        assert!(err.to_string().contains("ROUND scale overflow"), "{err}");
    }
}
