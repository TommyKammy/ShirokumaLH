"""Local DISTINCT workload. Enable via LH_EXTREME=1 --type-perf."""

import json
import os
import runpy
import statistics
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from decimal import Decimal
from pathlib import Path

import bi_e2e as bi
from stage3f_dashboard import reference
from stage3f_mart import read_token, saved_chart
from stage3f_million import load_sales
from stage3f_restart import admin_token


def query(cur, col, iteration, grouped=False):
    groups = 1000 if grouped else 1
    key = "id%1000" if grouped else str(iteration)
    sql = f"""SELECT {key} AS bucket, COUNT(*), COUNT(DISTINCT {col}),
         SUM(DISTINCT {col}), AVG(DISTINCT {col}), {iteration} AS marker
         FROM mart_sales"""
    if grouped:
        sql += " GROUP BY id%1000 ORDER BY 1"
    rows = cur.execute(sql).fetchall()
    assert len(rows) == groups
    for i, (k, n, count, total, avg, marker) in enumerate(rows):
        assert k == (i if grouped else iteration) and marker == iteration
        assert n == 10_000_000 // groups and type(count) is int
        assert type(total) is Decimal and type(avg) is Decimal
        size = 100_000 // groups
        if col == "wide_n":
            assert (count, total, avg) == (2 * size, 0, 0)
        else:
            mean = Decimal(2 * i + 100_000 - groups) * 19997 / 2
            assert (count, total, avg) == (size, mean * size, mean)


def measure(cur, port, output, result, rss, process):
    cur.execute("ALTER SESSION SET USE_CACHED_RESULT = FALSE")
    result["load_seconds"] = load_sales(cur, 24, 10_000_000, 100_000, extreme=True)
    bounds = cur.execute("SELECT MIN(wide_n),MAX(wide_n) FROM mart_sales").fetchone()
    limit = 10**37 + 99_999
    assert tuple(bounds) == (-limit, limit), bounds
    result["wide_bounds"] = [str(x) for x in bounds]
    for col in ("sparse_n", "wide_n"):
        for grouped in (False, True):
            times, peaks = [], []
            for i in range(4):
                pos = len(rss)
                start = time.perf_counter()
                query(cur, col, i, grouped)
                if i:
                    times.append(round(time.perf_counter() - start, 4))
                    peaks.append(max(rss[pos:] + [process.memory_info().rss]))
            name = col + ("_1000" if grouped else "_all")
            result[name] = {
                "seconds": times,
                "median": statistics.median(times),
                "peak_mib": round(max(peaks) / 2**20, 1),
            }
            print(name, result[name], flush=True)
    if os.getenv("LH_EXTREME_BI") == "1":
        result["parallel"] = concurrent(cur, port, rss)
    result["complete"] = True
    with output.open("x") as f:
        json.dump(result, f, indent=2)


def concurrent(cur, port, rss):
    local_api = runpy.run_path(str(Path(__file__).with_name("stage3f-native.py")))[
        "local_api"
    ]
    origin = f"http://localhost:{port}"
    parts = ("PERF_DB", "S", "MART_SALES")
    fields = {
        "ID",
        "SOLD_MONTH",
        "CATEGORY",
        "UNITS",
        "NET_SALES",
        "SPARSE_N",
        "WIDE_N",
    }
    expected = reference(0, 10_000_000)[1]
    with (
        read_token(port, cur, parts[0], "PERF_WH", local_api, admin_token(port)) as pat,
        saved_chart(origin, pat, parts, fields, "ID", second_user=True) as (
            api,
            cid,
            profile,
            other,
        ),
        ThreadPoolExecutor(3) as pool,
    ):
        context = api.get_chart(cid)["query_context"]
        results = []
        for turn in range(3):
            barrier = threading.Barrier(3, timeout=30)

            def run(client, turn=turn, barrier=barrier):
                barrier.wait()
                start = time.perf_counter()
                if client is None:
                    query(cur, "wide_n", turn + 10, True)
                else:
                    answer = client.post_chart_data(
                        context,
                        force=True,
                        where=f"ID < {10000001 + 2 * turn + int(client is other)}",
                    )
                    assert (
                        not answer.get("is_cached")
                        and bi.qualified_sql(parts) in answer["query"]
                    )
                    assert bi.chart_aggregate(answer, profile) == expected
                return start, time.perf_counter()

            pos = len(rss)
            spans = list(pool.map(run, [None, api, other]))
            overlap = min(b for _, b in spans) - max(a for a, _ in spans)
            assert overlap > 0
            results.append(
                {
                    "python_bi1_bi2_s": [round(b - a, 4) for a, b in spans],
                    "overlap_s": round(overlap, 4),
                    "peak_mib": round(max(rss[pos:]) / 2**20, 1),
                }
            )
            print(results[-1], flush=True)
        return results
