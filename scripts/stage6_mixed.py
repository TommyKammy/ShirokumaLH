"""Unconsumed Stream over mixed operations. Separate small-table depth probe."""

import sys
import time
from pathlib import Path

import shirokumalh as lh
from stage3f_restart import admin_token
from stage3i_external import local_catalog, tables
from stage3j_scan import measure, stats
from stage5_history import SQL


def run(port, pid, work, engine):
    cat = local_catalog()
    with lh.connect(f"http://localhost:{port}", token=admin_token(port)) as db:
        c = db.cursor()
        before = tables(cat)
        for s in [
            "CREATE WAREHOUSE WH",
            "USE WAREHOUSE WH",
            "CREATE DATABASE GD",
            "CREATE SCHEMA GD.S",
            "USE SCHEMA GD.S",
            "ALTER SESSION SET USE_CACHED_RESULT=FALSE",
            "CREATE TABLE orders(id BIGINT,period BIGINT,cents BIGINT)",
            "INSERT INTO orders VALUES (1,2,10),(2,2,20)",
            "CREATE STREAM hist ON TABLE orders",
        ]:
            c.execute(s)
        (table,) = tables(cat) - before
        initial = len(cat.load_table(table).metadata.snapshots)
        start = time.monotonic()
        a, b = 10, 20
        for n in range(1, 4097):
            match n % 64:
                case 1:
                    s = f"INSERT INTO orders VALUES ({n + 100},1,99)"
                case 2:
                    s = "ALTER TABLE orders COMPACT"
                case 3:
                    s = "DELETE FROM orders WHERE period=1"
                case 4:
                    s = "UPDATE orders SET cents=cents+1 WHERE id=2"
                    b += 1
                case _:
                    s = "UPDATE orders SET cents=cents+1 WHERE id=1"
                    a += 1
            c.execute(s)
            if n % 128 == 0 or n == 8:
                print(
                    "depth",
                    n,
                    len(cat.load_table(table).metadata.snapshots) - initial,
                    round(time.monotonic() - start, 2),
                    flush=True,
                )
            if n in (256, 1024, 4096):
                assert len(cat.load_table(table).metadata.snapshots) - initial == n
                stats(engine, True)
                with measure(work, pid, f"mixed-{n}"):
                    rows = c.execute(SQL).fetchall()
                assert rows == [
                    (1, 2, 10, "DELETE"),
                    (1, 2, a, "INSERT"),
                    (2, 2, 20, "DELETE"),
                    (2, 2, b, "INSERT"),
                ], rows
                print("PASS", n, stats(engine)["spill_peak"], flush=True)


if __name__ == "__main__":
    if not __debug__:
        raise ValueError("assertions required")
    run(int(sys.argv[1]), int(sys.argv[2]), Path(sys.argv[3]), int(sys.argv[4]))
