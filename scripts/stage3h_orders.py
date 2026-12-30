"""Single-writer local publication. Amounts are integer cents, one line per (order, SKU)."""

import json
from collections import Counter


def settle(orders, events, opening):
    rows, stock, _ = allocate(list(orders), events, opening)
    return rows, stock


def allocate(orders, events, opening):
    """Replay immutable event IDs in arrival order. Reject the whole invalid batch."""
    stock = Counter(opening)
    if any(type(k) is not int or type(v) is not int or v < 0 for k, v in stock.items()):
        raise ValueError("invalid opening inventory")
    balances = {}
    # Accounting dates belong to SKU lines. The buyer is fixed per order.
    customers = {}
    skus = {}
    seen = {}
    for oid, customer, sku, sold, qty, paid in orders:
        if (
            any(type(x) is not int for x in (oid, customer, sku))
            or (oid, sku) in balances
            or customers.setdefault(oid, customer) != customer
            or type(qty) is not int
            or type(paid) is not int
            or min(qty, paid) <= 0
        ):
            raise ValueError("invalid order")
        balances[oid, sku] = [qty, paid]
        skus.setdefault(oid, []).append(sku)
        stock[sku] -= qty
        if stock[sku] < 0:
            raise ValueError("insufficient opening stock")
    for event in events:
        if len(event) == 5:
            eid, oid, kind, qty, amount = event
            if len(skus.get(oid, [])) != 1:
                raise ValueError("explicit SKU required")
            sku = skus[oid][0]
        else:
            eid, oid, sku, kind, qty, amount = event
        if any(type(x) is not int for x in (eid, oid, sku, qty, amount)):
            raise ValueError("invalid event type")
        payload = oid, sku, kind, qty, amount
        if eid in seen:
            if seen[eid] != payload:
                raise ValueError("conflicting event")
            continue
        seen[eid] = payload
        if (oid, sku) not in balances or kind not in ("RETURN", "CANCEL"):
            raise ValueError("unknown order or action")
        units, cents = balances[oid, sku]
        if (
            type(qty) is not int
            or type(amount) is not int
            or not 0 < qty <= units
            or not 0 < amount <= cents
            or (qty == units) != (amount == cents)
            or (kind == "CANCEL" and qty != units)
        ):
            raise ValueError("invalid refund")
        balances[oid, sku] = [units - qty, cents - amount]
        stock[sku] += qty
    return (
        [
            (
                oid,
                customer,
                sku,
                sold,
                paid,
                paid - balances[oid, sku][1],
                *balances[oid, sku],
            )
            for oid, customer, sku, sold, _, paid in orders
        ],
        stock,
        seen,
    )


