"""Two years of sales, rolling KPIs and a saved local Superset dashboard."""
import json
import sys
import time
from collections import defaultdict
from datetime import date
from decimal import Decimal
from functools import lru_cache
from pathlib import Path

import bi_e2e as bi
from stage3f_mart import read_token
from stage3f_million import CATEGORIES, N, load_sales

DEPTS = ("Media", "Grocery", "Household", "Household", "Household")
WINDOWS = """, trends AS (
    SELECT sold_month, category, dept, lines, revenue,
        LAG(revenue,12) OVER (PARTITION BY category ORDER BY sold_month) AS prior_sales,
        AVG(CAST(revenue AS DOUBLE)) OVER (PARTITION BY category ORDER BY sold_month
            ROWS BETWEEN 2 PRECEDING AND CURRENT ROW) AS ma3,
        RANK() OVER (PARTITION BY sold_month ORDER BY revenue DESC) AS sales_rank
    FROM monthly
)
SELECT sold_month, category, dept, lines, revenue, revenue-prior_sales AS yoy_change,
       100.0 * CAST(revenue-prior_sales AS DOUBLE) / NULLIF(CAST(prior_sales AS DOUBLE),0) AS yoy_pct,
       ma3, sales_rank,
       EXTRACT(YEAR FROM sold_month)*100 + EXTRACT(MONTH FROM sold_month) AS period_id
FROM trends
"""

JOIN_FIRST = """
WITH monthly AS (
    SELECT s.sold_month, s.category, d.dept, COUNT(*) AS lines, CAST(SUM(s.net_sales) AS NUMBER(18,2)) AS revenue
    FROM mart_sales s JOIN dim_category d ON s.category = d.category
    GROUP BY s.sold_month, s.category, d.dept
)""" + WINDOWS

# One row per dimension key is checked when loading this specific mart.
ANALYSIS = """
WITH by_category AS (
    SELECT sold_month, category, COUNT(*) AS lines, CAST(SUM(net_sales) AS NUMBER(18,2)) AS revenue
    FROM mart_sales GROUP BY sold_month, category
), monthly AS (
    SELECT t.sold_month, t.category, d.dept, t.lines, t.revenue
    FROM by_category t JOIN dim_category d ON t.category = d.category
)""" + WINDOWS


@lru_cache(maxsize=1)
def baseline(count):
    # Independent integer-cent model, including the first two partial windows.
    counts, cents = defaultdict(int), defaultdict(int)
    for i in range(count):
        key = i % 24, i % 5
        counts[key] += 1
        cents[key] += i % 997 + 1
    return counts, cents


