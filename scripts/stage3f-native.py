"""Real, local CTAS regression. Launched only by stage3f-native.sh."""
import argparse
import http.client
import json
import os
import secrets
import sys
from datetime import date, datetime, time
from decimal import Decimal

import pyarrow as pa
import shirokumalh as lh


def local_api(port, method, path, body=None, token=None):
    origin = f"http://localhost:{port}"
    headers = {"Origin": origin, "Content-Type": "application/json"}
    if token:
        headers["Authorization"] = f"Bearer {token}"
    client = http.client.HTTPConnection("127.0.0.1", port, timeout=10)
    try:
        client.request(method, path, json.dumps(body) if body else None, headers)
        reply = client.getresponse()
        if reply.status != (204 if method == "DELETE" else 201):
            raise RuntimeError(f"local {method} failed: HTTP {reply.status}")
        return json.load(reply) if reply.status == 201 else None
    finally:
        client.close()


def admin_token(port):
    return local_api(port, "POST", "/v1/sessions", {"user": "ADMIN"})["token"]


def check_error(cur, sql, expected):
    try:
        cur.execute(sql)
    except lh.Error as error:
        if error.code == expected:
            return
        raise
    raise AssertionError(f"expected {expected} for {sql}")


QUERY = """SELECT i, t, stamp, DATEADD(second, 1, stamp) AS plus_one,
 ROW_NUMBER() OVER (ORDER BY i) AS rn, RANK() OVER (ORDER BY i) AS rk,
 SPLIT('a,b', ',') AS parts, TRY_TO_NUMBER('1.60',4,2) AS amount,
 LAST_DAY(stamp) AS month_end, COALESCE(t, TIME '00:00:00') AS computed_time
 FROM (VALUES (1, TIME '23:59:59.999999', TIMESTAMP '1969-12-31 23:59:59.999999'),
              (2, NULL, NULL)) src(i,t,stamp)"""
EXPECTED = [
    (1, time.max, datetime(1969, 12, 31, 23, 59, 59, 999999),
     datetime(1970, 1, 1, 0, 0, 0, 999999), 1, 1, '["a","b"]', Decimal("1.60"),
     date(1969, 12, 31), time.max),
    (2, None, None, None, 2, 2, '["a","b"]', Decimal("1.60"), None, time.min),
]


def verify(cur, sql, expected, stored):
    cur.execute(sql)
    assert cur.fetchall() == expected, sql
    schema = cur.fetch_arrow_table().schema
    unit = "us" if stored else "ns"
    rank = pa.int64() if stored else pa.uint64()
    assert schema.types == [
        pa.int64(), pa.time64(unit), pa.timestamp(unit), pa.timestamp(unit),
        rank, rank, pa.string(), pa.decimal128(4, 2), pa.date32(), pa.time64(unit),
    ], schema
    assert schema.field("PARTS").metadata[b"shirokuma.logical_type"] == b"ARRAY"


