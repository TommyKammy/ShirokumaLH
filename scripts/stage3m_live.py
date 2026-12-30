"""Distributed writes, two dynamic parents and two real Superset clients."""

import os
import sys
import time
from concurrent.futures import ThreadPoolExecutor
from threading import Barrier, Event

import bi_e2e as bi
import shirokumalh as lh
from stage3f_mart import read_token, saved_chart
from stage3f_restart import admin_token
from stage3i_publication import local_api
from stage3l_native import wait
from stage3m_chain import JOIN, PARENT


def run(port, n):
    assert n in (2000000, 100000000)
    token = admin_token(port)
    origin = f"http://localhost:{port}"
    with lh.connect(origin, token=token) as admin:
        c = admin.cursor()
        phase = os.getenv("LH_FINAL_PHASE")
        if phase != "resume":
            for sql in (
                "CREATE WAREHOUSE WH",
                "USE WAREHOUSE WH",
                "CREATE DATABASE GD",
                "CREATE SCHEMA GD.S",
                "USE SCHEMA GD.S",
                "ALTER SESSION SET USE_CACHED_RESULT=FALSE",
                "CREATE TABLE orders(id BIGINT NOT NULL,category VARCHAR,cents BIGINT)",
                "CREATE TABLE refunds(category VARCHAR,cents BIGINT)",
                "INSERT INTO refunds VALUES('0',10),('1',10)",
            ):
                c.execute(sql)
            for b in range(n // 1000000):
                c.execute(f"""INSERT INTO orders WITH d AS (SELECT * FROM (VALUES(0),(1),(2),(3),(4),(5),(6),(7),(8),(9)) t(x)),
                ids AS (SELECT a.x+10*b.x+100*c.x+1000*d1.x+10000*e.x+100000*f.x AS i
                FROM d a CROSS JOIN d b CROSS JOIN d c CROSS JOIN d d1 CROSS JOIN d e CROSS JOIN d f)
                SELECT i+{b * 1000000},CAST(i%2 AS VARCHAR),100 FROM ids""")
                if b % 10 == 0:
                    print("LOADED", b + 1, flush=True)
            for sql in (
                PARENT.format(target="GROSS", source="ORDERS"),
                PARENT.format(target="RETURNS_DT", source="REFUNDS"),
                JOIN,
            ):
                c.execute(sql.replace("1 MINUTE", "1440 MINUTES"))
        else:
            for sql in (
                "USE WAREHOUSE WH",
                "USE SCHEMA GD.S",
                "ALTER SESSION SET USE_CACHED_RESULT=FALSE",
            ):
                c.execute(sql)
        base = n * 50 - 10
        if phase:
            query = "SELECT category,net FROM mart_sales ORDER BY category"
            gross = "SELECT category,net FROM gross ORDER BY category"

            def pair(amount):
                return [("0", amount), ("1", amount)]

            if phase == "start":
                wait(c, query, pair(base))
                c.execute("ALTER TASK GD.S.LH_DT_MART_SALES SUSPEND")
                assert (
                    c.execute(
                        "UPDATE orders SET cents=cents+1 WHERE id BETWEEN 999950 AND 1000049"
                    ).fetchone()[0]
                    == 100
                )
                c.execute("ALTER DYNAMIC TABLE GD.S.GROSS REFRESH")
                wait(c, gross, pair(base + 60))
                assert c.execute(query).fetchall() == pair(base)
                print("PARENT COMMITTED", n, flush=True)
                return
            assert c.execute(query).fetchall() == pair(base)
            assert c.execute(gross).fetchall() == pair(base + 60)
            c.execute("ALTER TASK GD.S.LH_DT_MART_SALES RESUME")
            c.execute("ALTER DYNAMIC TABLE GD.S.MART_SALES REFRESH")
            base += 50
            wait(c, query, pair(base))
            print("RECOVERED", n, flush=True)
        starts = list(range(500000, n, max(1000000, n // 4)))
        delta = 50 * len(starts)

        def image(x, y):
            return {"0": (1, base + x), "1": (1, base + y)}

        old = image(0, 0)
        end = image(delta - 1, delta)
        with (
            read_token(port, c, "GD", "WH", local_api, token) as pat,
            saved_chart(
                origin,
                pat,
                ("GD", "S", "MART_SALES"),
                {"CATEGORY", "LINES", "NET"},
                "LINES",
                metric="NET",
                second_user=True,
            ) as (api, cid, profile, other),
        ):
            ctx = api.get_chart(cid)["query_context"]
            ready = Barrier(3, timeout=60)
            done = Event()

            def observe(user):
                samples = []
                while True:
                    final = done.is_set()
                    t = time.monotonic()
                    result = user.post_chart_data(ctx, force=True)
                    elapsed = time.monotonic() - t
                    value = bi.chart_aggregate(result, profile)
                    assert not result.get("is_cached") and value in (old, end), value
                    samples.append((value == end, elapsed))
                    if len(samples) == 1:
                        assert value == old
                        ready.wait()
                    if final:
                        assert value == end and [v for v, _ in samples] == sorted(
                            v for v, _ in samples
                        )
                        return len(samples), max(t for _, t in samples)
                    if done.wait(0.15):
                        continue

            with ThreadPoolExecutor(2) as pool:
                futures = [pool.submit(observe, u) for u in (api, other)]
                try:
                    ready.wait()
                    t = time.monotonic()
                    for x in starts:
                        assert (
                            c.execute(
                                f"UPDATE orders SET cents=cents+1 WHERE id>={x} AND id<{x + 100}"
                            ).fetchone()[0]
                            == 100
                        )
                    c.execute("UPDATE refunds SET cents=11 WHERE category='0'")
                    print("WRITE", starts, time.monotonic() - t, flush=True)
                    for name, expected in [
                        ("gross", [("0", base + 10 + delta), ("1", base + 10 + delta)]),
                        ("returns_dt", [("0", 11), ("1", 10)]),
                        ("mart_sales", [("0", base + delta - 1), ("1", base + delta)]),
                    ]:
                        c.execute(f"ALTER DYNAMIC TABLE GD.S.{name} REFRESH")
                        wait(
                            c,
                            f"SELECT category,net FROM {name} ORDER BY category",
                            expected,
                        )
                        print("REFRESH", name, time.monotonic() - t, flush=True)
                    assert c.execute(
                        "SELECT category,SUM(cents) FROM orders GROUP BY category ORDER BY category"
                    ).fetchall() == [(str(i), base + 10 + delta) for i in range(2)]
                finally:
                    done.set()
                print("MATCH", n, [f.result() for f in futures], flush=True)


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("assertions required")
    run(int(sys.argv[1]), int(os.environ["LH_FLOW_ROWS"]))
