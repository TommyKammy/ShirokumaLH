"""Pre-publication checks for an append-only batch of order adjustments."""


def adjustments(rows, last_order):
    seen = set()
    refund = units = 0
    for order, paid, amount, quantity, action, update, _ in rows:
        if action != "INSERT" or update:
            raise ValueError("expected new adjustments")
        if any(type(x) is not int for x in (order, paid, amount, quantity)):
            raise ValueError("missing or non-integer adjustment")
        if order in seen or order <= last_order:
            raise ValueError("invalid or duplicate order in batch")
        if not 0 < amount <= paid or quantity <= 0:
            raise ValueError("invalid refund or quantity")
        seen.add(order)
        refund += amount
        units += quantity
    if not seen:
        raise ValueError("empty adjustment batch")
    # This feed assigns consecutive order numbers, one settlement per order.
    if max(seen) != last_order + len(seen):
        raise ValueError("missing order in settlement sequence")
    return -refund, refund, units, len(seen)


def settlement_lineage(receipt):
    """Trace the four published values to the exact consumed input interval."""
    source_columns = {
        "SALES": "REFUND",
        "REFUNDS": "REFUND",
        "INVENTORY": "UNITS",
        "PROGRESS": "ID",
    }
    if len(receipt) != 4 or len({tuple(row[:4]) for row in receipt}) != 1:
        raise ValueError("incomplete or mixed commit")
    paths = {}
    for operation, stream, start, end, target, snapshot in receipt:
        if (
            target not in source_columns
            or target + ".VAL" in paths
            or not snapshot
            or not end
        ):
            raise ValueError("invalid target or snapshot")
        paths[target + ".VAL"] = (
            operation,
            snapshot,
            stream + "." + source_columns[target],
            start,
            end,
        )
    if len(paths) != 4:
        raise ValueError("duplicate target")
    return paths
