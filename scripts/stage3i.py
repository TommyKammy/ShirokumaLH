"""Disposable Iceberg maintenance benchmark. Run via --isolated --3i."""

import os
from pathlib import Path
import statistics
import time

from stage3f_million import CATEGORIES


def load(cur, count, parts):
    cur.execute("""CREATE TABLE mart_sales (id BIGINT, sold_month DATE, category VARCHAR,
                 units BIGINT, net_sales NUMBER(12,2))""")
    case = " ".join(f"WHEN {i} THEN '{s}'" for i, s in enumerate(CATEGORIES))
    digits = ",".join(f"({i})" for i in range(10))
    start = time.perf_counter()
    for part in range(parts):
        low, high = part * count // parts, (part + 1) * count // parts
        width = len(str(high - low - 1))
        expr = "+".join(f"{10**j}*d{j}.n" for j in range(width))
        source = " CROSS JOIN ".join(f"digits d{j}" for j in range(width))
        cur.execute(f"""INSERT INTO mart_sales
            WITH digits AS (SELECT * FROM (VALUES {digits}) t(n)),
            sales AS (SELECT {low}+{expr} AS id FROM {source} WHERE {expr} < {high - low})
            SELECT id, DATEADD(month,id%24,DATE '2024-01-01'),
                   CASE id%5 {case} END, id%7+1,
                   CAST((id%997+1)*0.01 AS NUMBER(12,2)) FROM sales""")
        if part % 50 == 0:
            print("Loaded", high, flush=True)
    print(
        "RESULT load", count, parts, round(time.perf_counter() - start, 3), flush=True
    )


def measure(cur, label, count):
    times = []
    for trial in range(4):
        start = time.perf_counter()
        rows = cur.execute(f"""SELECT sold_month,category,COUNT(*),SUM(net_sales)
            FROM mart_sales WHERE id >= {-trial} GROUP BY sold_month,category""").fetchall()
        times.append(round((time.perf_counter() - start) * 1000, 1))
        assert sum(row[2] for row in rows) == count
        if not trial:
            expected = sorted(rows)
        assert sorted(rows) == expected
    print("RESULT", label, times, statistics.median(times[1:]), flush=True)
    return expected


def run(port, token, cur, db, wh, local_api, directory):
    if not __debug__:
        raise RuntimeError("Assertions required")
    count = int(os.getenv("LH_FLOW_ROWS", "10000000"))
    parts = int(os.getenv("LH_PARTS", "128"))
    assert 1 <= parts <= count
    load(cur, count, parts)
    before = measure(cur, "before", count)
    start = time.perf_counter()
    cur.execute("ALTER TABLE mart_sales COMPACT")
    print("RESULT compact", round(time.perf_counter() - start, 3), flush=True)
    metrics = [
        line
        for line in Path(os.environ["LH_MAINT_LOG"]).read_text().splitlines()
        if line.startswith("maintenance files=")
    ]
    assert len(metrics) == 1, metrics
    print("RESULT", metrics[0], flush=True)
    assert before == measure(cur, "after", count)
