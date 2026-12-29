"""Compare interrupted incremental dbt materializations with a clean build."""

import json
import sys

import shirokumalh as lh
from stage3f_flow import dbt_runner
from stage3f_history import extract, latest
from stage3f_million import load_sales
from stage3f_restart import admin_token, operation


def verify(cur, expected):
    rows = cur.execute(
        "SELECT sold_month,category,code,lines,net_sales FROM monthly"
    ).fetchall()
    direct = cur.execute(
        "SELECT f.sold_month,f.category,c.code,COUNT(*),SUM(f.net_sales) "
        "FROM mart_sales f JOIN category_map c ON f.category=c.category "
        "GROUP BY f.sold_month,f.category,c.code"
    ).fetchall()
    assert len({r[:2] for r in rows}) == len(rows) == expected
    assert sorted(rows) == sorted(direct)
    assert cur.execute("SELECT COUNT(*) FROM sales_delta").fetchone() == (0,)
    return sorted(rows)


def run(port, directory):
    token = admin_token(port)
    invoke, timings, dest, _, _ = dbt_runner(port, token, directory)
    with lh.connect(f"http://localhost:{port}", token=token) as conn:
        cur = conn.cursor()
        for sql in (
            "CREATE WAREHOUSE REBUILD_WH",
            "USE WAREHOUSE REBUILD_WH",
            "CREATE DATABASE REBUILD_DB",
            "CREATE SCHEMA REBUILD_DB.S",
            "USE SCHEMA REBUILD_DB.S",
        ):
            cur.execute(sql)
        count = 10_000_000
        load_sales(cur, 24, count)
        invoke("seed", "seed", 0, 1)
        all_keys = (
            "CREATE TABLE changed_groups AS SELECT DISTINCT 1 AS seq,"
            "sold_month,category FROM mart_sales"
        )
        cur.execute(all_keys)
        invoke("initial", "run", 0, 1)
        cur.execute("CREATE STREAM sales_delta ON TABLE mart_sales")
        previous = latest(cur)
        verify(cur, 120)
        for seq, stage, statements in [
            (
                2,
                "delta",
                [
                    "INSERT INTO mart_sales VALUES (10000000,DATE '2026-01-01','Books',1,12.34)",
                    "UPDATE mart_sales SET net_sales=net_sales+1 WHERE id=23",
                ],
            ),
            (
                3,
                "monthly",
                [
                    "DELETE FROM mart_sales WHERE id=10000000",
                    "DELETE FROM mart_sales WHERE id=0",
                ],
            ),
        ]:
            for sql in statements:
                cur.execute(sql)
            journal = dest / f"stream{seq}.json"
            current, groups = extract(cur, previous, seq, stream=True, journal=journal)
            assert current != previous and groups == 2
            assert extract(cur, previous, seq, stream=True, journal=journal) == (
                current,
                groups,
            )
            op = operation()
            invoke(
                stage + "_stop",
                "run",
                seq - 1,
                seq,
                op=op,
                interrupt=lambda: None,
                stage=stage,
            )
            published = latest(cur, "monthly")
            invoke(stage + "_resume", "run", seq - 1, seq, op=op)
            assert (latest(cur, "monthly") == published) == (stage == "monthly")
            invoke(stage + "_test", "test", seq - 1, seq)
            incremental = verify(cur, 121 if seq == 2 else 120)
            assert sum(r[3] for r in incremental) == count + (1 if seq == 2 else -1)
            assert latest(cur) == current
            print("OK", stage, seq, groups, len(incremental), flush=True)
            previous = current

        for table in ("monthly", "delta_months", "changed_groups"):
            cur.execute(f"DROP TABLE {table}")
        cur.execute(all_keys)
        invoke("rebuild", "run", 0, 1)
        invoke("rebuild_test", "test", 0, 1)
        assert incremental == verify(cur, 120)
        assert latest(cur) == previous
        print(
            "OK rebuild",
            len(incremental),
            sum(r[3] for r in incremental),
            json.dumps(timings),
        )


if __name__ == "__main__":
    run(int(sys.argv[1]), sys.argv[2])
