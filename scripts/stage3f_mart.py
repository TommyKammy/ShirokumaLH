"""Sales mart through the local SQL API and a disposable Apache Superset server."""
import calendar
from contextlib import contextmanager
import sys
import time
from datetime import date, datetime
from decimal import Decimal, InvalidOperation, ROUND_HALF_UP
from pathlib import Path

import bi_e2e as bi
import shirokumalh as lh

CATEGORIES = {"A": "Books", "B": "Books", "C": "Food", "D": "日用品"}
# ID, event time, SKU, signed units, net line amount (including returns).
SALES = [
    (1, "2024-02-28 09:00:00", "A", 2, "29.90"),
    (2, "2024-02-29 23:59:59", "B", 1, "5.00"),
    (3, "2024-02-29 12:00:00", "C", 1, "3.15"),
    (4, "2024-03-01 00:00:00", "A", -1, "-14.95"),
    (5, "2024-03-02 10:00:00", "B", 1, "5.00"),
    (6, "2024-03-10 10:00:00", "C", 2, "6.30"),
    (7, "2024-02-30 10:00:00", "C", 1, "3.15"),
    (8, "2024-03-11 10:00:00", "A", 1, "invalid"),
] + [
    (1000 + i, f"2024-{i // 1000 + 1:02}-{i % 28 + 1:02} 08:30:00", "D",
     i % 5 + 1, f"{i % 37 + 1}.{i % 100:02}")
    for i in range(12000)
]
MART = """
WITH cleaned AS (
    SELECT LAST_DAY(TRY_TO_TIMESTAMP(event_ts, 'YYYY-MM-DD HH24:MI:SS')) AS month_end,
           sku, units, TRY_TO_NUMBER(raw_amount,12,2) AS amount
    FROM sales_raw
)
SELECT month_end, category, COUNT(*) AS lines, SUM(amount) AS net_sales,
       SUM(units) AS total_units, DIV0NULL(SUM(amount), SUM(units)) AS avg_price
FROM cleaned c JOIN dim_sku d ON c.sku = d.sku
WHERE month_end IS NOT NULL AND amount IS NOT NULL
GROUP BY month_end, category
"""


def reference(sales):
    groups = {}
    for _, stamp, sku, units, value in sales:
        try:
            day = datetime.fromisoformat(stamp)
            amount = Decimal(value)
        except (ValueError, InvalidOperation):
            continue
        end = date(day.year, day.month, calendar.monthrange(day.year, day.month)[1])
        key = (end, CATEGORIES[sku])
        n, net, qty = groups.get(key, (0, Decimal(0), 0))
        groups[key] = n + 1, net + amount, qty + units
    rows, chart = [], {}
    for (end, category), (n, net, qty) in sorted(groups.items()):
        avg = (net / qty).quantize(Decimal("0.00000001"), rounding=ROUND_HALF_UP) if qty else 0
        rows.append((end, category, n, net, qty, avg))
        months, total = chart.get(category, (0, Decimal(0)))
        chart[category] = (months + 1, total + net)
    return rows, chart


def check_python(reader, parts, sales):
    rows, chart = reference(sales)
    sql = f"SELECT * FROM {bi.qualified_sql(parts)} ORDER BY month_end, category"
    actual = reader.execute(sql, page_size=2).fetchall()
    assert actual == rows, (actual, rows)
    assert len(rows) == 16 and sum(r[2] for r in rows) == 12006
    assert all(isinstance(r[3], Decimal) and isinstance(r[5], Decimal) for r in actual)
    return chart


def check_chart(api, chart_id, profile, parts, expected):
    start = time.perf_counter()
    result = api.chart_data(chart_id, force=True)
    elapsed = time.perf_counter() - start
    assert bi.qualified_sql(parts) in result["query"], result["query"]
    actual = bi.chart_aggregate(result, profile)
    assert actual == expected, (actual, expected)
    print(f"OK sales mart: Python + Superset ({elapsed:.3f}s chart API), {actual}")


