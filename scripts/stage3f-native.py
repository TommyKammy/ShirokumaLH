"""Real, local CTAS regression. Launched only by stage3f-native.sh."""
import http.client
import json
import secrets
import sys
from datetime import date, datetime, time
from decimal import Decimal

import pyarrow as pa
import shirokumalh as lh


def session(port):
    origin = f"http://localhost:{port}"
    client = http.client.HTTPConnection("127.0.0.1", port, timeout=10)
    try:
        client.request("POST", "/v1/sessions", '{"user":"ADMIN"}',
                     {"Origin": origin, "Content-Type": "application/json"})
        reply = client.getresponse()
        if reply.status != 201:
            raise RuntimeError(f"local dev session failed: HTTP {reply.status}")
        return lh.connect(origin, token=json.load(reply)["token"])
    finally:
        client.close()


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
    with session(port) as reader:
        cur = reader.cursor()
        cur.execute(f"USE WAREHOUSE {wh}")
        cur.execute(f"USE SCHEMA {db}.S")
        assert {r[1] for r in cur.execute("SHOW TABLES").fetchall()} == {"CONVERTED", "EMPTY_RESULT", "MART"}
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


def main(port):
    db = "F" + secrets.token_hex(8)
    wh = "W" + db
    with session(port) as conn:
        cur = conn.cursor()
        cur.execute(f"CREATE WAREHOUSE {wh}")
        try:
            cur.execute(f"USE WAREHOUSE {wh}")
            cur.execute(f"CREATE DATABASE {db}")
            try:
                test_ctas(port, cur, db, wh)
                test_sparse_dates(cur)
            finally:
                cur.execute(f"DROP DATABASE {db}")
        finally:
            cur.execute(f"DROP WAREHOUSE {wh}")
    print("OK native CTAS: SELECT, persisted and empty tables, schema, second session, precision rejection")
    print("OK native sparse dates: INSERT, UPDATE, DELETE, MERGE, complete row comparison")


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("Assertions must be enabled")
    main(int(sys.argv[1]))
