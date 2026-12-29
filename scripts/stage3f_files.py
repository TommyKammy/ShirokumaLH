"""Fixed eight mutations per transaction on one, two, four or eight physical files."""

import json
import os
import statistics
import subprocess
import sys
import threading
import time
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from decimal import Decimal
from pathlib import Path

import shirokumalh as lh
from stage3f_million import load_sales
from stage3f_restart import admin_token


def measure(cur, trace):
    cur.execute("CREATE WAREHOUSE FILE_WH")
    cur.execute("USE WAREHOUSE FILE_WH")
    cur.execute("CREATE DATABASE FILE_DB")
    cur.execute("CREATE SCHEMA FILE_DB.S")
    cur.execute("USE SCHEMA FILE_DB.S")
    load = load_sales(cur, 24, 10_000_000)
    trace.touch()
    samples = {n: [] for n in [1, 2, 4, 8]}
    changes = Counter()
    peaks = {n: [] for n in samples}

    def monitor(stop, rss):
        while True:
            rss.append(
                int(
                    subprocess.check_output(
                        [
                            "ps",
                            "-o",
                            "rss=",
                            "-p",
                            str(int(os.environ["LH_ENGINE_PID"])),
                        ]
                    )
                )
            )
            if stop.wait(0.04):
                break

    for order in [(1, 2, 4, 8), (8, 4, 2, 1), (2, 8, 1, 4), (4, 1, 8, 2)]:
        for n in order:
            keys = [i % n * 50000 + i + 1 for i in range(8)]
            cur.execute("BEGIN")
            for k in keys:
                cur.execute(f"UPDATE mart_sales SET net_sales=net_sales+1 WHERE id={k}")
            before = trace.stat().st_size
            rss = []
            stop = threading.Event()
            with ThreadPoolExecutor(max_workers=1) as pool:
                sampler = pool.submit(monitor, stop, rss)
                try:
                    start = time.perf_counter()
                    cur.execute("COMMIT")
                    elapsed = time.perf_counter() - start
                finally:
                    stop.set()
                sampler.result()
            peaks[n].append(round(max(rss) / 1024, 1))
            with trace.open() as f:
                f.seek(before)
                counts = [json.loads(line) for line in f]
            assert counts == [[n, n]], counts
            changes.update(keys)
            samples[n].append(round(elapsed, 4))
            print(n, elapsed, counts, flush=True)
    ids = ",".join(map(str, changes))
    rows = cur.execute(
        f"SELECT id,net_sales FROM mart_sales WHERE id IN ({ids})"
    ).fetchall()
    assert len(rows) == len(changes) and dict(rows) == {
        k: Decimal(k % 997 + 1) / 100 + d for k, d in changes.items()
    }
    assert cur.execute("SELECT COUNT(*) FROM mart_sales").fetchone() == (10_000_000,)
    return {
        "rows": 10000000,
        "load": load,
        "commit_seconds": samples,
        "peak_engine_rss_mib": peaks,
        "median": {n: statistics.median(v) for n, v in samples.items()},
    }


if __name__ == "__main__":
    port = int(sys.argv[1])
    with lh.connect(f"http://localhost:{port}", token=admin_token(port)) as conn:
        result = measure(conn.cursor(), Path(sys.argv[2]))
        with Path(sys.argv[3]).open("x") as out:
            json.dump(result, out, indent=2)
        print(result)