def publish(cur, orders, events, opening, version, *, after_commit=None, before_commit=None, monthly=None):
    """Keep all four domains behind a single Iceberg snapshot."""
    orders, events = list(orders), list(events)
    rows, stock, seen = allocate(orders, events, opening)
    current = cur.execute("SELECT MAX(batch) FROM commerce_release").fetchone()[0]
    if type(version) is not int or version < 1:
        raise ValueError("invalid version")
    if current is not None and current > version:
        raise ValueError("stale release")
    # Persist the order contract and exact refund IDs with the same snapshot.
    # A later full replay may add events but cannot drop or alter a paid refund.
    receipts = {}
    for oid, customer, sku, sold, qty, paid in orders:
        receipts[oid, sku] = {
            "order": [customer, sku, sold.isoformat(), qty, paid],
            "events": {},
        }
    for eid, (oid, sku, kind, qty, amount) in seen.items():
        if type(eid) is not int:
            raise ValueError("invalid event ID")
        receipts[oid, sku]["events"][str(eid)] = [kind, qty, amount]
    for oid, sku, raw in cur.execute(
        "SELECT oid,sku,receipt FROM commerce_release WHERE kind='ORDER'"
    ).fetchall():
        prior = json.loads(raw)
        if (
            (oid, sku) not in receipts
            or prior["order"] != receipts[oid, sku]["order"]
            or any(
                receipts[oid, sku]["events"].get(k) != v
                for k, v in prior["events"].items()
            )
        ):
            raise ValueError("conflicting release")
    rows = [
        (*row, json.dumps(receipts[row[0], row[2]], sort_keys=True)) for row in rows
    ]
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
        "SELECT o.oid "
        + join
        + " GROUP BY o.oid,o.sku HAVING count(*)<>1 OR count(h.segment)<>1"
    ).fetchall():
        raise ValueError("missing or ambiguous customer version")
    cur.execute(f"""INSERT OVERWRITE INTO candidate_release
      SELECT {version}, 'ORDER', o.oid, o.customer_id, o.sku, o.paid, o.refund,
        o.remaining, o.net, h.segment, h.valid_from, h.valid_to, o.receipt {join}""")
    cur.execute(f"""INSERT INTO candidate_release SELECT {version}, 'STOCK', sku AS oid, CAST(NULL AS BIGINT) AS customer_id, sku,
        CAST(NULL AS BIGINT) AS paid, CAST(NULL AS BIGINT) AS refund, available, CAST(NULL AS BIGINT) AS net,
        CAST(NULL AS VARCHAR) AS segment, CAST(NULL AS DATE) AS valid_from, CAST(NULL AS DATE) AS valid_to, CAST(NULL AS VARCHAR) AS receipt FROM inventory_stage""")
    # Replays compare both multisets without materializing the history in staging.
    history = f"""SELECT CAST({version} AS BIGINT) AS batch, 'HISTORY' AS kind, customer_id AS oid,
        customer_id,CAST(NULL AS BIGINT) AS sku,CAST(NULL AS BIGINT) AS paid,CAST(NULL AS BIGINT) AS refund,
        CAST(NULL AS BIGINT) AS remaining,CAST(NULL AS BIGINT) AS net,segment,valid_from,valid_to,CAST(NULL AS VARCHAR) AS receipt FROM customer_history"""
    if monthly is not None:
        # The single publisher owns both staging tables until the final swap.
        monthly(cur, version, rows)
    if current == version:
        expected = "(SELECT * FROM candidate_release UNION ALL " + history + ") expected_rows"
        for a, b in [
            (expected, "commerce_release"),
            ("commerce_release", expected),
        ]:
            if cur.execute(
                f"SELECT COUNT(*) FROM (SELECT * FROM {a} EXCEPT ALL SELECT * FROM {b}) diff"
            ).fetchone()[0]:
                raise ValueError("conflicting release")
        return
    from stage3j_release import prepare

    sql = prepare(cur, current, version, history)
    if before_commit:
        before_commit()
    cur.execute(sql)
    if after_commit:
        after_commit()


def setup_release(cur):
    cur.execute(
        "CREATE TABLE order_stage (oid BIGINT,customer_id BIGINT,sku BIGINT,sold DATE,paid BIGINT,refund BIGINT,remaining BIGINT,net BIGINT,receipt VARCHAR)"
    )
    cur.execute("CREATE TABLE inventory_stage (sku BIGINT,available BIGINT)")
    target = "commerce_files"
    cur.execute(f"""CREATE TABLE {target} (batch BIGINT,kind VARCHAR,oid BIGINT,
        customer_id BIGINT,sku BIGINT,paid BIGINT,refund BIGINT,remaining BIGINT,net BIGINT,
        segment VARCHAR,valid_from DATE,valid_to DATE,receipt VARCHAR)""")
    from stage3j_release import COLUMNS
    cur.execute("ALTER TABLE commerce_files CLUSTER BY (oid)")
    # Physical batch tracks last change. Resolve the logical release from
    # the same pinned scan, including for unchanged historical records.
    cur.execute("CREATE VIEW commerce_release AS SELECT MAX(batch) OVER () AS batch," +
                COLUMNS.split(",", 1)[1] + " FROM commerce_files")
    cur.execute("CREATE TABLE release_deletes AS SELECT * FROM commerce_files")
    cur.execute(f"CREATE TABLE candidate_release AS SELECT * FROM {target}")
