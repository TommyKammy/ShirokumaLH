"""Check single-statement visibility across two tables on one local Edge."""

import sys
from concurrent.futures import ThreadPoolExecutor
from threading import Barrier
from time import perf_counter

import shirokumalh as lh
from stage3f_restart import admin_token


def connect(port):
    return lh.connect(f"http://localhost:{port}", token=admin_token(port))


def setup(c):
    for sql in (
        "USE WAREHOUSE SW",
        "USE SCHEMA SD.S",
        "ALTER SESSION SET USE_CACHED_RESULT = FALSE",
    ):
        c.execute(sql)


def main(port):
    with (
        connect(port) as writer,
        connect(port) as r1,
        connect(port) as r2,
        ThreadPoolExecutor(3) as pool,
    ):
        for sql in ("CREATE WAREHOUSE SW", "CREATE DATABASE SD", "CREATE SCHEMA SD.S"):
            writer.execute(sql)
        for c in (writer, r1, r2):
            setup(c)
        for table in ("aa", "bb"):
            writer.execute(f"CREATE TABLE {table} (id BIGINT,v BIGINT)")
            writer.execute(f"INSERT INTO {table} VALUES (1,0)")

        def read(c):
            return c.execute(
                "SELECT a.v AS av,b.v AS bv FROM aa a JOIN bb b ON a.id=b.id WHERE a.id=1"
            ).fetchall()

        def timed(barrier, fn, *args):
            barrier.wait(timeout=30)
            start = perf_counter()
            value = fn(*args)
            return start, perf_counter(), value

        overlaps = 0
        for i in range(8):
            writer.begin()
            for table in ("aa", "bb") if i % 2 else ("bb", "aa"):
                writer.execute(f"UPDATE {table} SET v=v+1 WHERE id=1")
                assert read(r1) == [(i, i)]
            barrier = Barrier(3)
            readers = [pool.submit(timed, barrier, read, c) for c in (r1, r2)]
            start, end, _ = timed(barrier, writer.commit)
            for future in readers:
                left, right, rows = future.result()
                if left >= end:
                    assert rows == [(i + 1, i + 1)]
                elif right <= start:
                    assert rows == [(i, i)]
                else:
                    assert rows in ([(i, i)], [(i + 1, i + 1)]), (i, rows)
                    overlaps += 1
            for c in (r1, r2):
                assert read(c) == [(i + 1, i + 1)]
        assert overlaps > 0
        print("OK snapshot joins: 8 commits, 48 reads, overlapping requests", overlaps)


if __name__ == "__main__":
    main(int(sys.argv[1]))
