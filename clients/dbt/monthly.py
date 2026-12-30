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


def dirty(cur):
    return cur.execute("SELECT SYSTEM$STREAM_HAS_DATA('GD.S.CHANGES')").fetchone()[0]


def refresh(cur, baseline, build, *, images=None):
    """Writer estimates only affect cost. Only the pinned MERGE consumes changes."""
    start = monotonic()
    mode = strategy(images or 1, baseline)
    if not dirty(cur):
        mode = "reuse"
    else:
        build("ledger", True, mode == "rebuild")
    print("AUTO", mode, images, monotonic() - start, flush=True)
    return mode


def read(cur):
    """Never serve a known dirty ledger. Use an uncached connection."""

    if not dirty(cur):
        rows = cur.execute(MONTHLY).fetchall()
        if not dirty(cur):
            return "ledger", rows
    return "raw", cur.execute(RAW).fetchall()
