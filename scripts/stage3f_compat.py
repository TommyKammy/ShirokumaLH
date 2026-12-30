"""Run the original 78 expressions through the local native SQL API."""

import json
import os
import sys
from pathlib import Path

import shirokumalh as lh
from stage3f_restart import admin_token


def second_gap(cur, dest):
    """Local acceptance probes. Keep errors and mismatches visible."""
    cases = [
        ("CAST('99999999999999999999999999999999999999' AS NUMBER(38,0))", 10**38 - 1),
        ("TO_TIMESTAMP_TZ('2024-01-01 09:00:00 +09:00')", "2024-01-01 09:00:00+09:00"),
        ("WEEKISO(DATE '2021-01-01')", 53),
        ("YEAROFWEEKISO(DATE '2021-01-01')", 2020),
        ("DIV0NULL(7,NULL)", 0),
        ("DIV0NULL(7,0)", 0),
        ("EQUAL_NULL(NULL,NULL)", True),
        ("EQUAL_NULL(3,NULL)", False),
        ("TRY_TO_DECIMAL('bad',10,2)", None),
        ("TRY_TO_DECIMAL('123.456',10,2)", "123.46"),
        ("ADD_MONTHS(DATE '2024-02-29',1)", "2024-03-31"),
        ("ADD_MONTHS(DATE '2024-03-31',-1)", "2024-02-29"),
        ("LAST_DAY(DATE '2024-02-01')", "2024-02-29"),
        ("LAST_DAY(DATE '2024-05-01','quarter')", "2024-06-30"),
        ("REGEXP_SUBSTR('a12b34','[0-9]+',1,2)", "34"),
        ("REGEXP_SUBSTR('abc','[0-9]+')", None),
    ]
    results = []
    for expression, expected in cases:
        row = {"expression": expression, "expected": expected, "match": False}
        try:
            [(actual,)] = cur.execute("SELECT " + expression).fetchall()
            row.update(actual=actual, type=str(cur.description[0][1]))
            row["match"] = (
                actual is expected
                if expected is None or isinstance(expected, bool)
                else (
                    str(actual) == expected
                    if isinstance(expected, str)
                    else actual == expected and type(actual) != bool
                )
            )
        except lh.Error as error:
            row["error"] = error.code
        results.append(row)
    dest.with_suffix(".gap2.json").write_text(
        json.dumps(results, default=str, indent=2)
    )

    for row in results:
        if not row["match"]:
            raise AssertionError(row)


def third_gap(cur, dest):
    """Multi-row analytical contracts, with explicit NULL and tie handling."""
    prefix = "WITH s AS (SELECT * FROM (VALUES (1,'A',10),(2,'A',20),(3,'B',5),(4,'B',NULL)) t(id,g,v)) "
    cases = {
        "control": ("SELECT COUNT(*),SUM(v) FROM s", [(4, 35)]),
        "qualify": (
            "SELECT id FROM s QUALIFY ROW_NUMBER() OVER(PARTITION BY g ORDER BY id)=1 ORDER BY id",
            [(1,), (3,)],
        ),
        "lag": (
            "SELECT LAG(v,1,0) OVER(ORDER BY id) FROM s ORDER BY id",
            [(0,), (10,), (20,), (5,)],
        ),
        "frame": (
            "SELECT SUM(v) OVER(ORDER BY id ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) FROM s ORDER BY id",
            [(10,), (30,), (25,), (5,)],
        ),
        "group_all": (
            "SELECT g,SUM(v) FROM s GROUP BY ALL ORDER BY g",
            [("A", 30), ("B", 5)],
        ),
        "sets": (
            "SELECT g,SUM(v) FROM s GROUP BY GROUPING SETS ((g),()) ORDER BY g NULLS LAST",
            [("A", 30), ("B", 5), (None, 35)],
        ),
        "count_if": ("SELECT COUNT_IF(v>6) FROM s", [(2,)]),
        "ratio": (
            "SELECT RATIO_TO_REPORT(v) OVER(PARTITION BY g) FROM s WHERE g='B' ORDER BY id",
            [(1,), (None,)],
        ),
        "listagg": (
            "SELECT LISTAGG(g,',') WITHIN GROUP (ORDER BY id) FROM s",
            [("A,A,B,B",)],
        ),
        "median": ("SELECT MEDIAN(v) FROM s", [(10,)]),
        "percentile": (
            "SELECT PERCENTILE_CONT(0.5) WITHIN GROUP (ORDER BY v) FROM s",
            [(10,)],
        ),
        "ignore": (
            "SELECT LAST_VALUE(v) IGNORE NULLS OVER(ORDER BY id ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) FROM s ORDER BY id",
            [(10,), (20,), (5,), (5,)],
        ),
        "pivot": (
            "SELECT * FROM (SELECT g,v FROM s) PIVOT (SUM(v) FOR g IN ('A','B'))",
            [(30, 5)],
        ),
        "anti": (
            "SELECT id FROM s a WHERE NOT EXISTS (SELECT 1 FROM s b WHERE b.g=a.g AND b.id>a.id) ORDER BY id",
            [(2,), (4,)],
        ),
        "regex_group": (
            "SELECT REGEXP_SUBSTR('ab42','([a-z]+)([0-9]+)',1,1,'e',2)",
            [("42",)],
        ),
        "div0null": ("SELECT DIV0NULL(10,NULL)", [(0,)]),
    }
    results = {}
    for name, (sql, expected) in cases.items():
        row = results[name] = {
            "sql": prefix + sql,
            "expected": expected,
            "match": False,
        }
        try:
            actual = cur.execute(row["sql"]).fetchall()
            row.update(actual=actual, match=actual == expected)
        except lh.Error as error:
            row.update(error=error.code, detail=str(error)[:180])
    dest.with_suffix(".gap3.json").write_text(
        json.dumps(results, default=str, indent=2)
    )
    failures = {
        k: v.get("error", "wrong result") for k, v in results.items() if not v["match"]
    }
    if failures:
        raise AssertionError(failures)
    print(
        f"Third gap: {len(results) - len(failures)}/{len(results)} matched, gaps: {failures}"
    )


