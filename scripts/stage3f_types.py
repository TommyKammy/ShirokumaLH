"""Check SQL, Arrow, DB-API and the actual dbt adapter on an isolated stack."""

import os
import sys
from datetime import date, datetime
from decimal import Decimal
from pathlib import Path

import pyarrow as pa
import shirokumalh as lh
from run import DuckDBAdapter, Plugin, dbtRunner
from stage3f_restart import admin_token

SQL = """SELECT CAST('99999999999999999999999999999999999999' AS NUMBER)-1 AS big_n,
ROUND(CAST('-12345678901234567890123456789012345675' AS NUMBER),-1) AS rounded_n,
CAST(2 AS NUMBER)/3 AS fraction_n,
DATEADD(month,1,TO_TIMESTAMP_TZ('2024-01-31 00:30:00 +0545','YYYY-MM-DD HH24:MI:SS TZHTZM')) AS zoned,
CAST('2024-02-29T23:30:00-03:30' AS TIMESTAMP_TZ) AS western,
WEEK(DATE '2021-01-03') AS wk, YEAROFWEEK(DATE '2021-01-03') AS yr,
DATE_TRUNC('week',DATE '2021-01-03') AS start_d,
LAST_DAY(DATE '2021-01-03','week') AS end_d,
WEEKISO(DATE '2021-01-03') AS iso_wk"""


MIXED = "SELECT TO_TIMESTAMP_TZ(raw_ts) AS event_at FROM raw_times ORDER BY id"


DECIMALS = """SELECT CAST('12.34' AS NUMBER(8,2))+CAST('0.005' AS NUMBER(6,3)) AS plus_n,
CAST('12.34' AS NUMBER(8,2))-CAST('0.005' AS NUMBER(6,3)) AS minus_n,
CAST('-1.23' AS NUMBER(5,2))*CAST('0.125' AS NUMBER(5,3)) AS mul_n,
CAST('1.00' AS NUMBER(6,2))/3 AS div_n,
SUM(x) AS sum_n,AVG(x) AS avg_n
FROM (SELECT CAST(v AS NUMBER(38,2)) x FROM (VALUES ('1.00'),('2.00'),('2.00'),(NULL)) t(v)) a"""


def decimals(row):
    expected = ("12.345", "12.335", "-0.15375", "0.33333333", "5.00", "1.666667")
    assert all(type(x) is Decimal for x in row), row
    assert tuple(row) == tuple(map(Decimal, expected)), row


ZONES = """SELECT
CAST(event_at AS TIMESTAMP_NTZ) AS wall,
CAST(event_at AS TIMESTAMP_LTZ) AS local_time,
TO_TIMESTAMP_TZ(event_at) AS original,
TO_TIMESTAMP_TZ(CAST('2024-03-10 01:59:59' AS TIMESTAMP_NTZ)) AS before_dst,
TO_TIMESTAMP_TZ(CAST('2024-03-10 03:00:00' AS TIMESTAMP_NTZ)) AS after_dst,
TO_TIMESTAMP_LTZ(TO_TIMESTAMP_TZ('2024-11-03T01:30:00-04:00')) AS first_hour,
TO_TIMESTAMP_LTZ(TO_TIMESTAMP_TZ('2024-11-03T01:30:00-05:00')) AS second_hour
FROM saved_times WHERE id=1"""


def zones(row):
    assert all(type(x) is datetime for x in row), row
    values = [x.isoformat() for x in row]
    assert values == [
        "2024-01-01T12:00:00",
        "2024-01-01T01:30:00-05:00",
        "2024-01-01T12:00:00+05:30",
        "2024-03-10T01:59:59-05:00",
        "2024-03-10T03:00:00-04:00",
        "2024-11-03T01:30:00-04:00",
        "2024-11-03T01:30:00-05:00",
    ], values


CALENDAR = """SELECT DATEADD(hour,2,DATEADD(month,1,event_at)) AS shifted,
DATEDIFF(minute,event_at,TO_TIMESTAMP_TZ('2024-01-01T06:30:00Z')) AS elapsed,
TO_CHAR(DATEADD(day,-1,event_at),'YYYY-MM-DD HH24:MI:SS TZH:TZM') AS rendered
FROM copied_times WHERE id=1"""


def calendar(row):
    assert (
        type(row[0]) is datetime and row[0].isoformat() == "2024-02-01T14:00:00+05:30"
    ), row
    assert type(row[1]) is int and row[1] == 0, row
    assert row[2] == "2023-12-31 12:00:00 +05:30", row


UNIQUE = """SELECT SUM(DISTINCT v) AS s,AVG(DISTINCT v) AS a,COUNT(DISTINCT v) AS c, BITXOR(13,7) AS mask,
UNICODE('雪') AS codepoint, BIT_LENGTH('雪🐻') AS bits, -1/2000000 AS quotient, CAST('1.25' AS NUMBER(3,2))*9223372036854775807 AS product
FROM (SELECT CAST(x AS NUMBER(38,8)) AS v FROM (VALUES ('1.00000001'),('2.00000002'),('1.00000001'),(NULL)) t(x)) d"""


