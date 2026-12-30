"""Measure local object response bytes separately from Arrow memory."""

import http.client
import os
import statistics
import subprocess
import sys
import time
from datetime import date
from decimal import Decimal
from pathlib import Path
from threading import Event, Thread

import shirokumalh as lh
from stage3f_restart import admin_token
from stage3i import CATEGORIES, load


def run(port, pid, work):
    if not __debug__:
        raise RuntimeError("assertions required")
    n = int(os.getenv("LH_FLOW_ROWS", "10000000"))
    parts = int(os.getenv("LH_PARTS", "128"))
    assert 120 <= n <= 50000000 and 2 <= parts <= n // 2
    totals = [0] * 120
    for i in range(n):
        totals[i % 120] += i % 997 + 1
    expected = {
        (
            date(2024 + i % 24 // 12, i % 12 + 1, 1),
            CATEGORIES[i % 5],
            (n + 119 - i) // 120,
            Decimal(v) / 100,
        )
        for i, v in enumerate(totals)
    }
    log = work / "io"

    def boundary():
        if not log.exists():
            return None
        port = int((work / "io.port").read_text().split(":")[-1])
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=30)
        try:
            conn.request("GET", "/__lh_meter_boundary")
            assert conn.getresponse().status == 204
            return log.stat().st_size
        finally:
            conn.close()

    with lh.connect(f"http://localhost:{port}", token=admin_token(port)) as con:
        c = con.cursor()
        for sql in [
            "CREATE WAREHOUSE wh",
            "USE WAREHOUSE wh",
            "CREATE DATABASE gd",
            "CREATE SCHEMA gd.s",
            "USE SCHEMA gd.s",
            "ALTER SESSION SET USE_CACHED_RESULT=FALSE",
        ]:
            c.execute(sql)
        stream = os.getenv("LH_STREAM_CHECK") == "1"
        if stream:
            from stage3i_external import clients, tables
            from stage3j_stream import verify

            cat, db = clients()
            old = tables(cat)
        previous = sizes = None
        load(c, n, parts)
        for phase in ("before", "after"):
            if phase == "after":
                c.execute("ALTER TABLE mart_sales COMPACT")
                (record,) = [
                    line
                    for line in (work / "engine.log").read_text().splitlines()
                    if line.startswith("maintenance files=")
                ]
                sizes = dict(x.split("=") for x in record.split()[1:])
                print("LAYOUT", record, flush=True)
                assert int(sizes["files"]) >= parts and int(sizes["output_files"]) > 0
            elapsed = []
            for i in range(4):
                offset = boundary()
                stop = Event()
                rss = []

                def sample(rss=rss, stop=stop):
                    while True:
                        rss.append(
                            int(
                                subprocess.check_output(["ps", "-o", "rss=", "-p", pid])
                            )
                        )
                        if stop.wait(0.02):
                            break

                t = Thread(target=sample)
                t.start()
                try:
                    start = time.perf_counter()
                    rows = c.execute(
                        "SELECT sold_month,category,COUNT(*),SUM(net_sales) FROM mart_sales WHERE id>=0 GROUP BY sold_month,category"
                    ).fetchall()
                    elapsed.append(round((time.perf_counter() - start) * 1000, 1))
                finally:
                    stop.set()
                    t.join()
                assert len(rows) == 120 and set(rows) == expected and rss
                io = None
                if offset is not None:
                    io = {}
                    boundary()
                    with log.open() as f:
                        f.seek(offset)
                        for line in f:
                            kind, b, us = line.split()
                            a = io.setdefault(kind, [0, 0, 0])
                            a[0] += 1
                            a[1] += int(b)
                            a[2] += int(us)
                if i in (0, 3):
                    profile = c.execute(
                        "SELECT operator_type,output_rows,bytes_scanned,elapsed_ns,spill_bytes "
                        f"FROM TABLE(GET_QUERY_OPERATOR_STATS('{c.query_id}'))"
                    ).fetchall()
                    print("PROFILE", phase, i, profile, flush=True)
                print(
                    "SCAN",
                    phase,
                    i,
                    elapsed[-1],
                    round(max(rss) / 1024, 1),
                    io,
                    flush=True,
                )
            print("MEDIAN", phase, statistics.median(elapsed[1:]), flush=True)
            # A smaller encoded ID column must not enlarge the allocation
            # batch of a downstream text expression past its 16 MiB budget.
            limit = min(n, 90000)
            result = c.execute(
                f"SELECT SUM(LENGTH(SPACE(1100 + id % 2))) FROM mart_sales WHERE id < {limit}"
            ).fetchone()
            assert result == (1100 * limit + limit // 2,), result
            print("OK text", phase, flush=True)
            if stream:
                previous = verify(c, cat, db, old, n, phase, previous, sizes)
        if stream:
            db.close()


if __name__ == "__main__":
    run(int(sys.argv[1]), sys.argv[2], Path(sys.argv[3]))
