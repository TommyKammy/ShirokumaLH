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
        cur.execute("UPDATE saved_times SET event_at='2024-01-01T07:30:00+01:00' WHERE id=1")
        assert cur.execute(saved).fetchone()[0].isoformat()=="2024-01-01T07:30:00+01:00"
        cur.execute("UPDATE saved_times SET event_at='2024-01-01T12:00:00+05:30' WHERE id=1")
        offsets(cur.execute(saved).fetchall())
        cur.execute("INSERT OVERWRITE INTO saved_times SELECT id,TO_TIMESTAMP_TZ(raw_ts) FROM raw_times")
        offsets(cur.execute(saved).fetchall())
        assert cur.execute("SELECT COUNT(DISTINCT event_at) FROM saved_times").fetchone()[0]==1
        assert cur.execute("SELECT COUNT(*) FROM saved_times WHERE event_at IS NOT NULL GROUP BY event_at").fetchall()==[(2,)]
        assert cur.execute("SELECT COUNT(*) FROM saved_times WHERE event_at=TO_TIMESTAMP_TZ('2024-01-01T06:30:00Z')").fetchone()[0]==2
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
            + "{% endset %}{% do run_query(m) %}{% endmacro %}"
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
        assert result.success and len(tables) == 2 and len(tables[0].rows) == 1, (
            result.exception
        )
        verify(tuple(tables[0].rows[0]))
        offsets(tables[1].rows)
        print("OK dbt and DB-API type contract")


if __name__ == "__main__":
    run(int(sys.argv[1]), Path(sys.argv[2]))
