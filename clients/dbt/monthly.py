"""Single-writer monthly mart. Only the refresh job consumes CHANGES."""

from time import monotonic

RAW = """SELECT period, SUM(cents) AS net FROM GD.S.raw_orders
GROUP BY period ORDER BY period NULLS LAST"""
MONTHLY = """SELECT period, SUM(net) AS net FROM GD.S.ledger
GROUP BY period ORDER BY period NULLS LAST"""


def strategy(events, rows):
    """UPDATE produces two events. Recompute from 1% changed images."""
    if events < 0 or rows <= 0:
        raise ValueError("invalid change or baseline count")
    if not events:
        return "reuse"
    return "rebuild" if events * 100 >= rows else "incremental"


def refresh(cur, baseline, build):
    start = monotonic()
    events = cur.execute("SELECT COUNT(*) FROM GD.S.changes").fetchone()[0]
    mode = strategy(events, baseline)
    if mode != "reuse":
        build("ledger", True, mode == "rebuild")
    print("AUTO", mode, events, monotonic() - start, flush=True)
    return mode


def read(cur):
    """Never serve a known dirty ledger. Use an uncached connection."""

    def dirty():
        return cur.execute("SELECT SYSTEM$STREAM_HAS_DATA('GD.S.CHANGES')").fetchone()[
            0
        ]

    if not dirty():
        rows = cur.execute(MONTHLY).fetchall()
        if not dirty():
            return "ledger", rows
    return "raw", cur.execute(RAW).fetchall()
