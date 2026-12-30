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


def queries(*, by_sku=False, start=None, stop=None, sku=None, counts=False):
    """Generate equivalent SQL for the supported monthly shapes only."""
    dims = "period,sku" if by_sku else "period"
    order = "period NULLS LAST" + (",sku NULLS LAST" if by_sku else "")
    conditions = []
    for predicate, value in (("period>=", start), ("period<", stop), ("sku=", sku)):
        if value is not None:
            if type(value) is not int or not -(2**63) <= value < 2**63:
                raise ValueError("expected BIGINT filter")
            conditions.append(predicate + str(value))
    where = " WHERE " + " AND ".join(conditions) if conditions else ""

    def query(table, amount, extra):
        return (
            f"SELECT {dims}, SUM({amount}) AS net{extra if counts else ''} FROM GD.S.{table}{where}\n"
            f"GROUP BY {dims} ORDER BY {order}"
        )

    return (
        query("raw_orders", "cents", ", COUNT(*) AS lines, COUNT(cents) AS priced"),
        query(
            "ledger",
            "net",
            ", CAST(SUM(lines) AS BIGINT) AS lines, CAST(SUM(priced) AS BIGINT) AS priced",
        ),
    )


def read(cur, **options):
    """Single refresh writer. Use an uncached connection and check twice."""
    raw, ledger = queries(**options)
    if not dirty(cur):
        rows = cur.execute(ledger).fetchall()
        if not dirty(cur):
            return "ledger", rows
    return "raw", cur.execute(raw).fetchall()
