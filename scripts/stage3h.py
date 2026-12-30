"""Local-only dbt sales ledger regression on the isolated stage3f stack."""

import json
import os
import time
from collections import defaultdict
from datetime import date
from decimal import Decimal

from stage3f_dashboard import reference
from stage3f_flow import dbt_runner
from stage3f_million import CATEGORIES, load_sales


def versions(count):
    base = {k: v[1:3] for k, v in reference(0, count)[0].items()}
    changed = base.copy()
    # Partial return on id 23, complete cancellation of id 1 and a late sale.
    for month, category, lines, cents in [
        (date(2025, 12, 1), "Home", 0, -10),
        (date(2024, 2, 1), "Food", -1, -2),
        (date(2024, 1, 1), "Books", 1, 345),
    ]:
        n, amount = changed[month, category]
        changed[month, category] = n + lines, amount + Decimal(cents) / 100

    def result(data):
        sums = defaultdict(lambda: (0, Decimal(0)))
        for (_, category), (_, amount) in data.items():
            n, total = sums[category]
            sums[category] = n + 1, total + amount
        return data, dict(sums)

    return result(base), result(changed)


def run(port, token, cur, db, wh, local_api, directory):
    if not __debug__:
        raise RuntimeError("Validation requires Python assertions enabled")
    invoke, timings, dest, *_ = dbt_runner(port, token, directory, events=True)
    count = int(os.environ.get("LH_FLOW_ROWS", "10000000"))
    old, new = versions(count)
    load_sales(cur, 24, count)
    cur.execute("""CREATE TABLE sale_events (event_id BIGINT, customer_id BIGINT, seq BIGINT,
        sold_month DATE, category VARCHAR, kind VARCHAR, amount NUMBER(12,2))""")

    cur.execute("""CREATE TABLE customer_changes (customer_id BIGINT, seq BIGINT,
        valid_from DATE, segment VARCHAR)""")
    cur.execute("""INSERT INTO customer_changes VALUES
        (1,1,DATE '2023-01-01','basic'), (1,1,DATE '2025-01-01','gold'),
        (2,1,DATE '2023-01-01','staff'), (2,1,DATE '2024-01-01','staff'),
        (1,2,DATE '2024-02-01','silver'), (1,3,DATE '2024-02-01','plus')""")

    def history(mid=None):
        start, split, end = date(2023, 1, 1), date(2024, 2, 1), date(2025, 1, 1)
        expected = [(1, "basic", start, split if mid else end)]
        if mid:
            expected.append((1, mid, split, end))
        expected.extend([(1, "gold", end, None), (2, "staff", start, None)])
        rows = cur.execute(
            "SELECT customer_id,segment,valid_from,valid_to FROM customer_history ORDER BY customer_id,valid_from"
        ).fetchall()
        assert rows == expected, rows
        return rows

    def verify(expected):
        rows = cur.execute(
            "SELECT sold_month, category, code, lines, net_sales FROM monthly"
        ).fetchall()
        wanted = sorted(
            (m, c, CATEGORIES.index(c) + 1, n, v)
            for (m, c), (n, v) in expected[0].items()
        )
        assert sorted(rows) == wanted, (
            set(rows) - set(wanted),
            set(wanted) - set(rows),
        )
        return sorted(rows)

    invoke("seed", "seed", 0, 1)
    invoke("initial", "run", 0, 1)
    verify(old)
    history()
    # Base facts stay immutable. Consume appended event files once into a
    # durable buffer; retries never need to rewind the Iceberg stream.
    cur.execute("CREATE TABLE base_months AS SELECT * FROM monthly")
    cur.execute("CREATE TABLE event_files AS SELECT * FROM sale_events")
    cur.execute("CREATE STREAM event_delta ON TABLE sale_events")
    cur.execute("""INSERT INTO sale_events VALUES
        (11,1,2,DATE '2025-12-01','Home','RETURN',0.10),
        (12,1,2,DATE '2024-02-01','Food','CANCEL',0.02),
        (13,2,2,DATE '2024-01-01','Books','SALE',3.45)""")
    invoke("preflight", "test", 0, 3)

    def drain(expected):
        start = time.perf_counter()
        cur.execute("""INSERT INTO event_files SELECT event_id,customer_id,seq,sold_month,
            category,kind,amount FROM event_delta""")
        timings.setdefault(f"drain_{expected}", []).append(
            round(time.perf_counter() - start, 3)
        )
        assert cur.execute("SELECT COUNT(*) FROM event_delta").fetchone() == (0,)
        assert cur.execute("SELECT COUNT(*) FROM event_files").fetchone() == (expected,)

    drain(3)
    from stage3f_mart import read_token, saved_chart
    from stage3f_readers import readers

    origin = f"http://localhost:{port}"
    parts = db, "S", "MONTHLY"
    fields = {"SOLD_MONTH", "CATEGORY", "CODE", "LINES", "NET_SALES"}
    with (
        read_token(port, cur, db, wh, local_api, token, monthly=True) as pat,
        saved_chart(origin, pat, parts, fields, "LINES", second_user=True) as (
            api,
            cid,
            profile,
            other,
        ),
        readers(
            origin,
            pat,
            parts,
            (api, other),
            cid,
            profile,
            (old, new),
            timings,
            barrier=dest,
        ) as observed,
    ):
        invoke("delta", "run", 1, 2, files=True)
        observed()
    history("silver")
    incremental = verify(new)
    assert cur.execute("SELECT COUNT(*) FROM delta_months").fetchone() == (3,)
    buffered = cur.execute("SELECT * FROM event_files ORDER BY event_id").fetchall()
    drain(3)
    assert (
        cur.execute("SELECT * FROM event_files ORDER BY event_id").fetchall()
        == buffered
    )
    invoke("retry", "run", 1, 2, files=True)
    assert cur.execute("SELECT COUNT(*) FROM event_delta").fetchone() == (0,)
    verify(new)
    invoke("uncached_retry", "run", 1, 2)
    verify(new)
    cur.execute(
        "INSERT INTO sale_events VALUES (11,1,3,DATE '2025-12-01','Home','RETURN',0.10)"
    )
    invoke("preflight_retry", "test", 0, 3)
    drain(4)
    invoke("duplicate", "run", 2, 3, files=True)
    assert cur.execute("SELECT COUNT(*) FROM delta_months").fetchone() == (0,)
    verify(new)
    scd = history("plus")
    matches = cur.execute("""SELECT e.event_id, h.segment FROM sale_events e JOIN customer_history h
        ON h.customer_id=e.customer_id AND e.sold_month>=h.valid_from
        AND (h.valid_to IS NULL OR e.sold_month<h.valid_to)
        WHERE e.seq=2 ORDER BY e.event_id""").fetchall()
    assert matches == [(11, "gold"), (12, "plus"), (13, "staff")], matches
    invoke("quality", "test", 0, 3)
    for name in ("monthly", "delta_months", "customer_history"):
        cur.execute(f"DROP TABLE {name}")
    invoke("clean", "run", 0, 3)
    assert scd == history("plus")
    assert incremental == verify(new)
    # Challenge the compiled dbt tests on a disposable copy of the inputs
    # after comparison. No further publication occurs on this stack.
    manifest = json.loads((dest / "quality" / "manifest.json").read_text())
    checks = {
        n["name"]: n["compiled_code"]
        for n in manifest["nodes"].values()
        if n["resource_type"] == "test"
    }
    cur.execute(
        """INSERT INTO customer_changes VALUES (1,3,DATE '2024-02-01','conflict')"""
    )
    cur.execute("""INSERT INTO sale_events VALUES
      (11,2,2,DATE '2025-12-01','Home','RETURN',0.10),
      (14,1,3,DATE '2026-01-01','Food','CANCEL',1.00),
      (15,1,3,DATE '2026-02-01','Food','RETURN',1.00),
      (16,1,3,DATE '2026-03-01','Food','SALE',3.00),
      (17,1,3,DATE '2026-03-01','Food','CANCEL',1.00),
      (18,1,3,DATE '2026-03-01','Food','CANCEL',1.00),
      (19,1,3,DATE '2026-04-01','Food','SALE',1.00),
      (20,1,3,DATE '2026-04-01','Food','RETURN',2.00)""")
    assert sorted(cur.execute(checks["event_inputs"]).fetchall()) == [(1,), (11,)]
    cur.execute("INSERT INTO monthly VALUES (DATE '2026-03-01','Food',2,-1,1.00)")
    cur.execute("INSERT INTO monthly VALUES (DATE '2026-04-01','Food',2,1,-1.00)")
    assert sorted(cur.execute(checks["reconcile"]).fetchall()) == [
        (date(2026, m, 1), "Food") for m in (1, 2, 3, 4)
    ]
    print("OK exact rebuild", count, len(incremental), json.dumps(timings), flush=True)
