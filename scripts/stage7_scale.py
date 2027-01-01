"""Measure two immutable publications under a single isolated writer."""

import statistics
import subprocess
import sys
import time

import shirokumalh as lh
from mart_reader import names, pin
from stage3f_restart import admin_token
from stage6_prune import load


def run(port, pid, size):
    if size not in (10000000, 100000000):
        raise ValueError(size)
    with lh.connect(f"http://localhost:{port}", token=admin_token(port)) as conn:
        c = conn.cursor()
        for sql in (
            "CREATE WAREHOUSE WH",
            "USE WAREHOUSE WH",
            "CREATE DATABASE GD",
            "CREATE SCHEMA GD.S",
            "USE SCHEMA GD.S",
            "ALTER SESSION SET USE_CACHED_RESULT=FALSE",
            "CREATE TABLE progress(id BIGINT,val BIGINT)",
            "INSERT INTO progress VALUES(1,0)",
            "CREATE VIEW mart_done AS SELECT val AS batch_id FROM progress WHERE val>0",
            "CREATE TABLE audit(id BIGINT,val BIGINT)",
            "INSERT INTO audit VALUES(1,0)",
        ):
            c.execute(sql)
        load(c, size)

        def rollup(table):
            return f"SELECT bucket,COUNT(*) AS n,SUM(cents) AS gross FROM {table} GROUP BY bucket"

        c.execute("CREATE TABLE totals AS " + rollup("sales"))

        def check(pair, version):
            start = time.monotonic()
            detail = c.execute(rollup(pair[0]) + " ORDER BY bucket").fetchall()
            summary = c.execute(
                f"SELECT bucket,n,gross FROM {pair[1]} ORDER BY bucket"
            ).fetchall()

            def prefix(n):
                q, r = divmod(n, 997)
                return q * 997 * 498 + r * (r - 1) // 2

            expected = [
                (
                    i,
                    10000,
                    prefix((i + 1) * 10000) - prefix(i * 10000) + version * (i == 0),
                )
                for i in range(size // 10000)
            ]
            if detail != expected or summary != expected:
                raise RuntimeError("mixed publication")
            print("verified", version, time.monotonic() - start, flush=True)

        for version in range(2):
            if version:
                c.execute("UPDATE sales SET cents=cents+1 WHERE id=0")
                c.execute("DROP TABLE totals")
                c.execute("CREATE TABLE totals AS " + rollup("sales"))
            start = time.monotonic()
            for table, source in zip(names(version), ("sales", "totals"), strict=True):
                c.execute(f"CREATE TABLE {table} CLONE {source}")
            print("clone", version, time.monotonic() - start, flush=True)
            if version:
                check(names(version), version)
                if pin(c) != names(0):
                    raise RuntimeError("premature publication")
                try:
                    pin(c, generation=1)
                except ValueError:
                    pass
                else:
                    raise RuntimeError("unpublished generation resolved")
                start = time.monotonic()
                conn.begin()
                conn.execute(f"UPDATE audit SET val={size} WHERE id=1")
                conn.execute("UPDATE progress SET val=val+1 WHERE id=1")
                conn.commit()
                print("commit", time.monotonic() - start, flush=True)
                if c.execute("SELECT * FROM audit").fetchall() != [(1, size)]:
                    raise RuntimeError("audit missing")
                check(pin(c, generation=0), 0)
            samples = []
            for _ in range(21):
                start = time.monotonic()
                pair = pin(c)
                samples.append((time.monotonic() - start) * 1000)
                if pair != names(version):
                    raise RuntimeError("wrong version")
            check(pair, version)
            print(
                "pin ms median/p95",
                statistics.median(samples),
                sorted(samples)[19],
                "RSS KiB",
                subprocess.check_output(
                    ["ps", "-o", "rss=", "-p", pid], text=True
                ).strip(),
                flush=True,
            )


if __name__ == "__main__":
    run(sys.argv[1], sys.argv[2], int(sys.argv[3]))
