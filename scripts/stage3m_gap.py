"""Gap 20: typed client projections and grouped numeric conversions."""

from decimal import Decimal


def cases():
    out = {}
    for fn in ("TRY_TO_NUMBER", "TRY_TO_DECIMAL", "TRY_TO_NUMERIC"):
        for raw, value in [
            ("'-1.235'", "-1.24"),
            ("'99.995'", None),
            ("NULL", None),
            ("'bad'", None),
            ("'0.005'", "0.01"),
        ]:
            expr = f"{fn}({raw},4,2)"
            out[expr] = ("SELECT " + expr, [(Decimal(value) if value else None,)])
        expr = f"{fn}('{'9' * 38}',38,0)"
        out[expr] = ("SELECT " + expr, [(Decimal("9" * 38),)])
        out[fn + " grouped"] = (
            f"""WITH sales AS (SELECT k,{fn}(v,9,2) AS price
        FROM (VALUES (1,'1.25'),(1,'-0.05'),(2,'x')) t(k,v))
        SELECT k,SUM(price) AS net FROM sales GROUP BY k ORDER BY k""",
            [(1, Decimal("1.20")), (2, None)],
        )
    return out
