"""Long sparse chain followed by delete, late insert and mid-chain compaction."""

import sys
from time import perf_counter

import shirokumalh as lh
from stage3f_restart import admin_token


def run(port):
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
            "CREATE TABLE orders(id BIGINT, period BIGINT, cents BIGINT)",
            "INSERT INTO orders VALUES (1,2,10),(2,2,20),(3,2,30),(4,2,40)",
            "CREATE STREAM hist ON TABLE orders",
        ):
            c.execute(sql)
        for _ in range(70):
            c.execute("UPDATE orders SET cents=cents+1 WHERE id=1")
        sql = "SELECT id,period,cents,METADATA$ACTION FROM hist ORDER BY id,METADATA$ACTION"
        start = perf_counter()
        rows = c.execute(sql).fetchall()
        assert rows == [(1, 2, 10, "DELETE"), (1, 2, 80, "INSERT")], rows
        print("70 snapshots", perf_counter() - start, flush=True)
        c.execute("DELETE FROM orders WHERE id=2")
        c.execute("INSERT INTO orders VALUES(5,1,50)")
        expected = rows + [(2, 2, 20, "DELETE"), (5, 1, 50, "INSERT")]
        assert c.execute(sql).fetchall() == expected
        c.execute("ALTER TABLE orders COMPACT")
        assert c.execute(sql).fetchall() == expected
        c.execute("UPDATE orders SET cents=10 WHERE id=1")
        expected = expected[2:]
        rows = c.execute(sql).fetchall()
        assert rows == expected, rows
        c.execute(
            "CREATE TABLE receipts(id BIGINT, period BIGINT, cents BIGINT, act VARCHAR)"
        )
        c.execute(
            "INSERT INTO receipts SELECT id,period,cents,METADATA$ACTION FROM hist"
        )
        assert c.execute("SELECT * FROM receipts ORDER BY id").fetchall() == expected
        assert c.execute(sql).fetchall() == []
        print("PASS mixed history and consumption")


if __name__ == "__main__":
    run(int(sys.argv[1]))