def test_ctas(port, writer, db, wh):
    writer.execute(f"CREATE SCHEMA {db}.S")
    writer.execute(f"USE SCHEMA {db}.S")
    boundaries = writer.execute("""SELECT DIV0(NULL,0), DIV0NULL(NULL,NULL),
        TRY_TO_TIMESTAMP('2024-02-29T00:00:00.123456'),
        TRY_TO_TIMESTAMP('2024-02-29T00:00:00Z'),
        TRY_TO_TIMESTAMP('1709164800123456000'),
        TRY_TO_TIMESTAMP('1709164800123456001')""").fetchall()
    leap = datetime(2024, 2, 29, microsecond=123456)
    assert boundaries == [(Decimal(0), Decimal(0), leap, None, leap, None)], boundaries
    check_error(writer, "SELECT TRY_TO_TIMESTAMP('2024', 'YYYY')", "FEATURE_NOT_SUPPORTED")
    limits = writer.execute("""SELECT TRY_TO_DOUBLE('+inf'), TRY_TO_DOUBLE('-nan'),
        TRY_TO_DOUBLE(?), TRY_TO_DOUBLE(?)""", ("\u00a01\u00a0", "\t1.25\t")).fetchall()
    assert limits == [(float("inf"), None, None, 1.25)], limits
    writer.execute("""CREATE TABLE cleaned_labels AS
        SELECT i, INITCAP(v,'_') AS label, TRANSLATE(v,'_雪','-') AS normalized,
               EDITDISTANCE(v,'A_B',cap) AS distance
        FROM (VALUES (1,'a_b',1),(2,'A_雪B',3),(3,NULL,3)) s(i,v,cap)""")
    cleaned = writer.execute("SELECT label, normalized, distance FROM cleaned_labels ORDER BY i").fetchall()
    assert cleaned == [("A_B", "a-b", 1), ("A_雪b", "A-B", 1), (None, None, None)], cleaned
    assert writer.fetch_arrow_table().schema.types == [pa.string(), pa.string(), pa.int64()]
    check_error(writer, "SELECT TRANSLATE('a','a','ab')", "INVALID_VALUE_FOR_TYPE")
    writer.execute("""CREATE TABLE encoded_labels AS
        SELECT i, BASE64_ENCODE(v,0,'-_%') AS encoded,
        BASE64_DECODE_STRING(BASE64_ENCODE(v,4)) AS decoded,
        TRY_BASE64_DECODE_STRING(raw) AS imported
        FROM (VALUES (1,'雪','6Zuq'),(2,'f','/w=='),(3,NULL,'!')) t(i,v,raw)""")
    labels = writer.execute("SELECT encoded, decoded, imported FROM encoded_labels ORDER BY i").fetchall()
    assert labels == [("6Zuq", "雪", "雪"), ("Zg%%", "f", None), (None, None, None)], labels
    assert writer.fetch_arrow_table().schema.types == [pa.string()] * 3
    check_error(writer, "SELECT BASE64_DECODE_STRING('!')", "INVALID_VALUE_FOR_TYPE")
    writer.execute("""CREATE TABLE parsed_sales AS SELECT STRTOK(label,'./',2) AS category,
        STARTSWITH(label,'JP') AS domestic, ENDSWITH(label,'csv') AS csv_file,
        TRY_TO_BOOLEAN(active) AS active, TRY_TO_DOUBLE(rate) AS rate
        FROM (VALUES ('JP//食品.csv','ON','1.5e-2'),('US','invalid','bad')) s(label,active,rate)""")
    parsed = writer.execute("SELECT * FROM parsed_sales ORDER BY domestic").fetchall()
    assert parsed == [(None, False, False, None, None), ("食品", True, True, True, 0.015)], parsed
    assert writer.fetch_arrow_table().schema.types == [
        pa.string(), pa.bool_(), pa.bool_(), pa.bool_(), pa.float64()]
    assert writer.execute("""SELECT TRY_TO_DATE('01-02-24'), TRY_TO_DATE('24-02-29'),
        TRY_TO_DATE('+2024-02-29'), TRY_TO_DATE('2024-1-1')""").fetchall() == [(None,) * 4]
    assert writer.execute("""SELECT SPLIT_PART('abc','',n)
        FROM (VALUES (-2),(-1),(0),(1),(2)) v(n) ORDER BY n""").fetchall() == [
            ("",), ("abc",), ("abc",), ("abc",), ("",)]
    verify(writer, QUERY + " ORDER BY i", EXPECTED, False)
    writer.execute("CREATE TABLE converted AS " + QUERY)
    writer.execute("CREATE TABLE empty_result AS " + QUERY + " WHERE FALSE")
    writer.execute("""CREATE TABLE mart AS
        SELECT i, DAYNAME(d) AS dow, MONTHNAME(d) AS mon, SPLIT_PART(label, '.', 0) AS tag,
               ZEROIFNULL(amount) AS filled, NULLIFZERO(amount) AS nonzero
        FROM (SELECT i, TRY_TO_DATE(s) AS d, label, TRY_TO_NUMBER(v, 5, 2) AS amount
              FROM (VALUES (1,'2024-02-29','a.b','0'), (2,'invalid','c','bad'),
                           (3,'-1',NULL,'-1.25')) src(i,s,label,v)) t""")
    for literal in ["TIME '00:00:00.000000001'", "TIMESTAMP '1969-12-31 23:59:59.999999999'"]:
        check_error(writer, f"CREATE TABLE bad AS SELECT {literal} AS v",
                    "NUMERIC_VALUE_OUT_OF_RANGE")
        check_error(writer, "SELECT * FROM bad", "OBJECT_NOT_FOUND")
    with lh.connect(f"http://localhost:{port}", token=admin_token(port)) as reader:
        cur = reader.cursor()
        cur.execute(f"USE WAREHOUSE {wh}")
        cur.execute(f"USE SCHEMA {db}.S")
        assert {r[1] for r in cur.execute("SHOW TABLES").fetchall()} == {
            "CONVERTED", "EMPTY_RESULT", "MART", "PARSED_SALES", "ENCODED_LABELS", "CLEANED_LABELS"}
        rows = cur.execute("SELECT * FROM mart ORDER BY i").fetchall()
        assert rows == [(1, "Thu", "Feb", "a", Decimal("0.00"), None),
                        (2, None, None, "c", Decimal("0.00"), None),
                        (3, "Wed", "Dec", None, Decimal("-1.25"), Decimal("-1.25"))], rows
        assert cur.fetch_arrow_table().schema.types[-2:] == [pa.decimal128(5, 2)] * 2
        verify(cur, "SELECT * FROM converted ORDER BY i", EXPECTED, True)
        verify(cur, "SELECT * FROM empty_result", [], True)
        types = [r[1] for r in cur.execute("DESC TABLE converted").fetchall()]
        assert types == ["BIGINT", "TIME", "TIMESTAMP_NTZ", "TIMESTAMP_NTZ", "BIGINT",
                         "BIGINT", "ARRAY", "NUMBER(4,2)", "DATE", "TIME"], types


