"""Gap 17: conditional expressions over numeric text and local wall times."""

from datetime import datetime
from decimal import Decimal


def cases():
    result = {}

    def add(expr, expected, source=""):
        result[expr + source] = ("SELECT " + expr + source, [(expected,)])

    for fn in ("COALESCE", "NVL", "IFNULL"):
        for target in ("1", "CAST(1 AS NUMBER(8,2))", "CAST(1 AS NUMBER(38,0))"):
            for raw in ("12.375", "-0.0625"):
                add(f"{fn}('{raw}',{target})", Decimal(raw))
            add(f"{fn}(s,{target})", Decimal("12.375"), " FROM k17")
        add(f"{fn}(CAST(NULL AS VARCHAR),1)", Decimal(1))
        add(f"{fn}('1.23456',CAST(0 AS NUMBER(33,0)))", Decimal("1.23456"))
    for month, zone in (("01", "-05:00"), ("07", "-04:00")):
        stamp = f"2024-{month}-15 12:00:00"
        n = f"CAST('{stamp}' AS TIMESTAMP_NTZ)"
        z = "GREATEST(TO_TIMESTAMP_TZ('2024-01-01T00:00:00+01:00'),NULL,TO_TIMESTAMP_TZ('2024-01-02T00:00:00-03:30'))"
        for expr in (
            f"COALESCE({z},{n})",
            f"CASE WHEN TRUE THEN {n} ELSE {z} END",
            f"COALESCE(z,{n})",
            f"COALESCE({n},z)",
            f"CASE WHEN z IS NULL THEN {n} ELSE z END",
            f"TO_TIMESTAMP_TZ({n})",
        ):
            add(expr, datetime.fromisoformat(stamp + zone), " FROM k17")
    add("TRY_TO_NUMBER('" + "9" * 39 + "')", None)
    add("GREATEST('9',10)", "9")
    add("GREATEST(2,'10')", 10)
    return result
