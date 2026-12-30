"""Large dimension, small order replay and a single Iceberg publication boundary."""

import os
from concurrent.futures import ThreadPoolExecutor
from datetime import date
from threading import Event

import shirokumalh as lh
from stage3f_flow import dbt_runner
from stage3h_orders import publish


def run(port, token, cur, db, wh, local_api, directory):
    if not __debug__:
        raise RuntimeError("Enable assertions")
    invoke, times, *_ = dbt_runner(port, token, directory, events=True)
    cur.execute(
        "CREATE TABLE customer_changes (customer_id BIGINT, seq BIGINT, valid_from DATE, segment VARCHAR)"
    )
    n = int(os.getenv("LH_CUSTOMERS", "100000"))
    for offset in range(0, n, 25000):
        cur.execute(f"""INSERT INTO customer_changes WITH d AS (
            SELECT * FROM (VALUES (0),(1),(2),(3),(4),(5),(6),(7),(8),(9)) t(i))
            SELECT {offset}+1+a.i+10*b.i+100*c.i+1000*e.i+10000*f.i,1,v.dt,v.tier
            FROM d a CROSS JOIN d b CROSS JOIN d c CROSS JOIN d e CROSS JOIN d f
            CROSS JOIN (VALUES (DATE '2023-01-01','base'),(DATE '2025-01-01','gold')) v(dt,tier)
            WHERE a.i+10*b.i+100*c.i+1000*e.i+10000*f.i<{min(25000, n - offset)}""")
    invoke("first", "run", 0, 1, history_only=True)
    cur.execute(
        "CREATE TABLE order_stage (oid BIGINT,customer_id BIGINT,sku BIGINT,sold DATE,paid BIGINT,refund BIGINT,remaining BIGINT,net BIGINT,receipt VARCHAR)"
    )
    cur.execute("CREATE TABLE inventory_stage (sku BIGINT,available BIGINT)")
    cur.execute("""CREATE TABLE commerce_release (batch BIGINT,kind VARCHAR,oid BIGINT,
        customer_id BIGINT,sku BIGINT,paid BIGINT,refund BIGINT,remaining BIGINT,net BIGINT,
        segment VARCHAR,valid_from DATE,valid_to DATE,receipt VARCHAR)""")
    cur.execute("CREATE TABLE candidate_release AS SELECT * FROM commerce_release")
    orders = [
        (1, 1, 11, date(2024, 3, 1), 2, 2000),
        (2, 2, 11, date(2025, 4, 1), 1, 700),
    ]
    events = [(1, 1, "RETURN", 1, 1000), (2, 2, "CANCEL", 1, 700)]
    publish(cur, orders, [], {11: 10}, 1)
    cur.execute("""INSERT INTO customer_changes VALUES (1,2,DATE '2024-03-01','silver'),
      (2,2,DATE '2025-01-01','base')""")

    def delta(name):
        result = invoke(name, "run", 1, 2, history_only=True)
        return result["results"][0]["adapter_response"]["rows_affected"]

    assert delta("late") == 4
    assert delta("replay") == 0
    assert cur.execute("SELECT COUNT(*) FROM customer_history").fetchone() == (2 * n,)
    try:
        publish(cur, orders, events + [(3, 1, "RETURN", 1, 1001)], {11: 10}, 2)
    except ValueError as exc:
        assert str(exc) == "invalid refund"
    else:
        raise AssertionError("accepted overpayment")
    sql = """SELECT batch,kind,oid,paid,refund,remaining,net,segment,valid_from,valid_to,
                    kind_count,first_batch,last_batch,total
             FROM (SELECT *,COUNT(*) OVER(PARTITION BY kind) AS kind_count,
                   MIN(batch) OVER() AS first_batch,MAX(batch) OVER() AS last_batch,
                   COUNT(*) OVER() AS total FROM commerce_release) r
             WHERE kind<>'HISTORY' OR customer_id IN (1,2)
             ORDER BY kind,oid,valid_from"""

    def read(cursor):
        rows = cursor.execute(sql).fetchall()
        counts = {"HISTORY": 2 * n, "ORDER": 2, "STOCK": 1}
        assert {row[1] for row in rows} == set(counts)
        for row in rows:
            assert row[-4:] == (counts[row[1]], row[0], row[0], 2 * n + 3), row
        return [row[:-4] for row in rows]

    before = read(cur)
    assert len(before) == 7 and all(row[0] == 1 for row in before)
    ready, stop = Event(), Event()
    read_token = local_api(port, "POST", "/v1/sessions", {"user": "ADMIN"})["token"]

    def observe():
        reads = []
        with lh.connect(f"http://localhost:{port}", token=read_token) as conn:
            cursor = conn.cursor()
            cursor.execute(f"USE WAREHOUSE {wh}")
            cursor.execute(f"USE SCHEMA {db}.S")
            cursor.execute("ALTER SESSION SET USE_CACHED_RESULT = FALSE")
            while not stop.is_set():
                reads.append(read(cursor))
                ready.set()
                stop.wait(0.02)
                if reads[-1] != before:
                    break
        return reads

    with ThreadPoolExecutor(1) as pool:
        future = pool.submit(observe)
        try:
            assert ready.wait(15)
            publish(cur, orders, events, {11: 10}, 2)
            reads = future.result(30)
        finally:
            stop.set()
    after = read(cur)
    assert len(after) == 7 and all(row[0] == 2 for row in after)
    assert reads == [before] * (len(reads) - 1) + [after] and len(reads) >= 2
    assert [row[3:8] for row in after[-3:]] == [
        (2000, 1000, 1, 1000, "silver"),
        (700, 700, 0, 0, "base"),
        (None, None, 9, None, None),
    ], after
    assert [row[7] for row in after[:4]] == ["base", "silver", "gold", "base"]
    publish(cur, orders, events, {11: 10}, 2)
    for version, reason in [
        (1, "stale release"),
        (2, "conflicting release"),
        (3, "conflicting release"),
    ]:
        try:
            publish(cur, orders, [], {11: 10}, version)
        except ValueError as exc:
            assert str(exc) == reason
        else:
            raise AssertionError(reason)
    try:
        publish(cur, orders, events, {11: 11}, 2)
    except ValueError as exc:
        assert str(exc) == "conflicting release"
    else:
        raise AssertionError("same version accepted a changed inventory")
    assert read(cur) == after
    cur.execute("CREATE TABLE saved_history AS SELECT * FROM customer_history")
    cur.execute("DROP TABLE customer_history")
    invoke("clean", "run", 0, 2, history_only=True)
    for a, b in [
        ("saved_history", "customer_history"),
        ("customer_history", "saved_history"),
    ]:
        assert cur.execute(
            f"SELECT COUNT(*) FROM (SELECT * FROM {a} EXCEPT ALL SELECT * FROM {b}) diff"
        ).fetchone() == (0,)
    print("OK release", n, len(reads), times, flush=True)