def fourth_gap(cur, dest):
    base = "WITH s AS (SELECT * FROM (VALUES (1,'B',3),(1,'A',7),(2,'A',5),(2,'A',9)) t(k,g,v)) "
    cases = {
        "any": (
            "SELECT * FROM (SELECT g,v FROM s) PIVOT(SUM(v) FOR g IN (ANY))",
            [(21, 3)],
        ),
        "desc": (
            "SELECT * FROM (SELECT k,g,v FROM s) PIVOT(MAX(v) FOR g IN (ANY ORDER BY G DESC)) ORDER BY k",
            [(1, 3, 7), (2, None, 9)],
        ),
        "min": (
            "SELECT * FROM (SELECT g,v FROM s) PIVOT(MIN(v) FOR g IN ('A','B'))",
            [(5, 3)],
        ),
        "count": (
            "SELECT * FROM (SELECT g,v FROM s) PIVOT(COUNT(v) FOR g IN ('B','C'))",
            [(1, 0)],
        ),
        "avg": (
            "SELECT * FROM (SELECT g,v FROM s) PIVOT(AVG(v) FOR g IN ('A','B'))",
            [(7, 3)],
        ),
        "default": (
            "SELECT * FROM (SELECT g,v FROM s) PIVOT(SUM(v) FOR g IN ('C') DEFAULT ON NULL (0))",
            [(0,)],
        ),
        "by_name": (
            "SELECT 1 AS a,2 AS b UNION ALL BY NAME SELECT 3 AS b,4 AS a ORDER BY a",
            [(1, 2), (4, 3)],
        ),
        "exclude": (
            "SELECT * EXCLUDE g FROM s ORDER BY k,v",
            [(1, 3), (1, 7), (2, 5), (2, 9)],
        ),
        "top": ("SELECT TOP 2 v FROM s ORDER BY v DESC", [(9,), (7,)]),
        "rollup": (
            "SELECT k,SUM(v) FROM s GROUP BY ROLLUP(k) ORDER BY k NULLS LAST",
            [(1, 10), (2, 14), (None, 24)],
        ),
        "nested": (
            "SELECT k,SUM(SUM(v)) OVER() FROM s GROUP BY k ORDER BY k",
            [(1, 24), (2, 24)],
        ),
        "conditional": (
            "SELECT CONDITIONAL_TRUE_EVENT(v>5) OVER(ORDER BY v) FROM s ORDER BY v",
            [(0,), (0,), (1,), (2,)],
        ),
        "min_by": ("SELECT MIN_BY(g,v),MAX_BY(g,v) FROM s", [("B", "A")]),
        "any_value": ("SELECT ANY_VALUE(g) FROM s WHERE k=2", [("A",)]),
        "percent_rank": (
            "SELECT PERCENT_RANK() OVER(ORDER BY v) FROM s WHERE k=1 ORDER BY v",
            [(0,), (1,)],
        ),
        "unpivot": (
            "SELECT val FROM (SELECT 1 AS a,2 AS b) UNPIVOT(val FOR col IN (a,b)) ORDER BY val",
            [(1,), (2,)],
        ),
    }
    results = {}
    for name, (sql, expected) in cases.items():
        row = results[name] = {"sql": base + sql, "expected": expected, "match": False}
        try:
            actual = cur.execute(row["sql"]).fetchall()
            row.update(actual=actual, match=actual == expected)
        except lh.Error as exc:
            row.update(error=exc.code, detail=str(exc)[:180])
    dest.with_suffix(".gap4.json").write_text(
        json.dumps(results, default=str, indent=2)
    )
    failures = {
        k: v.get("error", "wrong result") for k, v in results.items() if not v["match"]
    }
    print("Fourth gap", failures)
    if failures:
        raise AssertionError(failures)


