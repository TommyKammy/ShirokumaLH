"""Publish one sales/refund/stock adjustment with a progress row atomically."""

import os
import sys
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from threading import Event

import shirokumalh as lh
from stage3f_restart import admin_token

TABLES = ("sales", "refunds", "inventory", "progress")
READ = """SELECT s.val,r.val,i.val,p.val FROM sales s JOIN refunds r ON s.id=r.id
JOIN inventory i ON s.id=i.id JOIN progress p ON s.id=p.id WHERE s.id=1"""


def expected(version):
    return (1000 - 10 * version, 10 * version, 5 + version, version)


def stage(writer, refund, units):
    writer.begin()
    try:
        # Non-idempotent arithmetic makes accidental duplicate commits observable.
        for table, change in zip(TABLES, (-refund, refund, units, 1)):
            writer.execute(f"UPDATE {table} SET val=val{change:+d} WHERE id=1")
    except Exception:
        writer.rollback()
        raise


def run(port, phase, path):
    if not __debug__:
        raise RuntimeError("assertions required")
    origin = f"http://localhost:{port}"
    with (
        lh.connect(origin, token=os.environ["LH_MERGE_SESSION"]) as a,
        lh.connect(origin, token=admin_token(port)) as b,
    ):
        if phase == "start":
            for sql in (
                "CREATE WAREHOUSE wh",
                "USE WAREHOUSE wh",
                "CREATE DATABASE gd",
                "CREATE SCHEMA gd.s",
                "USE SCHEMA gd.s",
            ):
                a.execute(sql)
            for table, value in zip(TABLES, expected(0)):
                a.execute(f"CREATE TABLE {table}(id BIGINT,val BIGINT)")
                a.execute(f"INSERT INTO {table} VALUES(1,{value})")
        b.execute("USE WAREHOUSE wh")
        b.execute("USE SCHEMA gd.s")
        b.execute("ALTER SESSION SET USE_CACHED_RESULT=FALSE")

        def snapshot():
            rows = b.execute(READ).fetchall()
            assert len(rows) == 1
            row = rows[0]
            assert row == expected(row[-1]), row
            return row[-1]

        if phase == "start":
            stage(a, 10, 1)
            assert snapshot() == 0
            path.write_text(a.transaction_id)
            Path(os.environ["LH_ARM"]).write_text(os.environ["LH_EDGE_PAIR"])
            a.commit()
            raise AssertionError("expected interruption")
        assert snapshot() == (0 if os.environ["LH_EDGE_PAIR"] == "before" else 1)
        for _ in range(2):
            a.execute("COMMIT", operation_id=path.read_text())
            assert snapshot() == 1
        done = Event()
        ready = Event()

        def observe():
            seen = [snapshot()]
            ready.set()
            while not done.is_set():
                value = snapshot()
                assert seen[-1] <= value <= 9
                seen.append(value)
            return seen

        with ThreadPoolExecutor(1) as pool:
            result = pool.submit(observe)
            try:
                assert ready.wait(20)
                for _ in range(2, 10):
                    stage(a, 10, 1)
                    a.commit()
            finally:
                done.set()
            seen = result.result()
        assert snapshot() == 9 and len(set(seen)) > 1, seen
        print(
            "OK four-table publish",
            os.environ["LH_EDGE_PAIR"],
            len(seen),
            sorted(set(seen)),
        )


if __name__ == "__main__":
    run(int(sys.argv[1]), sys.argv[2], Path(sys.argv[3]))