FLAGS = """SELECT BITAND_AGG(v) AS all_bits,BITOR_AGG(v) AS any_bits,BITXOR_AGG(v) AS odd_bits,
BOOLXOR_AGG(v=5) AS one_match, BOOLXOR_AGG(v<6) AS many_matches
FROM (VALUES(3),(5),(3),(6),(NULL)) t(v)"""


def flags(row):
    assert tuple(row) == (0, 7, 3, True, False), row
    assert [type(x) for x in row] == [int, int, int, bool, bool], row


def unique(row):
    assert [type(v) for v in row] == [
        Decimal,
        Decimal,
        int,
        Decimal,
        int,
        int,
        Decimal,
        Decimal,
    ], row
    assert tuple(row) == (
        Decimal("3.00000003"),
        Decimal("1.50000002"),
        2,
        10,
        38634,
        56,
        Decimal("-0.000001"),
        Decimal("11529215046068469758.75"),
    ), row


def offsets(rows):
    values = [r[0].isoformat() if r[0] is not None else None for r in rows]
    assert values == ["2024-01-01T12:00:00+05:30", "2024-01-01T03:00:00-03:30", None], (
        values
    )


def verify(row):
    print("types", [type(v).__name__ for v in row], [str(v) for v in row], flush=True)
    assert all(type(v) is Decimal for v in row[:3])
    assert tuple(row[:3]) == (
        Decimal(99999999999999999999999999999999999998),
        Decimal(-12345678901234567890123456789012345680),
        Decimal("0.666667"),
    )
    assert all(type(v) is datetime for v in row[3:5])
    assert row[3].isoformat() == "2024-02-29T00:30:00+05:45"
    assert row[4].isoformat() == "2024-02-29T23:30:00-03:30"
    assert all(type(row[i]) is int for i in (5, 6, 9))
    assert tuple(row[5:]) == (2, 2021, date(2021, 1, 3), date(2021, 1, 9), 53)


