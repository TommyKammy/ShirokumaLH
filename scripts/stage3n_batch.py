"""Interrupt a queued INSERT with its client, engine and Edge in flight."""

import os
import queue
import sys
import time
from pathlib import Path

import shirokumalh as lh
from shirokumalh.batch import InsertQueue


def benchmark(c, path, rows):
    for size in (1, 8, 32):
        table = f"cd.s.bench_{size}"
        c.execute(f"CREATE TABLE {table}(id BIGINT,amount BIGINT)")
        q = InsertQueue(
            path.with_suffix(f".{size}"),
            c,
            table,
            scope="bench",
            size=size,
            wait_ms=60000,
        )
        try:
            start = time.perf_counter()
            for key, row in enumerate(rows):
                q.add(str(key), row)
            q.flush()
            seconds = time.perf_counter() - start
            commits = q.db.execute(
                "SELECT COUNT(DISTINCT op) FROM events WHERE done=1"
            ).fetchone()[0]
            assert commits == len(rows) // size
            assert (
                c.execute(f"SELECT id,amount FROM {table} ORDER BY id").fetchall()
                == rows
            )
            print("DURABLE", size, commits, round(seconds, 4), flush=True)
        finally:
            q.close()


def idle_and_compact(c, path):
    c.execute("CREATE TABLE sparse_events(id BIGINT, payload VARCHAR)")
    path = path.with_suffix(".sparse")
    q = InsertQueue(path, c, "cd.s.sparse_events", scope="sparse", size=32, wait_ms=100)
    try:

        class Idle(queue.SimpleQueue):
            def get(self, *, timeout):
                if timeout is None and self.empty():
                    return None
                return super().get(timeout=timeout)

        inbox = Idle()
        inbox.put(("0", (0, "first")))
        start = time.perf_counter()
        assert q.consume(inbox) == 1
        elapsed = time.perf_counter() - start
        assert elapsed >= 0.099
        assert c.execute("SELECT id,payload FROM sparse_events").fetchall() == [
            (0, "first")
        ]
        print("IDLE ACK", round(elapsed, 4), flush=True)
        rows = [(i, "x" * 1024) for i in range(1, 1025)]
        for row in rows:
            q.add(str(row[0]), row)
        q.flush()
        before = path.stat().st_size
        assert q.compact() == 1025
        after = path.stat().st_size
        assert after < before
        for row in rows:
            assert q.add(str(row[0]), row) == 0
        assert (
            c.execute(
                "SELECT id,payload FROM sparse_events WHERE id>0 ORDER BY id"
            ).fetchall()
            == rows
        )
        print("COMPACT BYTES", before, after, flush=True)
    finally:
        q.close()


def run(port, phase, path):
    with lh.connect(
        f"http://localhost:{port}", token=os.environ["LH_MERGE_SESSION"]
    ) as conn:
        c = conn.cursor()
        if phase == "start":
            for sql in (
                "CREATE WAREHOUSE cw",
                "USE WAREHOUSE cw",
                "CREATE DATABASE cd",
                "CREATE SCHEMA cd.s",
                "USE SCHEMA cd.s",
                "CREATE TABLE events(id BIGINT, amount BIGINT)",
                "CREATE STREAM changes ON TABLE events",
            ):
                c.execute(sql)
        q = InsertQueue(
            path,
            c,
            "cd.s.events",
            scope="test",
            size=32 if phase == "start" else 8,
            wait_ms=60000,
        )
        events = [(i, i % 7 - 3) for i in range(1, 66)]
        try:
            if phase == "start":
                for row in events[:31]:
                    assert not q.add(str(row[0]), row)
                Path(os.environ["LH_ARM"]).touch()
                q.add("32", events[31])
                raise AssertionError("expected interruption")
            old = q.db.execute("SELECT DISTINCT op FROM events").fetchall()
            assert len(old) == 1 and old[0][0]
            assert q.poll() == 32
            new = q.db.execute("SELECT DISTINCT op FROM events").fetchall()
            assert (old != new) == bool(os.getenv("LH_BEFORE"))
            for row in events:
                q.add(str(row[0]), row)
            assert q.flush() == 1
            assert q.flush() == 0
            for source in ("events", "changes"):
                assert (
                    c.execute(f"SELECT id,amount FROM {source} ORDER BY id").fetchall()
                    == events
                )
            benchmark(c, path, events[:64])
            idle_and_compact(c, path)
            print("QUEUE MATCH", len(events), flush=True)
        finally:
            q.close()


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("assertions required")
    run(int(sys.argv[1]), sys.argv[2], Path(sys.argv[3]))
