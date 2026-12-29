"""Reproducible local development benchmark. Run via stage3f-native.sh --million."""
import json
import statistics
import time
from collections import defaultdict
from datetime import date
from decimal import Decimal

import bi_e2e as bi
from stage3f_mart import read_token, saved_chart

N = 1_000_000
CATEGORIES = ("Books", "Food", "日用品", "Home", "Tools")
KEYS = (520101, 520107, 520139)
GROUP_SQL = """SELECT sold_month, category, COUNT(*), SUM(units), SUM(net_sales)
    FROM mart_sales GROUP BY sold_month, category ORDER BY sold_month, category"""


def load_sales(
    cur, months=12, count=N, batch_rows=50_000, *, cardinalities=(), extreme=False, random_values=None
):
    assert batch_rows in (50_000, 100_000) and count > 0 and count % batch_rows == 0
    extra_columns = "".join(f", price_{int(n)} NUMBER(12,2)" for n in cardinalities)
    extra_values = "".join(
        f", CAST((id%{int(n)}+1)*0.01 AS NUMBER(12,2))" for n in cardinalities
    )
    if extreme:
        extra_columns += ", sparse_n NUMBER(12,0), wide_n NUMBER(38,0)"
        extra_values += """, (id%100000)*19997,
            CASE WHEN id%200000 < 100000
              THEN CAST('10000000000000000000000000000000000000' AS NUMBER(38,0)) + id%100000
              ELSE CAST('-10000000000000000000000000000000000000' AS NUMBER(38,0)) - id%100000 END"""
    join = ""
    if random_values is not None:
        assert len(random_values) == 5000
        if not extreme:
            extra_columns += ", sparse_n NUMBER(12,0)"
            extra_values += ", (id%100000)*19997"
        cur.execute("CREATE TABLE samples (k BIGINT, v NUMBER(38,0))")
        for start in range(0, len(random_values), 500):
            data = ",".join(
                f"({k},CAST('{v}' AS NUMBER(38,0)))"
                for k, v in enumerate(random_values[start : start + 500], start)
            )
            cur.execute("INSERT INTO samples VALUES " + data)
        join = " JOIN samples ON id%5000=k"
        extra_columns += ", random_n NUMBER(38,0)"
        extra_values += """, CASE WHEN id%100000 < 50000 THEN v + CAST(FLOOR((id%50000)/5000) AS BIGINT)
              ELSE CAST(1 AS NUMBER(38,0)) - v - CAST(FLOOR((id%50000)/5000) AS BIGINT) END"""
    cur.execute(f"""CREATE TABLE mart_sales (id BIGINT, sold_month DATE, category VARCHAR,
                 units BIGINT, net_sales NUMBER(12,2){extra_columns})""")
    cur.execute("CREATE TABLE delta_sales (id BIGINT)")
    cur.execute("INSERT INTO delta_sales VALUES (?), (?), (?)", KEYS)
    # One INSERT per range of consecutive IDs. Avoid a million client round trips.
    digits = ",".join(f"({i})" for i in range(10))
    case = " ".join(f"WHEN {i} THEN '{s}'" for i, s in enumerate(CATEGORIES))
    start = time.perf_counter()
    for offset in range(0, count, batch_rows):
        cur.execute(f"""INSERT INTO mart_sales
            WITH digits AS (SELECT * FROM (VALUES {digits}) t(n)),
            sales AS (SELECT {offset}+a.n+10*b.n+100*c.n+1000*d.n+10000*e.n AS id
                      FROM digits a CROSS JOIN digits b CROSS JOIN digits c
                      CROSS JOIN digits d CROSS JOIN digits e WHERE e.n < {batch_rows // 10_000})
            SELECT id, DATEADD(month,id%{months},DATE '2024-01-01'),
                   CASE id%5 {case} END, id%7+1,
                   CAST((id%997+1)*0.01 AS NUMBER(12,2)){extra_values} FROM sales{join}""")
        if offset % 250000 == 0:
            print("Loaded", offset + batch_rows, flush=True)
    seconds = round(time.perf_counter()-start, 3)
    print(f"Load {count} rows: {seconds}s", flush=True)
    return seconds