def fifth_gap(cur, dest):
    base = "WITH s AS (SELECT * FROM (VALUES (1,3),(2,5),(3,7),(4,NULL)) t(x,y)) "
    cases = {
        "slope": ("SELECT REGR_SLOPE(y,x) FROM s", [(2,)]),
        "intercept": ("SELECT REGR_INTERCEPT(y,x) FROM s", [(1,)]),
        "regr_count": ("SELECT REGR_COUNT(y,x) FROM s", [(3,)]),
        "corr": ("SELECT ROUND(CORR(y,x),6) FROM s", [(1,)]),
        "variance": ("SELECT VARIANCE(y) FROM s", [(4,)]),
        "stddev": ("SELECT STDDEV(y) FROM s", [(2,)]),
        "median_null": ("SELECT MEDIAN(y),COUNT(y) FROM s", [(5, 3)]),
        "ntile": (
            "SELECT NTILE(2) OVER(ORDER BY x) FROM s ORDER BY x",
            [(1,), (1,), (2,), (2,)],
        ),
        "lead_ignore": (
            "SELECT LEAD(y) IGNORE NULLS OVER(ORDER BY x DESC) FROM s ORDER BY x",
            [(None,), (3,), (5,), (7,)],
        ),
        # No matching rows => NULL per https://docs.snowflake.com/en/sql-reference/functions/count_if
        "running_count": (
            "SELECT COUNT_IF(y>3) OVER(ORDER BY x ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) FROM s ORDER BY x",
            [(None,), (1,), (2,), (2,)],
        ),
        "json_null": ("SELECT IS_NULL_VALUE(PARSE_JSON('null'))", [(True,)]),
        "json_size": ("SELECT ARRAY_SIZE(PARSE_JSON('[1,null,3]'))", [(3,)]),
        "json_bad": ("SELECT TRY_PARSE_JSON('{') IS NULL", [(True,)]),
        "nested": ("""SELECT PARSE_JSON('{"a":[1,5]}'):a[1]::INT""", [(5,)]),
        "split_neg": ("SELECT SPLIT_PART('a/b/c','/',-1)", [("c",)]),
        "iso": (
            "SELECT WEEKISO(DATE '2021-01-01'),YEAROFWEEKISO(DATE '2021-01-01')",
            [(53, 2020)],
        ),
    }
    compare_gap(cur, dest, base, cases, 5)


def sixth_gap(cur, dest):
    base = (
        "WITH s AS (SELECT * FROM (VALUES (1,3),(2,5),(3,7),(4,NULL),(NULL,8)) t(x,y)) "
    )
    cases = {
        "avgx": ("SELECT REGR_AVGX(y,x) FROM s", [(2,)]),
        "avgy": ("SELECT REGR_AVGY(y,x) FROM s", [(5,)]),
        "sxx": ("SELECT REGR_SXX(y,x) FROM s", [(2,)]),
        "syy": ("SELECT REGR_SYY(y,x) FROM s", [(8,)]),
        "sxy": ("SELECT REGR_SXY(y,x) FROM s", [(4,)]),
        "r2": ("SELECT ROUND(REGR_R2(y,x),6) FROM s", [(1,)]),
        "empty_pairs": (
            "SELECT REGR_COUNT(y,x) FROM s WHERE x IS NULL OR y IS NULL",
            [(0,)],
        ),
        "constant_x": ("SELECT REGR_SLOPE(y,1) FROM s", [(None,)]),
        "singleton": ("SELECT STDDEV_SAMP(x) FROM s WHERE x=2", [(None,)]),
        "cov_pop": ("SELECT ROUND(COVAR_POP(y,x)*3,6) FROM s", [(4,)]),
        "cov_samp": ("SELECT COVAR_SAMP(y,x) FROM s", [(2,)]),
        "negative": ("SELECT REGR_SLOPE(-y,x) FROM s", [(-2,)]),
        "null_eq": ("SELECT EQUAL_NULL(NULL,0),EQUAL_NULL(NULL,NULL)", [(False, True)]),
        "bad_cast": ("SELECT TRY_TO_DECIMAL('1000',3,0)", [(None,)]),
        "iso_boundary": (
            "SELECT WEEKISO(DATE '2019-12-30'),YEAROFWEEKISO(DATE '2019-12-30')",
            [(1, 2020)],
        ),
        "leap": (
            "SELECT CAST(ADD_MONTHS(DATE '2020-02-29',12) AS VARCHAR)",
            [("2021-02-28",)],
        ),
    }
    compare_gap(cur, dest, base, cases, 6)


