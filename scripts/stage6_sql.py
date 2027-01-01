# ruff: noqa: DTZ001 -- three-argument CONVERT_TIMEZONE returns NTZ.
"""Round 25, isolated Native only. Optional verified UCI Bike Sharing ZIP."""

import math
import sys
from datetime import datetime as dt

import shirokumalh as lh
from stage3f_restart import admin_token


def gap(c):
    quarter = math.pi * 6371 / 2
    cases = {
        "0,0,0,0": 0,
        "0,0,90,0": quarter,
        "0,0,0,-90": quarter,
        "0,0,-90,0": quarter,
        "0,0,0,180": 2 * quarter,
        "-90,0,90,0": 2 * quarter,
        "0,179,0,-179": quarter / 45,
        "0,-180,0,180": 0,
        "90,10,90,-50": 0,
        "45.5,2.3,45.5,2.3": 0,
        "40.7127,-74.0059,34.0500,-118.2500": 3936.385096389,
        "34.0500,-118.2500,40.7127,-74.0059": 3936.385096389,
        "0::DOUBLE,0,0,1::NUMBER(5,2)": quarter / 90,
        "NULL,0,0,0": None,
        "0,NULL,0,0": None,
        "0,0,CAST(NULL AS DOUBLE),0": None,
        "0,0,0,NULL": None,
    }
    for args, want in cases.items():
        got = c.execute(f"SELECT HAVERSINE({args}) AS km").fetchone()[0]
        if want is None:
            if got is not None:
                raise AssertionError((args, got))
        elif not isinstance(got, float) or not math.isclose(got, want, abs_tol=1e-8):
            raise AssertionError((args, got, want))
    c.execute("CREATE TABLE route(id BIGINT, lat DOUBLE)")
    c.execute("INSERT INTO route VALUES (1,90),(2,NULL),(3,0)")
    c.execute(
        "CREATE VIEW distances AS SELECT id,HAVERSINE(0,0,lat,0) AS km FROM route"
    )
    c.execute("CREATE TABLE copied AS SELECT * FROM distances")
    for table in ("distances", "copied"):
        rows = c.execute(f"SELECT km FROM {table} ORDER BY id").fetchall()
        if (
            len(rows) != 3
            or not math.isclose(rows[0][0], quarter)
            or rows[1:] != [(None,), (0.0,)]
        ):
            raise AssertionError(rows)
        if not c.arrow_table.schema[0].nullable or not c.description[0][6]:
            raise AssertionError(table)
    # UTC inputs are unambiguous on both sides of the clock change.
    transitions = [
        ("2024-03-10 06:59:59", dt(2024, 3, 10, 1, 59, 59)),
        ("2024-03-10 07:00:00", dt(2024, 3, 10, 3)),
        ("2024-11-03 05:30:00", dt(2024, 11, 3, 1, 30)),
        ("2024-11-03 06:30:00", dt(2024, 11, 3, 1, 30)),
    ]
    for utc, local in transitions:
        c.execute(
            f"SELECT CONVERT_TIMEZONE('UTC','America/New_York',TIMESTAMP '{utc}')"
        )
        if c.fetchone() != (local,):
            raise AssertionError(utc)
    print("GAP 25", len(cases) + len(transitions), "PASS + VIEW/CTAS")


if __name__ == "__main__":
    port = int(sys.argv[1])
    with lh.connect(f"http://localhost:{port}", token=admin_token(port)) as conn:
        cursor = conn.cursor()
        for sql in [
            "CREATE WAREHOUSE WH",
            "USE WAREHOUSE WH",
            "CREATE DATABASE GD",
            "CREATE SCHEMA GD.S",
            "USE SCHEMA GD.S",
            "ALTER SESSION SET USE_CACHED_RESULT=FALSE",
        ]:
            cursor.execute(sql)
        gap(cursor)
        if len(sys.argv) == 3:
            from stage6_bike import verify

            verify(cursor, sys.argv[2])
