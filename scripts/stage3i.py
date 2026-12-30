"""Disposable Iceberg maintenance benchmark. Run via --isolated --3i."""

import os
import statistics
import time
from datetime import date
from decimal import Decimal
from pathlib import Path

CATEGORIES = ("Books", "Food", "日用品", "Home", "Tools")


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
    assert 1 <= parts <= count and 24 <= count <= 10_000_000
    load(cur, count, parts)
    before = measure(cur, "before", count)
    verify = os.getenv("LH_SCAN_ONLY") != "1"
    if verify:
        from stage3f_flow import dbt_runner
        from stage3f_history import latest

        invoke, *_ = dbt_runner(port, token, directory)
        invoke("seed", "seed", 0, 1)
        cur.execute(
            "CREATE TABLE changed_groups AS SELECT DISTINCT 1 AS seq,sold_month,category FROM mart_sales"
        )
        invoke("initial", "run", 0, 1)
        monthly = cur.execute("SELECT * FROM monthly ORDER BY 1,2").fetchall()
        assert monthly == [
            (month, category, CATEGORIES.index(category) + 1, n, total)
            for month, category, n, total in before
        ]
        cur.execute("CREATE STREAM sales_delta ON TABLE mart_sales")
        cur.execute("CREATE STREAM sales_append ON TABLE mart_sales APPEND_ONLY = TRUE")
        source = latest(cur)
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
    sizes = dict(item.split("=") for item in metrics[0].split()[1:])
    assert int(sizes["files"]) >= parts
    assert int(sizes["output_files"]) > 0
    if parts >= 128:
        assert int(sizes["output_files"]) < int(sizes["files"])
    assert before == measure(cur, "after", count)
    if verify:
        check_release(cur, invoke, source, monthly, count)
        check_identity(cur)


def check_release(cur, invoke, source, monthly, count):
    from stage3f_history import extract, latest

    current = latest(cur)
    assert current != source
    for stream in ("sales_delta", "sales_append"):
        assert cur.execute(f"SELECT COUNT(*) FROM {stream}").fetchone() == (0,)
    offset = "SELECT SYSTEM$STREAM_HAS_DATA('sales_delta')"
    assert cur.execute(offset).fetchone() == (True,)
    assert extract(cur, source, 2, stream=True) == (current, 0)
    assert cur.execute(offset).fetchone() == (False,)
    invoke("incremental", "run", 1, 2)
    assert cur.execute("SELECT COUNT(*) FROM delta_months").fetchone() == (0,)
    assert cur.execute("SELECT * FROM monthly ORDER BY 1,2").fetchall() == monthly
    print("RESULT no stream or dbt changes", flush=True)
    old = f"mart_sales AT (STATEMENT => '{source}')"
    for a, b in ((old, "mart_sales"), ("mart_sales", old)):
        diff = cur.execute(
            f"SELECT COUNT(*) FROM (SELECT * FROM {a} AS lhs EXCEPT ALL SELECT * FROM {b} AS rhs) diff"
        ).fetchone()
        assert diff == (0,), diff
        print("RESULT EXCEPT ALL", count, diff, flush=True)
    # Control: the next real change must remain visible and be consumed once.
    cur.execute("UPDATE mart_sales SET net_sales=net_sales+1 WHERE id=23")
    actions = cur.execute(
        "SELECT METADATA$ACTION, id, net_sales FROM sales_delta ORDER BY 1"
    ).fetchall()

    assert actions == [
        ("DELETE", 23, Decimal("0.24")),
        ("INSERT", 23, Decimal("1.24")),
    ], actions
    assert extract(cur, current, 3, stream=True)[1] == 1
    invoke("update", "run", 2, 3)
    result = cur.execute("SELECT * FROM monthly ORDER BY 1,2").fetchall()
    assert result == [
        (
            month,
            category,
            code,
            n,
            total + int((month, category) == (date(2025, 12, 1), "Home")),
        )
        for month, category, code, n, total in monthly
    ]
    for name in ("monthly", "delta_months"):
        cur.execute(f"DROP TABLE {name}")
    invoke("clean", "run", 0, 3)
    assert cur.execute("SELECT * FROM monthly ORDER BY 1,2").fetchall() == result
    print("RESULT update and full rebuild identical", len(result), flush=True)


def check_identity(cur):
    # Keep the stream unconsumed across inserts and a delete. The mixed chain
    # forces the ordinary snapshot reader even when COMPACT is at the tip.
    cur.execute("CREATE TABLE probe_rows (id BIGINT, amount BIGINT)")
    cur.execute("CREATE STREAM probe_delta ON TABLE probe_rows")
    cur.execute("INSERT INTO probe_rows VALUES (1,10),(2,20)")
    cur.execute("INSERT INTO probe_rows VALUES (3,30),(4,40)")
    cur.execute("DELETE FROM probe_rows WHERE id=2")
    query = "SELECT id,amount,METADATA$ROW_ID FROM probe_delta ORDER BY id"
    before = cur.execute(query).fetchall()
    assert [row[:2] for row in before] == [(1, 10), (3, 30), (4, 40)]
    assert all(row[2] for row in before) and len({row[2] for row in before}) == 3
    cur.execute("ALTER TABLE probe_rows COMPACT")
    assert cur.execute(query).fetchall() == before
    print("RESULT mixed history retained row identities and delete", flush=True)
