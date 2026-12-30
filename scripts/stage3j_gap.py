"""Sixteenth gap: typed NULL, extrema, coercion and calendar expressions."""

from datetime import date, datetime
from decimal import Decimal


def cases():
    x = "CAST('1.20' AS NUMBER(8,2))"
    y = "CAST('1.205' AS NUMBER(9,3))"
    big = "99999999999999999999999999999999999999"
    d = "DATE '2024-02-29'"
    t = "TO_TIMESTAMP_TZ('2024-03-01T00:15:00+05:30')"
    u = "TO_TIMESTAMP_TZ('2024-02-29T20:30:00-03:30')"
    expressions = {
        f"COALESCE(GREATEST({t},{u}),TIMESTAMP '2024-01-01 00:00:00')": datetime.fromisoformat(
            "2024-02-29T20:30:00-03:30"
        ),
        f"DATE_TRUNC('month',{d}) + INTERVAL '1 hour'": datetime(2024, 2, 1, 1),  # noqa: DTZ001
        f"LEAST_IGNORE_NULLS(CAST(NULL AS VARCHAR),{d})": "2024-02-29",
        "GREATEST_IGNORE_NULLS('9',NULL,10)": "9",
        "LEAST('9',10)": "10",
        f"GREATEST({t},{u}) + INTERVAL '1 day'": datetime.fromisoformat(
            "2024-03-01T20:30:00-03:30"
        ),
        f"INTERVAL '1 day' + LEAST_IGNORE_NULLS({t},NULL,{u})": datetime.fromisoformat(
            "2024-03-02T00:15:00+05:30"
        ),
        "GREATEST(2,NULL,7)": None,
        "LEAST(NULL,-3,8)": None,
        "GREATEST('a','z',NULL)": None,
        f"LEAST({x},NULL,{y})": None,
        f"GREATEST({x},{y})": Decimal("1.205"),
        f"LEAST({x},{y})": Decimal("1.200"),
        "GREATEST_IGNORE_NULLS(1,NULL,5,-4)": 5,
        "LEAST_IGNORE_NULLS(NULL,5,-4)": -4,
        "LEAST_IGNORE_NULLS(NULL,NULL)": None,
        "GREATEST_IGNORE_NULLS(CAST(NULL AS NUMBER(8,2)),NULL)": None,
        "LEAST_IGNORE_NULLS('z',NULL,'a')": "a",
        "GREATEST_IGNORE_NULLS('氷','雪',NULL)": "雪",
        f"GREATEST_IGNORE_NULLS({x},NULL,{y})": Decimal("1.205"),
        f"LEAST_IGNORE_NULLS(NULL,{x},{y})": Decimal("1.200"),
        f"GREATEST_IGNORE_NULLS(CAST('{big}' AS NUMBER),NULL,CAST(1 AS NUMBER))": Decimal(
            big
        ),
        f"LEAST_IGNORE_NULLS({d},NULL,DATEADD(day,1,{d}))": date(2024, 2, 29),
        f"GREATEST_IGNORE_NULLS({d},NULL,DATEADD(day,1,{d}))": date(2024, 3, 1),
        f"LEAST_IGNORE_NULLS(NULL,{t},{u})": datetime.fromisoformat(
            "2024-03-01T00:15:00+05:30"
        ),
        f"GREATEST_IGNORE_NULLS({t},NULL,{u})": datetime.fromisoformat(
            "2024-02-29T20:30:00-03:30"
        ),
        "COALESCE('17',1)": 17,
        "COALESCE(NULL,'-3',1)": -3,
        "COALESCE('12.375',CAST(2 AS NUMBER(8,2)))": Decimal("12.375"),
        "COALESCE(NULLIF('7','7'),2)": 2,
        "COALESCE(TRY_TO_DECIMAL('bad',8,2),1.25)": Decimal("1.25"),
        "IFF(EQUAL_NULL(NULL,NULL),NULLIFZERO(0),1)": None,
        "NVL2(NULL,1,COALESCE(NULL,3))": 3,
        f"ROUND(GREATEST_IGNORE_NULLS({x},{y},NULL),2)": Decimal("1.21"),
        f"DATEADD(hour,25,{d})": datetime(2024, 3, 1, 1),  # noqa: DTZ001 — TIMESTAMP_NTZ
        f"ADD_MONTHS({d},1)": date(2024, 3, 31),
        f"DATEADD(month,1,{d})": date(2024, 3, 29),
        f"DATE_TRUNC('month',DATEADD(day,1,{d}))": date(2024, 3, 1),
        f"COALESCE(CAST(NULL AS DATE),LEAST_IGNORE_NULLS(NULL,{d}))": date(2024, 2, 29),
    }
    return {expr: ("SELECT " + expr, [(value,)]) for expr, value in expressions.items()}


def same_result(actual, expected):
    # datetime equality alone compares instants and silently accepts lost offsets.
    if actual != expected:
        return False
    a, e = actual[0][0], expected[0][0]
    return type(a) is type(e) and (
        not isinstance(e, datetime) or a.isoformat() == e.isoformat()
    )
