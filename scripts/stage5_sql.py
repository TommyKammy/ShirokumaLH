# ruff: noqa: DTZ001 -- TIMESTAMP_NTZ intentionally has no tzinfo.
"""Round 24. Run only through stage3f-native.sh --isolated --5-sql."""

import json
import os
import shutil
import subprocess
import sys
from datetime import datetime as dt
from decimal import Decimal as D
from pathlib import Path
from tempfile import TemporaryDirectory

import pyarrow as pa
import shirokumalh as lh
from sqlalchemy import create_engine
from stage3f_restart import admin_token
from stage7_types import (
    dst,
    dynamic_round,
    integer_aliases,
    integer_profile,
    integer_round,
    integer_storage,
    nullability,
    wide_integers,
)

DEC = pa.decimal128
TS = pa.timestamp("us")
ERR = "INVALID_VALUE_FOR_TYPE"
RANGE = "NUMERIC_VALUE_OUT_OF_RANGE"
GAP = [
    ("CAST('2024-02-29 01:02:03' AS TIMESTAMPNTZ(6))", dt(2024, 2, 29, 1, 2, 3), TS),
    ("ROUND(1.25::NUMBER(4,2),39::INT)", RANGE, None),
    ("ROUND(1.25::NUMBER(4,2),-39::INT,'HALF_TO_EVEN')", RANGE, None),
    ("ROUND(1.25::NUMBER(4,2),NULL::NUMBER)", None, DEC(38, 0)),
    ("ROUND(1.25::NUMBER(4,2),NULL::DECIMAL(4))", None, DEC(38, 0)),
    ("ROUND(1.25::NUMBER(4,2),CAST(NULL::VARCHAR(10) AS INT))", None, DEC(38, 0)),
    ("ROUND(1.25::NUMBER(4,2),CAST(NULL::NUMBER(4,2) AS INT))", None, DEC(38, 0)),
    ("ROUND(1.25::NUMBER(4,2),CAST(NULL::DOUBLE AS INT))", None, DEC(38, 0)),
    ("ROUND(1.25::NUMBER(4,2),1::NUMBER(4,0),'HALF_TO_EVEN')", D("1.2"), DEC(38, 1)),
    (
        "TRY_CAST('2024-02-29 01:02:03' AS TIMESTAMPNTZ(6))",
        dt(2024, 2, 29, 1, 2, 3),
        TS,
    ),
    ("ROUND(COALESCE(NULL,'1.234567',1),2,'HALF_TO_EVEN')", D("1.23"), DEC(38, 2)),
    (
        "ROUND(COALESCE(NULL,'1.234567',1),2,'HALF_AWAY_FROM_ZERO')",
        D("1.23"),
        DEC(38, 2),
    ),
    ("ROUND(1.25::NUMBER(4,2),CAST(NULL::VARCHAR AS INT))", None, DEC(38, 0)),
    ("ROUND(1.25::NUMBER(4,2),TRY_CAST(NULL::VARCHAR AS INT))", None, DEC(38, 0)),
    ("ROUND(1.25::NUMBER(4,2),NULL::BYTEINT)", None, DEC(38, 0)),
    ("ROUND(1.25::NUMBER(4,2),NULL::NUMBER(4,0))", None, DEC(38, 0)),
    ("ROUND(1.25::NUMBER(4,2),1::INT,'HALF_TO_EVEN')", D("1.2"), DEC(38, 1)),
    ("ROUND(1.25::NUMBER(4,2),DATE '2024-01-01','HALF_TO_EVEN')", ERR, None),
    (
        "TRY_CAST('2024-02-29 01:02:03' AS TIMESTAMP_NTZ(6))",
        dt(2024, 2, 29, 1, 2, 3),
        TS,
    ),
    ("TRY_CAST('2024-02-29 01:02:03' AS TIMESTAMPNTZ)", dt(2024, 2, 29, 1, 2, 3), TS),
    ("TRY_CAST('2024-02-29 01:02:03' AS DATETIME)", dt(2024, 2, 29, 1, 2, 3), TS),
    ("TRY_TO_TIMESTAMP_NTZ('1704067200')", dt(2024, 1, 1), TS),
    ("TO_TIMESTAMP_NTZ('1704067200000')", dt(2024, 1, 1), TS),
    ("TRY_TO_TIMESTAMP_NTZ('1704067200000001')", dt(2024, 1, 1, 0, 0, 0, 1), TS),
    ("TRY_TO_TIMESTAMP_NTZ('1704067200000001999')", dt(2024, 1, 1, 0, 0, 0, 1), TS),
    ("TRY_TO_TIMESTAMP_NTZ('20240229','YYYYMMDD')", dt(2024, 2, 29), TS),
    ("TRY_TO_TIMESTAMP_NTZ('999999999999999999999999999999')", None, TS),
    ("TRY_TO_TIMESTAMP_NTZ('-1')", dt(1969, 12, 31, 23, 59, 59), TS),
    ("ROUND(1.25::NUMBER(4,2),NULL::DATE)", ERR, None),
    ("ROUND(1.25::NUMBER(4,2),NULL::BOOLEAN,'HALF_TO_EVEN')", ERR, None),
    ("ROUND(1.25::NUMBER(4,2),NULL::INT::BIGINT,'HALF_TO_EVEN')", None, DEC(38, 0)),
    ("ROUND(1.25::NUMBER(4,2),TRY_CAST(NULL AS INT),'HALF_TO_EVEN')", None, DEC(38, 0)),
    ("TRY_CAST(NULL AS TIMESTAMP_NTZ)", None, TS),
    ("ROUND(2.51::DOUBLE,0,'HALF_TO_EVEN')", "FEATURE_NOT_SUPPORTED", None),
    ("ROUND(2.51::NUMBER(4,2),0,UPPER('half_to_even'))", ERR, None),
    ("ROUND(2.51::NUMBER(4,2),0,'HALF_TO_EVEN')", D(3), DEC(38, 0)),
    ("ROUND(-2.60::NUMBER(4,2),0,'HALF_TO_EVEN')", D(-3), DEC(38, 0)),
    ("ROUND(0.50::NUMBER(4,2),0,'HALF_TO_EVEN')", D(0), DEC(38, 0)),
    ("ROUND(2.49::NUMBER(4,2),0,'HALF_TO_EVEN')", D(2), DEC(38, 0)),
    ("ROUND(2.49::NUMBER(4,2),38,'HALF_TO_EVEN')", D("2.49"), DEC(38, 2)),
    ("ROUND(2.49::NUMBER(4,2),-38,'HALF_TO_EVEN')", D(0), DEC(38, 0)),
    ("ROUND(2.49::NUMBER(4,2),-39,'HALF_TO_EVEN')", RANGE, None),
    ("ROUND(2.49::NUMBER(4,2),39,'HALF_TO_EVEN')", RANGE, None),
    ("ROUND(2.49::NUMBER(4,2),NULL,'HALF_TO_EVEN')", None, DEC(38, 0)),
    ("ROUND(2.49::NUMBER(4,2),NULL::INT,'HALF_TO_EVEN')", None, DEC(38, 0)),
    ("ROUND(2.49::NUMBER(4,2),0,NULL)", ERR, None),
    ("ROUND(1::NUMBER(5,2)/0,NULL)", RANGE, None),
    ("ROUND(CAST('x' AS NUMBER(5,2)),NULL)", ERR, None),
    ("TO_TIMESTAMP_NTZ(NULL)", None, TS),
    ("CONVERT_TIMEZONE('UTC','America/New_York',NULL)", None, TS),
    (
        "ROUND(2.5::NUMBER(3,1),0,'HALF_TO_EVEN')-ROUND(2.5::NUMBER(3,1),0,'HALF_AWAY_FROM_ZERO')",
        D(-1),
        DEC(38, 0),
    ),
    ("ROUND(-350::NUMBER(6,0),-2,'HALF_TO_EVEN')", D(-400), DEC(38, 0)),
    (
        "ROUND(99999999999999999999999999999999999999::NUMBER(38,0),-1,'HALF_TO_EVEN')",
        RANGE,
        None,
    ),
    ("TRY_CAST('2024-02-29 01:02:03' AS TIMESTAMP_NTZ)", dt(2024, 2, 29, 1, 2, 3), TS),
    ("COALESCE(NULL,'1e2147483648',1)", RANGE, None),
    ("COALESCE(NULL,'1e+',1)", ERR, None),
    ("CAST('not-a-date' AS TIMESTAMP_NTZ)", ERR, None),
    ("TRY_CAST('not-a-date' AS TIMESTAMP_NTZ)", None, TS),
    ("ROUND(-2.5::NUMBER(38,1),0,'HALF_TO_EVEN')", D(-2), DEC(38, 0)),
    ("ROUND(3.5::NUMBER(38,1),0,'HALF_TO_EVEN')", D(4), DEC(38, 0)),
    ("ROUND(250::NUMBER(8,0),-2,'half_to_even')", D(200), DEC(38, 0)),
    ("ROUND(-2.5::NUMBER(4,1),0,'HALF_AWAY_FROM_ZERO')", D(-3), DEC(38, 0)),
    ("ROUND(2.5::NUMBER(4,1),0,'bad')", ERR, None),
    ("ROUND(1.125::NUMBER(5,3),NULL)", None, DEC(38, 0)),
    ("ROUND(NULL::NUMBER(9,3),2,'HALF_TO_EVEN')", None, DEC(38, 2)),
    ("ROUND(1.125::NUMBER(5,3),39)", RANGE, None),
    ("ROUND(9.995::NUMBER(4,3),2)", D("10.00"), DEC(38, 2)),
    ("ROUND(12.345::NUMBER(9,3),5)", D("12.345"), DEC(38, 3)),
    ("CAST(9.995 AS NUMBER(3,2))", RANGE, None),
    ("CAST('x' AS NUMBER(3,1))", ERR, None),
    ("CAST('1.235' AS NUMBER(4,2))", D("1.24"), DEC(4, 2)),
    ("TRY_CAST('x' AS NUMBER(4,2))", None, DEC(4, 2)),
    ("CAST(1 AS NUMBER(5,2))/0", RANGE, None),
    ("NULLIF(2.30::NUMBER(5,2),NULL)", D("2.30"), DEC(5, 2)),
    ("COALESCE(NULL,'1.234567',1)", D("1.234567"), DEC(25, 6)),
    ("COALESCE(NULL,'x',1)", ERR, None),
    ("1.25::NUMBER(5,2)*2.55::NUMBER(6,2)", D("3.1875"), DEC(11, 4)),
    ("1::NUMBER(38,0)/6::NUMBER(38,0)", D("0.166667"), DEC(38, 6)),
    (
        "99999999999999999999999999999999999999::NUMBER(38,0)+1::NUMBER(1,0)",
        RANGE,
        None,
    ),
    (
        "CONVERT_TIMEZONE('UTC','America/New_York',TIMESTAMP '2024-03-10 06:59:59')",
        dt(2024, 3, 10, 1, 59, 59),
        TS,
    ),
    (
        "CONVERT_TIMEZONE('UTC','America/New_York',TIMESTAMP '2024-03-10 07:00:00')",
        dt(2024, 3, 10, 3),
        TS,
    ),
    (
        "CONVERT_TIMEZONE('America/New_York','UTC',TIMESTAMP '2024-03-10 02:30:00')",
        ERR,
        None,
    ),
    (
        "CONVERT_TIMEZONE('America/New_York','UTC',TIMESTAMP '2024-11-03 01:30:00')",
        dt(2024, 11, 3, 5, 30),
        TS,
    ),
    ("CONVERT_TIMEZONE('Bad/Zone','UTC',TIMESTAMP '2024-01-01 00:00:00')", ERR, None),
    ("CONVERT_TIMEZONE('UTC','America/New_York',NULL::TIMESTAMP_NTZ)", None, TS),
    ("TIMEADD(minute,1,DATE '2024-01-01')", dt(2024, 1, 1, 0, 1), TS),
    ("TIMESTAMPADD(minute,1,DATE '2024-01-01')", dt(2024, 1, 1, 0, 1), TS),
    ("DIV0NULL(1,NULL)", D(0), DEC(38, 6)),
    ("TRY_TO_DECIMAL('x',4,2)", None, DEC(4, 2)),
    ("ZEROIFNULL(NULL::NUMBER(8,2))", D(0), DEC(8, 2)),
]


