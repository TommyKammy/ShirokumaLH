"""Disposable Native SQL generation session across SIGKILL of both services."""

import os
import sys
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from threading import Barrier
from time import perf_counter
from uuid import uuid4

import shirokumalh as lh
from mart_generation import History, pair
from stage3f_restart import admin_token
from stage6_prune import load


def race(history, origin, port, total):
    """Race independent writers and rebuild the loser using the winner's facts."""
    gate = Barrier(2)

    def writer(delta):
        with lh.connect(origin, token=admin_token(int(port))) as conn:
            c = conn.cursor()
            c.execute("USE WAREHOUSE WH")
            c.execute("USE SCHEMA GD.S")

            def build(base, sources, targets):
                if base == 1:
                    gate.wait(45)
                fact, summary = targets
                c.execute(f"CREATE TABLE {fact} CLONE {sources[0]}")
                c.execute(f"UPDATE {fact} SET cents=cents+{delta} WHERE id=1")
                for attempt in range(3):
                    try:
                        c.execute(
                            f"CREATE TABLE IF NOT EXISTS {summary} AS SELECT category,COUNT(*) AS n,SUM(cents) AS total FROM {fact} GROUP BY category"
                        )
                        break
                    except lh.Error as exc:
                        if exc.code != "CATALOG_VERSION_CHANGED" or attempt == 2:
                            raise
                old = c.execute(f"SELECT SUM(total) FROM {sources[1]}").fetchone()[0]
                assert (
                    c.execute(f"SELECT SUM(total) FROM {summary}").fetchone()[0]
                    == old + delta
                )

            request = str(uuid4())
            result = history.publish_retry(request, str(delta), build)
            assert (
                history.publish_retry(
                    request, str(delta), lambda *_: sys.exit("duplicate")
                )
                == result
            )
            return result

    with ThreadPoolExecutor(2) as pool:
        assert sorted(pool.map(writer, (2, 4))) == [2, 3]
    with lh.connect(origin, token=admin_token(int(port))) as reader:
        reader.execute("USE WAREHOUSE WH")
        reader.execute("USE SCHEMA GD.S")
        reader.execute("USE GENERATION LATEST")
        assert (
            reader.execute("SELECT SUM(total) FROM SUMMARY").fetchone()[0] == total + 7
        )
        assert reader.execute("SELECT cents FROM FACT WHERE id=1").fetchall() == [(8,)]
        reader.execute("UNSET GENERATION")
        assert history.reap(lambda t: reader.execute(f"DROP TABLE IF EXISTS {t}")) == 1
    print("PASS rebuilt competing candidate and reclaimed loser", flush=True)


def run(port, phase, path):
    if not __debug__:
        raise RuntimeError("assertions required")
    size = int(os.environ["LH_GENERATION_RESTART"])
    origin = f"http://localhost:{port}"
    history = History(os.environ["SHIROKUMA_GENERATIONS"])
    reader = path.with_suffix(".reader")
    if phase == "start":
        reader.write_text(admin_token(int(port)))
    with (
        lh.connect(origin, token=os.environ["LH_MERGE_SESSION"]) as a,
        lh.connect(origin, token=reader.read_text()) as b,
    ):
        c = a.cursor()

        def publish(base):
            op = str(uuid4())
            fact, summary = pair(op)
            c.execute(f"CREATE TABLE {fact} CLONE sales")
            c.execute(
                f"CREATE TABLE {summary} AS SELECT category,COUNT(*) AS n,SUM(cents) AS total FROM {fact} GROUP BY category"
            )

            def verify(tables):
                assert c.execute(
                    f"SELECT SUM(n),SUM(total) FROM {tables[1]}"
                ).fetchone() == (size, total + base + 1)

            history.publish(base, op, str(base), verify)

        q, r = divmod(size, 997)
        total = q * 997 * 498 + r * (r - 1) // 2

        def check(version):
            assert b.execute("SELECT SUM(n),SUM(total) FROM SUMMARY").fetchone() == (
                size,
                total + version,
            )
            start = perf_counter()
            rows = b.execute(
                "SELECT category,COUNT(*),SUM(cents) FROM FACT GROUP BY category ORDER BY category"
            ).fetchall()
            assert (
                rows
                == b.execute(
                    "SELECT category,n,total FROM SUMMARY ORDER BY category"
                ).fetchall()
            )
            print("pinned", version, round(perf_counter() - start, 3), flush=True)

        if phase == "start":
            for sql in (
                "CREATE WAREHOUSE WH",
                "USE WAREHOUSE WH",
                "CREATE DATABASE GD",
                "CREATE SCHEMA GD.S",
                "USE SCHEMA GD.S",
                "CREATE TABLE audit(id BIGINT,val BIGINT)",
                "INSERT INTO audit VALUES(1,0)",
            ):
                c.execute(sql)
            for sql in (
                "USE WAREHOUSE WH",
                "USE SCHEMA GD.S",
                "ALTER SESSION SET USE_CACHED_RESULT=FALSE",
            ):
                b.execute(sql)
            load(c, size, categories=True)
            publish(-1)
            b.execute("USE GENERATION LATEST")
            check(0)
            a.begin()
            a.execute("UPDATE sales SET cents=cents+1 WHERE id=1")
            a.execute("UPDATE audit SET val=val+1 WHERE id=1")
            path.write_text(a.transaction_id)
            Path(os.environ["LH_ARM"]).write_text(os.environ["LH_EDGE_PAIR"])
            a.commit()
            raise AssertionError("missing interruption")
        observer = lh.connect(origin, token=admin_token(int(port)))
        observer.execute("USE WAREHOUSE WH")
        observer.execute("USE SCHEMA GD.S")
        observer.execute("ALTER SESSION SET USE_CACHED_RESULT=FALSE")

        def state(n):
            assert observer.execute(
                "SELECT cents FROM sales WHERE id=1"
            ).fetchall() == [(1 + n,)]
            assert observer.execute("SELECT val FROM audit WHERE id=1").fetchall() == [
                (n,)
            ]

        state(int(os.environ["LH_EDGE_PAIR"] == "after"))
        for _ in range(2):
            a.execute("COMMIT", operation_id=path.read_text())
            state(1)
        observer.close()
        publish(0)
        check(0)
        assert history.collect(1, lambda _: sys.exit("pinned retired")) == 0
        b.execute("USE GENERATION 1")
        check(1)
        b.execute("UNSET GENERATION")
        assert history.collect(1, lambda t: c.execute(f"DROP TABLE IF EXISTS {t}")) == 1
        race(history, origin, port, total)
        print(
            "PASS Native generation restart",
            size,
            os.environ["LH_EDGE_PAIR"],
            flush=True,
        )


if __name__ == "__main__":
    run(sys.argv[1], sys.argv[2], Path(sys.argv[3]))
