"""Two independent Python writers and a saved Superset chart on one sales table."""
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from decimal import Decimal
import json
from pathlib import Path
import threading
import time

import bi_e2e as bi
import shirokumalh as lh
from stage3f_dashboard import JOIN_FIRST, reference, setup_dimension, verify
from stage3f_mart import read_token, saved_chart
from stage3f_million import CATEGORIES, load_sales


def update(cur, keys, amount):
    try:
        rows = cur.execute(f"UPDATE mart_sales SET net_sales=net_sales+{amount}.00 "
                           "WHERE id IN (?,?)", keys).fetchall()
    except lh.Error as exc:
        # Only the exact local check_physical_write fence is observable here.
        # Keep 40003 distinct from retryable serialization failures.
        if (exc.sqlstate == "40003" and exc.code == "OPERATION_OUTCOME_UNKNOWN"
                and exc.message == "A pending commit on this table requires reconciliation."):
            return "pending_fence"
        if exc.sqlstate != "40001" or exc.code not in ("COMMIT_CONFLICT", "CATALOG_VERSION_CHANGED"):
            raise
        return exc.code
    assert rows == [(2,)], rows
    return "ok"


def race(pool, first, second, chart):
    barrier = threading.Barrier(3)

    def timed(call):
        barrier.wait(timeout=30)
        start = time.perf_counter()
        result = call()
        return start, time.perf_counter(), result

    b = pool.submit(timed, second)
    reader = pool.submit(timed, chart)
    a = timed(first)
    b, reader = b.result(), reader.result()
    overlap = min(a[1], b[1], reader[1]) - max(a[0], b[0], reader[0])
    assert overlap > 0, "no overlap between both writers and the BI request"

    def ms(t):
        return round((t[1]-t[0])*1000, 2)

    return dict(a=a[2], b=b[2], a_ms=ms(a), b_ms=ms(b), superset_ms=ms(reader),
                overlap_ms=round(overlap*1000, 2)), reader[2]


def check_keys(cur, keys, changes):
    marks = ",".join("?" for _ in keys)
    actual = cur.execute(f"SELECT id,net_sales FROM mart_sales WHERE id IN ({marks}) ORDER BY id",
                         keys).fetchall()
    expected = [(k, Decimal(k % 997 + 1 + changes[k])/100) for k in keys]
    assert actual == expected, (actual, expected)


def category_totals(initial, changes):
    result = initial.copy()
    for key, cents in changes.items():
        label = CATEGORIES[key % 5]
        n, value = result[label]
        result[label] = n, value + Decimal(cents)/100
    return result


def validate_read(initial, before, deltas, sample, observed):
    # A single reader can see a prefix of some serial order of successful writes.
    # Both updates touch different categories, and have distinguishable amounts.
    states = {"before": before}
    for writer, delta in deltas.items():
        if sample[writer] == "ok":
            states.update({label+"+"+writer: state+delta for label, state in states.items()})
    assert len(states) > 1, sample
    matches = [k for k, v in states.items() if category_totals(initial, v) == observed]
    assert len(matches) == 1, (sample, observed, states)
    sample["seen"] = matches[0]


def run_contention(port, cur, db, wh, local_api, token, output, count=10_000_000):
    assert count >= 200_000 and count % 50_000 == 0
    cur.execute("ALTER SESSION SET USE_CACHED_RESULT = FALSE")
    load_seconds = load_sales(cur, months=24, count=count)
    setup_dimension(cur)
    origin = f"http://localhost:{port}"
    parts = db, "S", "MART_SALES"
    fields = {"ID", "SOLD_MONTH", "CATEGORY", "UNITS", "NET_SALES"}
    writer = local_api(port, "POST", "/v1/sessions", {"user": "ADMIN"})["token"]
    initial = reference(0, count)[1]
    changes = Counter()
    samples = []
    keys_a = (23, count-4)
    other = (50_002, count-50_005)
    keys = tuple(sorted(keys_a + other))
    assert len({k // 50_000 for k in keys}) == len({k % 5 for k in keys}) == 4
    with lh.connect(origin, token=writer) as conn, \
            read_token(port, cur, db, wh, local_api, token) as pat, \
            saved_chart(origin, pat, parts, fields, "ID") as (api, cid, profile), \
            ThreadPoolExecutor(max_workers=2) as pool:
        second = conn.cursor()
        second.execute(f"USE WAREHOUSE {wh}")
        second.execute(f"USE SCHEMA {db}.S")
        second.execute("ALTER SESSION SET USE_CACHED_RESULT = FALSE")
        context = api.get_chart(cid)["query_context"]

        def chart(index):
            upper = count + index + 1
            result = api.post_chart_data(context, force=True, where=f"ID < {upper}")
            assert bi.qualified_sql(parts) in result["query"] and str(upper) in result["query"]
            assert not result.get("is_cached")
            return bi.chart_aggregate(result, profile)

        assert chart(0) == initial
        for i in range(6):
            modes = ("same", "disjoint")
            for mode in modes if i % 2 == 0 else reversed(modes):
                keys_b = keys_a if mode == "same" else other
                deltas = {"a": Counter({k: 100 for k in keys_a}), "b": Counter({k: 700 for k in keys_b})}
                calls = {"a": lambda: update(cur, keys_a, 1), "b": lambda: update(second, keys_b, 7)}
                index = 1 + 2 * len(samples)
                sample, observed = race(pool, calls["a"], calls["b"], lambda: chart(index))
                sample.update(mode=mode, warmup=i == 0)
                validate_read(initial, changes, deltas, sample, observed)
                for name in calls:
                    if sample[name] == "ok":
                        changes.update(deltas[name])
                check_keys(cur, keys, changes)
                # Retry only an explicitly rejected transaction, once, after
                # checking the actual winners. Do not replay ambiguous errors.
                for name, call in calls.items():
                    if sample[name] in ("COMMIT_CONFLICT", "CATALOG_VERSION_CHANGED"):
                        start = time.perf_counter()
                        assert call() == "ok"
                        sample["retry_ms"] = round((time.perf_counter()-start)*1000, 2)
                        changes.update(deltas[name])
                check_keys(cur, keys, changes)
                assert chart(index+1) == category_totals(initial, changes)
                samples.append(sample)
                print("contention", sample, flush=True)
        verify(cur.execute(JOIN_FIRST).fetchall(), reference(0, count, changes)[0])
        assert cur.execute("SELECT COUNT(*),COUNT(DISTINCT id) FROM mart_sales").fetchall() == [(count,count)]
    out = Path(output)
    out.mkdir(parents=True, exist_ok=True)
    report = dict(rows=count, load_seconds=load_seconds, samples=samples, final_cents=dict(changes))
    (out/"contention.json").write_text(json.dumps(report, indent=2)+"\n")
    print("OK contention: exact keys, chart, 120 groups and distinct IDs")
