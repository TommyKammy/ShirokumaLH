"""Measure local object response bytes separately from Arrow memory."""

import http.client
import json
import os
import statistics
import subprocess
import sys
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from datetime import date
from decimal import Decimal
from pathlib import Path
from threading import Event

import shirokumalh as lh
from stage3f_restart import admin_token
from stage3i import CATEGORIES, load


@contextmanager
def monitor(pid):
    stop = Event()

    def reading():
        return int(subprocess.check_output(["ps", "-o", "rss=", "-p", str(pid)]))

    rss = [reading()]

    def sample():
        while not stop.wait(0.02):
            rss.append(reading())

    with ThreadPoolExecutor(max_workers=1) as executor:
        task = executor.submit(sample)
        try:
            yield rss
        finally:
            stop.set()
        task.result()
        rss.append(reading())


@contextmanager
def measure(work, pid, label):
    log = work / "io"

    def boundary():
        port = int((work / "io.port").read_text().split(":")[-1])
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=30)
        try:
            conn.request("GET", "/__lh_meter_boundary")
            assert conn.getresponse().status == 204
            return log.stat().st_size
        finally:
            conn.close()

    offset = boundary()
    with monitor(pid) as rss:
        t = time.perf_counter()
        yield
        elapsed = time.perf_counter() - t
    end = boundary()
    counts = {"data": [0, 0], "metadata": [0, 0]}
    with log.open("rb") as f:
        f.seek(offset)
        for line in f.read(end - offset).decode().splitlines():
            kind, size, _ = line.split()
            counts[kind][0] += 1
            counts[kind][1] += int(size)
    print(
        "PROFILE",
        label,
        round(elapsed, 4),
        [round(x / 1024, 1) for x in (rss[0], max(rss), max(rss) - rss[0])],
        counts,
        flush=True,
    )


def stats(engine, reset=False):
    conn = http.client.HTTPConnection("127.0.0.1", engine, timeout=10)
    try:
        conn.request(
            "POST" if reset else "GET", "/v1/stats/reset" if reset else "/v1/stats"
        )
        response = conn.getresponse()
        assert response.status == 200
        return json.load(response)
    finally:
        conn.close()


def spill_sql(n):
    # Order IDs by residue then quotient. The first n%997 buckets have
    # one extra row, so each rank is predictable without a second sort.
    return f"""SELECT COUNT(*), SUM(CASE WHEN id>=0 AND id<{n} AND rn =
        (id%997)*{n // 997}+LEAST(id%997,{n % 997})+FLOOR(id/997)+1 THEN 1 ELSE 0 END)
        FROM (SELECT id, ROW_NUMBER() OVER (ORDER BY id%997,id) AS rn FROM mart_sales) ranked"""


def spill(c, n, engine, pid):
    sql = spill_sql(n)
    initial = stats(engine, True)
    assert initial["spill_used"] == initial["spill_files"] == 0
    with monitor(pid) as rss:
        start = time.perf_counter()
        row = c.execute(sql).fetchone()
        duration = time.perf_counter() - start
    st = stats(engine)
    profile = c.execute(
        f"SELECT operator_type,spill_bytes FROM TABLE(GET_QUERY_OPERATOR_STATS('{c.query_id}'))"
    ).fetchall()
    written = sum(b or 0 for op, b in profile if op == "SortExec")
    print(
        "SPILL",
        row,
        round(duration, 3),
        round(max(rss) / 1024, 1),
        profile,
        st,
        flush=True,
    )
    assert row == (n, n)
    assert (
        written > 0
        and st["spill_peak"] > 0
        and st["spill_used"] == st["spill_files"] == 0
    )


def run(port, pid, work, engine):
    if not __debug__:
        raise RuntimeError("assertions required")
    n = int(os.getenv("LH_FLOW_ROWS", "10000000"))
    parts = int(os.getenv("LH_PARTS", "128"))
    assert 120 <= n <= 100000000 and 2 <= parts <= n // 2
    check_spill = os.getenv("LH_SPILL_CHECK") == "1"
    if check_spill and not stats(engine)["memory_limit"]:
        raise RuntimeError("LH_SPILL_CHECK requires SHIROKUMA_MEMORY_LIMIT (e.g. 128M)")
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
                stats(engine, True)
                with monitor(pid) as samples:
                    time.sleep(0.15)
                    start = time.perf_counter()
                    c.execute("ALTER TABLE mart_sales COMPACT")
                    elapsed_s = time.perf_counter() - start
                    time.sleep(1)
                print(
                    "COMPACT",
                    stats(engine),
                    round(elapsed_s, 3),
                    [
                        round(x / 1024, 1)
                        for x in (samples[0], max(samples), samples[-1])
                    ],
                    flush=True,
                )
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
                with monitor(pid) as rss:
                    start = time.perf_counter()
                    rows = c.execute(
                        "SELECT sold_month,category,COUNT(*),SUM(net_sales) FROM mart_sales WHERE id>=0 GROUP BY sold_month,category"
                    ).fetchall()
                    elapsed.append(round((time.perf_counter() - start) * 1000, 1))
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
        if check_spill:
            spill(c, n, engine, pid)


if __name__ == "__main__":
    run(int(sys.argv[1]), sys.argv[2], Path(sys.argv[3]), int(sys.argv[4]))
