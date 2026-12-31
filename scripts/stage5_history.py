"""Native Stream depth and I/O tests on isolated synthetic data."""

import sys
from pathlib import Path
from time import perf_counter

import shirokumalh as lh
from stage3f_restart import admin_token
from stage3j_scan import measure
from stage3l_native import wait

SQL = "SELECT id,period,cents,METADATA$ACTION FROM hist ORDER BY id,METADATA$ACTION"
AGG = "SELECT period,COUNT(*) AS lines,SUM(cents) AS net,MIN(cents) AS low_price,MAX(cents) AS high_price FROM GD.S.ORDERS GROUP BY period"


def history(c, pid, work, depth):
    c.execute("INSERT INTO orders VALUES(1,2,10),(2,2,20),(3,2,30),(4,2,40)")
    c.execute("CREATE STREAM hist ON TABLE orders")
    c.execute(
        "CREATE DYNAMIC TABLE GD.S.TOTALS TARGET_LAG='1 MINUTE' WAREHOUSE=WH AS " + AGG
    )
    c.execute("ALTER TASK GD.S.LH_DT_TOTALS SUSPEND")
    start = perf_counter()
    for n in range(1, depth + 1):
        c.execute("UPDATE orders SET cents=cents+1 WHERE id=1")
        if n % 100 == 0 or n in (1, 10, 70, 1024, 4096, 4097):
            print("DEPTH", n, perf_counter() - start, flush=True)
        if n in (70, 1024, 4096, 4097, depth):
            with (work / "engine.log").open() as log:
                log.seek(0, 2)
                with measure(work, pid, f"hist-{n}"):
                    rows = c.execute(SQL).fetchall()
                trace = [s.strip() for s in log if s.startswith("stream ")]
            print("ROUTE", trace, flush=True)
            assert rows == [(1, 2, 10, "DELETE"), (1, 2, 10 + n, "INSERT")], rows
            # Same generation, no SQL result cache. Keep the first read separate.
            for trial in range(1, 4):
                with measure(work, pid, f"repeat-{n}-{trial}"):
                    assert c.execute(SQL).fetchall() == rows
            if n > 1:
                route = "stream indexed" if n <= 4096 else "stream full"
                assert any(
                    s.startswith(route)
                    and f"snapshots={n} " in s
                    and (n <= 4096 or "depth_exceeded=true" in s)
                    for s in trace
                ), trace
    assert (
        c.execute(SQL.replace("FROM hist", "FROM totals_lh_changes")).fetchall() == rows
    )
    c.execute("ALTER TASK GD.S.LH_DT_TOTALS RESUME")

    def verify():
        expected = c.execute(AGG + " ORDER BY period").fetchall()
        wait(c, "SELECT * FROM totals ORDER BY period", expected)
        wait(c, "SELECT COUNT(*) FROM totals_lh_changes", [(0,)])
        assert c.execute("SELECT * FROM totals ORDER BY period").fetchall() == expected
        print("DT MATCH", expected, flush=True)

    verify()
    c.execute("DELETE FROM orders WHERE id=2")
    c.execute("INSERT INTO orders VALUES (5,1,50)")
    c.execute("ALTER TABLE orders COMPACT")
    c.execute("UPDATE orders SET cents=10 WHERE id=1")
    assert c.execute(SQL).fetchall() == [(2, 2, 20, "DELETE"), (5, 1, 50, "INSERT")]
    verify()
    # Exercise repeated catch-up (including disappearance of a whole group).
    for batch in range(10):
        c.execute("ALTER TASK GD.S.LH_DT_TOTALS SUSPEND")
        c.execute(f"INSERT INTO orders VALUES ({100 + batch},3,90)")
        for _ in range(4):
            c.execute("UPDATE orders SET cents=cents+1 WHERE id=3")
        c.execute(f"UPDATE orders SET cents=cents+2 WHERE id IN (4,{100 + batch})")
        c.execute("ALTER TABLE orders COMPACT")
        if batch % 2:
            c.execute("DELETE FROM orders WHERE period=3")
        c.execute("ALTER TASK GD.S.LH_DT_TOTALS RESUME")
        verify()
    assert c.execute(SQL).fetchall() == [
        (2, 2, 20, "DELETE"),
        (3, 2, 30, "DELETE"),
        (3, 2, 70, "INSERT"),
        (4, 2, 40, "DELETE"),
        (4, 2, 60, "INSERT"),
        (5, 1, 50, "INSERT"),
    ]
    print("PASS history", depth, flush=True)


