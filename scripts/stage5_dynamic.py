"""Native Dynamic Tables: compare every column against raw-source reconstruction."""

import json
import sys
import time

import shirokumalh as lh
from stage3f_restart import admin_token
from stage3l_native import wait

DDL = "CREATE DYNAMIC TABLE GD.S.{} TARGET_LAG='1 MINUTE' WAREHOUSE=WH AS "
PARENT = """SELECT "CATEGORY", COUNT(*) AS "Row Count", SUM("Unit Price") AS "Total",
MIN("Unit Price") AS "floor""price", MAX("Unit Price") AS peak FROM GD.S.{} GROUP BY category"""
JOIN = """SELECT a."CATEGORY", COUNT(*) AS pairs, SUM(a."Total"-b."Total") AS "Net Value",
MAX(a.peak+b.peak) AS highest, MIN(a."floor""price"-b."floor""price") AS lowest
FROM GD.S.GROSS a JOIN GD.S.CREDITS b ON a.category=b.category GROUP BY a.category"""
READ = "SELECT * FROM mart ORDER BY category"
MODELS = [("GROSS", "ORDERS"), ("CREDITS", "REFUNDS")]


def rebuild(c):
    for target, source in MODELS:
        expected = c.execute(PARENT.format(source) + " ORDER BY category").fetchall()
        wait(c, f"SELECT * FROM {target} ORDER BY category", expected)
    full = JOIN
    for target, source in MODELS:
        full = full.replace("GD.S." + target, "(" + PARENT.format(source) + ")")
    return c.execute(full + " ORDER BY a.category").fetchall()


def verify(c, before):
    expected = rebuild(c)
    end = time.monotonic() + 45
    while True:
        actual = c.execute(READ).fetchall()
        if actual == expected:
            break
        assert actual == before and time.monotonic() < end, (actual, before, expected)
        time.sleep(0.2)
    for stream in (
        "gross_lh_changes",
        "credits_lh_changes",
        "mart_lh_left",
        "mart_lh_right",
    ):
        wait(c, "SELECT COUNT(*) FROM " + stream, [(0,)])
    print("FULL MATCH", actual, flush=True)
    return expected


def run(port, phase):
    with lh.connect(f"http://localhost:{port}", token=admin_token(port)) as conn:
        c = conn.cursor()
        if phase == "start":
            for sql in (
                "CREATE WAREHOUSE WH",
                "USE WAREHOUSE WH",
                "CREATE DATABASE GD",
                "CREATE SCHEMA GD.S",
                "USE SCHEMA GD.S",
            ):
                c.execute(sql)
            for target, source in MODELS:
                c.execute(
                    f'CREATE TABLE {source}(category VARCHAR,"Unit Price" BIGINT)'
                )
                values = (
                    "('A',100),('A',20),('B',90)"
                    if source == "ORDERS"
                    else "('A',1),('B',2)"
                )
                c.execute(f"INSERT INTO {source} VALUES " + values)
                c.execute(DDL.format(target) + PARENT.format(source))
            c.execute(DDL.format("MART") + JOIN)
            initial = verify(c, [])
            c.execute("ALTER TASK GD.S.LH_DT_CREDITS SUSPEND")
            c.execute("DELETE FROM refunds WHERE category='B'")
            c.execute("""UPDATE orders SET "Unit Price"=40 WHERE "Unit Price"=20""")
            wait(c, "SELECT \"Total\" FROM gross WHERE category='A'", [(140,)])
            end = time.monotonic() + 25
            while True:
                assert c.execute(READ).fetchall() == initial
                if ("LH_DT_MART", "SKIPPED") in c.execute(
                    "SELECT NAME,STATE FROM TABLE(INFORMATION_SCHEMA.TASK_HISTORY())"
                ).fetchall():
                    break
                assert time.monotonic() < end
                time.sleep(0.2)
            c.execute("ALTER TASK GD.S.LH_DT_MART SUSPEND")
            c.execute("ALTER TASK GD.S.LH_DT_CREDITS RESUME")
            wait(c, "SELECT COUNT(*) FROM credits", [(1,)])
            assert c.execute(READ).fetchall() == initial
            print("PARENTS READY", flush=True)
            return
        c.execute("USE WAREHOUSE WH")
        c.execute("USE SCHEMA GD.S")
        initial = [("A", 1, 119, 101, 19), ("B", 1, 88, 92, 88)]
        assert c.execute(READ).fetchall() == initial
        rows = c.execute("SHOW DYNAMIC TABLES").fetchall()
        policy = {r[0]: r[-5:-2] for r in rows}
        assert policy["LH_DT_MART"] == (
            "FULL",
            "INCREMENTAL",
            "UNION_OF_PARENT_STREAM_KEYS",
        )
        assert policy["LH_DT_GROSS"] == ("FULL", "INCREMENTAL", "DISTINCT_STREAM_KEYS")
        lineage = {r[0]: json.loads(r[-1]) for r in rows}
        assert lineage["LH_DT_MART"]["Net Value"] == [
            'GD.S.GROSS."Total"',
            'GD.S.CREDITS."Total"',
            "GD.S.GROSS.CATEGORY",
            "GD.S.CREDITS.CATEGORY",
        ]
        assert lineage["LH_DT_GROSS"]["Total"][0] == 'GD.S.ORDERS."Unit Price"'
        c.execute("ALTER TASK GD.S.LH_DT_MART RESUME")
        actual = verify(c, initial)
        for change in (
            "INSERT INTO refunds VALUES ('B',5)",
            "UPDATE refunds SET \"Unit Price\"=NULL WHERE category='A'",
            "DELETE FROM orders WHERE category='B'",
        ):
            c.execute(change)
            actual = verify(c, actual)
        print("MATCH 5-03", flush=True)


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("assertions required")
    run(int(sys.argv[1]), sys.argv[2])
