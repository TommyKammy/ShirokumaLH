"""Single-writer local publication. Amounts are integer cents, one SKU per order."""

import json
from collections import Counter


def settle(orders, events, opening):
    """Replay immutable event IDs in arrival order. Reject the whole invalid batch."""
    stock = Counter(opening)
    balances = {}
    seen = {}
    for oid, customer, sku, sold, qty, paid in orders:
        if (
            oid in balances
            or type(qty) is not int
            or type(paid) is not int
            or min(qty, paid) <= 0
        ):
            raise ValueError("invalid order")
        balances[oid] = [qty, paid]
        stock[sku] -= qty
        if stock[sku] < 0:
            raise ValueError("insufficient opening stock")
    skus = {row[0]: row[2] for row in orders}
    for eid, oid, kind, qty, amount in events:
        if any(type(x) is not int for x in (eid, oid, qty, amount)):
            raise ValueError("invalid event type")
        payload = oid, kind, qty, amount
        if eid in seen:
            if seen[eid] != payload:
                raise ValueError("conflicting event")
            continue
        seen[eid] = payload
        if oid not in balances or kind not in ("RETURN", "CANCEL"):
            raise ValueError("unknown order or action")
        units, cents = balances[oid]
        if (
            type(qty) is not int
            or type(amount) is not int
            or not 0 < qty <= units
            or not 0 < amount <= cents
            or (qty == units) != (amount == cents)
            or (kind == "CANCEL" and qty != units)
        ):
            raise ValueError("invalid refund")
        balances[oid] = [units - qty, cents - amount]
        stock[skus[oid]] += qty
    return [
        (oid, customer, sku, sold, paid, paid - balances[oid][1], *balances[oid])
        for oid, customer, sku, sold, _, paid in orders
    ], stock


def publish(cur, orders, events, opening, version):
    """Keep all four domains behind a single Iceberg snapshot."""
    orders, events = list(orders), list(events)
    rows, stock = settle(orders, events, opening)
    current = cur.execute("SELECT MAX(batch) FROM commerce_release").fetchone()[0]
    if type(version) is not int or version < 1:
        raise ValueError("invalid version")
    if current is not None and current > version:
        raise ValueError("stale release")
    # Persist the order contract and exact refund IDs with the same snapshot.
    # A later full replay may add events but cannot drop or alter a paid refund.
    receipts = {}
    for oid, customer, sku, sold, qty, paid in orders:
        receipts[oid] = {
            "order": [customer, sku, sold.isoformat(), qty, paid],
            "events": {},
        }
    for eid, oid, kind, qty, amount in events:
        if type(eid) is not int:
            raise ValueError("invalid event ID")
        receipts[oid]["events"][str(eid)] = [kind, qty, amount]
    for oid, raw in cur.execute(
        "SELECT oid,receipt FROM commerce_release WHERE kind='ORDER'"
    ).fetchall():
        prior = json.loads(raw)
        if (
            oid not in receipts
            or prior["order"] != receipts[oid]["order"]
            or any(
                receipts[oid]["events"].get(k) != v for k, v in prior["events"].items()
            )
        ):
            raise ValueError("conflicting release")
    rows = [(*row, json.dumps(receipts[row[0]], sort_keys=True)) for row in rows]
    cur.execute(
        "INSERT OVERWRITE INTO order_stage VALUES "
        + ",".join(["(?,?,?,?,?,?,?,?,?)"] * len(rows)),
        tuple(x for row in rows for x in row),
    )
    cur.execute(
        "INSERT OVERWRITE INTO inventory_stage VALUES "
        + ",".join(["(?,?)"] * len(stock)),
        tuple(x for pair in stock.items() for x in pair),
    )
    # One writer owns the staging tables and customer dimension until publication.
    join = """FROM order_stage o LEFT JOIN customer_history h ON o.customer_id=h.customer_id
        AND o.sold>=h.valid_from AND (h.valid_to IS NULL OR o.sold<h.valid_to)"""
    if cur.execute(
        "SELECT o.oid " + join + " GROUP BY o.oid HAVING count(h.segment)<>1"
    ).fetchall():
        raise ValueError("missing or ambiguous customer version")
    cur.execute(f"""INSERT OVERWRITE INTO candidate_release
      SELECT {version}, 'ORDER', o.oid, o.customer_id, o.sku, o.paid, o.refund,
        o.remaining, o.net, h.segment, h.valid_from, h.valid_to, o.receipt {join}""")
    cur.execute(f"""INSERT INTO candidate_release SELECT {version}, 'STOCK', sku AS oid, CAST(NULL AS BIGINT) AS customer_id, sku,
        CAST(NULL AS BIGINT) AS paid, CAST(NULL AS BIGINT) AS refund, available, CAST(NULL AS BIGINT) AS net,
        CAST(NULL AS VARCHAR) AS segment, CAST(NULL AS DATE) AS valid_from, CAST(NULL AS DATE) AS valid_to, CAST(NULL AS VARCHAR) AS receipt FROM inventory_stage""")
    cur.execute(f"""INSERT INTO candidate_release SELECT {version}, 'HISTORY', customer_id AS oid,
        customer_id,CAST(NULL AS BIGINT) AS sku,CAST(NULL AS BIGINT) AS paid,CAST(NULL AS BIGINT) AS refund,
        CAST(NULL AS BIGINT) AS remaining,CAST(NULL AS BIGINT) AS net,segment,valid_from,valid_to,CAST(NULL AS VARCHAR) AS receipt FROM customer_history""")
    if current == version:
        for a, b in [
            ("candidate_release", "commerce_release"),
            ("commerce_release", "candidate_release"),
        ]:
            if cur.execute(
                f"SELECT COUNT(*) FROM (SELECT * FROM {a} EXCEPT ALL SELECT * FROM {b}) diff"
            ).fetchone()[0]:
                raise ValueError("conflicting release")
        return
    cur.execute(
        "INSERT OVERWRITE INTO commerce_release SELECT * FROM candidate_release"
    )