def seventh_gap(cur, dest):
    """Exact decimal and timezone boundaries. Compare text to include offsets."""
    cases = {
        "mixed_add": (
            "CAST('12.34' AS NUMBER(8,2))+CAST('0.005' AS NUMBER(6,3))",
            "12.345",
        ),
        "mixed_sub": (
            "CAST('12.34' AS NUMBER(8,2))-CAST('0.005' AS NUMBER(6,3))",
            "12.335",
        ),
        "mixed_mul": (
            "CAST('-1.23' AS NUMBER(5,2))*CAST('0.125' AS NUMBER(5,3))",
            "-0.15375",
        ),
        "mixed_div": ("CAST('1.00' AS NUMBER(6,2))/3", "0.33333333"),
        "carry": (
            "CAST('9999999999999999999999999999999999999' AS NUMBER)+CAST('0.1' AS NUMBER(2,1))",
            "9" * 37 + ".1",
        ),
        "wide_product": (
            "CAST('0.99999999999999999999' AS NUMBER(20,20))*CAST('0.99999999999999999999' AS NUMBER(20,20))",
            "0.99999999999999999998",
        ),
        "signed_tie": ("ROUND(CAST('-0.005' AS NUMBER(5,3)),2)", "-0.01"),
        "divide_null": ("CAST(NULL AS NUMBER(8,2))/3", None),
        "avg": (
            "AVG(CAST(v AS NUMBER(6,2))) FROM (VALUES(1),(2),(2),(NULL)) t(v)",
            "1.666667",
        ),
        "sum": (
            "SUM(CAST(v AS NUMBER(6,2))) FROM (VALUES(1),(2),(2),(NULL)) t(v)",
            "5.00",
        ),
        "empty_avg": ("AVG(CAST(NULL AS NUMBER(6,2)))", None),
        "empty_sum": ("SUM(CAST(NULL AS NUMBER(6,2)))", None),
        "ntz": (
            "CAST(TO_TIMESTAMP_TZ('2024-01-01T00:15:00+05:45') AS TIMESTAMP_NTZ)",
            "2024-01-01 00:15:00",
        ),
        "ltz": (
            "CAST(TO_TIMESTAMP_TZ('2024-01-01T00:15:00+05:45') AS TIMESTAMP_LTZ)",
            "2023-12-31 18:30:00+00:00",
        ),
        "tz": (
            "CAST('2024-03-01T00:00:00-03:30' AS TIMESTAMP_TZ)",
            "2024-03-01 00:00:00-03:30",
        ),
        "leap": (
            "DATEADD(month,1,TO_TIMESTAMP_TZ('2024-01-31T00:15:00+05:45'))",
            "2024-02-29 00:15:00+05:45",
        ),
    }
    results = {}
    for name, (expr, expected) in cases.items():
        sql = "SELECT " + expr
        row = results[name] = {"sql": sql, "expected": expected, "match": False}
        try:
            value = cur.execute(sql).fetchone()[0]
            actual = None if value is None else str(value)
            kind = cur.description[0][1].name
            expected_type = (
                "DATETIME" if name in ("ntz", "ltz", "tz", "leap") else "NUMBER"
            )
            row.update(
                actual=actual,
                type=kind,
                match=actual == expected and kind == expected_type,
            )
        except lh.Error as exc:
            row.update(error=exc.code, detail=str(exc)[:180])
    dest.with_suffix(".gap7.json").write_text(json.dumps(results, indent=2))
    failures = {k: r for k, r in results.items() if not r["match"]}
    print("Gap 7", failures)
    assert not failures, failures


def eighth_gap(cur, dest):
    from decimal import Decimal

    base = "WITH s AS (SELECT k,v,CAST(v AS NUMBER(20,2)) AS n FROM (VALUES(1,3),(1,5),(1,3),(2,6),(2,NULL)) t(k,v)) "
    cases = {
        "sum_avg": (
            "SELECT SUM(DISTINCT n), AVG(DISTINCT n) FROM s",
            [(Decimal("14.00"), Decimal("4.666667"))],
        ),
        "group": (
            "SELECT k,AVG(DISTINCT n),SUM(DISTINCT n) FROM s GROUP BY k ORDER BY k",
            [(1, 4, 8), (2, 6, 6)],
        ),
        "empty": (
            "SELECT SUM(DISTINCT n), AVG(DISTINCT n) FROM s WHERE v IS NULL",
            [(None, None)],
        ),
        "separate": (
            "SELECT SUM(DISTINCT n), AVG(DISTINCT n+1) FROM s",
            [(14, Decimal("5.666667"))],
        ),
        "and": ("SELECT BITAND_AGG(v) FROM s", [(0,)]),
        "or": ("SELECT BITOR_AGG(v) FROM s", [(7,)]),
        "xor": ("SELECT BITXOR_AGG(v) FROM s", [(3,)]),
        "xor_distinct": ("SELECT BITXOR_AGG(DISTINCT v) FROM s", [(3,)]),
        "bit_empty": ("SELECT BITOR_AGG(v) FROM s WHERE v IS NULL", [(None,)]),
        "bit_round": ("SELECT BITOR_AGG(CAST('2.5' AS NUMBER(3,1)))", [(3,)]),
        "bit_window": (
            "SELECT DISTINCT k,BITAND_AGG(v) OVER(PARTITION BY k) FROM s ORDER BY k",
            [(1, 1), (2, 6)],
        ),
        "one_true": ("SELECT BOOLXOR_AGG(v=5) FROM s", [(True,)]),
        "three_true": ("SELECT BOOLXOR_AGG(v<6) FROM s", [(False,)]),
        "zero_true": ("SELECT BOOLXOR_AGG(v=0) FROM s", [(False,)]),
        "null_bool": ("SELECT BOOLXOR_AGG(v=0) FROM s WHERE v IS NULL", [(None,)]),
        "bool_window": (
            "SELECT DISTINCT k,BOOLXOR_AGG(v=5) OVER(PARTITION BY k) FROM s ORDER BY k",
            [(1, True), (2, False)],
        ),
    }
    compare_gap(cur, dest, base, cases, 8)


