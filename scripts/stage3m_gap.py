"""Gap 20: typed client projections and grouped numeric conversions."""

from datetime import date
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


def twenty_first():
    out = {}
    for fn in ("TRY_TO_NUMBER", "TRY_TO_DECIMAL", "TRY_TO_NUMERIC"):
        for raw, expected in [
            ("'0.12'", "0.12"),
            ("'-.005'", "-0.01"),
            ("'0.995'", None),
            ("'1'", None),
            ("NULL", None),
            ("'bad'", None),
        ]:
            expr = f"{fn}({raw},2,2)"
            out[expr] = ("SELECT " + expr, [(Decimal(expected) if expected else None,)])
        maximum = "0." + "9" * 37
        out[fn + " limit"] = (
            f"SELECT {fn}('{maximum}',37,37), {fn}('{maximum}5',37,37)",
            [(Decimal(maximum), None)],
        )
    for grain, month, day in [("day", 2, 29), ("month", 2, 1), ("year", 1, 1)]:
        sql = f"""WITH sales AS (SELECT 1 AS id, TIMESTAMP '2024-02-29 23:59:59' AS ts),
        customers AS (SELECT 1 AS id, 7 AS n)
        SELECT CAST(DATE_TRUNC('{grain}',s.ts) AS DATE) AS "Order Date", SUM(c.n) AS "Net Sales"
        FROM sales s JOIN customers c ON s.id=c.id GROUP BY 1"""
        out[grain] = (sql, [(date(2024, month, day), Decimal(7))])
    return out