def reference(correction, count=N, changes=None):
    counts, cents = (values.copy() for values in baseline(count))
    cents[23, 3] += correction
    for i, delta in (changes or {}).items():
        key = i % 24, i % 5
        if delta is None:
            counts[key] -= 1
            cents[key] -= i % 997 + 1
        else:
            cents[key] += delta
    rows, categories, departments = {}, {}, {}
    for (m, k), value in cents.items():
        change = Decimal(value - cents[m-12, k]) / 100 if m >= 12 else None
        pct = 100 * (value - cents[m-12, k]) / cents[m-12, k] if m >= 12 else None
        months = range(max(0, m-2), m+1)
        ma = sum(cents[j, k] for j in months) / (100 * len(months))
        rank = 1 + sum(cents[m, j] > value for j in range(5))
        sales = Decimal(value) / 100
        n = counts[m, k]
        rows[date(2024 + m//12, m%12+1, 1), CATEGORIES[k]] = (DEPTS[k], n, sales, change, pct, ma, rank)
        for result, label, count, amount in ((categories, CATEGORIES[k], n, sales),
                                             (departments, DEPTS[k], 1, change or Decimal(0))):
            num, revenue = result.get(label, (0, Decimal(0)))
            result[label] = num + count, revenue + amount
    return rows, categories, departments


def verify(rows, expected):
    assert len(rows) == len(expected) == 120
    remaining = expected.copy()
    for month, category, dept, lines, sales, change, pct, ma, rank, period in rows:
        assert period == month.year * 100 + month.month
        ref = remaining.pop((month, category))
        assert (dept, lines, sales, change) == ref[:4], (month, category, ref, sales, change)
        if ref[4] is None:
            assert pct is None
        else:
            assert abs(float(pct) - ref[4]) < 1e-6, (pct, ref)
        assert abs(float(ma) - ref[5]) < 1e-6 and rank == ref[6], (ma, rank, ref)


KPI = {"SALES_RANK": "Rank", "REVENUE": "Sales", "YOY_CHANGE": "Change",
       "YOY_PCT": "YoY (%)", "MA3": "3-month average"}


def december(params, context, columns):
    # Use the same monthly dataset as the annual comparison. Only one row per
    # category can match the selected month, including for non-additive metrics.
    metrics = [dict(expressionType="SIMPLE", column=dict(column_name=col, type=columns[col]),
                    aggregate="MAX", label=label, hasCustomLabel=True, optionName="metric_" + col)
               for col, label in KPI.items()]
    params.update(metrics=metrics, show_cell_bars=False, order_desc=False, timeseries_limit_metric=metrics[0],
                  column_config={label: {"d3NumberFormat": ",.0f" if col == "SALES_RANK" else ",.4f" if col == "YOY_PCT" else ",.2f"}
                                 for col, label in KPI.items()},
                  adhoc_filters=[dict(expressionType="SIMPLE", subject="PERIOD_ID",
                                      operator="==", comparator=202512, clause="WHERE")])
    context["queries"][0].update(metrics=metrics, orderby=[[metrics[0], True]],
                                 filters=[dict(col="PERIOD_ID", op="==", val=202512)])


def save_dashboard(api, db_id, db):
    title = "Sales performance  |  2024–2025"
    did = int(api.request("POST", "/api/v1/dashboard/", expected=201,
                          json={"dashboard_title": title})["id"])
    layout = {
        "DASHBOARD_VERSION_KEY": "v2",
        "HEADER_ID": dict(type="HEADER", id="HEADER_ID", meta={"text": title}),
        "ROOT_ID": dict(type="ROOT", id="ROOT_ID", children=["GRID_ID"]),
        "GRID_ID": dict(type="GRID", id="GRID_ID", parents=["ROOT_ID"], children=["ROW-sales", "ROW-trends"]),
        "ROW-sales": dict(type="ROW", id="ROW-sales", parents=["ROOT_ID", "GRID_ID"],
                          children=[], meta={"background": "BACKGROUND_TRANSPARENT"}),
        "ROW-trends": dict(type="ROW", id="ROW-trends", parents=["ROOT_ID", "GRID_ID"],
                           children=[], meta={"background": "BACKGROUND_TRANSPARENT"}),
    }
    saved, datasets = [], {}
    for name, table, fields in [
        ("Category  /  Order lines and sales", "MART_SALES", ("ID", "NET_SALES", "CATEGORY")),
        ("Department  /  Category-months and annual change", "ANALYTICS", ("LINES", "YOY_CHANGE", "DEPT")),
        ("December 2025  /  Category ranking and year-over-year growth", "ANALYTICS",
         ("LINES", "REVENUE", "CATEGORY")),
    ]:
        trend = table == "ANALYTICS" and "CATEGORY" in fields
        row = "ROW-trends" if trend else "ROW-sales"
        parts = (db, "S", table)
        if table not in datasets:
            datasets[table] = api.create_dataset(db_id, *parts)
        dataset = datasets[table]
        ds_id = int(dataset["id"])
        columns = {c["column_name"]: c["type"] for c in dataset["data"]["columns"]}
        profile = bi.choose_profile([{"name": k, "type": columns[k]} for k in fields])
        params, context = bi.build_chart_payload(ds_id, profile)
        params["column_config"] = {profile["metric_label"]: {"d3NumberFormat": ",.2f"},
                                   "count": {"d3NumberFormat": ",.0f"}}
        if trend:
            december(params, context, columns)
        cid = api.create_chart(ds_id, name, params, context)
        api.request("PUT", f"/api/v1/chart/{cid}", json={"dashboards": [did]})
        key = f"CHART-{cid}"
        layout[row]["children"].append(key)
        layout[key] = dict(type="CHART", id=key, children=[], parents=["ROOT_ID", "GRID_ID", row],
                           meta=dict(chartId=cid, sliceName=name, height=34, width=12 if trend else 6,
                                     uuid=api.get_chart(cid)["uuid"]))
        saved.append((cid, profile, parts))
    api.request("PUT", f"/api/v1/dashboard/{did}",
                json={"position_json": json.dumps(layout), "published": True})
    return did, saved


def check_dashboard(api, saved, expected, api_times):
    def fetch(cid):
        start = time.perf_counter()
        data = api.chart_data(cid, force=True)
        api_times.append(round((time.perf_counter()-start)*1000, 2))
        return data

    visible = []
    for (cid, profile, parts), totals in zip(saved[:2], expected[1:], strict=True):
        data = fetch(cid)
        assert bi.qualified_sql(parts) in data["query"]
        actual = bi.chart_aggregate(data, profile)
        assert actual == totals, (actual, totals)
        for name, (count, revenue) in totals.items():
            visible.append(f"{name} {count:,} {revenue:,.2f}")
    cid, _, parts = saved[2]
    data = fetch(cid)
    assert bi.qualified_sql(parts) in data["query"]
    assert len(data["data"]) == 5
    assert {r["CATEGORY"] for r in data["data"]} == set(CATEGORIES)
    for row in data["data"]:
        _, _, sales, change, pct, ma, rank = expected[0][date(2025, 12, 1), row["CATEGORY"]]
        for col, value in zip(KPI.values(), (rank, sales, change, pct, ma), strict=True):
            assert abs(float(row[col])-float(value)) < 1e-6, (col, value, row)
        visible.append(f"{row['CATEGORY']} {rank} {sales:,.2f} {change:,.2f} {pct:,.4f} {ma:,.2f}")
    return visible


def setup_dimension(cur):
    cur.execute("CREATE TABLE dim_category (category VARCHAR, dept VARCHAR)")
    cur.execute("INSERT INTO dim_category VALUES " + ",".join(["(?,?)"] * len(DEPTS)),
                [v for pair in zip(CATEGORIES, DEPTS, strict=True) for v in pair])
    assert cur.execute("SELECT COUNT(DISTINCT category) FROM dim_category").fetchall() == [(len(DEPTS),)]


def time_analysis(cur, sql, expected):
    verify(cur.execute(sql).fetchall(), expected)
    samples = []
    for _ in range(5):
        start = time.perf_counter()
        rows = cur.execute(sql).fetchall()
        samples.append(round((time.perf_counter() - start) * 1000, 2))
        verify(rows, expected)
    print("Verified analytic SQL (ms)", samples, flush=True)
    return samples


def measure_layout(cur, output, batch_rows, join_first):
    """Use a fresh engine per layout. Run the high-memory uniqueness check last."""
    from stage3f_scale import ResidentMemory, measure_writes
    count = 10_000_000
    out = Path(output).resolve()
    out.mkdir(parents=True, exist_ok=True)
    cur.execute("ALTER SESSION SET USE_CACHED_RESULT = FALSE")
    with ResidentMemory().monitor() as memory:
        memory.enter("load")
        seconds = load_sales(cur, months=24, count=count, batch_rows=batch_rows)
        setup_dimension(cur)
        initial = reference(0, count)
        sql = JOIN_FIRST if join_first else ANALYSIS
        memory.enter("analysis")
        samples = time_analysis(cur, sql, initial[0])
        writes, changes = measure_writes(cur, memory)
        memory.enter("verify")
        expected = reference(0, count, changes)[0]
        for query in (ANALYSIS, JOIN_FIRST):
            verify(cur.execute(query).fetchall(), expected)
        assert cur.execute("SELECT COUNT(*), COUNT(DISTINCT id) FROM mart_sales").fetchall() == [(count-6, count-6)]
    report = dict(rows=count, join_first=join_first, batch_rows=batch_rows, inserts=count//batch_rows,
                  load_seconds=seconds, analysis_ms=samples, writes_ms=writes,
                  rss_kib=memory.peaks, samples=memory.samples, executables=memory.commands)
    (out / "layout.json").write_text(json.dumps(report, indent=2) + "\n")
    print("OK layout", count//batch_rows, "inserts", flush=True)


def check_mixed(port, cur, db, wh, local_api, chart, totals, count, memory, before, sql):
    import shirokumalh as lh
    from stage3f_scale import measure_mixed

    # Opposite ends of the table, different categories, same atomic UPDATE.
    second = count - 4
    assert 23 % 5 != second % 5 and 23 // 50000 != second // 50000
    reader_token = local_api(port, "POST", "/v1/sessions", {"user": "ADMIN"})["token"]

    def update():
        return cur.execute("UPDATE mart_sales SET net_sales=net_sales+1.00 WHERE id IN (?, ?)",
                           (23, second)).fetchall()

    def check(i, rows, data, latest, fresh_chart):
        nonlocal before
        delta = (i+1)*100
        after = reference(123456+delta, count, {second: delta})
        # Either committed snapshot is legal for each independent reader. Select
        # one version by a sentinel, then compare every KPI against that version.
        key = date(2025, 12, 1), CATEGORIES[3]
        sentinel, = [row[4] for row in rows if row[:2] == key]
        old = sentinel == before[0][key][2]
        verify(rows, (before if old else after)[0])
        observed = totals(data, count+100+2*i)
        assert observed == before[1] or observed == after[1], observed
        versions = dict(python_version="before" if old else "after",
                        superset_version="before" if observed == before[1] else "after")
        verify(latest, after[0])
        assert totals(fresh_chart, count+101+2*i) == after[1]
        before = after
        return versions

    # The reader owns a separate session. Use a fresh cursor for each call.
    with lh.connect(f"http://localhost:{port}", token=reader_token) as reader:
        rc = reader.cursor()
        rc.execute(f"USE WAREHOUSE {wh}")
        rc.execute(f"USE SCHEMA {db}.S")
        rc.execute("ALTER SESSION SET USE_CACHED_RESULT = FALSE")
        return measure_mixed(memory, lambda: reader.cursor().execute(sql).fetchall(),
                             lambda n: chart(count+100+n), update, check)


def _measure(port, cur, db, wh, local_api, token, out, count, memory):
    def phase_name(name):
        if memory:
            memory.enter(name)

    cur.execute("ALTER SESSION SET USE_CACHED_RESULT = FALSE")
    phase_name("load")
    load_seconds = load_sales(cur, months=24, count=count)
    setup_dimension(cur)
    initial = reference(0, count)
    phase_name("analysis")
    # Keep the timed Python SQL identical in all modes. The saved dashboard
    # still materializes the explicit monthly rollup as an independent check.
    sql = JOIN_FIRST if memory else ANALYSIS
    samples = time_analysis(cur, sql, initial[0])
    phase_name("verify")
    assert cur.execute("SELECT COUNT(*), COUNT(DISTINCT id) FROM mart_sales").fetchall() == [(count, count)]
    phase_name("ctas")
    cur.execute("CREATE TABLE analytics AS " + ANALYSIS)
    phase_name("superset_setup")
    report = dict(rows=count, months=24, load_seconds=load_seconds, analysis_ms=samples, renders=[],
                  python_sql="JOIN_FIRST" if memory else "ANALYSIS", dashboard_sql="ANALYSIS")
    with read_token(port, cur, db, wh, local_api, token) as pat:
        cur.execute(f"GRANT SELECT ON TABLE {db}.S.ANALYTICS TO ROLE BI_READ")
        server = bi.SupersetFixtureServer(
            bi_python=sys.executable, pat=pat,
            shirokumalh_pythonpaths=[Path("clients/python").resolve()],
        )
        try:
            server.start()
            if memory:
                memory.enter("superset_setup", server.process)
            api = bi.SupersetApi(server.base_url, server.admin_user, server.admin_password)
            api.login()
            uri = bi.build_live_uri(f"http://localhost:{port}", (db, "S", "MART_SALES"))
            db_id = int(api.create_database("ShirokumaLH sales", uri)["id"])
            did, saved = save_dashboard(api, db_id, db)
            for phase in ("before", "after"):
                if phase == "before":
                    expected = initial
                else:
                    phase_name("refresh")
                    cur.execute("UPDATE mart_sales SET net_sales=net_sales+1234.56 WHERE id=23")
                    cur.execute("INSERT OVERWRITE INTO analytics " + ANALYSIS)
                    expected = reference(123456, count)
                    assert initial[1] != expected[1] and initial[2] != expected[2]
                verify(cur.execute("SELECT * FROM analytics").fetchall(), expected[0])
                phase_name("charts")
                api_times = []
                visible = check_dashboard(api, saved, expected, api_times)
                phase_name("browser")
                print(phase, "verified three saved charts", flush=True)
                view = bi.run_browser_evidence(
                    base_url=server.base_url, user=server.admin_user, password=server.admin_password,
                    chart_id=saved[0][0], dashboard_id=did, phase=phase, evidence_dir=out,
                    expected=visible, secrets_list=[pat, token, server.admin_password, server.secret_key])
                report["renders"].append(dict(phase=phase, api_ms=api_times, display_ms=view["display_ms"],
                                              expected=visible, sha256=view["screenshot_sha256"]))
                print(phase, "display (ms)", view["display_ms"], flush=True)
            if memory:
                from stage3f_scale import measure_concurrent
                cid, profile, parts = saved[0]
                saved_context = api.get_chart(cid)["query_context"]

                def chart(upper):
                    # Same set of IDs, distinct SQL each time, no saved-chart mutation.
                    return api.post_chart_data(saved_context, force=True, where=f"ID < {upper}")

                def totals(data, upper):
                    assert bi.qualified_sql(parts) in data["query"]
                    assert str(upper) in data["query"] and not data.get("is_cached")
                    return bi.chart_aggregate(data, profile)

                def verify_chart(data, upper):
                    assert totals(data, upper) == expected[1]

                report["concurrency"] = measure_concurrent(
                    memory, count, lambda: cur.execute(sql).fetchall(),
                    lambda rows: verify(rows, expected[0]), chart, verify_chart)
                report["mixed"] = check_mixed(port, cur, db, wh, local_api, chart, totals,
                                               count, memory, expected, sql)
        finally:
            try:
                if memory:
                    memory.enter("shutdown")
            finally:
                server.stop()
    if memory:
        from stage3f_scale import measure_writes
        report["writes_ms"], changes = measure_writes(cur, memory)
        correction = (1 + len(report["mixed"]["samples"])) * 100
        changes[count-4] += correction
        verify(cur.execute(ANALYSIS).fetchall(), reference(123456+correction, count, changes)[0])
        assert cur.execute("SELECT COUNT(*) FROM mart_sales").fetchall() == [(count-6,)]
    return report


def run_dashboard(port, cur, db, wh, local_api, token, output, *, count=N):
    out = Path(output).resolve()
    out.mkdir(parents=True, exist_ok=True)
    if count == 10_000_000:
        from stage3f_scale import ResidentMemory
        with ResidentMemory().monitor() as memory:
            report = _measure(port, cur, db, wh, local_api, token, out, count, memory)
        report["executables"] = memory.commands
        report["rss_kib"] = dict(memory.peaks)
        report["samples"] = dict(memory.samples)
        for name in ("load", "analysis", "update", "delete", "merge", "charts", "browser", "concurrent", "mixed"):
            assert memory.peaks[name].get("engine", 0) > 0, name
        assert memory.peaks["browser"].get("superset", 0) > 0
    else:
        report = _measure(port, cur, db, wh, local_api, token, out, count, None)
    (out / "dashboard.json").write_text(json.dumps(report, indent=2, ensure_ascii=False) + "\n")
    print("OK dashboard: 120 monthly groups, 3 saved charts, before and after correction")