def ninth_gap(cur, dest):
    from decimal import Decimal

    base = "WITH s AS (SELECT k,CAST(v AS NUMBER(38,2)) AS n FROM (VALUES (1,3),(1,3),(1,5),(2,NULL)) t(k,v)) "
    cases = {
        "triple": (
            "SELECT COUNT(DISTINCT n),SUM(DISTINCT n),AVG(DISTINCT n) FROM s",
            [(2, 8, 4)],
        ),
        "pairs": ("SELECT AVG(DISTINCT n),COUNT(DISTINCT n) FROM s", [(4, 2)]),
        "groups": (
            "SELECT k,SUM(DISTINCT n),COUNT(DISTINCT n) FROM s GROUP BY k ORDER BY k",
            [(1, 8, 2), (2, None, 0)],
        ),
        "empty": (
            "SELECT COUNT(DISTINCT n),AVG(DISTINCT n) FROM s WHERE k=9",
            [(0, None)],
        ),
        "and": ("SELECT BITAND(13,7)", [(5,)]),
        "or": ("SELECT BITOR(12,5)", [(13,)]),
        "xor": ("SELECT BITXOR(12,5)", [(9,)]),
        "not": ("SELECT BITNOT(0)", [(-1,)]),
        "negative": ("SELECT BITAND(-1,7)", [(7,)]),
        "null": ("SELECT BITXOR(NULL,1)", [(None,)]),
        "nested": ("SELECT BITOR(BITAND(5,3),8)", [(9,)]),
        "string": ("SELECT BITAND('12.3',7)", [(4,)]),
        "decimal": ("SELECT BITOR(CAST('2.8' AS NUMBER(5,1)),4)", [(7,)]),
        "mask": ("SELECT COUNT(*) FROM s WHERE BITAND(n,2)=2", [(2,)]),
        "flags": ("SELECT BITOR_AGG(BITXOR(n,1)) FROM s", [(6,)]),
        "sum": ("SELECT SUM(DISTINCT BITAND(n,3)) FROM s", [(Decimal(4),)]),
    }
    compare_gap(cur, dest, base, cases, 9)


def tenth_gap(cur, dest):
    from decimal import Decimal

    cases = {
        "round_pos": ("SELECT 1/2000000", [(Decimal("0.000001"),)]),
        "round_neg": ("SELECT -1/2000000", [(Decimal("-0.000001"),)]),
        "div": (
            "SELECT 9223372036854775807/3",
            [(Decimal("3074457345618258602.333333"),)],
        ),
        "mul": (
            "SELECT CAST('1.25' AS NUMBER(3,2))*9223372036854775807",
            [(Decimal("11529215046068469758.75"),)],
        ),
        "empty": ("SELECT UNICODE('')", [(0,)]),
        "ascii": ("SELECT UNICODE('Aa')", [(65,)]),
        "kanji": ("SELECT UNICODE('雪だるま')", [(38634,)]),
        "emoji": ("SELECT UNICODE('🐻')", [(128059,)]),
        "null": ("SELECT UNICODE(CAST(NULL AS VARCHAR))", [(None,)]),
        "bits": ("SELECT BIT_LENGTH('abc')", [(24,)]),
        "utf8": ("SELECT BIT_LENGTH('雪🐻')", [(56,)]),
        "bytes": ("SELECT BIT_LENGTH(TO_BINARY('00FF','HEX'))", [(16,)]),
        "bits_null": ("SELECT BIT_LENGTH(CAST(NULL AS VARCHAR))", [(None,)]),
        "zero": ("SELECT BIT_LENGTH('')", [(0,)]),
        "groups": (
            "SELECT BIT_LENGTH(x),COUNT(*) FROM (VALUES('A'),('猫'),('B')) s(x) GROUP BY BIT_LENGTH(x) ORDER BY 1",
            [(8, 2), (24, 1)],
        ),
        "nested": ("SELECT BITAND(UNICODE('A'),7)", [(1,)]),
    }
    compare_gap(cur, dest, "", cases, 10)


def eleventh_gap(cur, dest):
    # Nullable business flags: round before testing zero and use three-valued logic.
    cases = {}
    for op, fn in [("BOOLAND", lambda x, y: x and y), ("BOOLOR", lambda x, y: x or y),
                   ("BOOLXOR", lambda x, y: x != y)]:
        for i, (a, b) in enumerate([(0, 0), (0, -1), (2, 3), (1, "NULL")]):
            expected = (True if op == "BOOLOR" else None) if b == "NULL" else fn(bool(a), bool(b))
            cases[f"{op}_{i}"] = (f"SELECT {op}({a},{b})", [(expected,)])
    for i, a in enumerate([0, -1, "0.001", "NULL"]):
        cases[f"BOOLNOT_{i}"] = (f"SELECT BOOLNOT({a})", [(None if a == "NULL" else a in (0, "0.001"),)])
    compare_gap(cur, dest, "", cases, 11)


