"""Single isolated Native stack. Timings include the client round trip."""

import os
import sys
import time

import shirokumalh as lh
from stage3f_restart import admin_token
from stage3i import load
from stage3j_concurrent import concurrent
from stage3j_pressure import pressure
from stage3j_scan import monitor, stats


def sqls(n):
    hot, keys = n * 4 // 5, n // 100
    fact = f"""SELECT CASE WHEN id<{hot} THEN 0 ELSE 1+(id-{hot})%{keys} END AS k FROM mart_sales"""
    groups = f"SELECT k, COUNT(*) AS qty FROM ({fact}) f GROUP BY k"
    dim = f"SELECT id AS k,units AS wt FROM mart_sales WHERE id<={keys}"
    # The hot key is known in this fixture. Combine only its rows and keep
    # all cold-key multiplicities, without a million-entry grouping table.
    split = f"""SELECT CAST(0 AS BIGINT) AS k, COUNT(*) AS qty FROM mart_sales WHERE id<{hot}
        UNION ALL SELECT 1+(id-{hot})%{keys} AS k, CAST(1 AS BIGINT) AS qty
        FROM mart_sales WHERE id>={hot}"""
    high = n // 20
    return {
        "cardinality": f"""SELECT COUNT(*),SUM(qty),MIN(qty),MAX(qty) FROM
            (SELECT id%{high} AS k,COUNT(*) AS qty FROM mart_sales GROUP BY id%{high}) g""",
        "skew": f"""SELECT COUNT(*), SUM(qty), SUM(CASE WHEN k=0 AND qty={hot}
              OR k BETWEEN 1 AND {keys} AND qty=20 THEN 1 ELSE 0 END) FROM ({groups}) g""",
        "direct": f"""SELECT d.wt, COUNT(*) FROM ({dim}) d JOIN ({fact}) f ON d.k=f.k GROUP BY d.wt""",
        "split": f"""SELECT d.wt, SUM(f.qty) FROM ({dim}) d JOIN ({split}) f ON d.k=f.k GROUP BY d.wt""",
        "rollup": f"""SELECT d.wt, SUM(f.qty) FROM ({dim}) d JOIN ({groups}) f ON d.k=f.k GROUP BY d.wt""",
    }


def check(label, n, rows):
    assert n >= 1000 and n % 100 == 0
    keys = n // 100
    if label == "cardinality":
        assert rows == [(n // 20, n, 20, 20)], rows
    elif label == "skew":
        assert rows == [(keys + 1, n, keys + 1)], rows
    else:
        # keys 1..K each occur 20 times, plus the hot key 0.
        expected = [
            (i + 1, 20 * ((keys + 7 - i) // 7 - int(i == 0)) + int(i == 0) * n * 4 // 5)
            for i in range(7)
        ]
        assert sorted(rows) == expected, (rows, expected)


def analytical(c, n, pid, engine, phase):
    queries = sqls(n)
    labels = ["direct", "rollup", "split"]
    for label in [
        "cardinality",
        "skew",
        *labels,
        *labels[1:],
        labels[0],
        labels[2],
        *labels[:2],
    ]:
        phase(label)
        sql = queries[label]
        stats(engine, True)
        print("START", label, flush=True)
        with monitor(pid) as rss:
            t = time.perf_counter()
            rows = c.execute(sql).fetchall()
            duration = time.perf_counter() - t
        usage = stats(engine)
        check(label, n, rows)
        plan = c.execute(
            f"""SELECT operator_type,output_rows,spill_bytes FROM TABLE(GET_QUERY_OPERATOR_STATS('{c.query_id}'))"""
        ).fetchall()
        if label in labels:
            cardinality = {"direct": n, "rollup": n // 100 + 1, "split": n // 5 + 1}[
                label
            ]
            assert [r for op, r, _ in plan if op == "HashJoinExec"] == [cardinality], (
                plan
            )
        assert usage["spill_files"] == usage["spill_used"] == 0
        print(
            "QUERY",
            label,
            round(duration, 3),
            round(max(rss) / 1024, 1),
            usage["memory_peak"],
            usage["spill_peak"],
            plan,
            flush=True,
        )


def run(port, pid, work, engine):
    if not __debug__:
        raise RuntimeError("assertions required")
    n = int(os.getenv("LH_FLOW_ROWS", "100000000"))
    parts = int(os.getenv("LH_PARTS", "200"))
    rounds = int(os.getenv("LH_ROUNDS", "20"))
    assert (
        1000 <= n <= 100000000
        and n % 100 == 0
        and 2 <= parts <= n // 100
        and rounds >= 0
    )
    assert stats(engine)["memory_limit"]
    origin = f"http://localhost:{port}"
    token = admin_token(port)
    with lh.connect(origin, token=token) as conn:
        c = conn.cursor()
        for sql in (
            "CREATE WAREHOUSE WH",
            "USE WAREHOUSE WH",
            "CREATE DATABASE GD",
            "CREATE SCHEMA GD.S",
            "USE SCHEMA GD.S",
            "ALTER SESSION SET USE_CACHED_RESULT=FALSE",
        ):
            c.execute(sql)
        with pressure(work, pid, engine) as phase:
            phase("load")
            load(c, n, parts)
            analytical(c, n, pid, engine, phase)
            if rounds:
                phase("warmup")
                concurrent(port, origin, token, c, n, rounds, pid, engine, phase)


if __name__ == "__main__":
    run(int(sys.argv[1]), sys.argv[2], sys.argv[3], int(sys.argv[4]))
