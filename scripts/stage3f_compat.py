"""Run the original 78 expressions through the local native SQL API."""

import json
import sys
from pathlib import Path

import shirokumalh as lh
from stage3f_restart import admin_token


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
                    dict(sql=sql, value=rows, type=str(cur.description[0][1]))
                )
            except lh.Error as e:
                results.append(dict(sql=sql, error=e.code, message=str(e)[:220]))
    dest.write_text(json.dumps(results, default=str, indent=2))


if __name__ == "__main__":
    measure(int(sys.argv[1]), Path(sys.argv[2]))