def twelfth_gap(cur, dest):
    # Numeric status flags for order, refund and inventory pipelines.
    expressions = [
        ("GETBIT(11,0)",1),("GETBIT(11,1)",1),("GETBIT(11,2)",0),
        ("GETBIT(11,3)",1),("GETBIT(11,100)",0),("GETBIT(-1,127)",1),
        ("GETBIT(NULL,3)",None),("GETBIT(3,NULL)",None),
        ("GETBIT(CAST('18446744073709551616' AS NUMBER(38,0)),64)",1),
        ("BITSHIFTLEFT(3,4)",48),("BIT_SHIFTRIGHT(48,4)",3),
        ("BIT_SHIFTLEFT(1,64)",2**64),("BITSHIFTRIGHT(15,2)",3),
        ("BITSHIFTLEFT('12.3',2)",48),("BITSHIFTRIGHT('bad',1)",None),
        ("GETBIT(BITSHIFTLEFT(1,96),96)",1),
    ]
    compare_gap(cur,dest,"",{expr:("SELECT "+expr,[(v,)]) for expr,v in expressions},12)


def thirteenth_gap(cur, dest):
    from decimal import Decimal

    hi = 2**80
    n = f"CAST('{hi}' AS NUMBER(38,0))"
    expressions = [
        (f"BITAND({n},-1)",hi),(f"BITAND({n},7)",0),
        (f"BITOR({n},7)",hi+7),(f"BITXOR({n},{n})",0),
        (f"BITNOT({n})",-hi-1),(f"BITNOT(-{n})",hi-1),
        (f"BITXOR({n},-1)",-hi-1),("BITOR('9223372036854775808',1)",2**63+1),
        ("BITAND('12.5',7)",5),("BITOR('-12.5',2)",-13 | 2),
        ("BITNOT('bad')",None),("BITAND(NULL,3)",None),
        ("BITOR(NULL,1)",None),("BITXOR(1,NULL)",None),
        ("BITAND(BITSHIFTLEFT(1,96),-1)",2**96),
        ("BITNOT('99999999999999999999999999999999999998')",-(10**38-1)),
    ]
    compare_gap(cur,dest,"",{expr:("SELECT "+expr,[(v,)]) for expr,v in expressions},13)
    cur.execute(f"CREATE TABLE wide_flags AS SELECT BITOR({n},7) AS flags, BITNOT({n}) AS inverted")
    row = cur.execute("SELECT flags, inverted FROM wide_flags").fetchone()
    assert row == (hi+7, -hi-1) and all(isinstance(v,Decimal) for v in row), row
    assert all(col[1].name == "NUMBER" for col in cur.description)
    for expr in ("BITNOT('99999999999999999999999999999999999999')",
                 "BITOR(BITSHIFTLEFT(1,126),BITSHIFTLEFT(1,125))"):
        try:
            cur.execute("SELECT "+expr).fetchall()
        except lh.Error as exc:
            assert exc.code == "NUMERIC_VALUE_OUT_OF_RANGE", exc
        else:
            raise AssertionError("accepted 39-digit bit result")


def fourteenth_gap(cur, dest):
    # Count UTF-8 octets, Unicode scalar values and UTF-8 bits separately.
    expressions = {
        "LENGTH('日🧊')": 2, "LEN('東京都')": 3, "LENGTH('が')": 2,
        "OCTET_LENGTH('日🧊')": 7, "OCTET_LENGTH('')": 0,
        "OCTET_LENGTH(NULL)": None, "BIT_LENGTH('日🧊')": 56,
        "UNICODE('')": 0, "UNICODE('🧊')": 129482, "UNICODE(NULL)": None,
        "CHR(26085)": "日", "CHAR(26085)": "日", "CHAR(129482)": "🧊",
        "CHR(NULL)": None, "CHAR(NULL)": None,
        "CHAR(UNICODE('本'))": "本", "OCTET_LENGTH(CHAR(129482))": 4,
        "CHAR(CAST(26085 AS NUMBER(38,0)))": "日",
        "CHR(CAST(26085 AS NUMBER(38,0)))": "日",
    }
    compare_gap(cur, dest, "", {k: ("SELECT "+k, [(v,)]) for k,v in expressions.items()}, 14)
    cur.execute("CREATE TABLE unicode_text AS SELECT CHAR(CAST(26085 AS NUMBER(38,0))) AS glyph")
    cur.execute("CREATE VIEW unicode_alias AS SELECT CHR(UNICODE(glyph)) AS glyph FROM unicode_text")
    assert cur.execute("SELECT glyph FROM unicode_alias").fetchall() == [("日",)]


