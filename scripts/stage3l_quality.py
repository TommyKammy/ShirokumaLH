"""Pre-publication checks for an append-only batch of order adjustments."""


def adjustments(rows):
    seen = set()
    refund = units = 0
    for order, paid, amount, quantity, action, update, _ in rows:
        if action != "INSERT" or update:
            raise ValueError("expected new adjustments")
        if any(type(x) is not int for x in (order, paid, amount, quantity)):
            raise ValueError("missing or non-integer adjustment")
        if order in seen or order <= 0:
            raise ValueError("invalid or duplicate order in batch")
        if not 0 < amount <= paid or quantity <= 0:
            raise ValueError("invalid refund or quantity")
        seen.add(order)
        refund += amount
        units += quantity
    if not seen:
        raise ValueError("empty adjustment batch")
    return -refund, refund, units, 1
