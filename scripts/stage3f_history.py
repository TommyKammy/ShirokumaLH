"""Iceberg time travel for the monthly count and net sales model."""

import json
import os
import re
import signal
from pathlib import Path


def latest(cur, table="MART_SALES"):
    if table not in ("MART_SALES", "monthly"):
        raise ValueError(table)
    rows = cur.execute(
        f"SELECT committed_at, query_id FROM TABLE(INFORMATION_SCHEMA.TABLE_SNAPSHOTS('{table}')) "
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


def extract(cur, previous, seq, *, stream=False, journal=None, interrupt=None):
    current = latest(cur)
    saved = json.loads(journal.read_text()) if journal and journal.exists() else None
    bounds = {"previous": previous, "current": current, "seq": seq}
    if saved is not None:
        if not stream or any(saved[k] != v for k, v in bounds.items()):
            raise RuntimeError("changed stream bounds")
        if "groups" in saved:
            return current, saved["groups"]
    if current == previous:
        return current, 0
    if stream:
        import shirokumalh as lh
        from stage3f_publish import operation, save

        if type(seq) is not int or seq < 1:
            raise ValueError("invalid batch")
        sql = f"INSERT INTO changed_groups SELECT DISTINCT {seq}, sold_month, category FROM sales_delta"
        op = saved["operation"] if saved else operation()
        if journal and not saved:
            save(journal, dict(bounds, operation=op))
            if interrupt == "prepared":
                os.kill(os.getpid(), signal.SIGKILL)
        if not saved and seq == 3 and "LH_ARM" in os.environ:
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
            if journal:
                os.kill(os.getpid(), signal.SIGKILL)
        cur.execute(sql, operation_id=op)
        if interrupt == "consumed":
            os.kill(os.getpid(), signal.SIGKILL)
        if cur.execute("SELECT COUNT(*) FROM sales_delta").fetchone() != (0,):
            raise RuntimeError("stream not drained")
        groups = cur.execute(
            f"SELECT COUNT(*) FROM changed_groups WHERE seq={seq}"
        ).fetchone()[0]
        if journal:
            save(journal, dict(bounds, operation=op, groups=groups))
        return current, groups
    keys = changed(totals(cur, previous), totals(cur, current))
    for month, category in keys:
        cur.execute(
            "INSERT INTO changed_groups VALUES (?, CAST(? AS DATE), ?)",
            (seq, month.isoformat(), category),
        )
    return current, len(keys)


if __name__ == "__main__":
    import sys

    import shirokumalh as lh

    with lh.connect(
        "http://localhost:" + str(int(os.environ["LH_PORT"])),
        token=os.environ["LH_TOKEN"],
    ) as conn:
        extract(
            conn.cursor(),
            sys.argv[2],
            int(sys.argv[3]),
            stream=True,
            journal=Path(sys.argv[1]),
            interrupt=sys.argv[4] if len(sys.argv) == 5 else None,
        )
