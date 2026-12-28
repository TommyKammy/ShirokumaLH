"""Iceberg time travel for the monthly count and net sales model."""

import re


def latest(cur):
    rows = cur.execute(
        "SELECT committed_at, query_id FROM TABLE(INFORMATION_SCHEMA.TABLE_SNAPSHOTS('MART_SALES')) "
        "ORDER BY committed_at DESC LIMIT 2"
    ).fetchall()
    if not rows or (len(rows) > 1 and rows[0][0] == rows[1][0]):
        raise RuntimeError("missing or ambiguous sales history")
    return rows[0][1]


def totals(cur, statement):
    if not re.fullmatch(r"[a-zA-Z0-9_-]+", statement):
        raise ValueError("invalid history cursor")
    rows = cur.execute(
        "SELECT sold_month, category, COUNT(*), SUM(net_sales) "
        f"FROM mart_sales AT (STATEMENT => '{statement}') GROUP BY sold_month, category"
    ).fetchall()
    return {(month, category): (n, amount) for month, category, n, amount in rows}


def changed(before, after):
    return sorted(
        k for k in before.keys() | after.keys() if before.get(k) != after.get(k)
    )


def extract(cur, previous, seq, *, stream=False):
    current = latest(cur)
    if current == previous:
        return current, 0
    # The disposable flow creates this standard stream at the initial checkpoint.
    # Include both DELETE and INSERT images, so moved keys invalidate both groups.
    if stream:
        keys = cur.execute(
            "SELECT DISTINCT sold_month, category FROM sales_delta"
        ).fetchall()
    else:
        keys = changed(totals(cur, previous), totals(cur, current))
    for month, category in keys:
        cur.execute(
            "INSERT INTO changed_groups VALUES (?, CAST(? AS DATE), ?)",
            (seq, month.isoformat(), category),
        )
    return current, len(keys)