def gap(c):
    misses = []
    for expr, value, ty in GAP:
        try:
            c.execute("SELECT " + expr + " AS v")
            rows = c.fetchall()
            schema = c.arrow_table.schema
        except lh.Error as exc:
            if ty is not None or exc.code != value:
                misses.append((expr, str(exc), exc.code))
        else:
            if (
                rows != [(value,)]
                or type(rows[0][0]) is not type(value)
                or schema.types != [ty]
            ):
                misses.append((expr, rows, str(schema)))
    print("GAP 24", len(GAP), len(misses), misses, flush=True)
    return misses


QUERY = """SELECT 1 AS id, ROUND(12.345::NUMBER(12,3),2) AS a,
1.2::NUMBER(6,2)*3::NUMBER(4,0) AS b, TIMEADD(m,1,DATE '2024-01-01') AS t,
COALESCE(NULL::NUMBER(8,2),1.23::NUMBER(8,2)) AS n, NULL::NUMBER(8,2) AS z,
CONVERT_TIMEZONE('UTC','America/New_York',TIMESTAMP '2024-03-10 07:00:00') AS local_at,
ROUND(1.25::NUMBER(4,2),(1),'HALF_TO_EVEN') AS tie,
ROUND(1.25::NUMBER(4,2),NULL::BYTEINT) AS absent,
TRY_CAST('2024-02-29 01:02:03' AS TIMESTAMP_NTZ(6)) AS parsed_at"""
EXPECTED = (
    1,
    D("12.35"),
    D("3.60"),
    dt(2024, 1, 1, 0, 1),
    D("1.23"),
    None,
    dt(2024, 3, 10, 3),
    D("1.2"),
    None,
    dt(2024, 2, 29, 1, 2, 3),
)
TYPES = [
    pa.int64(),
    DEC(38, 2),
    DEC(10, 2),
    TS,
    DEC(8, 2),
    DEC(8, 2),
    TS,
    DEC(38, 1),
    DEC(38, 0),
    TS,
]
LOGICAL = [
    "BIGINT",
    "NUMBER(38,2)",
    "NUMBER(10,2)",
    "TIMESTAMP_NTZ",
    "NUMBER(8,2)",
    "NUMBER(8,2)",
    "TIMESTAMP_NTZ",
    "NUMBER(38,1)",
    "NUMBER(38,0)",
    "TIMESTAMP_NTZ",
]


