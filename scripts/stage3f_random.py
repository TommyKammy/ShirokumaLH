"""Seeded decimal DISTINCT benchmark on local disposable sales data."""

import json
import os
import random
import statistics
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from decimal import Decimal

import shirokumalh as lh
from stage3f_million import load_sales
from stage3f_restart import admin_token


def measure(cur, port, output, result, rss, process):
    rng = random.Random(150)
    samples = [rng.randrange(10**36 + 1, 10**37 - 1) * 10 for _ in range(5000)]
    assert len(set(samples)) == 5000
    result["load_seconds"] = load_sales(
        cur, 24, 10_000_000, 100_000, random_values=samples
    )
    cur.execute("ALTER SESSION SET USE_CACHED_RESULT = FALSE")
    limit = max(samples) + 9
    assert tuple(
        cur.execute(
            "SELECT MIN(random_n),MAX(random_n),COUNT(*),COUNT(random_n),COUNT(sparse_n),MIN(id),MAX(id) FROM mart_sales"
        ).fetchone()
    ) == (1 - limit, limit, 10_000_000, 10_000_000, 10_000_000, 0, 9_999_999)
    assert cur.execute(
        "SELECT id, random_n FROM mart_sales WHERE id IN (0,50000,9999999) ORDER BY id"
    ).fetchall() == [
        (0, samples[0]),
        (50000, 1 - samples[0]),
        (9999999, 1 - samples[-1] - 9),
    ]
    cases = {}
    for col, expected in [
        ("sparse_n", (100000, 99999 * 19997 * 50000, Decimal("999840001.5"))),
        ("random_n", (100000, 50000, Decimal("0.5"))),
    ]:
        for idx, fn in enumerate(("COUNT", "SUM", "AVG", "triple")):
            names = ("COUNT", "SUM", "AVG") if idx == 3 else (fn,)
            select = ",".join(f"{f}(DISTINCT {col})" for f in names)
            cases[col + "_" + fn] = (select, expected if idx == 3 else (expected[idx],))

    def run(c, name, marker):
        select, expected = cases[name]
        start = time.perf_counter()
        row = c.execute(
            f"SELECT {select},{marker} AS marker FROM mart_sales"
        ).fetchone()
        elapsed = time.perf_counter() - start
        assert tuple(row) == (*expected, marker), (name, row, expected)
        assert all(
            type(x)
            is (int if i == 0 and name.endswith(("COUNT", "triple")) else Decimal)
            for i, x in enumerate(row[:-1])
        )
        return round(elapsed, 4)

    if os.getenv("LH_RANDOM_BI") == "1":
        result["bi"] = bi_readers(port, cur, run, rss)
        result["complete"] = True
        with output.open("x") as f:
            json.dump(result, f, indent=2)
        return
    for name in cases:
        run(cur, name, 0)
        pos = len(rss)
        times = [run(cur, name, i) for i in range(1, 4)]
        result[name] = {
            "median": statistics.median(times),
            "seconds": times,
            "peak_mib": round(max(rss[pos:] + [process.memory_info().rss]) / 2**20, 1),
        }
        print(name, result[name], flush=True)
    if os.getenv("LH_CONCURRENT_DISTINCT") == "1":

        def client(index):
            with lh.connect(
                f"http://localhost:{port}", token=admin_token(port)
            ) as conn:
                c = conn.cursor()
                for sql in (
                    "USE WAREHOUSE PERF_WH",
                    "USE SCHEMA PERF_DB.S",
                    "ALTER SESSION SET USE_CACHED_RESULT = FALSE",
                ):
                    c.execute(sql)
                spans = []
                for i in range(3):
                    barrier.wait(timeout=60)
                    start = time.perf_counter()
                    elapsed = run(
                        c,
                        ["random_n_SUM", "sparse_n_AVG", "random_n_triple"][index],
                        100 + 10 * i + index,
                    )
                    spans.append((start, start + elapsed))
                return spans

        barrier = threading.Barrier(3)
        with ThreadPoolExecutor(3) as pool:
            pos = len(rss)
            rounds = list(zip(*pool.map(client, range(3))))
            result["concurrent"] = []
            for spans in rounds:
                overlap = min(b for _, b in spans) - max(a for a, _ in spans)
                assert overlap > 0
                result["concurrent"].append(
                    {
                        "seconds": [round(b - a, 4) for a, b in spans],
                        "overlap": round(overlap, 4),
                    }
                )
            result["parallel_peak_mib"] = round(max(rss[pos:]) / 2**20, 1)
    result["complete"] = True
    with output.open("x") as f:
        json.dump(result, f, indent=2)


def bi_readers(port, cur, run, rss):
    import runpy
    from pathlib import Path

    import bi_e2e as bi
    from stage3f_mart import read_token, saved_chart
    from stage3f_million import CATEGORIES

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
        "RANDOM_N",
    }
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
        saved = json.loads(api.get_chart(cid)["query_context"])
        metric = {
            "expressionType": "SQL",
            "sqlExpression": "SUM(DISTINCT RANDOM_N)",
            "label": "UNIQUE_TOTAL",
            "hasCustomLabel": True,
            "optionName": profile["metric_option"],
        }
        for block in (saved["queries"][0], saved["form_data"]):
            block["metrics"] = ["count", metric]
        context = json.dumps(saved)
        profile = dict(profile, metric_label=metric["label"])

        def chart(client, marker):
            cutoff = 10_000_000 - marker - 1
            # Different row counts detect accidentally reused responses. Each
            # excluded key is still present in the preceding 99 cycles.
            expected = {
                key: ((cutoff + 4 - i) // 5, 10_000) for i, key in enumerate(CATEGORIES)
            }
            answer = client.post_chart_data(context, force=True, where=f"ID < {cutoff}")
            assert not answer.get("is_cached") and "DISTINCT" in answer["query"].upper()
            assert bi.qualified_sql(parts) in answer["query"]
            assert len(answer["data"]) == len(CATEGORIES)
            actual = bi.chart_aggregate(answer, profile)
            assert actual == expected, actual

        results = []
        for turn in range(3):
            barrier = threading.Barrier(3, timeout=60)

            def timed(client, turn=turn, barrier=barrier):
                barrier.wait()
                start = time.perf_counter()
                if client is None:
                    run(cur, "random_n_triple", 200 + turn)
                else:
                    chart(client, 2 * turn + int(client is other))
                return start, time.perf_counter()

            pos = len(rss)
            spans = list(pool.map(timed, [None, api, other]))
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
