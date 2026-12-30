"""Exercise Native SQL dynamic tables without a Python scheduler."""

import json
import sys
import time

import shirokumalh as lh
from stage3f_restart import admin_token


def wait(c, sql, expected):
    end = time.monotonic() + 30
    while True:
        rows = c.execute(sql).fetchall()
        if rows == expected:
            return
        if time.monotonic() > end:
            raise AssertionError(
                (
                    rows,
                    c.execute("SHOW DYNAMIC TABLES").fetchall(),
                    c.execute(
                        "SELECT NAME,STATE,ERROR_CODE FROM TABLE(INFORMATION_SCHEMA.TASK_HISTORY())"
                    ).fetchall(),
                )
            )
        time.sleep(0.25)


def run(port):
    origin = f"http://localhost:{port}"
    token = admin_token(port)
    with lh.connect(origin, token=token) as conn:
        c = conn.cursor()
        for sql in (
            "CREATE WAREHOUSE wh",
            "USE WAREHOUSE wh",
            "CREATE DATABASE gd",
            "CREATE SCHEMA gd.s",
            "USE SCHEMA gd.s",
            "CREATE TABLE orders(id BIGINT,cents BIGINT)",
            "INSERT INTO orders VALUES(1,7),(2,11)",
            "CREATE TABLE totals(untouched BIGINT)",
            "CREATE TASK LH_DT_FAKE WAREHOUSE=WH AS INSERT INTO orders VALUES(3,99)",
        ):
            c.execute(sql)
        ddl = "CREATE DYNAMIC TABLE GD.S.TOTALS TARGET_LAG='1 MINUTE' WAREHOUSE=WH AS SELECT id,COUNT(*) AS lines,SUM(cents) AS net FROM GD.S.ORDERS GROUP BY id"
        for rejected in ("ALTER DYNAMIC TABLE GD.S.FAKE REFRESH", ddl):
            try:
                c.execute(rejected)
            except lh.Error as e:
                print("rejected", e.code, flush=True)
            else:
                raise AssertionError(rejected)
        assert c.execute("SELECT untouched FROM totals").fetchall() == []
        c.execute("DROP TABLE totals")
        c.execute(ddl)
        rows = c.execute("SHOW DYNAMIC TABLES").fetchall()
        assert len(rows) == 1 and rows[0][0] == "LH_DT_TOTALS", rows
        c.execute(
            ddl.replace("GD.S.TOTALS", "GD.S.ROLLUP")
            .replace("GD.S.ORDERS", "GD.S.TOTALS")
            .replace("SUM(cents)", "SUM(net)")
        )

        edges = {
            r[-2]: json.loads(r[-1])
            for r in c.execute("SHOW DYNAMIC TABLES").fetchall()
        }
        assert edges["GD.S.TOTALS"]["NET"][0] == "GD.S.TOTALS.NET"
        assert edges["GD.S.ORDERS"]["NET"][0] == "GD.S.ORDERS.CENTS"
        c.execute("INSERT INTO orders VALUES(1,2)")
    with lh.connect(origin, token=admin_token(port)) as conn:
        c = conn.cursor()
        c.execute("USE WAREHOUSE wh")
        c.execute("USE SCHEMA gd.s")
        q = "SELECT * FROM totals ORDER BY id NULLS LAST"
        wait(c, q, [(1, 2, 9), (2, 1, 11)])
        wait(c, q.replace("totals", "rollup"), [(1, 1, 9), (2, 1, 11)])
        c.execute("DELETE FROM orders WHERE id=2")
        c.execute("UPDATE orders SET id=NULL WHERE cents=2")
        c.execute("ALTER DYNAMIC TABLE GD.S.TOTALS REFRESH")
        wait(c, q, [(1, 1, 7), (None, 1, 2)])
        wait(c, q.replace("totals", "rollup"), [(1, 1, 7), (None, 1, 2)])
        wait(c, "SELECT COUNT(*) FROM totals_lh_changes", [(0,)])
        # Updating the first sort key can move it to the last file position.
        # No unchanged neighbor may appear in the net Stream interval.
        c.execute("CREATE TABLE ranked(id BIGINT)")
        c.execute("ALTER TABLE ranked CLUSTER BY (id)")
        c.execute("INSERT INTO ranked VALUES(1),(2),(3)")
        c.execute("CREATE STREAM moves ON TABLE ranked")
        c.execute("UPDATE ranked SET id=4 WHERE id=1")
        assert c.execute(
            "SELECT id,METADATA$ACTION FROM moves ORDER BY id"
        ).fetchall() == [(1, "DELETE"), (4, "INSERT")]
        print("OK SQL dynamic", c.execute("SHOW DYNAMIC TABLES").fetchall())


if __name__ == "__main__":
    run(int(sys.argv[1]))