def dbt(port):
    with TemporaryDirectory() as tmp:
        p = Path(tmp)
        shutil.copy("samples/quickstart/dbt/profiles.yml", p)
        (p / "dbt_project.yml").write_text("""name: type_check
version: '1.0'
profile: lh_sales
quoting:
  database: false
  schema: false
  identifier: false
""")
        (p / "models").mkdir()
        for kind in ("table", "view"):
            (p / "models" / f"typed_{kind}.sql").write_text(
                "{{ config(materialized='" + kind + "') }}\n" + QUERY
            )
        env = dict(
            os.environ,
            LH_PORT=str(port),
            DBT_ENV_SECRET_LH_TOKEN=admin_token(port),
            DBT_SEND_ANONYMOUS_USAGE_STATS="false",
            PYTHONPATH="",
        )
        subprocess.run(
            ["dbt", "run", "--profiles-dir", "."],
            cwd=p,
            env=env,
            check=True,
            timeout=150,
        )
        results = json.loads((p / "target/run_results.json").read_text())["results"]
        if len(results) != 2 or not all(
            r["status"] == "success" and r["adapter_response"]["query_id"]
            for r in results
        ):
            raise RuntimeError("Missing dbt execution")


def check(rows, types, sql):
    if (
        rows != [EXPECTED]
        or list(map(type, rows[0])) != list(map(type, EXPECTED))
        or types != TYPES
    ):
        raise AssertionError((sql, rows, types))
    print("PASS", sql[:35], flush=True)


