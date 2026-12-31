"""Native two-parent refresh across a stopped child and hard restart."""

import json
import sys
import time

import shirokumalh as lh
from stage3f_restart import admin_token
from stage3l_native import wait

JOIN = """CREATE DYNAMIC TABLE GD.S.MART_SALES TARGET_LAG='1 MINUTE' WAREHOUSE=WH AS
SELECT a.category,COUNT(*) AS lines,SUM(a.net-b.net) AS net FROM GD.S.GROSS a
JOIN GD.S.RETURNS_DT b ON a.category=b.category GROUP BY a.category"""
PARENT = """CREATE DYNAMIC TABLE GD.S.{target} TARGET_LAG='1 MINUTE' WAREHOUSE=WH AS
SELECT category,COUNT(*) AS lines,SUM(cents) AS net FROM GD.S.{source} GROUP BY category"""


QUERY = "SELECT category,net FROM mart_sales ORDER BY category"
INITIAL = [("A", 99), ("B", 88)]


def wait_publication(c, before, after):
    end = time.monotonic() + 30
    while True:
        rows = c.execute(QUERY).fetchall()
        if rows == after:
            return
        assert rows == before, ("partial publication", rows)
        assert time.monotonic() < end, rows
        time.sleep(0.1)


def run(port, phase):
    phase, _, variant = phase.partition("-")
    fn = {"": "SUM", "peak": "MAX", "floor": "MIN"}[variant]
    with lh.connect(f"http://localhost:{port}", token=admin_token(port)) as conn:
        c = conn.cursor()
        if phase == "start":
            for sql in (
                "CREATE WAREHOUSE WH",
                "USE WAREHOUSE WH",
                "CREATE DATABASE GD",
                "CREATE SCHEMA GD.S",
                "USE SCHEMA GD.S",
                "CREATE TABLE orders(category VARCHAR,cents BIGINT)",
                "CREATE TABLE refunds(category VARCHAR,cents BIGINT)",
                "INSERT INTO orders VALUES('A',100),('B',90)",
                "INSERT INTO refunds VALUES('A',1),('B',2)",
                PARENT.format(target="GROSS", source="ORDERS"),
                PARENT.format(target="RETURNS_DT", source="REFUNDS").replace(
                    "SUM(", fn + "("
                ),
                JOIN,
            ):
                c.execute(sql)
            wait(
                c,
                "SELECT category,net FROM mart_sales ORDER BY category",
                [("A", 99), ("B", 88)],
            )
            c.execute("ALTER TASK GD.S.LH_DT_RETURNS_DT SUSPEND")
            c.execute("DELETE FROM refunds WHERE category='B'")
            c.execute("INSERT INTO orders VALUES('A',20)")
            wait(c, "SELECT net FROM gross WHERE category='A'", [(120,)])
            try:
                c.execute(JOIN.replace("MART_SALES", "BLOCKED"))
            except lh.Error as exc:
                assert exc.code == "COMMIT_CONFLICT", exc
            else:
                raise AssertionError("materialized a stale parent pair")
            history = "SELECT NAME,STATE FROM TABLE(INFORMATION_SCHEMA.TASK_HISTORY())"
            start = time.monotonic()
            while True:
                wait_rows = c.execute(history).fetchall()
                assert c.execute(QUERY).fetchall() == INITIAL, wait_rows
                if (
                    time.monotonic() - start > 3
                    and ("LH_DT_MART_SALES", "SKIPPED") in wait_rows
                ):
                    break
                assert time.monotonic() - start < 15, wait_rows
                time.sleep(0.2)
            c.execute("ALTER TASK GD.S.LH_DT_MART_SALES SUSPEND")
            c.execute("ALTER TASK GD.S.LH_DT_RETURNS_DT RESUME")
            wait(c, "SELECT COUNT(*) FROM returns_dt", [(1,)])
            print("parents committed", flush=True)
            return
        c.execute("USE WAREHOUSE WH")
        c.execute("USE SCHEMA GD.S")
        rows = c.execute("SHOW DYNAMIC TABLES").fetchall()
        assert set(
            json.loads(next(r[-1] for r in rows if r[0] == "LH_DT_MART_SALES"))["NET"]
        ) == {
            "GD.S.GROSS.NET",
            "GD.S.RETURNS_DT.NET",
            "GD.S.GROSS.CATEGORY",
            "GD.S.RETURNS_DT.CATEGORY",
        }
        assert c.execute(QUERY).fetchall() == INITIAL
        c.execute("ALTER TASK GD.S.LH_DT_MART_SALES RESUME")
        updated = [("A", 119)]
        wait_publication(c, INITIAL, updated)
        c.execute("INSERT INTO refunds VALUES('A',3),('B',5)")
        result = [("A", {"SUM": 116, "MAX": 117, "MIN": 119}[fn]), ("B", 85)]
        wait_publication(c, updated, result)
        if variant:
            extreme = 3 if fn == "MAX" else 1
            c.execute(f"DELETE FROM refunds WHERE category='A' AND cents={extreme}")
            reduced = [("A", 119 if fn == "MAX" else 117), ("B", 85)]
            wait_publication(c, result, reduced)
            c.execute("UPDATE refunds SET cents=NULL WHERE category='A'")
            wait_publication(c, reduced, [("A", None), ("B", 85)])
        for side in ("left", "right"):
            wait(c, "SELECT COUNT(*) FROM mart_sales_lh_" + side, [(0,)])
        print("MATCH chain", flush=True)


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("assertions required")
    run(int(sys.argv[1]), sys.argv[2])
