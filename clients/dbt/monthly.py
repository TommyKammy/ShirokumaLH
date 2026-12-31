"""Single-writer monthly mart. Only the refresh job consumes CHANGES."""

from __future__ import annotations

import json
from dataclasses import asdict, dataclass
from time import monotonic

RAW = """SELECT period, SUM(cents) AS net FROM GD.S.raw_orders
GROUP BY period ORDER BY period NULLS LAST"""
MONTHLY = """SELECT period, SUM(net) AS net FROM GD.S.ledger
GROUP BY period ORDER BY period NULLS LAST"""


@dataclass
class WriterEstimate:
    """Track committed writes from a single owner without scanning the stream."""

    rows: int = 0
    images: int = 0

    def record(self, action, count):
        if action not in ("INSERT", "UPDATE", "DELETE") or count < 0:
            raise ValueError("invalid committed write")
        if action != "INSERT" and count > self.rows:
            raise ValueError("affected rows exceed current size")
        self.rows += {"INSERT": count, "UPDATE": 0, "DELETE": -count}[action]
        self.images += count * (2 if action == "UPDATE" else 1)

    def refresh(self, cur, build):
        # Empty source with pending deletions must clear the ledger.
        mode = refresh(cur, max(1, self.rows), build, images=self.images)
        self.images = 0
        return mode


def strategy(events, rows):
    """UPDATE produces two events. Recompute from 1% changed images."""
    if events < 0 or rows <= 0:
        raise ValueError("invalid change or baseline count")
    if not events:
        return "reuse"
    return "rebuild" if events * 100 >= rows else "incremental"


def dirty(cur):
    return cur.execute("SELECT SYSTEM$STREAM_HAS_DATA('GD.S.CHANGES')").fetchone()[0]


@dataclass(frozen=True)
class RefreshDecision:
    mode: str
    reason: str
    baseline_rows: int
    estimated_images: int | None
    effective_images: int
    threshold_images: int


def explain_refresh(baseline, images, *, pending):
    """Explain the writer hint and the authoritative non-consuming Stream check."""
    effective = images or 1
    mode = strategy(effective, baseline)
    if not pending:
        mode, reason, effective = "reuse", "STREAM_CLEAN", 0
    elif not images:
        reason = "STREAM_DIRTY_ASSUME_ONE"
    else:
        reason = "AT_OR_ABOVE_ONE_PERCENT" if mode == "rebuild" else "BELOW_ONE_PERCENT"
    return RefreshDecision(
        mode, reason, baseline, images, effective, (baseline + 99) // 100
    )


def refresh(cur, baseline, build, *, images=None):
    """Writer estimates only affect cost. Only the pinned MERGE consumes changes."""
    start = monotonic()
    decision = explain_refresh(baseline, images, pending=dirty(cur))
    print("AUTO_DECISION", json.dumps(asdict(decision), sort_keys=True), flush=True)
    if decision.mode != "reuse":
        build("ledger", True, decision.mode == "rebuild")
    print("AUTO", decision.mode, images, monotonic() - start, flush=True)
    return decision.mode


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