def volume(c, pid, work, size):
    from stage3i import load

    assert size in (10000000, 100000000)
    load(c, size, size // 1000000)
    with measure(work, pid, "monthly"):
        rows = c.execute(
            "SELECT sold_month,category,COUNT(*),SUM(units) FROM mart_sales GROUP BY sold_month,category"
        ).fetchall()
    assert len(rows) == 120 and sum(r[2] for r in rows) == size
    assert sum(r[3] for r in rows) == size // 7 * 28 + sum(range(1, size % 7 + 1))
    for name, ids in (
        ("focused", list(range(100, 110))),
        ("spread", [i * size // 10 + 500 for i in range(10)]),
    ):
        c.execute(f"CREATE STREAM {name} ON TABLE mart_sales")
        with measure(work, pid, name + "-update"):
            c.execute(
                "UPDATE mart_sales SET units=units+1 WHERE id IN ("
                + ",".join(map(str, ids))
                + ")"
            )
        with (work / "engine.log").open() as log:
            log.seek(0, 2)
            with measure(work, pid, name + "-read"):
                rows = c.execute(
                    f"SELECT id,units,METADATA$ACTION,METADATA$ISUPDATE FROM {name} ORDER BY id,METADATA$ACTION"
                ).fetchall()
            route = [s.strip() for s in log if s.startswith("stream ")]
        print(name, route, flush=True)
        expected_route = (
            ("stream rows=indexed ", "stream indexed files=1 ")
            if name == "focused"
            else "stream indexed files=10 positions=10 snapshots=1 ranges=10"
        )
        assert any(s.startswith(expected_route) for s in route), route
        assert rows == [
            (i, i % 7 + 1 + k, a, True)
            for i in ids
            for k, a in enumerate(("DELETE", "INSERT"))
        ], rows
    print("PASS volume", size, flush=True)


def bounds(c, pid, work):
    for part in range(5):
        c.execute(f"""INSERT INTO orders WITH d AS (SELECT * FROM (VALUES(0),(1),(2),(3),(4),(5),(6),(7),(8),(9)) t(x)),
            ids AS (SELECT a.x+10*b.x+100*c.x+1000*d1.x+10000*e.x+100000*f.x AS i
            FROM d a CROSS JOIN d b CROSS JOIN d c CROSS JOIN d d1 CROSS JOIN d e CROSS JOIN d f)
            SELECT i+{part * 1000000} AS id, 1 AS period, i+{part * 1000000} AS cents FROM ids ORDER BY id""")
    c.execute("CREATE STREAM hist ON TABLE orders")
    for count, predicate in ((512, "id%9000=0 AND id<=4599000"), (513, "id=4608000")):
        c.execute("UPDATE orders SET cents=cents+1 WHERE " + predicate)
        with (work / "engine.log").open() as log:
            log.seek(0, 2)
            with measure(work, pid, f"bounds-{count}"):
                rows = c.execute(SQL).fetchall()
            trace = [
                s
                for s in log
                if s.startswith(("stream indexed", "stream full", "stream limit"))
            ]
        print("TRACE", trace, flush=True)
        assert rows == [
            (i, 1, i + k, a)
            for i in range(0, count * 9000, 9000)
            for k, a in enumerate(("DELETE", "INSERT"))
        ], len(rows)
        if count == 512:
            assert any("stream indexed" in s and "ranges=512" in s for s in trace)
        else:
            assert any("limit=merged_ranges ranges=513" in s for s in trace) and any(
                s.startswith("stream full") and "paired=true" in s for s in trace
            )
    # All predicate columns are absent in the original Parquet files.
    # An empty leaf projection must still preserve physical row numbers.
    c.execute("CREATE TABLE evolved(id BIGINT, amount BIGINT)")
    for i in range(6):
        c.execute(f"INSERT INTO evolved VALUES ({2 * i},10),({2 * i + 1},20)")
    c.execute("ALTER TABLE evolved ADD COLUMN extra BIGINT")
    c.execute("UPDATE evolved SET extra=3 WHERE extra IS NULL")
    assert c.execute("SELECT id,amount,extra FROM evolved ORDER BY id").fetchall() == [
        (i, 10 + 10 * (i % 2), 3) for i in range(12)
    ]
    print("PASS bounds", flush=True)


def run(port, pid, work, mode, size):
    if not __debug__:
        raise RuntimeError("assertions required")
    with lh.connect(f"http://localhost:{port}", token=admin_token(port)) as conn:
        c = conn.cursor()
        for sql in (
            "CREATE WAREHOUSE WH",
            "USE WAREHOUSE WH",
            "CREATE DATABASE GD",
            "CREATE SCHEMA GD.S",
            "USE SCHEMA GD.S",
            "ALTER SESSION SET USE_CACHED_RESULT=FALSE",
            "CREATE TABLE orders(id BIGINT,period BIGINT,cents BIGINT)",
        ):
            c.execute(sql)
        if mode == "--5-history":
            assert 1 <= size <= 4097
            history(c, pid, work, size)
        elif size == 0:
            bounds(c, pid, work)
        else:
            volume(c, pid, work, size)


if __name__ == "__main__":
    run(
        int(sys.argv[1]),
        int(sys.argv[2]),
        Path(sys.argv[3]),
        sys.argv[4],
        int(sys.argv[5]),
    )