def test_arrays(cur):
    cur.execute("""CREATE TABLE basket AS
        SELECT DATE_FROM_PARTS(2024,3,0) AS d,
               OBJECT_KEYS(PARSE_JSON('{"食品":1}')) AS labels,
               ARRAY_REVERSE(PARSE_JSON('[9007199254740993,null,2]')) AS items""")
    values = cur.execute("""SELECT d, TO_JSON(labels), ARRAY_SIZE(items),
        IS_ARRAY(items), IS_OBJECT(PARSE_JSON('{}')), TO_JSON(items) FROM basket""").fetchall()
    assert values == [(date(2024, 2, 29), '["食品"]', 3, True, True, '[2,null,9007199254740993]')], values
    types = [r[1] for r in cur.execute("DESC TABLE basket").fetchall()]
    assert types == ["DATE", "ARRAY", "ARRAY"], types
    cur.execute("""CREATE VIEW basket_summary AS SELECT ARRAY_SIZE(items) AS n,
        ARRAY_REVERSE(labels) AS labels, IS_ARRAY(items) AS ok FROM basket""")
    assert cur.execute("SELECT n,ARRAY_SIZE(labels),ok FROM basket_summary").fetchall() == [(3, 1, True)]


def test_analytics_functions(cur):
    cur.execute("""CREATE TABLE adjusted AS SELECT ADD_MONTHS(d,1) AS closed_at,
        NEXT_DAY(d,'mo') AS first_mon, PREVIOUS_DAY(d,'FRI') AS last_fri,
        ARRAY_COMPACT(items) AS cleaned FROM basket""")
    assert [r[1] for r in cur.execute("DESC TABLE adjusted").fetchall()] == ["DATE","DATE","DATE","ARRAY"]
    assert cur.execute("SELECT closed_at,first_mon,last_fri,TO_JSON(cleaned) FROM adjusted").fetchall() == [
        (date(2024,3,31), date(2024,3,4), date(2024,2,23), "[2,9007199254740993]")]
    cur.execute("""CREATE VIEW summary_flags AS SELECT BOOLAND_AGG(ARRAY_SIZE(cleaned)=2) AS valid_rows,
        BOOLOR_AGG(first_mon < closed_at) AS early FROM adjusted""")
    assert cur.execute("SELECT valid_rows,early FROM summary_flags").fetchall() == [(True,True)]
    print("OK native calendar, compact array and boolean aggregate functions")