def run(port, work):
    import stage3j_types
    token = admin_token(port)
    with lh.connect(f"http://localhost:{port}", token=token) as conn:
        cur = conn.cursor()
        for sql in (
            "CREATE WAREHOUSE TYPE_WH",
            "USE WAREHOUSE TYPE_WH",
            "CREATE DATABASE TYPE_DB",
            "CREATE SCHEMA TYPE_DB.S",
            "USE SCHEMA TYPE_DB.S",
        ):
            cur.execute(sql)
        for text in ("'2024-03-01T00:00:00-03:30'", "('2024-03-01T00:00:00-03:30')"):
            expr = f"TO_TIMESTAMP_TZ({text})"
            for suffix in ("", " ORDER BY 1"):
                cur.execute("SELECT " + expr + suffix)
                assert cur.description[0][0].upper() == expr, cur.description
                assert cur.fetch_arrow_table().schema.types == [pa.timestamp("us", tz="-03:30")]
        stage3j_types.setup(cur)
        cur.execute("CREATE TABLE boundary_times (id BIGINT, z TIMESTAMP_TZ)")
        cur.execute("""INSERT INTO boundary_times VALUES
            (1,'2024-01-01T00:30:00+05:30'),(2,'2023-12-31T15:30:00-03:30'),(3,NULL)""")
        cur.execute("ALTER TABLE boundary_times ALTER COLUMN z SET DATA TYPE TIMESTAMP_TZ")
        assert cur.execute("""SELECT COUNT(*) FROM boundary_times a CROSS JOIN boundary_times b
            WHERE EQUAL_NULL(a.z,b.z)""").fetchone()[0] == 5
        assert cur.execute("SELECT COUNT(*) OVER (PARTITION BY z) FROM boundary_times ORDER BY id").fetchall() == [(2,), (2,), (1,)]
        assert cur.execute("SELECT COUNT(*) FROM boundary_times WHERE z IS NOT NULL GROUP BY DATEADD(day,0,z)").fetchall() == [(2,)]
        cur.execute("CREATE TABLE epoch_times (z TIMESTAMP_TZ)")
        cur.execute("""INSERT INTO epoch_times VALUES (TO_TIMESTAMP_TZ(0)),
            (TO_TIMESTAMP_TZ('1970-01-01T01:00:00+01:00'))""")
        assert cur.execute("SELECT COUNT(DISTINCT z), COUNT(*) FROM epoch_times").fetchone() == (1, 2)
        cur.execute("INSERT INTO epoch_times VALUES(NULL)")
        cur.execute("UPDATE epoch_times SET z=IFF(z IS NULL,TO_TIMESTAMP_TZ(0),z)")
        assert cur.execute("SELECT COUNT(DISTINCT z),COUNT(z) FROM epoch_times").fetchone() == (1,3)
        assert cur.execute("SELECT DECODE(z,TO_TIMESTAMP_TZ(0),1,0) FROM epoch_times").fetchall() == [(1,)] * 3
        dates = cur.execute("SELECT CAST(z AS DATE) AS d1, z::DATE AS d2 FROM boundary_times ORDER BY id").fetchall()
        tried = cur.execute("""SELECT TRY_CAST(z AS DATE) AS d, TRY_CAST(z AS VARCHAR) AS s,
            TO_VARCHAR(z) AS plain FROM boundary_times ORDER BY id""").fetchall()
        assert [r[0] for r in tried] == [r[0] for r in dates] and all(s == plain for _,s,plain in tried), tried
        assert [(str(a),str(b)) for a,b in dates] == [(d,d) for d in ("2024-01-01","2023-12-31","None")], dates
        assert cur.execute("SELECT COUNT(DISTINCT z) OVER () FROM epoch_times").fetchall() == [(1,)] * 3
        for grouping in ("ROLLUP(z)", "CUBE(z)", "GROUPING SETS ((z), ())"):
            counts = cur.execute(f"SELECT COUNT(*) FROM epoch_times GROUP BY {grouping}").fetchall()
            assert counts == [(3,), (3,)], (grouping, counts)
        projected = cur.execute("""SELECT COALESCE(z,TO_TIMESTAMP_TZ(0)) AS a,
            CASE WHEN z IS NULL THEN TO_TIMESTAMP_TZ(0) ELSE z END AS b,
            CAST(z AS VARCHAR) AS s, z::VARCHAR AS t, TO_VARCHAR(z) AS u FROM boundary_times ORDER BY id""").fetchall()
        assert [int(a.utcoffset().total_seconds()) for a,*_ in projected] == [19800,-12600,0], projected
        assert all(a == b and s == t == u for a,b,s,t,u in projected), projected
        cur.execute("ALTER SESSION SET TIMESTAMP_OUTPUT_FORMAT='YYYY-MM-DD HH24:MI TZHTZM'")
        assert cur.execute("SELECT z::VARCHAR FROM boundary_times WHERE id=1").fetchone()[0] == "2024-01-01 00:30 +0530"
        cur.execute("ALTER SESSION UNSET TIMESTAMP_OUTPUT_FORMAT")
        assert cur.execute("SELECT CASE z WHEN TO_TIMESTAMP_TZ(0) THEN 1 ELSE 0 END FROM epoch_times").fetchall() == [(1,)] * 3
        assert cur.execute("SELECT id FROM boundary_times WHERE id=1 AND z IN (SELECT z FROM boundary_times WHERE id=2)").fetchall() == [(1,)]
        group_row = cur.execute("SELECT z,DATE_PART('year',z) FROM boundary_times WHERE id=1 GROUP BY z").fetchone()
        assert group_row[0].utcoffset().total_seconds() == 19800 and group_row[1] == 2024, group_row
        extrema = cur.execute("SELECT MIN(DISTINCT z),MAX(DISTINCT z),DATE_PART('year',MIN(DISTINCT z)) FROM boundary_times WHERE id=1").fetchone()
        assert extrema[2] == 2024 and all(t.utcoffset().total_seconds() == 19800 for t in extrema[:2]), extrema
        cur.execute("CREATE MASKING POLICY tz_replacement AS (v TIMESTAMP_TZ) RETURNS TIMESTAMP_TZ -> TO_TIMESTAMP_TZ('2000-01-01T00:00:00Z')")
        cur.execute("ALTER TABLE epoch_times MODIFY COLUMN z SET MASKING POLICY tz_replacement")
        assert [t.year for t, in cur.execute("SELECT z FROM epoch_times").fetchall()] == [2000] * 3
        cur.execute("ALTER TABLE epoch_times MODIFY COLUMN z UNSET MASKING POLICY")
        cur.execute("DROP MASKING POLICY tz_replacement")
        assert cur.execute("""SELECT DATE_PART('year',TO_TIMESTAMP_TZ(z)) AS y1,DATE_PART('year',z::TIMESTAMP_TZ) AS y2
            FROM boundary_times WHERE id=1""").fetchone() == (2024,2024)
        a = "SELECT z FROM boundary_times WHERE id=1"
        b = "SELECT TO_TIMESTAMP_TZ(0) AS z"
        for query in (a + " UNION ALL " + b, b + " UNION ALL " + a):
            assert sorted(t.utcoffset().total_seconds() for t, in cur.execute(query).fetchall()) == [0,19800]
        shifts = cur.execute("""SELECT LAG(z,1,TO_TIMESTAMP_TZ(0)) OVER(ORDER BY id) AS prev_z,
            LEAD(z,1,TO_TIMESTAMP_TZ(0)) OVER(ORDER BY id) AS next_z FROM boundary_times ORDER BY id""").fetchall()
        assert shifts[0][0].timestamp() == shifts[2][1].timestamp() == 0, shifts
        assert shifts[1][0].utcoffset().total_seconds() == 19800 and shifts[0][1].utcoffset().total_seconds() == -12600
        result = cur.execute("SELECT ARRAY_AGG(DISTINCT z) FROM boundary_times WHERE z IS NOT NULL").fetchone()[0]
        assert len(result) == 1 and result[0].utcoffset().total_seconds() in (19800,-12600), result
        raw_array = cur.execute("SELECT ARRAY_AGG(z) FROM boundary_times").fetchone()[0]
        assert raw_array.count(None)==1 and sorted(v.utcoffset().total_seconds() for v in raw_array if v)==[-12600,19800]
        arrays = cur.execute("""SELECT ARRAY_AGG(DISTINCT z) OVER () AS all_z,
            ARRAY_AGG(DISTINCT z) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) AS last_z
            FROM boundary_times ORDER BY id""").fetchall()
        assert all(len(a) == 2 and a.count(None) == 1 for a, _ in arrays), arrays
        assert arrays[0][1][0].utcoffset().total_seconds() == 19800 and len(arrays[1][1]) == 1, arrays
        assert [v.utcoffset().total_seconds() for v in arrays[2][1] if v] == [-12600], arrays
        cur.execute("CREATE TABLE frequency_times (k BIGINT, z TIMESTAMP_TZ)")
        cur.execute("""INSERT INTO frequency_times VALUES
            (1,'1970-01-01T05:30:00+05:30'), (1,'1970-01-01T05:30:00+05:30'),
            (1,'1970-01-01T00:00:00Z'), (1,'1970-01-01T00:00:00Z'),
            (2,'1970-01-02T00:00:00Z'), (2,'1970-01-02T00:00:00Z'),
            (2,'1970-01-02T00:00:00Z'), (NULL,'1970-01-03T00:00:00Z'), (3,NULL)""")
        counts = cur.execute("""SELECT COUNT(DISTINCT z,k) AS a, COUNT(DISTINCT k,z) AS b,
            COUNT(DISTINCT z,k,z) AS c FROM frequency_times""").fetchone()
        assert counts == (2, 2, 2), counts
        assert cur.execute("SELECT COUNT(DISTINCT z,k) OVER () FROM frequency_times").fetchall() == [(2,)] * 9
        mode = cur.execute("SELECT MODE(z) FROM frequency_times").fetchone()[0]
        assert mode.timestamp() == 0 and mode.utcoffset().total_seconds() in (0, 19800), mode
        local_mode = cur.execute("SELECT MODE(z) FROM boundary_times WHERE id=1").fetchone()[0]
        assert local_mode.utcoffset().total_seconds() == 19800, local_mode
        nullified = cur.execute("""SELECT NULLIF(z,TO_TIMESTAMP_TZ(0)) AS keep_z,
            NULLIF(TO_TIMESTAMP_TZ(0),z) AS keep_epoch,
            NULLIF(z,TO_TIMESTAMP_TZ('2023-12-31T19:00:00Z')) AS drop_z
            FROM boundary_times ORDER BY id""").fetchall()
        assert [r[0].utcoffset().total_seconds() for r in nullified[:2]] == [19800,-12600], nullified
        assert nullified[2][0] is None and all(b.timestamp()==0 and c is None for _,b,c in nullified)
        assert cur.execute("SELECT NULLIF(z,TO_TIMESTAMP_TZ(0)) FROM epoch_times").fetchall() == [(None,)]*3
        cur.execute("CREATE TABLE dual_times (id BIGINT,a TIMESTAMP_TZ,b TIMESTAMP_TZ)")
        cur.execute("""INSERT INTO dual_times VALUES
            (1,'2024-01-01T00:30:00.123456+05:30','2023-12-31T15:30:00.123456-03:30'),
            (2,NULL,'2023-12-31T15:30:00.123456-03:30')""")
        dual = cur.execute("""SELECT IFF(a IS NULL,b,a) AS x,COALESCE(a,b) AS y,
            CASE WHEN a IS NULL THEN b ELSE a END AS z,DECODE(a,b,1,0) AS same_instant,
            CAST(a AS TIME) AS t1,a::TIME AS t2,TRY_CAST(a AS TIME) AS t3
            FROM dual_times ORDER BY id""").fetchall()
        assert [[v.utcoffset().total_seconds() for v in r[:3]] for r in dual] == [[19800]*3,[-12600]*3], dual
        assert [r[3] for r in dual] == [1,0] and all(str(t)=="00:30:00.123456" for t in dual[0][4:]), dual
        assert dual[1][4:] == (None,None,None), dual
        picked = cur.execute("SELECT DISTINCT ON (z) z FROM boundary_times WHERE z IS NOT NULL").fetchall()
        assert len(picked) == 1 and picked[0][0].utcoffset().total_seconds() in (19800,-12600), picked
        picked = cur.execute("SELECT DISTINCT ON (z) z,id FROM boundary_times ORDER BY z NULLS LAST,id DESC").fetchall()
        assert len(picked)==2 and picked[0][1]==2 and picked[0][0].utcoffset().total_seconds()==-12600 and picked[1]==(None,3), picked
        extremes = cur.execute("""SELECT GREATEST(z,TO_TIMESTAMP_TZ(0)) AS later,
            LEAST(TO_TIMESTAMP_TZ(0),z) AS earlier FROM boundary_times ORDER BY id""").fetchall()
        assert [x.utcoffset().total_seconds() for x,_ in extremes[:2]] == [19800,-12600], extremes
        assert all(y.timestamp()==0 for _,y in extremes[:2]) and extremes[2]==(None,None), extremes
        assert cur.execute("SELECT APPROX_COUNT_DISTINCT(z) FROM boundary_times").fetchone() == (1,)
        assert cur.execute("SELECT APPROX_COUNT_DISTINCT(z) OVER () FROM boundary_times").fetchall() == [(1,)] * 3
        cur.execute("ALTER TABLE boundary_times CLUSTER BY (z,id)")
        clustered = cur.execute("SELECT z FROM boundary_times ORDER BY id").fetchall()
        assert [int(t.utcoffset().total_seconds()) if t else None for t, in clustered] == [19800,-12600,None], clustered
        cur.execute("ALTER TABLE boundary_times DROP CLUSTERING KEY")
        shifted = cur.execute("""SELECT z + INTERVAL '1 day' AS later, z - INTERVAL '1 day' AS earlier,
            INTERVAL '1 day' + z AS swapped, z - INTERVAL '1 month' AS prior_month,
            z + INTERVAL '1 month' AS next_month FROM boundary_times ORDER BY id""").fetchall()
        assert [t.isoformat() for t in shifted[0]] == [
            "2024-01-02T00:30:00+05:30", "2023-12-31T00:30:00+05:30",
            "2024-01-02T00:30:00+05:30", "2023-12-01T00:30:00+05:30",
            "2024-02-01T00:30:00+05:30"], shifted
        assert shifted[1][3].isoformat() == "2023-11-30T15:30:00-03:30" and shifted[2] == (None,)*5, shifted
        micro = cur.execute("SELECT a + INTERVAL '1 microsecond' FROM dual_times WHERE id=1").fetchone()[0]
        assert micro.isoformat() == "2024-01-01T00:30:00.123457+05:30", micro
        pairs = cur.execute(
            "SELECT a.id AS l,b.id AS r FROM boundary_times a JOIN boundary_times b ON a.z=b.z ORDER BY 1,2"
        ).fetchall()
        assert pairs == [(1, 1), (1, 2), (2, 1), (2, 2)], pairs
        assert cur.execute("SELECT a.id AS l,b.id AS r FROM boundary_times a JOIN boundary_times b USING(z) ORDER BY 1,2").fetchall() == pairs
        parts = cur.execute("""SELECT DATE_PART('year',z), DATE_PART('hour',z),
            DATE_TRUNC('day',z) FROM boundary_times ORDER BY id""").fetchall()
        assert [(y, h, t.isoformat() if t else None) for y, h, t in parts] == [
            (2024, 0, "2024-01-01T00:00:00+05:30"),
            (2023, 15, "2023-12-31T00:00:00-03:30"),
            (None, None, None),
        ], parts
        assert (
            cur.execute("""SELECT CAST(1 AS NUMBER(38,0))+CAST('0.25' AS NUMBER(12,2)),
            CAST(1 AS NUMBER)-CAST('0.25' AS NUMBER(12,2)),
            BITAND('9007199254740993.0',1),BITOR('9223372036854775807.0',0)""").fetchone()
            == (Decimal("1.25"), Decimal("0.75"), 1, 9223372036854775807)
        )
        assert cur.execute(SQL).fetchone()[5] == 53
        for key, value in [("WEEK_START", 7), ("WEEK_OF_YEAR_POLICY", 1)]:
            cur.execute(f"ALTER SESSION SET {key}={value}")
        cur.execute(SQL)
        assert [c[1].name for c in cur.description] == ["NUMBER"] * 3 + [
            "DATETIME"
        ] * 2 + ["NUMBER"] * 2 + ["DATETIME"] * 2 + ["NUMBER"]
        assert cur.fetch_arrow_table().schema.types == [
            pa.decimal128(38, 0),
            pa.decimal128(38, 0),
            pa.decimal128(38, 6),
            pa.timestamp("us", tz="+05:45"),
            pa.timestamp("us", tz="-03:30"),
            pa.int64(),
            pa.int64(),
            pa.date32(),
            pa.date32(),
            pa.int64(),
        ]
        verify(cur.fetchone())
        for sql, code in [
            (
                "SELECT CAST('" + "9" * 38 + "' AS NUMBER)+1",
                "NUMERIC_VALUE_OUT_OF_RANGE",
            ),
            ("ALTER SESSION SET WEEK_START=8", "INVALID_PARAMETER_VALUE"),
            ("ALTER SESSION SET WEEK_OF_YEAR_POLICY=2", "INVALID_PARAMETER_VALUE"),
        ]:
            try:
                cur.execute(sql)
            except lh.Error as exc:
                assert exc.code == code, exc
            else:
                raise AssertionError(sql)

        cur.execute("CREATE TABLE raw_times (id BIGINT,raw_ts VARCHAR)")
        cur.execute(
            "INSERT INTO raw_times VALUES (1,'2024-01-01T12:00:00+05:30'),(2,'2024-01-01T03:00:00-03:30'),(3,NULL)"
        )
        offsets(cur.execute(
            "SELECT GREATEST_IGNORE_NULLS(TO_TIMESTAMP_TZ(raw_ts),NULL) AS z "
            "FROM raw_times ORDER BY id"
        ).fetchall())
        cur.execute(MIXED)
        assert cur.description[0][1].name == "DATETIME"
        offsets(cur.fetchall())
        cur.execute("SELECT TO_TIMESTAMP_TZ(raw_ts) FROM raw_times ORDER BY id")
        assert "__lh_tz_result" not in cur.description[0][0].lower()
        offsets(cur.fetchall())
        cur.execute(
            "SELECT TO_TIMESTAMP_TZ(raw_ts) AS z,COUNT(*) FROM raw_times WHERE id<3 GROUP BY TO_TIMESTAMP_TZ(raw_ts)"
        )
        grouped = cur.fetchall()
        assert len(grouped) == 1 and grouped[0][1] == 2, grouped
        cur.execute("SELECT TO_TIMESTAMP_TZ(raw_ts) AS z FROM raw_times ORDER BY z")
        assert pa.types.is_timestamp(cur.fetch_arrow_table().column(0).type)
        cur.execute("CREATE TABLE saved_times (id BIGINT, event_at TIMESTAMP_TZ)")
        cur.execute("INSERT INTO saved_times SELECT id,raw_ts FROM raw_times")
        saved = "SELECT event_at FROM saved_times ORDER BY id"
        offsets(cur.execute(saved).fetchall())
        cur.execute(
            "UPDATE saved_times SET event_at='2024-01-01T07:30:00+01:00' WHERE id=1"
        )
        assert (
            cur.execute(saved).fetchone()[0].isoformat() == "2024-01-01T07:30:00+01:00"
        )
        cur.execute(
            "UPDATE saved_times SET event_at='2024-01-01T12:00:00+05:30' WHERE id=1"
        )
        offsets(cur.execute(saved).fetchall())
        cur.execute(
            "INSERT OVERWRITE INTO saved_times SELECT id,TO_TIMESTAMP_TZ(raw_ts) FROM raw_times"
        )
        offsets(cur.execute(saved).fetchall())
        assert (
            cur.execute("SELECT COUNT(DISTINCT event_at) FROM saved_times").fetchone()[
                0
            ]
            == 1
        )
        assert cur.execute(
            "SELECT COUNT(*) FROM saved_times WHERE event_at IS NOT NULL GROUP BY event_at"
        ).fetchall() == [(2,)]
        assert (
            cur.execute(
                "SELECT COUNT(*) FROM saved_times WHERE event_at=TO_TIMESTAMP_TZ('2024-01-01T06:30:00Z')"
            ).fetchone()[0]
            == 2
        )
        decimals(cur.execute(DECIMALS).fetchone())
        assert cur.execute(DECIMALS).fetch_arrow_table().schema.types == [
            pa.decimal128(p, s)
            for p, s in ((10, 3), (10, 3), (10, 5), (12, 8), (38, 2), (38, 6))
        ]
        assert cur.execute(
            "SELECT AVG(CAST(x AS NUMBER(6,2))) OVER(ORDER BY x ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) FROM (VALUES(1),(2),(4)) t(x) ORDER BY x"
        ).fetchall() == [(Decimal(1),), (Decimal("1.5"),), (Decimal(3),)]
        flags(cur.execute(FLAGS).fetchone())
        assert (
            cur.execute(FLAGS).fetch_arrow_table().schema.types
            == [pa.int64()] * 3 + [pa.bool_()] * 2
        )
        unique(cur.execute(UNIQUE).fetchone())
        assert cur.execute(UNIQUE).fetch_arrow_table().schema.types == [
            pa.decimal128(38, 8)
        ] * 2 + [pa.int64(), pa.decimal128(38, 0)] + [pa.int64()] * 2 + [pa.decimal128(38, 6), pa.decimal128(22, 2)]
        assert cur.execute(
            "SELECT SUM(DISTINCT x),AVG(DISTINCT x) FROM (SELECT CAST(NULL AS NUMBER(38,4)) x) t"
        ).fetchone() == (None, None)
        maximum = "9" * 38

        def total(values, fn):
            rows = ",".join(f"('{v}')" for v in values)
            return f"SELECT {fn}(CAST(v AS NUMBER(38,0))) FROM (VALUES {rows}) t(v)"

        assert cur.execute(total([maximum, maximum, "-" + maximum], "SUM")).fetchone()[
            0
        ] == Decimal(maximum)
        for query in (
            total([maximum, 1, 1], "SUM").replace("SUM(", "SUM(DISTINCT "),
            total([maximum, maximum], "AVG").replace("AVG(", "AVG(DISTINCT "),
            total([maximum, 1], "SUM"),
            total([maximum], "AVG"),
            f"SELECT CAST('{maximum}' AS NUMBER)*CAST('1.1' AS NUMBER(2,1))",
        ):
            try:
                cur.execute(query)
            except lh.Error as exc:
                assert exc.code == "NUMERIC_VALUE_OUT_OF_RANGE", exc
            else:
                raise AssertionError(query)
        cur.execute("ALTER SESSION SET TIMEZONE='America/New_York'")
        cur.execute("CREATE TABLE j5_wall(n TIMESTAMP_NTZ)")
        cur.execute("INSERT INTO j5_wall VALUES ('2024-01-15 12:00:00'),('2024-07-15 12:00:00')")
        wall = cur.execute(
            "SELECT GREATEST_IGNORE_NULLS(TO_TIMESTAMP_TZ(n),NULL) AS z FROM j5_wall ORDER BY n"
        ).fetchall()
        assert [r[0].isoformat() for r in wall] == [
            "2024-01-15T12:00:00-05:00", "2024-07-15T12:00:00-04:00"
        ], wall
        cur.execute("CREATE TABLE k17_target(id BIGINT, amount NUMBER(26,5), z TIMESTAMP_TZ)")
        cur.execute("CREATE TABLE k17_source(id BIGINT, raw_amount VARCHAR, wall TIMESTAMP_NTZ)")
        cur.execute("INSERT INTO k17_target VALUES (1,NULL,NULL),(2,NULL,NULL)")
        cur.execute("""INSERT INTO k17_source VALUES
            (1,'12.375','2024-01-15 12:00:00'),(2,NULL,'2024-07-15 12:00:00')""")
        cur.execute("""MERGE INTO k17_target t USING k17_source s ON t.id=s.id
            WHEN MATCHED THEN UPDATE SET amount=COALESCE(s.raw_amount,1)+1,
            z=COALESCE(t.z,s.wall)""")
        merged = cur.execute("SELECT amount,z FROM k17_target ORDER BY id").fetchall()
        assert [(n,z.isoformat()) for n,z in merged] == [
            (Decimal("13.375"),"2024-01-15T12:00:00-05:00"),
            (Decimal(2),"2024-07-15T12:00:00-04:00"),
        ], merged
        zones(cur.execute(ZONES).fetchone())
        cur.execute(
            "MERGE INTO saved_times t USING raw_times s ON t.id=s.id WHEN MATCHED THEN UPDATE SET event_at=TO_TIMESTAMP_TZ(s.raw_ts)"
        )
        offsets(cur.execute(saved).fetchall())
        cur.execute("CREATE TABLE updates_tz (id BIGINT, src VARCHAR, t TIMESTAMP_TZ)")
        cur.execute("INSERT INTO updates_tz (id,src) SELECT id,raw_ts FROM raw_times")
        cur.execute("UPDATE updates_tz SET t=TO_TIMESTAMP_TZ(src)")
        offsets(cur.execute("SELECT t FROM updates_tz ORDER BY id").fetchall())
        cur.execute("CREATE TABLE converted (id BIGINT, t TIMESTAMP_TZ)")
        cur.execute(
            "INSERT INTO converted SELECT id,TO_TIMESTAMP_TZ(event_at) FROM saved_times"
        )
        offsets(cur.execute("SELECT t FROM converted ORDER BY id").fetchall())
        cur.execute(
            "INSERT INTO converted VALUES (4, TO_TIMESTAMP_TZ(CAST('2024-03-10 01:59:59' AS TIMESTAMP_NTZ))), (5, TO_TIMESTAMP_TZ('2024-03-10T03:00:00-04:00'))"
        )
        assert [
            r[0].isoformat()
            for r in cur.execute(
                "SELECT t FROM converted WHERE id>=4 ORDER BY id"
            ).fetchall()
        ] == ["2024-03-10T01:59:59-05:00", "2024-03-10T03:00:00-04:00"]
        try:
            cur.execute("SELECT TO_TIMESTAMP_LTZ(CAST('2024-03-10 02:30:00' AS TIMESTAMP_NTZ))")
        except lh.Error as exc:
            assert "Nonexistent local timestamp" in str(exc), exc
        else:
            raise AssertionError("DST gap accepted")
        first = cur.execute(
            "SELECT TO_TIMESTAMP_LTZ(CAST('2024-11-03 01:30:00' AS TIMESTAMP_NTZ))"
        ).fetchone()[0]
        assert first.isoformat() == "2024-11-03T01:30:00-04:00", first
        cur.execute("CREATE TABLE copied_times AS SELECT id,event_at FROM saved_times")
        cur.execute(
            "CREATE TABLE projected_times AS SELECT id,TO_TIMESTAMP_TZ(raw_ts) AS event_at FROM raw_times"
        )
        for table in ("copied_times", "projected_times"):
            offsets(cur.execute(f"SELECT event_at FROM {table} ORDER BY id").fetchall())
        cur.execute(
            "CREATE TABLE shifted_times AS SELECT id, ADD_MONTHS(event_at,1) AS z FROM copied_times"
        )
        assert [
            r[0].isoformat() if r[0] else None
            for r in cur.execute("SELECT z FROM shifted_times ORDER BY id").fetchall()
        ] == ["2024-02-01T12:00:00+05:30", "2024-02-01T03:00:00-03:30", None]
        calendar(cur.execute(CALENDAR).fetchone())
        cur.execute(
            "CREATE TABLE distinct_times AS SELECT DISTINCT TO_TIMESTAMP_TZ(raw_ts) AS z FROM raw_times"
        )
        assert cur.execute(
            "SELECT COUNT(*),COUNT(z) FROM distinct_times"
        ).fetchone() == (2, 1)
        cur.execute(
            "CREATE TABLE zoned_copy AS SELECT id,TO_TIMESTAMP_TZ(TO_TIMESTAMP_LTZ(raw_ts)) AS z FROM raw_times"
        )
        assert [
            x[0].isoformat() if x[0] else None
            for x in cur.execute("SELECT z FROM zoned_copy ORDER BY id").fetchall()
        ] == ["2024-01-01T01:30:00-05:00"] * 2 + [None]
        cur.execute(
            "CREATE TABLE seasons AS SELECT id,TO_TIMESTAMP_TZ(TO_TIMESTAMP_LTZ(v)) AS z FROM (VALUES (1,'2024-01-15T12:00:00Z'),(2,'2024-07-15T12:00:00Z')) t(id,v)"
        )
        assert [
            r[0].isoformat()
            for r in cur.execute("SELECT z FROM seasons ORDER BY id").fetchall()
        ] == ["2024-01-15T07:00:00-05:00", "2024-07-15T08:00:00-04:00"]
        hour, last_day, shifted = cur.execute(
            "SELECT HOUR(event_at),LAST_DAY(event_at),ADD_MONTHS(event_at,1) FROM copied_times WHERE id=1"
        ).fetchone()
        assert (hour, last_day, shifted.isoformat()) == (
            12,
            date(2024, 1, 31),
            "2024-02-01T12:00:00+05:30",
        )
        fold = cur.execute(
            "SELECT DATEDIFF(minute,a,b),DATEADD(hour,0,b),DATEADD(hour,1,a) FROM (SELECT TO_TIMESTAMP_LTZ('2024-11-03T01:30:00-04:00') a,TO_TIMESTAMP_LTZ('2024-11-03T01:30:00-05:00') b) t"
        ).fetchone()
        assert fold[0] == 60 and all(
            v.isoformat() == "2024-11-03T01:30:00-05:00" for v in fold[1:]
        ), fold
        dedup = cur.execute("SELECT DISTINCT event_at FROM copied_times").fetchall()
        assert (
            len(dedup) == 2
            and (None,) in dedup
            and any(
                r[0] is not None
                and r[0].isoformat()
                in ("2024-01-01T12:00:00+05:30", "2024-01-01T03:00:00-03:30")
                for r in dedup
            )
        ), dedup
        for predicate in (
            "event_at BETWEEN TO_TIMESTAMP_TZ('2024-01-01T06:30:00Z') AND TO_TIMESTAMP_TZ('2024-01-01T06:30:00Z')",
            "event_at IN (TO_TIMESTAMP_TZ('2024-01-01T06:30:00Z'),NULL)",
            "event_at NOT IN (TO_TIMESTAMP_TZ('2024-01-02T06:30:00Z'))",
        ):
            assert (
                cur.execute(
                    "SELECT COUNT(*) FROM copied_times WHERE " + predicate
                ).fetchone()[0]
                == 2
            ), predicate
        os.environ.update(LH_PORT=str(port), LH_TOKEN=token)
        project = work / "types"
        (project / "macros").mkdir(parents=True)
        (project / "dbt_project.yml").write_text(
            "name: type_probe\nversion: '1.0'\nprofile: lh_sales\n"
        )
        (project / "macros" / "probe.sql").write_text(
            "{% macro probe() %}{% set q %}/*lh*/ "
            + SQL
            + "{% endset %}{% do run_query(q) %}{% set m %}/*lh*/ "
            + saved
            + "{% endset %}{% do run_query(m) %}{% set n %}/*lh*/ "
            + DECIMALS
            + "{% endset %}{% do run_query(n) %}{% set d %}/*lh*/ "
            + ZONES
            + "{% endset %}{% do run_query(d) %}{% set c %}/*lh*/ "
            + CALENDAR
            + "{% endset %}{% do run_query(c) %}{% set u %}/*lh*/ "
            + UNIQUE
            + "{% endset %}{% do run_query(u) %}{% set b %}/*lh*/ "
            + FLAGS
            + "{% endset %}{% do run_query(b) %}{% endmacro %}"
        )
        tables = []

        class Probe(DuckDBAdapter):
            def execute(self, sql, *args, **kwargs):
                response, table = super().execute(sql, *args, **kwargs)
                if sql.lstrip().startswith("/*lh*/"):
                    tables.append(table)
                return response, table

        Plugin.adapter = Probe
        profiles = Path(__file__).resolve().parents[1] / "clients/dbt"
        result = dbtRunner().invoke(
            [
                "run-operation",
                "probe",
                "--project-dir",
                str(project),
                "--profiles-dir",
                str(profiles),
            ]
        )
        assert result.success and len(tables) == 7 and len(tables[0].rows) == 1, (
            result.exception
        )
        verify(tuple(tables[0].rows[0]))
        offsets(tables[1].rows)
        decimals(tables[2].rows[0])
        zones(tables[3].rows[0])
        calendar(tables[4].rows[0])
        unique(tables[5].rows[0])
        flags(tables[6].rows[0])
        Plugin.adapter = DuckDBAdapter
        stage3j_types.model(cur, project, profiles, dbtRunner())
        print("OK dbt and DB-API type contract")


if __name__ == "__main__":
    run(int(sys.argv[1]), Path(sys.argv[2]))
