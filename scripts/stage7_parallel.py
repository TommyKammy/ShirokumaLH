"""One isolated sales mart, fresh workers at each target parallelism."""

import subprocess
import sys
import time
from threading import Event, Thread

import shirokumalh as lh
from sales_fixture import load
from stage3f_restart import admin_token


def run(port, pid, mode, size):
    if size not in (1000000, 100000000):
        raise ValueError(size)
    with lh.connect(f"http://localhost:{port}", token=admin_token(port)) as db:
        c = db.cursor()
        if mode == "load":
            for sql in (
                "CREATE WAREHOUSE WH",
                "USE WAREHOUSE WH",
                "CREATE DATABASE GD",
                "CREATE SCHEMA GD.S",
                "USE SCHEMA GD.S",
            ):
                c.execute(sql)
            load(c, size, categories=True)
            return
        for sql in (
            "USE WAREHOUSE WH",
            "USE SCHEMA GD.S",
            "ALTER SESSION SET USE_CACHED_RESULT=FALSE",
        ):
            c.execute(sql)
        q, r = divmod(size // 4, 997)
        expected = [
            (i, size // 4, q * 997 * 498 + sum((4 * k + i) % 997 for k in range(r)))
            for i in range(4)
        ]
        done = Event()
        samples = []

        def monitor():
            while not done.is_set():
                samples.append(
                    int(subprocess.check_output(["ps", "-o", "rss=", "-p", pid]))
                )
                done.wait(0.05)

        t = Thread(target=monitor)
        t.start()
        times = []
        try:
            for _ in range(4):
                start = time.monotonic()
                rows = c.execute(
                    "SELECT category,COUNT(*),SUM(cents) FROM sales GROUP BY category ORDER BY category"
                ).fetchall()
                times.append(round(time.monotonic() - start, 3))
                if rows != expected:
                    raise RuntimeError(rows)
        finally:
            done.set()
            t.join()
        print(
            "PASS partitions",
            mode,
            "seconds",
            times,
            "sampled peak MiB",
            round(max(samples) / 1024, 1),
            flush=True,
        )


if __name__ == "__main__":
    run(*sys.argv[1:4], int(sys.argv[4]))