def test_calendar_fields(cur):
    cur.execute("""CREATE TABLE week_boundary AS
        SELECT DATE '2021-01-03' AS d, TIMESTAMP '2019-12-30 00:01:00' AS ts""")
    cur.execute("""CREATE VIEW date_parts AS SELECT YEAR(d) AS yr, QUARTER(d) AS qtr,
        MONTH(d) AS mo, DAY(d) AS dy, DAYOFMONTH(d) AS dom, DAYOFYEAR(d) AS doy,
        DAYOFWEEK(d) AS dow_sun, DAYOFWEEKISO(d) AS dow_mon, WEEK(d) AS wk,
        WEEKOFYEAR(d) AS woy, WEEKISO(d) AS iso_wk, YEAROFWEEK(d) AS wk_year,
        YEAROFWEEKISO(ts) AS week_yr_ts FROM week_boundary""")
    cur.execute("CREATE TABLE persisted_dates AS SELECT * FROM date_parts")
    assert cur.execute("SELECT * FROM persisted_dates").fetchall() == [
        (2021, 1, 1, 3, 3, 3, 0, 7, 53, 53, 53, 2020, 2020)]
    assert cur.execute("SELECT YEAR(NULL), DAYOFYEAR(DATE '2024-12-31')").fetchall() == [(None, 366)]
    print("OK native calendar fields, ISO week boundaries, VIEW and CTAS")


def test_text_number(cur):
    cur.execute("""CREATE VIEW text_number AS SELECT CHARINDEX('茶','緑茶茶',3) AS idx,
        INSERT('箱🍵',2,1,'茶') AS word, SPACE(2) AS blanks, SQUARE(-1.5) AS squared,
        EDITDISTANCE('🐻','雪',1) AS distance, INITCAP('a_B','_') AS label,
        TRANSLATE('雪山','雪山','熊') AS slug""")
    cur.execute("CREATE TABLE persisted_text AS SELECT * FROM text_number")
    assert cur.execute("SELECT * FROM persisted_text").fetchall() == [(3, "箱茶", "  ", 2.25, 1, "A_B", "熊")]
    print("OK native CHARINDEX, INSERT, SPACE, SQUARE, EDITDISTANCE, INITCAP, TRANSLATE, VIEW and CTAS")


def test_clock(cur):
    cur.execute("""CREATE VIEW clock_values AS SELECT TIME_FROM_PARTS(23, 61, 2, 345000) AS t,
        TIMESTAMP_FROM_PARTS(2024, 3, 1, 0, 0, -1, 1000) AS ts""")
    cur.execute("""CREATE TABLE persisted_clock AS SELECT t, ts, HOUR(ts) AS hh, MINUTE(t) AS mm,
        SECOND(ts) AS ss FROM clock_values""")
    assert cur.execute("SELECT * FROM persisted_clock").fetchall() == [
        (time(0, 1, 2, 345), datetime(2024, 2, 29, 23, 59, 59, 1), 23, 1, 59)]
    check_error(cur, "SELECT TIME_FROM_PARTS(0, 0, 0, 1)", "FEATURE_NOT_SUPPORTED")
    print("OK native time and timestamp parts, rollover and CTAS")


def test_pair_rollback(cur):
    cur.execute("ALTER SESSION SET USE_CACHED_RESULT = FALSE")
    cur.execute("CREATE TABLE pair_target (id BIGINT, v BIGINT NOT NULL)")
    for key in range(1, 4):
        cur.execute("INSERT INTO pair_target VALUES (?, ?)", (key, key))
    # Whichever file is invalid, the successful sibling must stay invisible.
    for key in range(1, 4):
        check_error(cur, f"UPDATE pair_target SET v=CASE WHEN id={key} THEN NULL ELSE v+1 END",
                    "POLICY_VIOLATION")
        assert cur.execute("SELECT * FROM pair_target ORDER BY id").fetchall() == [(1, 1), (2, 2), (3, 3)]
    assert cur.execute("UPDATE pair_target SET v=v+1").fetchall() == [(3,)]
    assert cur.execute("SELECT * FROM pair_target ORDER BY id").fetchall() == [(1, 2), (2, 3), (3, 4)]
    print("OK native multi-file statement rollback and next write")


