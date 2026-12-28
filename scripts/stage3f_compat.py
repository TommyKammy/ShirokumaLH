"""Run the original 78 expressions through the local native SQL API."""

import json
import sys
from pathlib import Path

import shirokumalh as lh
from stage3f_restart import admin_token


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