@contextmanager
def saved_chart(origin, pat, parts, fields, identifier, *, second_user=False, metric="NET_SALES"):
    db = parts[0]
    server = bi.SupersetFixtureServer(
        bi_python=sys.executable, pat=pat,
        shirokumalh_pythonpaths=[Path("clients/python").resolve(), Path("clients/bi").resolve()],
    )
    try:
        if second_user:
            import secrets
            server.second_password = secrets.token_urlsafe(24)
        server.start()
        api = bi.SupersetApi(server.base_url, server.admin_user, server.admin_password)
        api.login()
        uri = bi.build_live_uri(origin, parts)
        db_id = int(api.create_database("ShirokumaLH sales", uri)["id"])
        assert parts[2] in api.tables(db_id, db, "S")
        dataset = api.create_dataset(db_id, *parts)
        ds_id = int(dataset["id"])
        columns = {c["column_name"]: c["type"] for c in dataset["data"]["columns"]}
        assert set(columns) == fields, columns
        profile = bi.choose_profile([{"name": k, "type": columns[k]}
                                     for k in (identifier, metric, "CATEGORY")])
        assert profile["metric_label"] == f"SUM({metric})"
        params, context = bi.build_chart_payload(ds_id, profile)
        chart_id = api.create_chart(ds_id, "Sales by category", params, context)
        if second_user:
            other = bi.SupersetApi(server.base_url, "analyst2", server.second_password)
            other.login()
            yield api, chart_id, profile, other
        else:
            yield api, chart_id, profile
    finally:
        server.stop()


def run_chart(origin, pat, cur, db):
    parts = (db, "S", "MART_SALES")
    fields = {"MONTH_END", "CATEGORY", "LINES", "NET_SALES", "TOTAL_UNITS", "AVG_PRICE"}
    with lh.connect(origin, token=pat) as conn:
        reader = conn.cursor()
        expected = check_python(reader, parts, SALES)
        with saved_chart(origin, pat, parts, fields, "LINES") as (api, chart_id, profile):
            check_chart(api, chart_id, profile, parts, expected)

            # A late correction must be visible to the same reader and saved chart.
            cur.execute("UPDATE sales_raw SET raw_amount = ? WHERE id = ?", ("7.20", 6))
            cur.execute("INSERT OVERWRITE INTO mart_sales " + MART)
            corrected = [(*row[:4], "7.20") if row[0] == 6 else row for row in SALES]
            refreshed = check_python(reader, parts, corrected)
            assert expected != refreshed
            check_chart(api, chart_id, profile, parts, refreshed)


def verify_mart(port, cur, db, wh, local_api, token):
    cur.execute("CREATE TABLE dim_sku (sku VARCHAR, category VARCHAR)")
    cur.execute("INSERT INTO dim_sku VALUES " + ",".join(["(?,?)"] * len(CATEGORIES)),
                [x for item in CATEGORIES.items() for x in item])
    cur.execute("""CREATE TABLE sales_raw
        (id BIGINT, event_ts VARCHAR, sku VARCHAR, units BIGINT, raw_amount VARCHAR)""")
    for start in range(0, len(SALES), 500):
        chunk = SALES[start:start + 500]
        cur.execute("INSERT INTO sales_raw VALUES " + ",".join(["(?,?,?,?,?)"] * len(chunk)),
                    [x for row in chunk for x in row])
    cur.execute("CREATE TABLE mart_sales AS " + MART)
    with read_token(port, cur, db, wh, local_api, token) as pat:
        run_chart(f"http://localhost:{port}", pat, cur, db)


@contextmanager
def read_token(port, cur, db, wh, local_api, token, *, released=False, monthly=False, monthly_view=False, sales=False):
    # This account is local to the temporary Node process.
    cur.execute("CREATE ROLE BI_READ")
    cur.execute("GRANT ROLE BI_READ TO USER ADMIN")
    cur.execute(f"GRANT USAGE ON WAREHOUSE {wh} TO ROLE BI_READ")
    cur.execute(f"ALTER USER ADMIN SET DEFAULT_WAREHOUSE = {wh}")
    cur.execute(f"GRANT USAGE ON DATABASE {db} TO ROLE BI_READ")
    cur.execute(f"GRANT USAGE ON SCHEMA {db}.S TO ROLE BI_READ")
    table = "SALES" if sales else "MONTHLY" if monthly else "RELEASED" if released else "MART_SALES"
    if monthly_view:
        cur.execute(f"GRANT SELECT ON VIEW {db}.S.MONTHLY TO ROLE BI_READ")
    else:
        cur.execute(f"GRANT SELECT ON TABLE {db}.S.{table} TO ROLE BI_READ")
    with reader_pat(port, local_api, token) as value:
        yield value


@contextmanager
def reader_pat(port, local_api, token):
    """Issue a read PAT without changing the established publication grants."""
    pat = local_api(port, "POST", "/v1/pats", {
        "role": "BI_READ", "purpose": "read", "expires_at": int(time.time()*1000) + 3600000,
    }, token)
    try:
        yield pat["token"]
    finally:
        local_api(port, "DELETE", f"/v1/pats/{pat['id']}", token=token)