def boundaries(c):
    c.execute(
        """CREATE VIEW scale_types AS SELECT ROUND(1.25::NUMBER(4,2),1::NUMBER(4,0),'HALF_TO_EVEN') AS amount,TRY_CAST('bad' AS TIMESTAMPNTZ(6)) AS event_at"""
    )
    c.execute("DESC VIEW scale_types")
    if [r[1].replace(" ", "") for r in c.fetchall()] != [
        "NUMBER(38,1)",
        "TIMESTAMP_NTZ",
    ]:
        raise AssertionError("alias metadata")
    c.execute("CREATE TABLE scales(n NUMBER(8,2))")
    c.execute("INSERT INTO scales VALUES (14.25),(16.25)")
    c.execute("""CREATE VIEW rounded AS SELECT ROUND(n,0,'HALF_TO_EVEN') AS a,
    ROUND(n,(-1),'HALF_TO_EVEN') AS b,ROUND(n,1::INT,'HALF_TO_EVEN') AS c FROM scales""")
    c.execute("CREATE TABLE rounded_copy AS SELECT * FROM rounded")
    for kind, table in (("VIEW", "rounded"), ("TABLE", "rounded_copy")):
        c.execute(f"DESC {kind} {table}")
        desc = [row[1].replace(" ", "") for row in c.fetchall()]
        if desc != ["NUMBER(38,0)", "NUMBER(38,0)", "NUMBER(38,1)"]:
            raise AssertionError(desc)
        c.execute(f"SELECT * FROM {table} ORDER BY a")
        rows = c.fetchall()
        if rows != [
            (D(14), D(10), D("14.2")),
            (D(16), D(20), D("16.2")),
        ] or c.arrow_table.schema.types != [DEC(38, 0), DEC(38, 0), DEC(38, 1)]:
            raise AssertionError((table, rows))
    c.execute("CREATE TABLE samples (id BIGINT, n NUMBER(8,2))")
    c.execute("INSERT INTO samples VALUES (0,2.50),(1,-3.50),(2,2.51),(3,NULL)")
    c.execute(
        "SELECT ROUND(n,0,'HALF_TO_EVEN') AS e, ROUND(n,0,'HALF_AWAY_FROM_ZERO') AS a FROM samples ORDER BY id"
    )
    if c.fetchall() != [(D(2), D(3)), (D(-4), D(-4)), (D(3), D(3)), (None, None)]:
        raise AssertionError("rounding mode collision")
    c.execute("SELECT ROUND(n,NULL,'HALF_TO_EVEN') AS v FROM samples")
    if c.fetchall() != [(None,)] * 4:
        raise AssertionError("NULL scale")
    try:
        c.execute("SELECT ROUND(1::NUMBER(5,2)/id,NULL) AS v FROM samples")
    except lh.Error as exc:
        if exc.code != RANGE:
            raise
    else:
        raise AssertionError("hidden division by zero")
    c.execute("ALTER SESSION SET TIMEZONE='America/New_York'")
    c.execute("CREATE TABLE dates_in(id BIGINT, txt VARCHAR)")
    c.execute(
        "INSERT INTO dates_in VALUES (1,'2024-02-29 12:34:56'),(2,'bad'),(3,NULL)"
    )
    c.execute(
        "CREATE VIEW dates_v AS SELECT id, TRY_TO_TIMESTAMP_NTZ(txt) AS v, id>0 AS ok FROM dates_in"
    )
    c.execute("DESC VIEW dates_v")
    desc = c.fetchall()
    if len(desc) != 3 or desc[1][1] != "TIMESTAMP_NTZ" or desc[2][0] != "OK":
        raise AssertionError(desc)
    c.execute(
        "CREATE TABLE dates_out AS SELECT id,TRY_CAST(txt AS TIMESTAMP_NTZ) AS v FROM dates_in"
    )
    for table in ("dates_v", "dates_out"):
        c.execute(f"SELECT v FROM {table} ORDER BY id")
        values = c.fetchall()
        if values != [
            (dt(2024, 2, 29, 12, 34, 56),),
            (None,),
            (None,),
        ] or c.arrow_table.schema.types != [TS]:
            raise AssertionError((table, values))
    c.execute(
        """INSERT INTO dates_in VALUES (4,'31536000000'),(5,'31536000000000'),(6,'31536000000000000')"""
    )
    c.execute("SELECT v FROM dates_v WHERE id>=4 ORDER BY id")
    if c.fetchall() != [(dt(1971, 1, 1),)] * 3:
        raise AssertionError("epoch unit boundaries in non-UTC session")
    c.execute("ALTER SESSION SET TIMEZONE='UTC'")
    for suffix in ("", " WHERE FALSE", " LIMIT 0"):
        c.execute("SELECT ROUND(n,id,'HALF_TO_EVEN') AS e FROM samples" + suffix)
        rows = c.fetchall()
        expected_rows = [] if suffix else [(D("2.00"),), (D("-3.50"),), (D("2.51"),), (None,)]
        if sorted(rows, key=str) != sorted(expected_rows, key=str) or c.arrow_table.schema.types != [DEC(38, 2)]:
            raise AssertionError((suffix, rows, c.arrow_table.schema))
    c.execute("""CREATE VIEW shapes AS SELECT n+n AS a,n-n AS b,n/n AS c,
    ROUND(n) AS d, ROUND(n,-1,'HALF_TO_EVEN') AS e,ROUND(n,NULL::INT) AS f,
    TIMESTAMPADD(minute,1,DATE '2024-01-01') AS t FROM samples""")
    expected = (
        ["NUMBER(9,2)", "NUMBER(9,2)", "NUMBER(16,8)"]
        + ["NUMBER(38,0)"] * 3
        + ["TIMESTAMP_NTZ"]
    )
    for sql in (
        "DESC VIEW shapes",
        "CREATE TABLE copies AS SELECT * FROM shapes",
        "DESC TABLE copies",
    ):
        c.execute(sql)
        if sql.startswith("DESC"):
            actual = [row[1].replace(" ", "") for row in c.fetchall()]
            if actual != expected:
                raise AssertionError((sql, actual))
    print("PASS round columns, empty results and arithmetic metadata", flush=True)