def reference():
    # Integer cents throughout the oracle. No results from the server enter it.
    groups = defaultdict(lambda: [0, 0, 0])
    for i in range(N):
        row = groups[i % 12, i % 5]
        row[0] += 1
        row[1] += i % 7 + 1
        row[2] += i % 997 + 1
    return groups


def check(groups, rows, result, profile, parts):
    expected, by_category = {}, {}
    for (month, k), (n, units, cents) in groups.items():
        label = CATEGORIES[k]
        net = Decimal(cents) / 100
        expected[date(2024, month+1, 1), label] = (n, units, net)
        count, sales = by_category.get(label, (0, Decimal(0)))
        by_category[label] = count+n, sales+net
    assert len(rows) == len(expected) == 60
    for month, label, *metrics in rows:
        assert tuple(metrics) == expected.pop((month, label)), (month, label, metrics)
    assert bi.qualified_sql(parts) in result["query"]
    actual = bi.chart_aggregate(result, profile)
    assert actual == by_category, (actual, by_category)


def benchmark(port, cur, db, wh, local_api, token):
    cur.execute("ALTER SESSION SET USE_CACHED_RESULT = FALSE")
    load_sales(cur)
    assert cur.execute("SELECT COUNT(*), MIN(id), MAX(id), COUNT(DISTINCT id) FROM mart_sales").fetchall() == [
        (N, 0, N-1, N)]
    parts = (db, "S", "MART_SALES")
    fields = {"ID", "SOLD_MONTH", "CATEGORY", "UNITS", "NET_SALES"}
    groups = reference()
    samples = defaultdict(list)
    origin = f"http://localhost:{port}"
    with read_token(port, cur, db, wh, local_api, token) as pat, \
            saved_chart(origin, pat, parts, fields, "ID") as (api, chart_id, profile):
        check(groups, cur.execute(GROUP_SQL).fetchall(),
              api.chart_data(chart_id, force=True), profile, parts)
        for r in range(6):
            def timed(label, call):
                start = time.perf_counter()
                result = call()
                ms = (time.perf_counter()-start) * 1000
                if r:
                    samples[label].append(ms)
                print(f"round={r} {label}={ms:.1f}ms", flush=True)
                return result

            # Each write changes the table version. Check all three changes
            # independently by touching different groups and different files.
            i, j = 120000+r, 920000+r
            timed("update", lambda: cur.execute(
                "UPDATE mart_sales SET units=units+1 WHERE id=?", (i,)).fetchall())
            groups[i % 12, i % 5][1] += 1
            timed("delete", lambda: cur.execute(
                "DELETE FROM mart_sales WHERE id=?", (j,)).fetchall())
            row = groups[j % 12, j % 5]
            row[0] -= 1
            row[1] -= j % 7 + 1
            row[2] -= j % 997 + 1
            timed("merge", lambda: cur.execute("""MERGE INTO mart_sales t USING delta_sales s
                ON t.id=s.id WHEN MATCHED THEN UPDATE SET net_sales=t.net_sales+1""").fetchall())
            for key in KEYS:
                groups[key % 12, key % 5][2] += 100
            rows = timed("aggregate", lambda: cur.execute(GROUP_SQL).fetchall())
            result = timed("superset", lambda: api.chart_data(chart_id, force=True))
            check(groups, rows, result, profile, parts)
        assert cur.execute("SELECT COUNT(*) FROM mart_sales").fetchall() == [(N-6,)]
    for label, values in samples.items():
        print(json.dumps(dict(name=label, ms=[round(x, 2) for x in values],
                              median_ms=round(statistics.median(values), 2))))
    print("OK million rows: 60 monthly groups and 5 Superset categories after every round")