def fifteenth_gap(cur, dest):
    expressions = {
        "SOUNDEX('Pfister')": "P236", "SOUNDEX_P123('Pfister')": "P123",
        "SOUNDEX('Marks')": "M620", "SOUNDEX('Marx')": "M620",
        "SOUNDEX('robert')": "R163", "SOUNDEX('Rupert')": "R163",
        "SOUNDEX('Ashcraft')": "A261", "SOUNDEX('Tymczak')": "T522",
        "SOUNDEX('I love rocks.')": "I416", "SOUNDEX_P123('Bob')": "B100",
        "SOUNDEX(NULL)": None, "SOUNDEX_P123(NULL)": None,
        "RTRIMMED_LENGTH(' ABCD ')": 5, "RTRIMMED_LENGTH('大阪🧊  ')": 3,
        "RTRIMMED_LENGTH('   ')": 0, "RTRIMMED_LENGTH(NULL)": None,
        "EDITDISTANCE('Marks','Marx')": 2, "CHARINDEX('京','東京都')": 2,
        "LENGTH(' ABCD ')": 6, "UPPER('Smith')": "SMITH",
    }
    compare_gap(cur, dest, "", {k: ("SELECT "+k, [(v,)]) for k,v in expressions.items()}, 15)


def compare_gap(cur, dest, base, cases, number, compare=None):
    results = {}
    for name, (sql, expected) in cases.items():
        row = results[name] = {"sql": base + sql, "expected": expected, "match": False}
        try:
            actual = cur.execute(row["sql"]).fetchall()
            row.update(actual=actual, match=compare(actual, expected) if compare else actual == expected)
        except lh.Error as exc:
            row.update(error=exc.code, detail=str(exc)[:180])
    dest.with_suffix(f".gap{number}.json").write_text(
        json.dumps(results, default=str, indent=2)
    )
    failures = {
        k: v.get("error", "wrong result") for k, v in results.items() if not v["match"]
    }
    print(f"Gap {number}", failures)
    if failures:
        raise AssertionError(failures)


def verify(results):
    """Value and broad DB-API type expectations in original fixture order."""
    from datetime import datetime
    from decimal import Decimal
    from uuid import UUID

    expected = [
        1,
        1,
        1,
        0,
        1,
        None,
        True,
        123,
        123,
        True,
        12,
        "2024-02-29",
        "2024-03-01",
        "2023-02-01 00:00:00",
        "2020-01-01",
        1,
        '["a","b"]',
        3,
        2,
        True,
        True,
        "a",
        2020,
        1,
        1,
        1,
        "12:34:56",
        "2024-01-01 00:00:00",
        1,
        1,
        True,
        False,
        1,
        1,
        None,
        2,
        0,
        1,
        1,
        9,
        2,
        "random",
        "a",
        "YQ==",
        1,
        "adc",
        "   ",
        "a",
        "uuid",
        "Mon",
        1,
        1,
        1,
        "now",
        0,
        0,
        0,
        "Jan",
        "2024-01-05",
        1,
        "now",
        "12:34:56",
        "13:00:00",
        1,
        "2024-01-01 00:00:00",
        "2024-01-02",
        1,
        1,
        1,
        1,
        True,
        "2024-01-01",
        1,
        1,
        "2024-01-01 00:00:00",
        1,
        1,
        1,
    ]
    for index, (entry, want) in enumerate(zip(results, expected, strict=True), 1):
        assert "error" not in entry, entry
        ((value,),) = entry["value"]
        kind = "NUMBER"
        if index in (12, 13, 14, 15, 27, 28, 54, 59, 61, 62, 63, 65, 66, 72, 75):
            kind = "DATETIME"
        elif isinstance(want, bool):
            kind = "BOOLEAN"
        elif isinstance(want, str) and want != "random":
            kind = "STRING"
        assert entry["type"] == f"DBAPITypeObject('{kind}')", entry
        if want == "now":
            assert isinstance(value, datetime)
        elif want == "uuid":
            assert UUID(value).version == 4
        elif want == "random":
            assert 1 <= value <= 9
        elif kind == "NUMBER" and want is not None:
            assert Decimal(str(value)) == want, entry
        else:
            assert str(value) == str(want), entry
    print("OK 78 expressions: values and DB-API types")


