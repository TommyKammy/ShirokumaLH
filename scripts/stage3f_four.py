"""Four or eight native transactions and three readers of a disposable local mart."""

import json
import runpy
import sys
import threading
import time
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
from pathlib import Path

import bi_e2e as bi
import shirokumalh as lh
from stage3f_contention import ANALYSIS, category_totals, check_keys, validate_read
from stage3f_dashboard import reference, setup_dimension, verify
from stage3f_mart import read_token, saved_chart
from stage3f_million import load_sales
from stage3f_restart import admin_token


def run(port, output, width=4):
    local_api = runpy.run_path(str(Path(__file__).with_name("stage3f-native.py")))[
        "local_api"
    ]
    origin = f"http://localhost:{port}"
    count = 10_000_000
    db, wh = "FOUR_DB", "FOUR_WH"
    changes = Counter()
    results = []
    token = admin_token(port)
    with ExitStack() as stack:

        def cursor(auth):
            return stack.enter_context(lh.connect(origin, token=auth)).cursor()

        cur = cursor(token)
        for sql in (
            "CREATE WAREHOUSE FOUR_WH",
            "CREATE DATABASE FOUR_DB",
            "CREATE SCHEMA FOUR_DB.S",
            "USE WAREHOUSE FOUR_WH",
            "USE SCHEMA FOUR_DB.S",
        ):
            cur.execute(sql)
        seconds = load_sales(cur, 24, count)
        setup_dimension(cur)
        initial = reference(0, count)[1]
        pat = stack.enter_context(read_token(port, cur, db, wh, local_api, token))
        parts = db, "S", "MART_SALES"
        fields = {"ID", "SOLD_MONTH", "CATEGORY", "UNITS", "NET_SALES"}
        api, cid, profile, other = stack.enter_context(
            saved_chart(origin, pat, parts, fields, "ID", second_user=True)
        )
        context = api.get_chart(cid)["query_context"]

        def chart(client, index):
            answer = client.post_chart_data(
                context, force=True, where=f"ID < {count + index + 1}"
            )
            assert (
                not answer.get("is_cached")
                and bi.qualified_sql(parts) in answer["query"]
            )
            return bi.chart_aggregate(answer, profile)

        writers = [cursor(admin_token(port)) for _ in range(width)]
        analyst = cursor(admin_token(port))
        for c in [*writers, analyst]:
            c.execute("USE WAREHOUSE FOUR_WH")
            c.execute("USE SCHEMA FOUR_DB.S")
            c.execute("ALTER SESSION SET USE_CACHED_RESULT = FALSE")
        assert chart(api, 0) == chart(other, 1) == initial
        pool = stack.enter_context(ThreadPoolExecutor(width + 3))
        for turn in range(4):
            # Same physical file in odd rounds, distinct files in even rounds.
            keys = [i + 1 + (0 if turn % 2 else 50000 * i) for i in range(width)]
            deltas = {str(i): Counter({k: 100 * (2**i)}) for i, k in enumerate(keys)}
            for i, c in enumerate(writers):
                c.execute("BEGIN")
                c.execute(
                    f"UPDATE mart_sales SET net_sales=net_sales+{2**i} WHERE id={keys[i]}"
                )
            barrier = threading.Barrier(width + 3, timeout=30)

            def timed(fn, *args, barrier=barrier):
                barrier.wait()
                start = time.perf_counter()
                value = fn(*args)
                return start, time.perf_counter(), value

            def commit(c):
                c.execute("COMMIT")
                return "ok"

            def analyze():
                return analyst.execute(ANALYSIS).fetchall()

            idx = turn * 4 + 2
            jobs = [pool.submit(timed, commit, c) for c in writers]
            jobs.extend(
                [
                    pool.submit(timed, chart, api, idx),
                    pool.submit(timed, chart, other, idx + 1),
                    pool.submit(timed, analyze),
                ]
            )
            calls = [j.result() for j in jobs]
            overlap = min(t[1] for t in calls) - max(t[0] for t in calls)
            assert overlap > 0
            sample = {str(i): calls[i][2] for i in range(width)}
            sample.update(
                layout="same" if turn % 2 else "separate",
                overlap_ms=round(overlap * 1000, 2),
                ms=[round((end - start) * 1000, 2) for start, end, _ in calls],
            )
            validate_read(
                initial,
                changes,
                deltas,
                sample,
                *[v for _, _, v in calls[width:]],
                count,
            )
            for delta in deltas.values():
                changes.update(delta)
            check_keys(cur, tuple(sorted(changes)), changes)
            assert (
                chart(api, idx + 2)
                == chart(other, idx + 3)
                == category_totals(initial, changes)
            )
            verify(analyze(), reference(0, count, changes)[0])
            results.append(sample)
            print(sample, flush=True)
        assert cur.execute(
            "SELECT COUNT(*), COUNT(DISTINCT id) FROM mart_sales"
        ).fetchone() == (count, count)
        with output.open("x") as f:
            json.dump(
                {
                    "rows": count,
                    "load": seconds,
                    "samples": results,
                    "final_cents": dict(changes),
                },
                f,
                indent=2,
            )


if __name__ == "__main__":
    run(int(sys.argv[1]), Path(sys.argv[2]), 8 if sys.argv[3:] == ["eight"] else 4)
