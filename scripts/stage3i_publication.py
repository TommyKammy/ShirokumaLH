"""Isolated single publisher, eight source writers and two Superset users."""

import json
import os
import runpy
import signal
import subprocess
import sys
import time
from collections import defaultdict
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
from datetime import date
from decimal import Decimal
from pathlib import Path
from threading import Barrier

import shirokumalh as lh
from stage3f_dashboard import reference
from stage3f_flow import dbt_runner
from stage3f_mart import read_token, saved_chart
from stage3f_readers import readers
from stage3f_restart import admin_token
from stage3h_orders import publish, setup_release
from stage3i import load

local_api = runpy.run_path(str(Path(__file__).with_name("stage3f-native.py")))[
    "local_api"
]
# In this fixture each SKU maps to one distinct mart line (id).
ORDERS = [
    (10, 1, 23, date(2025, 12, 1), 3, 24),
    (10, 1, 24, date(2024, 1, 1), 4, 25),
    (20, 2, 1, date(2024, 2, 1), 2, 2),
]
REFUNDS = [(71, 10, 23, "RETURN", 1, 8), (72, 20, 1, "CANCEL", 2, 2)]
OPENING = {23: 10, 24: 10, 1: 10}


def monthly(c, version, orders):
    # Called only after source writers have settled, while staging is exclusive.
    totals = {
        (d, k): [n, int(v * 100)]
        for d, k, n, v in c.execute(
            "SELECT sold_month,category,count(*),sum(net_sales) FROM mart_sales GROUP BY sold_month,category"
        ).fetchall()
    }
    lines = {
        i: (d, k, n, int(v * 100))
        for i, d, k, n, v in c.execute(
            "SELECT id,sold_month,category,units,net_sales FROM mart_sales WHERE id IN (1,23,24)"
        ).fetchall()
    }
    ordered = {sku: n for _, _, sku, _, n, _ in ORDERS}
    for _, _, sku, sold, paid, refund, left, _, _ in orders:
        month, category, units, amount = lines.pop(sku)
        if (month, amount, units) != (sold, paid, ordered[sku]):
            raise ValueError("order does not match sales")
        entry = totals[month, category]
        entry[0] -= int(left == 0)
        entry[1] -= refund
    if lines or len(totals) != 120:
        raise ValueError("incomplete monthly input")
    # MONTH rows use remaining for line count, net for cents, segment for category.
    values = [
        (version, "MONTH", i, n, cents, k, d)
        for i, ((d, k), (n, cents)) in enumerate(sorted(totals.items()))
    ]
    c.execute(
        "INSERT INTO candidate_release (batch,kind,oid,remaining,net,segment,valid_from) VALUES "
        + ",".join(["(?,?,?,?,?,?,?)"] * len(values)),
        tuple(x for row in values for x in row),
    )


def release(c, version, fail=None, barrier=None):
    def mark(name):
        (barrier / name).write_text(str(time.monotonic_ns()))

    def crash():
        mark(fail)
        os.kill(os.getpid(), signal.SIGKILL)

    if fail == "after":
        mark("prepare")
    publish(
        c,
        ORDERS,
        REFUNDS if version == 2 else [],
        OPENING,
        version,
        monthly=monthly,
        before_commit=(crash if fail == "before" else lambda: mark("swap"))
        if fail
        else None,
        after_commit=crash if fail == "after" else None,
    )


def expected(n, changes):
    rows = {k: v[1:3] for k, v in reference(0, n, changes)[0].items()}
    chart = defaultdict(lambda: (0, Decimal(0)))
    for (_, category), (_, amount) in rows.items():
        count, value = chart[category]
        chart[category] = count + 1, value + amount
    return rows, dict(chart)


def snapshots(c):
    return c.execute(
        "SELECT count(*) FROM TABLE(INFORMATION_SCHEMA.TABLE_SNAPSHOTS('COMMERCE_FILES'))"
    ).fetchone()[0]


def probe(c, versions, customers):
    rows = c.execute("""SELECT batch,kind,oid,sku,remaining,net,refund,segment,valid_from,valid_to,receipt,
        lo,hi,total,tagged FROM (
            SELECT *,MIN(batch) OVER() AS lo,MAX(batch) OVER() AS hi,
                   COUNT(*) OVER() AS total,COUNT(batch) OVER() AS tagged
            FROM commerce_release
        ) snapshot_rows WHERE kind <> 'HISTORY' OR oid IN (1,2)""").fetchall()
    v = rows[0][0]
    assert v in (1, 2) and len(rows) == 130 and all(r[0] == v for r in rows)
    total = 2 * customers + 126
    assert all(r[-4:] == (v, v, total, total) for r in rows)
    changed = v == 2
    months = {
        (r[8], r[7]): (r[4], Decimal(r[5]) / 100) for r in rows if r[1] == "MONTH"
    }
    assert months == versions[v - 1][0]
    assert sorted((r[3], r[4]) for r in rows if r[1] == "STOCK") == [
        (1, 10 if changed else 8),
        (23, 8 if changed else 7),
        (24, 6),
    ]
    orders = sorted(
        (r[3], r[5], r[6], json.loads(r[10])["events"]) for r in rows if r[1] == "ORDER"
    )
    assert orders == (
        [
            (1, 0, 2, {"72": ["CANCEL", 2, 2]}),
            (23, 16, 8, {"71": ["RETURN", 1, 8]}),
            (24, 25, 0, {}),
        ]
        if changed
        else [(1, 2, 0, {}), (23, 24, 0, {}), (24, 25, 0, {})]
    )
    base, late, gold = date(2023, 1, 1), date(2024, 3, 1), date(2025, 1, 1)
    history = sorted((r[2], r[8], r[9], r[7]) for r in rows if r[1] == "HISTORY")
    assert history == (
        [
            (1, base, late, "base"),
            (1, late, gold, "silver"),
            (1, gold, None, "gold"),
            (2, base, None, "base"),
        ]
        if changed
        else [
            (i, start, end, tier)
            for i in (1, 2)
            for start, end, tier in [(base, gold, "base"), (gold, None, "gold")]
        ]
    ), history
    return v