def test_joined_changes(cur):
    cur.execute("CREATE TABLE jt (id BIGINT, v BIGINT)")
    cur.execute("CREATE TABLE js (id BIGINT, v BIGINT)")
    cur.execute("INSERT INTO jt VALUES (1,10),(2,20),(NULL,30)")
    cur.execute("INSERT INTO js VALUES (1,42),(3,33),(NULL,99)")
    update = "/* maintenance */ UPDATE jt t SET v=s.v FROM js s WHERE t.id=s.id"
    delete = "-- cleanup\nDELETE FROM jt t USING js s WHERE t.id=s.id"
    assert cur.execute(update).fetchall() == [(1,)]
    assert cur.rowcount == 1
    assert cur.execute("UPDATE jt SET v=js.v FROM js WHERE js.id=jt.id").fetchall() == [(1,)]
    cur.execute("INSERT INTO js VALUES (1,42)")
    for sql in (update, delete):
        check_error(cur, sql, "INVALID_PARAMETER_VALUE")
    cur.execute("INSERT INTO js VALUES (1,43)")
    for sql in (update, delete):
        check_error(cur, sql, "INVALID_PARAMETER_VALUE")
    assert cur.execute("SELECT v FROM jt ORDER BY v").fetchall() == [(20,), (30,), (42,)]
    cur.execute("DELETE FROM js WHERE id=1")
    cur.execute("INSERT INTO js VALUES (1,88)")
    assert cur.execute(delete).fetchall() == [(1,)]
    assert cur.execute(delete).fetchall() == [(0,)]
    assert cur.execute("SELECT v FROM jt ORDER BY v").fetchall() == [(20,), (30,)]
    print("OK joined UPDATE and DELETE")


def test_sparse_dates(cur):
    """Keep untouched rows across separate writes and a date correction."""
    cur.execute("CREATE TABLE sales (id BIGINT, d DATE, cents BIGINT)")
    for i, day in enumerate(("1969-12-31", "1970-01-01", "1970-01-02"), start=1):
        cur.execute(f"INSERT INTO sales VALUES ({i}, DATE '{day}', 10), ({i+10}, NULL, 20)")
    selected = """SELECT id, cents FROM sales
                  WHERE d IN (DATE '1969-12-31', DATE '1970-01-02') ORDER BY id"""
    assert cur.execute(selected).fetchall() == [(1, 10), (3, 10)]
    cur.execute("UPDATE sales SET d = DATE '1970-01-01' WHERE id IN (1, 3)")
    assert cur.execute(selected).fetchall() == []
    assert cur.execute("SELECT id FROM sales WHERE d = DATE '1970-01-01' ORDER BY id").fetchall() == [
        (1,), (2,), (3,)]
    assert cur.execute("SELECT id, cents FROM sales ORDER BY id").fetchall() == [
        (1, 10), (2, 10), (3, 10), (11, 20), (12, 20), (13, 20)]
    cur.execute("DELETE FROM sales WHERE id = 12")
    cur.execute("""MERGE INTO sales t USING (SELECT 3 AS id UNION ALL SELECT 4) s
        ON t.id = s.id AND t.id IN (3,4)
        WHEN MATCHED THEN UPDATE SET cents = t.cents + 5
        WHEN NOT MATCHED THEN INSERT (id,d,cents) VALUES(s.id, DATE '1970-01-03', 30)""")
    jan = date(1970, 1, 1)
    assert cur.execute("SELECT * FROM sales ORDER BY id").fetchall() == [
        (1, jan, 10), (2, jan, 10), (3, jan, 15), (4, date(1970, 1, 3), 30),
        (11, None, 20), (13, None, 20)]


