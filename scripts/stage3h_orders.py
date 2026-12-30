"""Single-writer local publication. Amounts are integer cents, one SKU per order."""
from collections import Counter


def settle(orders, events, opening):
    """Replay immutable event IDs in arrival order. Reject the whole invalid batch."""
    stock = Counter(opening)
    balances = {}
    seen = {}
    for oid, customer, sku, sold, qty, paid in orders:
        if oid in balances or type(qty) is not int or type(paid) is not int or min(qty, paid) <= 0:
            raise ValueError("invalid order")
        balances[oid] = [qty, paid]
        stock[sku] -= qty
        if stock[sku] < 0:
            raise ValueError("insufficient opening stock")
    skus = {row[0]: row[2] for row in orders}
    for eid, oid, kind, qty, amount in events:
        payload = oid, kind, qty, amount
        if eid in seen:
            if seen[eid] != payload:
                raise ValueError("conflicting event")
            continue
        seen[eid] = payload
        if oid not in balances or kind not in ("RETURN", "CANCEL"):
            raise ValueError("unknown order or action")
        units, cents = balances[oid]
        if (type(qty) is not int or type(amount) is not int or not 0 < qty <= units
                or not 0 < amount <= cents or (qty == units) != (amount == cents)
                or (kind == "CANCEL" and qty != units)):
            raise ValueError("invalid refund")
        balances[oid] = [units - qty, cents - amount]
        stock[skus[oid]] += qty
    return [(oid, customer, sku, sold, paid, paid-balances[oid][1], *balances[oid])
            for oid, customer, sku, sold, _, paid in orders], stock


def publish(cur, orders, events, opening, version):
    """Keep all four domains behind a single Iceberg snapshot."""
    rows, stock = settle(orders, events, opening)
    cur.execute("INSERT OVERWRITE INTO order_stage VALUES " +
                ",".join(["(?,?,?,?,?,?,?,?)"]*len(rows)), tuple(x for row in rows for x in row))
    cur.execute("INSERT OVERWRITE INTO inventory_stage VALUES " +
                ",".join(["(?,?)"]*len(stock)), tuple(x for pair in stock.items() for x in pair))
    # One writer owns the staging tables and customer dimension until publication.
    join = """FROM order_stage o LEFT JOIN customer_history h ON o.customer_id=h.customer_id
        AND o.sold>=h.valid_from AND (h.valid_to IS NULL OR o.sold<h.valid_to)"""
    if cur.execute("SELECT o.oid " + join + " GROUP BY o.oid HAVING count(h.segment)<>1").fetchall():
        raise ValueError("missing or ambiguous customer version")
    cur.execute(f"""INSERT OVERWRITE INTO commerce_release
      SELECT {int(version)}, 'ORDER', o.oid, o.customer_id, o.sku, o.paid, o.refund,
        o.remaining, o.net, h.segment, h.valid_from, h.valid_to {join}
      UNION ALL SELECT {int(version)}, 'STOCK', sku, NULL, sku, NULL, NULL, available,
        NULL, NULL, NULL, NULL FROM inventory_stage
      UNION ALL SELECT {int(version)}, 'HISTORY', customer_id, customer_id,
        NULL,NULL,NULL,NULL,NULL,segment,valid_from,valid_to FROM customer_history""")