def check(c, version, customers, monthly_rows, base):
    assert snapshots(c) == base + version
    actual = c.execute(
        "SELECT batch,kind,count(*) FROM commerce_release GROUP BY batch,kind"
    ).fetchall()
    assert sorted(actual) == [
        (version, k, v)
        for k, v in (
            ("HISTORY", 2 * customers),
            ("MONTH", 120),
            ("ORDER", 3),
            ("STOCK", 3),
        )
    ], actual
    rows = c.execute(
        "SELECT sold_month,category,lines,net_sales FROM monthly"
    ).fetchall()
    assert len(rows) == 120 and {(d, k): (n, v) for d, k, n, v in rows} == monthly_rows
    v = version == 2
    assert c.execute(
        "SELECT sku,remaining FROM commerce_release WHERE kind='STOCK' ORDER BY sku"
    ).fetchall() == [(1, 10 if v else 8), (23, 8 if v else 7), (24, 6)]
    assert c.execute(
        "SELECT sku,refund,net,segment FROM commerce_release WHERE kind='ORDER' ORDER BY sku"
    ).fetchall() == [
        (1, 2 if v else 0, 0 if v else 2, "base"),
        (23, 8 if v else 0, 16 if v else 24, "gold"),
        (24, 0, 25, "base"),
    ]
    assert c.execute(
        "SELECT count(*) FROM commerce_release WHERE kind='HISTORY' AND segment='silver'"
    ).fetchone() == (int(v),)


