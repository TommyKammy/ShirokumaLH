"""Gap 23 and cache-disabled local SQL regression run."""
# ruff: noqa: DTZ001 -- Snowflake TIMESTAMP_NTZ has no offset.

import sys
from datetime import date, datetime
from decimal import Decimal
from statistics import median
from time import perf_counter

import shirokumalh as lh
from stage3f_restart import admin_token
from stage3m_gap import cases, twenty_first, twenty_second


def gap23():
    doc = '{"a":[{"x":1},{"x":2}],"b":3}'

    def flat(opts, doc=doc, cols="f.path,TO_JSON(f.value)"):
        return f"SELECT {cols} FROM TABLE(FLATTEN(INPUT=>PARSE_JSON('{doc}'),{opts})) f ORDER BY f.path"

    yield "path", flat("PATH=>'a'"), [("a[0]", '{"x":1}'), ("a[1]", '{"x":2}')]
    yield "index", flat("PATH=>'a[1]'"), [("a[1].x", "2")]
    yield (
        "array",
        flat("PATH=>'a',MODE=>'ARRAY',RECURSIVE=>TRUE"),
        [("a[0]", '{"x":1}'), ("a[1]", '{"x":2}')],
    )
    yield (
        "object",
        flat("MODE=>'OBJECT',RECURSIVE=>TRUE"),
        [("a", '[{"x":1},{"x":2}]'), ("b", "3")],
    )
    yield "outer", flat("PATH=>'missing',OUTER=>TRUE"), [("missing", None)]
    yield (
        "special",
        flat("""PATH=>'["a.b"]["雪"]'""", '{"a.b":{"雪":[4]}}'),
        [('["a.b"]["雪"][0]', "4")],
    )
    yield (
        "recursive",
        flat("PATH=>'a',RECURSIVE=>TRUE", cols="f.path,TO_JSON(f.this)"),
        [
            ("a[0]", '[{"x":1},{"x":2}]'),
            ("a[0].x", '{"x":1}'),
            ("a[1]", '[{"x":1},{"x":2}]'),
            ("a[1].x", '{"x":2}'),
        ],
    )
    yield (
        "lateral",
        """SELECT f.path,TO_JSON(f.value) FROM (SELECT PARSE_JSON('{"k":[null,5]}') AS v) t,LATERAL FLATTEN(INPUT=>t.v,PATH=>'k') f ORDER BY f.path""",
        [("k[0]", "null"), ("k[1]", "5")],
    )
    for alias, expected in [
        ("hrs", datetime(2024, 1, 1, 1)),
        ("minutes", datetime(2024, 1, 1, 0, 1)),
        ("seconds", datetime(2024, 1, 1, 0, 0, 1)),
        ("msec", datetime(2024, 1, 1, 0, 0, 0, 1000)),
        ("usec", datetime(2024, 1, 1, 0, 0, 0, 1)),
        ("years", date(2025, 1, 1)),
    ]:
        yield alias, f"SELECT DATEADD({alias},1,DATE '2024-01-01')", [(expected,)]
    for expr, want in [
        ("COALESCE('0.123456789012345678',1)", Decimal("0.123456789012345678")),
        (
            "COALESCE('999999999999999999999999999999.12345678',CAST(0 AS NUMBER(2,0)))",
            Decimal("999999999999999999999999999999.12345678"),
        ),
        (
            "COALESCE('12345678901234567890123456789012345678',0)",
            Decimal(12345678901234567890123456789012345678),
        ),
        ("COALESCE('1.23456789E-7',1)", Decimal("0.000000123456789")),
        ("TRY_TO_NUMBER('1e3',38,0)", Decimal(1000)),
        ("TRY_TO_NUMBER('-.005e0',9,2)", Decimal("-0.01")),
        ("TRY_TO_NUMBER('9.99E-3',38,3)", Decimal("0.010")),
        ("TRY_TO_NUMBER('1E38',38,0)", None),
        (
            "TRY_TO_NUMBER('9.9999999999999999999999999999999999999E37',38,0)",
            Decimal("9" * 38),
        ),
        ("TRY_TO_NUMBER('  -1.235  ',8,2)", Decimal("-1.24")),
        ("COALESCE(NULL, '12.34', 1)", Decimal("12.34")),
        ("COALESCE('0.125',1)", Decimal("0.125")),
        ("DATEADD(month,1,DATE '2024-01-31')", date(2024, 2, 29)),
        ("DATEADD(year,1,DATE '2024-02-29')", date(2025, 2, 28)),
        ("DATEADD(hour,-1,DATE '2024-03-01')", datetime(2024, 2, 29, 23)),
        (
            "DATEADD(microsecond,-1,DATE '2024-01-01')",
            datetime(2023, 12, 31, 23, 59, 59, 999999),
        ),
        ("DATEADD(quarter,1,DATE '2023-11-30')", date(2024, 2, 29)),
        ("DATEADD(second,1,DATE '2024-01-01')", datetime(2024, 1, 1, 0, 0, 1)),
    ]:
        yield expr, "SELECT " + expr, [(want,)]


def measure(c):
    import duckdb
    from quickstart_scale import load_large

    with duckdb.connect() as db:
        load_large(c, db, 10000000)
        for tag, sql in [
            (
                "group",
                "SELECT category,count(*),sum(cents) FROM sales GROUP BY category ORDER BY category",
            ),
            (
                "range",
                "SELECT count(*),sum(cents) FROM sales WHERE id BETWEEN 500000 AND 550000",
            ),
            (
                "distinct",
                "SELECT category,count(distinct cents) FROM sales GROUP BY category ORDER BY category",
            ),
            (
                "decimal",
                "SELECT category,sum(cast(cents as decimal(38,2))) FROM sales GROUP BY category ORDER BY category",
            ),
        ]:
            expected = db.execute(sql).fetchall()
            samples = []
            for _ in range(4):
                start = perf_counter()
                rows = c.execute(sql).fetchall()
                samples.append(round(perf_counter() - start, 4))
                if rows != expected:
                    raise ValueError((tag, rows, expected))
            print("PERF", tag, samples, median(samples[1:]), flush=True)


def main(port, mode):
    with lh.connect(f"http://localhost:{port}", token=admin_token(port)) as conn:
        c = conn.cursor()
        for sql in [
            "CREATE WAREHOUSE WH",
            "USE WAREHOUSE WH",
            "CREATE DATABASE GD",
            "CREATE SCHEMA GD.S",
            "USE SCHEMA GD.S",
            "ALTER SESSION SET USE_CACHED_RESULT=FALSE",
        ]:
            c.execute(sql)
        failed = 0
        for num, suite in [
            (20, cases()),
            (21, twenty_first()),
            (22, twenty_second()),
            (23, {k: (q, r) for k, q, r in gap23()}),
        ]:
            errors = 0
            for name, (sql, want) in suite.items():
                try:
                    rows = c.execute(sql).fetchall()
                    if rows != want or (
                        num == 23
                        and any(
                            type(a) is not type(b)
                            for r, w in zip(rows, want, strict=True)
                            for a, b in zip(r, w, strict=True)
                        )
                    ):
                        raise ValueError(repr(rows))
                except (lh.Error, ValueError) as e:
                    print("MISS", num, name, str(e)[:160], flush=True)
                    errors += 1
            print("GAP", num, len(suite), errors, flush=True)
            failed += errors
        if mode == "perf":
            measure(c)
        if failed:
            raise SystemExit(1)


if __name__ == "__main__":
    main(int(sys.argv[1]), sys.argv[2])
