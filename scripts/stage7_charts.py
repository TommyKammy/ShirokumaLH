"""Two actual Superset users keep an old publication through writer recovery."""

import os
import subprocess
import sys
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from pathlib import Path
from threading import Barrier
from uuid import uuid4

from mart_generation import History, Session, pair, protected_charts


def interrupt(root, op, when):
    class Interrupted(History):
        armed = False

        @contextmanager
        def write(self):
            with super().write() as db:
                yield db
                if self.armed and when == "before":
                    os._exit(71)
            if self.armed:
                os._exit(72)

    # Candidate was validated by parent before arming this fault.
    history = Interrupted(root)
    history.armed = True
    history.publish(0, op, "increment", lambda _: None)


def exercise(c, tmp, origin, api, other, save, fetch, size):
    history = History(tmp / "generations")
    first, second = str(uuid4()), str(uuid4())
    q, r = divmod(size // 4, 997)
    old = [
        [i, size // 4, q * 997 * 498 + sum((4 * k + i) % 997 for k in range(r))]
        for i in range(4)
    ]
    new = [row.copy() for row in old]
    new[0][2] += 1

    def prepare(op, expected):
        fact, summary = pair(op)
        c.execute(f"CREATE TABLE {fact} CLONE sales")
        c.execute(
            f"CREATE TABLE {summary} AS SELECT category, COUNT(*) AS n,SUM(cents) AS total FROM {fact} GROUP BY category"
        )
        for t in (fact, summary):
            c.execute(f"GRANT SELECT ON TABLE GD.S.{t} TO ROLE BI_READ")
        if [
            list(x)
            for x in c.execute(
                f"SELECT category,n,total FROM {summary} ORDER BY category"
            ).fetchall()
        ] != expected:
            raise ValueError("bad candidate")

    def register(op, generation):
        targets = pair(op)
        return generation, targets, save(api, origin, targets[1], targets)[1]

    def check(reader, expected):
        for sql in (
            "SELECT category,COUNT(*),SUM(cents) FROM FACT GROUP BY category ORDER BY category",
            "SELECT category,n,total FROM SUMMARY ORDER BY category",
        ):
            if [list(x) for x in reader.execute(sql)] != expected:
                raise ValueError("mixed SQL publication")

    def dashboard(client, charts, expected, barrier=None):
        generation, targets, ids = charts
        with protected_charts(history, generation, targets):
            if barrier:
                barrier.wait(30)
            times = []
            for chart in ids:
                rows, ms = fetch(client, chart)
                if rows != expected:
                    raise ValueError((rows, expected))
                times.append(round(ms))
            return times

    def drop(table):
        c.execute(f"DROP TABLE IF EXISTS GD.S.{table}")

    prepare(first, old)
    charts = register(first, 0)
    history.publish(-1, first, "initial", lambda _: None)
    with (
        Session(history, c) as pinned,
        Session(history, c) as latest,
        ThreadPoolExecutor(2) as pool,
    ):
        if pinned.execute("USE GENERATION LATEST") != 0:
            raise RuntimeError("initial generation")
        barrier = Barrier(3)
        jobs = [
            pool.submit(dashboard, client, charts, old, barrier)
            for client in (api, other)
        ]
        barrier.wait(30)
        c.execute("UPDATE sales SET cents=cents+1 WHERE id=0")
        prepare(second, new)
        print("BI during update ms", [j.result() for j in jobs], flush=True)
        current = register(second, 1)
        for when, rc, g in (("before", 71, 0), ("after", 72, 1)):
            jobs = [
                pool.submit(dashboard, client, charts, old) for client in (api, other)
            ]
            child = subprocess.run(
                [sys.executable, "-B", __file__, str(history.root), second, when],
                timeout=60,
                check=False,
            )
            if child.returncode != rc or latest.execute("USE GENERATION LATEST") != g:
                raise RuntimeError("bad recovery")
            print("BI", when, [j.result() for j in jobs], flush=True)
        if (
            history.publish(
                0, second, "increment", lambda _: sys.exit("unexpected replay")
            )
            != 1
        ):
            raise RuntimeError("duplicate")
        if history.collect(1, drop):
            raise RuntimeError("active generation dropped")
        check(pinned, old)
        check(latest, new)
        jobs = [pool.submit(dashboard, client, current, new) for client in (api, other)]
        print("BI new ms", [j.result() for j in jobs], flush=True)
        pinned.execute("UNSET GENERATION")
        if history.collect(1, drop) != 1:
            raise RuntimeError("old generation not reclaimed")
        check(latest, new)
        print("PASS generation recovery", size, flush=True)


if __name__ == "__main__":
    interrupt(Path(sys.argv[1]), sys.argv[2], sys.argv[3])
