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
    verify(writer, QUERY + " ORDER BY i", EXPECTED, False)
    writer.execute("CREATE TABLE converted AS " + QUERY)
    writer.execute("CREATE TABLE empty_result AS " + QUERY + " WHERE FALSE")
    for literal in ["TIME '00:00:00.000000001'", "TIMESTAMP '1969-12-31 23:59:59.999999999'"]:
        check_error(writer, f"CREATE TABLE bad AS SELECT {literal} AS v",
                    "NUMERIC_VALUE_OUT_OF_RANGE")
        check_error(writer, "SELECT * FROM bad", "OBJECT_NOT_FOUND")
    with session(port) as reader:
        cur = reader.cursor()
        cur.execute(f"USE WAREHOUSE {wh}")
        cur.execute(f"USE SCHEMA {db}.S")
        assert {r[1] for r in cur.execute("SHOW TABLES").fetchall()} == {"CONVERTED", "EMPTY_RESULT"}
        verify(cur, "SELECT * FROM converted ORDER BY i", EXPECTED, True)
        verify(cur, "SELECT * FROM empty_result", [], True)
        types = [r[1] for r in cur.execute("DESC TABLE converted").fetchall()]
        assert types == ["BIGINT", "TIME", "TIMESTAMP_NTZ", "TIMESTAMP_NTZ", "BIGINT",
                         "BIGINT", "ARRAY", "NUMBER(4,2)", "DATE", "TIME"], types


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
            finally:
                cur.execute(f"DROP DATABASE {db}")
        finally:
            cur.execute(f"DROP WAREHOUSE {wh}")
    print("OK native CTAS: SELECT, persisted and empty tables, schema, second session, precision rejection")


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("Assertions must be enabled")
    main(int(sys.argv[1]))
