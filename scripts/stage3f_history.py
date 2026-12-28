"""Iceberg time travel for the monthly count and net sales model."""

import os
import re
from pathlib import Path


def latest(cur):
    rows = cur.execute(
        "SELECT committed_at, query_id FROM TABLE(INFORMATION_SCHEMA.TABLE_SNAPSHOTS('MART_SALES')) "
        "ORDER BY committed_at DESC LIMIT 2"
    ).fetchall()
    if not rows or not rows[0][1] or (len(rows) > 1 and rows[0][0] == rows[1][0]):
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
    if stream:
        import shirokumalh as lh
        from stage3f_publish import operation

        if type(seq) is not int or seq < 1:
            raise ValueError("invalid batch")
        sql = f"INSERT INTO changed_groups SELECT DISTINCT {seq}, sold_month, category FROM sales_delta"
        op = operation()
        if seq == 3 and "LH_ARM" in os.environ:
            arm = Path(os.environ["LH_ARM"])
            arm.touch()
            try:
                cur.execute(sql, operation_id=op)
            except lh.Error as error:
                if error.code != "OPERATION_OUTCOME_UNKNOWN":
                    raise
            else:
                raise RuntimeError("loss was not observed")
            assert arm.with_suffix(".lost").exists()
            print("OK stream response lost", flush=True)
        cur.execute(sql, operation_id=op)
        if cur.execute("SELECT COUNT(*) FROM sales_delta").fetchone() != (0,):
            raise RuntimeError("stream not drained")
        return current, cur.execute(
            f"SELECT COUNT(*) FROM changed_groups WHERE seq={seq}"
        ).fetchone()[0]
    keys = changed(totals(cur, previous), totals(cur, current))
    for month, category in keys:
        cur.execute(
            "INSERT INTO changed_groups VALUES (?, CAST(? AS DATE), ?)",
            (seq, month.isoformat(), category),
        )
    return current, len(keys)
