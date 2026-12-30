"""Local-only dbt sales ledger regression on the isolated stage3f stack."""
import json
import os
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
        changed[month, category] = n + lines, amount + Decimal(cents)/100

    def result(data):
        sums = defaultdict(lambda: (0, Decimal(0)))
        for (_, category), (_, amount) in data.items():
            n, total = sums[category]
            sums[category] = n + 1, total + amount
        return data, dict(sums)

    return result(base), result(changed)


def run(port, token, cur, db, wh, local_api, directory):
    invoke, timings, *_ = dbt_runner(port, token, directory, events=True)
    count = int(os.environ.get("LH_FLOW_ROWS", "10000000"))
    old, new = versions(count)
    load_sales(cur, 24, count)
    cur.execute("""CREATE TABLE sale_events (event_id BIGINT, seq BIGINT,
        sold_month DATE, category VARCHAR, kind VARCHAR, amount NUMBER(12,2))""")

    cur.execute("""CREATE TABLE customer_changes (customer_id BIGINT, seq BIGINT,
        valid_from DATE, segment VARCHAR)""")
    cur.execute("""INSERT INTO customer_changes VALUES
        (1,1,DATE '2023-01-01','basic'), (1,1,DATE '2025-01-01','gold'),
        (2,1,DATE '2023-01-01','basic'), (2,1,DATE '2024-01-01','basic'),
        (1,2,DATE '2024-02-01','silver'), (1,3,DATE '2024-02-01','plus')""")

    def history(mid=None):
        start, split, end = date(2023,1,1), date(2024,2,1), date(2025,1,1)
        expected = [(1, "basic", start, split if mid else end)]
        if mid:
            expected.append((1, mid, split, end))
        expected.extend([(1, "gold", end, None), (2, "basic", start, None)])
        rows = cur.execute("SELECT customer_id,segment,valid_from,valid_to FROM customer_history ORDER BY customer_id,valid_from").fetchall()
        assert rows == expected, rows
        return rows

    def verify(expected):
        rows = cur.execute("SELECT sold_month, category, code, lines, net_sales FROM monthly").fetchall()
        wanted = sorted((m, c, CATEGORIES.index(c)+1, n, v) for (m,c),(n,v) in expected[0].items())
        assert sorted(rows) == wanted, (set(rows)-set(wanted), set(wanted)-set(rows))
        return wanted

    invoke("seed", "seed", 0, 1)
    invoke("initial", "run", 0, 1)
    verify(old)
    history()
    cur.execute("""INSERT INTO sale_events VALUES
        (11,2,DATE '2025-12-01','Home','RETURN',0.10),
        (12,2,DATE '2024-02-01','Food','CANCEL',0.02),
        (13,2,DATE '2024-01-01','Books','SALE',3.45),
        (11,3,DATE '2025-12-01','Home','RETURN',0.10)""")
    from stage3f_mart import read_token, saved_chart
    from stage3f_readers import readers

    origin = f"http://localhost:{port}"
    parts = db, "S", "MONTHLY"
    fields = {"SOLD_MONTH", "CATEGORY", "CODE", "LINES", "NET_SALES"}
    with (
        read_token(port, cur, db, wh, local_api, token, monthly=True) as pat,
        saved_chart(origin, pat, parts, fields, "LINES", second_user=True) as (api, cid, profile, other),
        readers(origin, pat, parts, (api, other), cid, profile, (old, new), timings) as observed,
    ):
        invoke("delta", "run", 1, 2)
        observed()
    history("silver")
    incremental = verify(new)
    assert cur.execute("SELECT COUNT(*) FROM delta_months").fetchone() == (3,)
    invoke("retry", "run", 1, 2)
    verify(new)
    invoke("duplicate", "run", 2, 3)
    assert cur.execute("SELECT COUNT(*) FROM delta_months").fetchone() == (0,)
    verify(new)
    scd = history("plus")
    matches = cur.execute("""SELECT e.event_id, h.segment FROM sale_events e JOIN customer_history h
        ON h.customer_id=1 AND e.sold_month>=h.valid_from
        AND (h.valid_to IS NULL OR e.sold_month<h.valid_to)
        WHERE e.seq=2 ORDER BY e.event_id""").fetchall()
    assert matches == [(11,"gold"), (12,"plus"), (13,"basic")], matches
    invoke("quality", "test", 0, 3)
    for name in ("monthly", "delta_months", "customer_history"):
        cur.execute(f"DROP TABLE {name}")
    invoke("clean", "run", 0, 3)
    assert scd == history("plus")
    assert incremental == verify(new)
    print("OK exact rebuild", count, len(incremental), json.dumps(timings), flush=True)