def measure(port, dest):
    cases = Path(__file__).with_name("stage3f_78.sql").read_text().splitlines()
    assert len(cases) == 78
    results = []
    with lh.connect(f"http://localhost:{port}", token=admin_token(port)) as conn:
        cur = conn.cursor()
        cur.execute("CREATE WAREHOUSE COMPAT_WH")
        cur.execute("USE WAREHOUSE COMPAT_WH")
        cur.execute("CREATE DATABASE COMPAT_DB")
        cur.execute("CREATE SCHEMA COMPAT_DB.S")
        cur.execute("USE SCHEMA COMPAT_DB.S")
        for sql in cases:
            try:
                rows = cur.execute(sql).fetchall()
                results.append(
                    {"sql": sql, "value": rows, "type": str(cur.description[0][1])}
                )
            except lh.Error as e:
                results.append({"sql": sql, "error": e.code, "message": str(e)[:220]})
        dest.write_text(json.dumps(results, default=str, indent=2))
        verify(results)
        second_gap(cur, dest)
        third_gap(cur, dest)
        fourth_gap(cur, dest)
        fifth_gap(cur, dest)
        sixth_gap(cur, dest)
        seventh_gap(cur, dest)
        eighth_gap(cur, dest)
        ninth_gap(cur, dest)
        tenth_gap(cur, dest)
        eleventh_gap(cur, dest)
        twelfth_gap(cur, dest)
        thirteenth_gap(cur, dest)
        fourteenth_gap(cur, dest)
        fifteenth_gap(cur, dest)
        from stage3j_gap import cases as sixteenth_cases, same_result
        compare_gap(cur, dest, "", sixteenth_cases(), 16, same_result)
        from stage3k_gap import cases as seventeenth_cases
        cur.execute("CREATE TABLE k17(s VARCHAR,z TIMESTAMP_TZ)")
        cur.execute("INSERT INTO k17 VALUES ('12.375',NULL)")
        cur.execute("ALTER SESSION SET TIMEZONE='America/New_York'")
        compare_gap(cur, dest, "", seventeenth_cases(), 17, same_result)
        from stage3k_json import cases as eighteenth_cases, commerce
        compare_gap(cur, dest, "", eighteenth_cases(), 18, same_result)
        from stage3l_gap import cases as nineteenth_cases, exact
        compare_gap(cur, dest, "", nineteenth_cases(), 19, exact)
        from stage3m_gap import cases as twentieth_cases
        compare_gap(cur, dest, "", twentieth_cases(), 20, exact)
        from stage3m_gap import twenty_first, twenty_second
        compare_gap(cur, dest, "", twenty_first(), 21, exact)
        compare_gap(cur, dest, "", twenty_second(), 22, exact)
        commerce(cur)
        cur.execute("ALTER SESSION SET TIMEZONE='UTC'")
        # Bits beyond the signed 128-bit word are dropped before the local
        # decimal precision check. A retained 39-digit result must fail.
        assert cur.execute("SELECT BITSHIFTLEFT(4,126),BITSHIFTLEFT(-4,126)").fetchone() == (0,0)
        for n in (1,-1):
            try:
                cur.execute(f"SELECT BITSHIFTLEFT({n},127)").fetchall()
            except lh.Error as err:
                assert err.code == "NUMERIC_VALUE_OUT_OF_RANGE", err
            else:
                raise AssertionError("accepted 39-digit shift result")
        if os.getenv("SHIROKUMA_SESSION_TX") == "1":
            cur.execute(
                "CREATE TABLE limits_tx (id BIGINT,v BIGINT,n NUMBER(38,0),f NUMBER(38,38))"
            )
            cur.execute("INSERT INTO limits_tx VALUES (1,0,0,0)")
            cur.execute("BEGIN")
            cur.execute(
                "UPDATE limits_tx SET v=-9223372036854775808,n="
                + "9" * 38
                + ",f=0."
                + "1" * 38
                + " WHERE id=1"
            )
            cur.execute("COMMIT")
            values = cur.execute("SELECT v,n,f FROM limits_tx").fetchone()
            assert tuple(map(str, values)) == (
                "-9223372036854775808",
                "9" * 38,
                "0." + "1" * 38,
            ), values
            print("OK signed minimum and 38-digit transaction round trip")
        assert (
            cur.execute(
                "SELECT MODE(x) OVER (), PERCENTILE_DISC(0.5) WITHIN GROUP (ORDER BY x DESC) OVER (PARTITION BY k) FROM (VALUES (1,1),(1,1),(1,2),(2,9),(2,NULL)) t(k,x) ORDER BY k"
            ).fetchall()
            == [(1, 1)] * 3 + [(1, 9)] * 2
        )
        assert cur.execute(
            "SELECT REGEXP_SUBSTR('雪1雪2','[0-9]',3), REGEXP_SUBSTR('a1','[0-9]',1,2)"
        ).fetchone() == ("2", None)
        assert (
            str(
                cur.execute(
                    "SELECT TO_TIMESTAMP_TZ('2024-02-29T23:00:00-03:30')"
                ).fetchone()[0]
            )
            == "2024-02-29 23:00:00-03:30"
        )
        assert cur.execute(
            "SELECT MODE(x), PERCENTILE_DISC(0.5) WITHIN GROUP (ORDER BY x) FROM (VALUES (1),(2),(3),(3),(NULL)) t(x)"
        ).fetchall() == [(3, 2)]
        assert (
            str(
                cur.execute(
                    "SELECT CONVERT_TIMEZONE('Asia/Tokyo','UTC',TIMESTAMP '2024-01-01 09:00:00')"
                ).fetchone()[0]
            )
            == "2024-01-01 00:00:00"
        )
        assert (
            str(cur.execute("SELECT TIMEADD(hour,2,TIME '23:00:00')").fetchone()[0])
            == "01:00:00"
        )
        print("OK grouped, Tokyo and midnight cases")


if __name__ == "__main__":
    measure(int(sys.argv[1]), Path(sys.argv[2]))
