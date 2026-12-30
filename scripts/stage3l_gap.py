"""Gap 19: integer flags used in monthly BI projections."""

from decimal import Decimal


def exact(actual, expected):
    return actual == expected and all(
        type(value) is type(want)
        for row, reference in zip(actual, expected, strict=True)
        for value, want in zip(row, reference, strict=True)
    )


def cases():
    cases = {}
    for alias, op in [
        ("BIT_AND", int.__and__),
        ("BIT_OR", int.__or__),
        ("BIT_XOR", int.__xor__),
    ]:
        for n in (0, -3, 2**70 + 3, None):
            expr = f"{alias}({n if n is not None else 'NULL'},5)"
            cases[expr] = ("SELECT " + expr, [(None if n is None else op(n, 5),)])
    for n in (0, -1, 2**70, None):
        expr = f"BIT_NOT({n if n is not None else 'NULL'})"
        cases[expr] = ("SELECT " + expr, [(None if n is None else ~n,)])
    cases["flags"] = (
        "SELECT BIT_AND(flags,3),BIT_OR(flags,8),BIT_XOR(flags,1),BIT_NOT(flags) FROM (VALUES (5),(6)) t(flags) ORDER BY flags",
        [(1, 13, 4, -6), (2, 14, 7, -7)],
    )
    # Both spellings yield NUMBER(38,0), mapped to Decimal by DB-API.
    return {
        name: (
            sql,
            [tuple(None if v is None else Decimal(v) for v in row) for row in rows],
        )
        for name, (sql, rows) in cases.items()
    }
