"""Local 10M sales benchmark. Keep the fixture identical across server builds."""

import hashlib
import json
import os
import statistics
import sys
import threading
import time
from decimal import Decimal
from pathlib import Path

import psutil
import shirokumalh as lh
from stage3f_million import CATEGORIES, GROUP_SQL, load_sales
from stage3f_restart import admin_token


def main(port, pid, output):
    process = psutil.Process(pid)
    with Path(process.exe()).open("rb") as binary:
        digest = hashlib.file_digest(binary, "sha256").hexdigest()
    result = {
        "server_sha256": digest,
        "cache_mib": os.getenv("SHIROKUMA_DECODED_CACHE_MIB"),
        "rows": 10_000_000,
        "sample_ms": 20,
    }
    stop = threading.Event()
    rss = []

    def monitor():
        while not stop.is_set():
            rss.append(process.memory_info().rss)
            stop.wait(0.02)

    thread = threading.Thread(target=monitor, daemon=True)
    thread.start()
    with lh.connect(f"http://localhost:{port}", token=admin_token(port)) as conn:
        cur = conn.cursor()
        for statement in (
            "CREATE WAREHOUSE PERF_WH",
            "USE WAREHOUSE PERF_WH",
            "CREATE DATABASE PERF_DB",
            "CREATE SCHEMA PERF_DB.S",
            "USE SCHEMA PERF_DB.S",
        ):
            cur.execute(statement)
        if os.getenv("LH_RANDOM_DISTINCT") == "1":
            from stage3f_random import measure
            measure(cur,port,output,result,rss,process)
            stop.set()
            thread.join()
            return
        if os.getenv("LH_EXTREME") == "1":
            from stage3f_extreme import measure

            measure(cur, port, output, result, rss, process)
            stop.set()
            thread.join()
            return
        sizes = (
            (10_000, 100_000, 1_000_000)
            if os.getenv("LH_HIGH_CARDINALITY") == "1"
            else ()
        )
        result["load_seconds"] = load_sales(
            cur, 24, 10_000_000, 100_000, cardinalities=sizes
        )
        result["load_peak_mib"] = round(max(rss) / 2**20, 1)
        queries = {
            "group": GROUP_SQL,
            "distinct": "SELECT COUNT(*), SUM(DISTINCT net_sales), AVG(DISTINCT net_sales) FROM mart_sales",
            "group_distinct": "SELECT category, SUM(DISTINCT net_sales), AVG(DISTINCT net_sales) FROM mart_sales GROUP BY category ORDER BY category",
        }
        for n in sizes:
            for grouped in (False, True):
                name = f"{'category' if grouped else 'all'}_{n}"
                queries[name] = (
                    f"SELECT {'category,' if grouped else ''} COUNT(*),SUM(DISTINCT price_{n}),AVG(DISTINCT price_{n}) FROM mart_sales"
                    + (" GROUP BY category ORDER BY category" if grouped else "")
                )
        for name, sql in queries.items():
            timings = []
            peaks = []
            for i in range(4):
                # Different projected literals force execution without changing input.
                pos = len(rss)
                start = time.perf_counter()
                rows = cur.execute(
                    sql.replace("SELECT ", f"SELECT {i} AS iteration, ", 1)
                ).fetchall()
                elapsed = time.perf_counter() - start
                peak = max(rss[pos:] + [process.memory_info().rss])
                assert all(r[0] == i for r in rows)
                if name.startswith(("all_", "category_")):
                    grouped = name.startswith("category_")
                    n = int(name.split("_")[-1])
                    stride = 5 if grouped else 1
                    assert len(rows) == stride
                    if grouped:
                        assert {row[1] for row in rows} == set(CATEGORIES)
                    for row in rows:
                        first = CATEGORIES.index(row[1]) + 1 if grouped else 1
                        last = first + n - stride
                        mean = Decimal(first + last) / 200
                        assert row[-3] == 10_000_000 // stride and row[-2:] == (
                            mean * (n // stride),
                            mean,
                        ), row
                        assert all(type(x) is Decimal for x in row[-2:])
                elif name == "group":
                    assert len(rows) == 120 and sum(r[3] for r in rows) == 10_000_000
                    q, r = divmod(10_000_000, 997)
                    assert (
                        sum(row[-1] for row in rows)
                        == Decimal(q * 997 * 499 + r * (r + 1) // 2) / 100
                    )
                else:
                    assert len(rows) == (1 if name == "distinct" else 5)
                    if name == "distinct":
                        assert rows[0][1] == 10_000_000
                    assert all(
                        row[-2:] == (Decimal("4975.03"), Decimal("4.99"))
                        for row in rows
                    ), rows
                if i:
                    timings.append(round(elapsed, 4))
                    peaks.append(round(peak / 2**20, 1))
            result[name] = {
                "seconds": timings,
                "median": statistics.median(timings),
                "peak_mib": max(peaks),
            }
            print(name, result[name], flush=True)
            if os.getenv("LH_HIGH_CARDINALITY") == "1":
                result["cardinalities"] = sizes

    stop.set()
    thread.join()
    result["complete"] = True
    with output.open("x") as report:
        json.dump(result, report, indent=2)


if __name__ == "__main__":
    main(int(sys.argv[1]), int(sys.argv[2]), Path(sys.argv[3]))