def run(port, work):
    if not __debug__:
        raise RuntimeError("Assertions required")
    n = int(os.getenv("LH_FLOW_ROWS", "10000000"))
    customers = int(os.getenv("LH_CUSTOMERS", "1000000"))
    assert 8000 <= n <= 10_000_000 and 2 <= customers <= min(n, 1_000_000)
    parts = int(os.getenv("LH_PARTS", "128"))
    assert 8 <= parts <= n // 110
    origin = f"http://localhost:{port}"
    token = admin_token(port)
    with ExitStack() as stack:
        conn = stack.enter_context(lh.connect(origin, token=token))
        c = conn.cursor()
        for sql in (
            "CREATE WAREHOUSE WH",
            "USE WAREHOUSE WH",
            "CREATE DATABASE GD",
            "CREATE SCHEMA GD.S",
            "USE SCHEMA GD.S",
            "ALTER SESSION SET USE_CACHED_RESULT=FALSE",
        ):
            c.execute(sql)
        load(c, n, parts)
        invoke, timing, *_ = dbt_runner(
            port, token, work / "dbt", events=True, history_stack=stack
        )
        c.execute(
            "CREATE TABLE customer_changes (customer_id BIGINT, seq BIGINT, valid_from DATE, segment VARCHAR)"
        )
        c.execute(f"""INSERT INTO customer_changes SELECT id+1,1,v.dt,v.tier FROM mart_sales
            CROSS JOIN (VALUES (DATE '2023-01-01','base'),(DATE '2025-01-01','gold')) v(dt,tier) WHERE id<{customers}""")
        invoke("first", "run", 0, 1, history_only=True)
        setup_release(c)
        base = snapshots(c)
        print("CLUSTER snapshots", base, flush=True)
        release(c, 1)
        c.execute("""CREATE VIEW monthly AS SELECT valid_from AS sold_month, segment AS category,
            remaining AS lines, CAST(net*0.01 AS NUMBER(20,2)) AS net_sales FROM commerce_release WHERE kind='MONTH'""")
        keys = [i * n // parts + 101 + i for i in range(8)]
        old = expected(n, {})
        new = expected(
            n, {**{key: (i + 1) * 100 for i, key in enumerate(keys)}, 23: -8, 1: None}
        )
        check(c, 1, customers, old[0], base)
        print("OK initial", n, customers, flush=True)
        writers = []
        for i, key in enumerate(keys):
            w = stack.enter_context(lh.connect(origin, token=admin_token(port)))
            w.execute("USE WAREHOUSE WH")
            w.execute("USE SCHEMA GD.S")
            w.begin()
            w.execute(
                f"UPDATE mart_sales SET net_sales=net_sales+{i + 1} WHERE id={key} AND units={key % 7 + 1}"
            )
            writers.append(w)
        pat = stack.enter_context(
            read_token(port, c, "GD", "WH", local_api, token, monthly_view=True)
        )
        table = ("GD", "S", "MONTHLY")
        fields = {"SOLD_MONTH", "CATEGORY", "LINES", "NET_SALES"}
        api, cid, profile, other = stack.enter_context(
            saved_chart(origin, pat, table, fields, "LINES", second_user=True)
        )
        barrier = work / "observe"
        barrier.mkdir()
        gate = Barrier(8, timeout=30)

        def commit(w):
            gate.wait()
            start = time.monotonic_ns()
            w.commit()
            return start, time.monotonic_ns()

        with readers(
            origin,
            pat,
            table,
            (api, other),
            cid,
            profile,
            (old, new),
            timing,
            barrier=barrier,
        ) as seen:
            (barrier / "ready").touch()
            for _ in range(300):
                if all(
                    (barrier / name).exists()
                    for name in ("python", "admin", "analyst2")
                ):
                    break
                time.sleep(0.1)
            else:
                raise RuntimeError("BI did not observe initial publication")
            (barrier / "ready").unlink()
            with ThreadPoolExecutor(8) as pool:
                spans = list(pool.map(commit, writers))
            ids = ",".join(map(str, keys))
            assert sorted(
                c.execute(
                    f"SELECT id,net_sales FROM mart_sales WHERE id IN ({ids})"
                ).fetchall()
            ) == [
                (key, Decimal(key % 997 + 1) / 100 + i + 1)
                for i, key in enumerate(keys)
            ]
            begins, ends = zip(*spans)
            assert max(begins) < min(ends), spans
            (barrier / "merge").write_text(f"{min(begins)} {max(ends)}")
            print("OK 8 commits", (max(ends) - min(begins)) / 1e9, flush=True)
            c.execute("""INSERT INTO customer_changes VALUES (1,2,DATE '2024-03-01','silver'),
                (2,2,DATE '2025-01-01','base')""")
            for name, expected_count in (("late", 4), ("replay", 0)):
                result = invoke(name, "run", 1, 2, history_only=True)
                assert (
                    result["results"][0]["adapter_response"]["rows_affected"]
                    == expected_count
                )
            for phase in ("before", "after"):
                spans = []
                with ThreadPoolExecutor(1) as pool:
                    future = pool.submit(
                        subprocess.run,
                        [sys.executable, __file__, str(port), phase, str(barrier)],
                        input=json.dumps(admin_token(port)),
                        text=True,
                        timeout=300,
                        check=False,
                    )
                    previous = 1
                    while not future.done():
                        start = time.monotonic_ns()
                        current = probe(c, (old, new), customers)
                        spans.append((start, time.monotonic_ns()))
                        assert current >= previous
                        if current == 2:
                            assert (barrier / "swap").exists()
                        previous = current
                        time.sleep(0.01)
                    child = future.result()
                assert (
                    child.returncode == -signal.SIGKILL and (barrier / phase).exists()
                )
                if phase == "after":
                    start, end = [
                        int((barrier / x).read_text()) for x in ("swap", "after")
                    ]
                    timing["publication_ms"] = (
                        end - int((barrier / "prepare").read_text())
                    ) / 1e6
                    timing["domain_overlap"] = sum(
                        a < end and b > start for a, b in spans
                    )
                    assert timing["domain_overlap"]
                v = 1 if phase == "before" else 2
                assert probe(c, (old, new), customers) == v
                check(c, v, customers, (old, new)[v - 1][0], base)
                print("OK crash", phase, flush=True)
            seen()
        release(c, 2)
        check(c, 2, customers, new[0], base)
        # A previously paid receipt must not disappear on retry.
        try:
            publish(c, ORDERS, [], OPENING, 2, monthly=monthly)
        except ValueError as exc:
            assert str(exc) == "conflicting release"
        else:
            raise AssertionError("accepted conflicting replay")
        try:
            publish(
                c,
                ORDERS,
                [(73, *REFUNDS[0][1:]), REFUNDS[1]],
                OPENING,
                3,
                monthly=monthly,
            )
        except ValueError as exc:
            assert str(exc) == "conflicting release"
        else:
            raise AssertionError("replaced receipt accepted")
        assert probe(c, (old, new), customers) == 2
        assert snapshots(c) == base + 2
        timing["commit_window_ms"] = timing.pop("merge_ms")
        print("OK replay", timing, flush=True)


if __name__ == "__main__":
    port = int(sys.argv[1])
    if sys.argv[2] in ("before", "after"):
        with lh.connect(f"http://localhost:{port}", token=json.load(sys.stdin)) as con:
            con.execute("USE WAREHOUSE WH")
            con.execute("USE SCHEMA GD.S")
            release(con.cursor(), 2, sys.argv[2], Path(sys.argv[3]))
    else:
        run(port, Path(sys.argv[2]))