def main(port, bi, million, dashboard, ten_million, contention, layout, batch_rows, join_first, dbt=False, flow=None):
    db = "F" + secrets.token_hex(8)
    wh = "W" + db
    token = admin_token(port)
    with lh.connect(f"http://localhost:{port}", token=token) as conn:
        cur = conn.cursor()
        cur.execute(f"CREATE WAREHOUSE {wh}")
        try:
            cur.execute(f"USE WAREHOUSE {wh}")
            cur.execute(f"CREATE DATABASE {db}")
            try:
                if million or dashboard or ten_million or contention or layout:
                    cur.execute(f"CREATE SCHEMA {db}.S")
                    cur.execute(f"USE SCHEMA {db}.S")
                    if contention:
                        from stage3f_contention import run_contention
                        run_contention(port, cur, db.upper(), wh.upper(), local_api, token, contention)
                    elif layout:
                        from stage3f_dashboard import measure_layout
                        measure_layout(cur, layout, batch_rows, join_first)
                    elif ten_million:
                        from stage3f_dashboard import run_dashboard
                        run_dashboard(port, cur, db.upper(), wh.upper(), local_api, token,
                                      ten_million, count=10_000_000)
                    elif dashboard:
                        from stage3f_dashboard import run_dashboard
                        run_dashboard(port, cur, db.upper(), wh.upper(), local_api, token, dashboard)
                    else:
                        from stage3f_million import benchmark
                        benchmark(port, cur, db.upper(), wh.upper(), local_api, token)
                    return
                if dbt or flow:
                    from stage3f_dbt import verify as verify_dbt
                    cur.execute(f"CREATE SCHEMA {db}.S")
                    cur.execute(f"USE SCHEMA {db}.S")
                    if flow:
                        if os.environ.get("LH_EVENT_FLOW") == "compact":
                            from stage3i import run as run_flow
                        elif os.environ.get("LH_EVENT_FLOW") == "scale":
                            from stage3h_scale import run as run_flow
                        elif os.environ.get("LH_EVENT_FLOW") == "1":
                            from stage3h import run as run_flow
                        else:
                            from stage3f_flow import run_flow
                        run_flow(port, token, cur, db.upper(), wh.upper(), local_api, flow)
                    else:
                        verify_dbt(port, token, cur)
                    return
                test_ctas(port, cur, db, wh)
                test_arrays(cur)
                test_analytics_functions(cur)
                test_calendar_fields(cur)
                test_clock(cur)
                test_text_number(cur)
                test_sparse_dates(cur)
                test_joined_changes(cur)
                test_pair_rollback(cur)
                if bi:
                    from stage3f_mart import verify_mart
                    verify_mart(port, cur, db.upper(), wh.upper(), local_api, token)
            finally:
                cur.execute(f"DROP DATABASE {db}")
        finally:
            cur.execute(f"DROP WAREHOUSE {wh}")
    print("OK native CTAS: SELECT, persisted and empty tables, schema, second session, precision rejection")
    print("OK native sparse dates: INSERT, UPDATE, DELETE, MERGE, complete row comparison")


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("Assertions must be enabled")
    parser = argparse.ArgumentParser()
    parser.add_argument("port", type=int)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--million", action="store_true", help="benchmark a million sales locally")
    mode.add_argument("--bi", action="store_true", help="run the local Superset sales mart test")
    mode.add_argument("--dashboard", metavar="DIR", help="render a local million-row dashboard and save evidence")
    mode.add_argument("--ten-million", metavar="DIR", help="measure writes, analytics, RSS and dashboard locally")
    mode.add_argument("--contention", metavar="DIR", help="race two writers and Superset on ten million sales")
    mode.add_argument("--dbt-flow", metavar="DIR")
    mode.add_argument("--dbt", action="store_true")
    mode.add_argument("--layout", metavar="DIR", help="compare layouts of ten million sales without BI")
    parser.add_argument("--batch-rows", type=int, choices=[50000, 100000], help="rows per INSERT in --layout")
    parser.add_argument("--join-first", action="store_true", help="benchmark original SQL in --layout")
    args = parser.parse_args()
    if (args.batch_rows or args.join_first) and not args.layout:
        parser.error("--batch-rows/--join-first require --layout")
    main(args.port, args.bi, args.million, args.dashboard, args.ten_million, args.contention, args.layout, args.batch_rows or 50000, args.join_first, args.dbt, args.dbt_flow)