def run(port):
    token = admin_token(port)
    with lh.connect(f"http://localhost:{port}", token=token) as conn:
        c = conn.cursor()
        for sql in [
            "CREATE WAREHOUSE WH",
            "USE WAREHOUSE WH",
            "CREATE DATABASE GD",
            "CREATE SCHEMA GD.S",
            "USE SCHEMA GD.S",
            "ALTER SESSION SET USE_CACHED_RESULT=FALSE",
        ]:
            c.execute(sql)
        misses = gap(c)
        boundaries(c)
        nullability(c)
        dynamic_round(c)
        integer_round(c)
        integer_aliases(c)
        wide_integers(c)
        integer_profile(c)
        integer_storage(c)
        dst(c)
        dbt(port)
        for kind in ("table", "view"):
            c.execute(f"DESC {kind} typed_{kind}")
            types = [r[1].replace(" ", "") for r in c.fetchall()]
            if types != LOGICAL:
                raise AssertionError((kind, types))
        engine = create_engine(
            f"shirokumalh://127.0.0.1:{port}/GD/S?protocol=http",
            connect_args={"token": token},
        )
        try:
            with engine.connect() as sa:
                sa.exec_driver_sql("USE WAREHOUSE WH")
                sa.exec_driver_sql("USE SCHEMA GD.S")
                for sql in [
                    QUERY,
                    "SELECT * FROM typed_view",
                    "SELECT * FROM typed_table",
                    "SELECT l.id,l.a,l.b,l.t,l.n,l.z,l.local_at,l.tie,l.absent,l.parsed_at FROM typed_table l JOIN typed_view r ON l.id=r.id",
                ]:
                    c.execute(sql)
                    check(c.fetchall(), c.arrow_table.schema.types, sql)
                    result = sa.exec_driver_sql(sql)
                    desc = result.cursor.description
                    actual = [
                        col[1].replace(" ", "").replace("NUMERIC", "NUMBER")
                        for col in desc
                    ]
                    if actual != LOGICAL:
                        raise AssertionError((sql, actual))
                    types = [
                        DEC(col[4], col[5])
                        if col[1].startswith("NUMERIC")
                        else {"BIGINT": pa.int64(), "TIMESTAMP_NTZ": TS}[col[1]]
                        for col in desc
                    ]
                    check(
                        [tuple(row) for row in result.fetchall()],
                        types,
                        sql,
                    )
        finally:
            engine.dispose()
        if misses:
            raise AssertionError(misses)


if __name__ == "__main__":
    run(int(sys.argv[1]))
