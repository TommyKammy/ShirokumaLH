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
    # All fixture ids are non-NULL. Reverse CASE to keep the ordinary
    # HashJoin as a control on the same snapshot.
    plain = f"SELECT CASE WHEN id>={hot} THEN 1+(id-{hot})%{keys} ELSE 0 END AS k FROM mart_sales"
    groups = f"SELECT k, COUNT(*) AS qty FROM ({fact}) f GROUP BY k"
    dim = f"SELECT id AS k,units AS wt FROM mart_sales WHERE id<={keys}"
    # The hot key is known in this fixture. Combine only its rows and keep
    # all cold-key multiplicities, without a million-entry grouping table.
    split = f"""SELECT CAST(0 AS BIGINT) AS k, COUNT(*) AS qty FROM mart_sales WHERE id<{hot}
        UNION ALL SELECT 1+(id-{hot})%{keys} AS k, CAST(1 AS BIGINT) AS qty
        FROM mart_sales WHERE id>={hot}"""
    # The shifted-key workload also executes checked addition. Its time
    # is not an A/B measurement. Use examples/group_memory for identical SQL.
    high = n // 20
    return {
        "plain": f"SELECT d.wt, COUNT(*) FROM ({dim}) d JOIN ({plain}) f ON d.k=f.k GROUP BY d.wt",
        "shifted_bigint": f"""SELECT COUNT(*),SUM(qty),MIN(qty),MAX(qty) FROM
            (SELECT 1+id%{high} AS k,COUNT(*) AS qty FROM mart_sales GROUP BY 1+id%{high}) g""",
        "hundred_per_key": f"""SELECT COUNT(*),SUM(qty),MIN(qty),MAX(qty) FROM
            (SELECT id%{keys} AS k,COUNT(*) AS qty FROM mart_sales GROUP BY id%{keys}) g""",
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
    if label in ("cardinality", "shifted_bigint"):
        assert rows == [(n // 20, n, 20, 20)], rows
    elif label == "hundred_per_key":
        assert rows == [(keys, n, 100, 100)], rows
    elif label == "skew":
        assert rows == [(keys + 1, n, keys + 1)], rows
    else:
        # keys 1..K each occur 20 times, plus the hot key 0.
        expected = [
            (i + 1, 20 * ((keys + 7 - i) // 7 - int(i == 0)) + int(i == 0) * n * 4 // 5)
            for i in range(7)
        ]
        assert sorted(rows) == expected, (rows, expected)


def ranges(n):
    edge = min(5000, n // 200)
    for label, key, value in [
        ("full", "ABS(id)", "id"),
        ("narrow", "id", "id"),
        ("wide", "id", "id,units"),
    ]:
        yield (
            label,
            f"""SELECT {value} FROM mart_sales
            WHERE {key}<{edge} OR {key}>={n - edge}""",
        )


def range_checks(c, n, phase):
    # Compare both ends of the table, including multiplicity, in bounded memory.
    edge = min(5000, n // 200)
    for label, sql in ranges(n):
        phase(label)
        seen = bytearray(2 * edge)
        start = time.perf_counter()
        c.execute(sql)
        while rows := c.fetchmany(4096):
            for row in rows:
                key = row[0]
                assert 0 <= key < edge or n - edge <= key < n
                if label == "wide":
                    assert row[1] == key % 7 + 1
                pos = key if key < edge else key - n + 2 * edge
                assert not seen[pos]
                seen[pos] = 1
        assert all(seen)
        print(
            "RANGE", label, len(seen), round(time.perf_counter() - start, 3), flush=True
        )


def analytical(c, n, pid, engine, phase):
    queries = sqls(n)
    labels = ["direct", "rollup", "split", "plain"]
    sequence = [
        "cardinality",
        "shifted_bigint",
        "shifted_bigint",
        "cardinality",
        "hundred_per_key",
        "skew",
    ]
    for i in range(len(labels)):
        sequence.extend(labels[i:] + labels[:i])
    for label in sequence:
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
        if label == "direct":
            # Batch boundaries depend on physical files. Cold rows are
            # distinct within each batch in this fixture. A small run can
            # consist entirely of mixed batches.
            outputs = [r for op, r, _ in plan if op == "HashJoinExec"]
            assert len(outputs) == 1 and n // 5 < outputs[0] <= n, plan
            if n == 100000000 and int(os.getenv("LH_PARTS", "200")) == 200:
                assert outputs[0] < n // 4, plan
        elif label in labels:
            cardinality = {
                "plain": n,
                "rollup": n // 100 + 1,
                "split": n // 5 + 1,
            }[label]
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
            range_checks(c, n, phase)
            if rounds:
                phase("warmup")
                concurrent(port, origin, token, c, n, rounds, pid, engine, phase)


if __name__ == "__main__":
    run(int(sys.argv[1]), sys.argv[2], sys.argv[3], int(sys.argv[4]))
