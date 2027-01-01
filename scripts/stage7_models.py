"""Native three-model publication during concurrent chart reads and publisher loss."""

import os
import subprocess
import sys
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from uuid import uuid4

import shirokumalh as lh
from mart_generation import History, Session, protected_charts
from stage3f_restart import admin_token

MODELS = ("ORDERS", "BY_REGION", "CONTROL_TOTALS")


def expected(size, delta):
    q, r = divmod(size // 4, 997)
    return [
        [
            i,
            size // 4,
            q * 997 * 498
            + sum((4 * k + i) % 997 for k in range(r))
            + (delta if i == 1 else 0),
        ]
        for i in range(4)
    ]


def wait(path):
    deadline = time.monotonic() + 240
    while not path.exists():
        if time.monotonic() > deadline:
            raise TimeoutError(path)
        time.sleep(0.05)


def candidate(c, source, targets, size, delta, net):
    fact, summary, control = targets
    c.execute(f"CREATE TABLE {fact} CLONE {source}")
    if delta:
        c.execute(f"UPDATE {fact} SET cents=cents+{delta} WHERE id=1")
    for table, query in (
        (
            summary,
            f"SELECT category,COUNT(*) AS n,SUM(cents) AS total FROM {fact} GROUP BY category",
        ),
        (
            control,
            f"SELECT SUM(n) AS records_total,SUM(total) AS amount FROM {summary}",
        ),
    ):
        for attempt in range(3):
            try:
                c.execute(f"CREATE TABLE IF NOT EXISTS {table} AS {query}")
                break
            except lh.Error as exc:
                if exc.code != "CATALOG_VERSION_CHANGED" or attempt == 2:
                    raise
    want = expected(size, net)
    if [
        list(row)
        for row in c.execute(
            f"SELECT category,n,total FROM {summary} ORDER BY category"
        ).fetchall()
    ] != want or c.execute(f"SELECT * FROM {control}").fetchall() != [
        (size, sum(row[2] for row in want))
    ]:
        raise ValueError("candidate mismatch")


def writer(root, port, size, request, mode):
    history = History(root)
    delta = 4 if mode == "winner" else 2
    with lh.connect(f"http://localhost:{port}", token=admin_token(int(port))) as conn:
        c = conn.cursor()
        c.execute("USE WAREHOUSE WH")
        c.execute("USE SCHEMA GD.S")

        def build(base, sources, targets):
            if base != (1 if mode == "recover" else 0):
                raise ValueError("unexpected base")
            if mode != "recover":
                (root / mode).touch()
                wait(root / "start")
            candidate(c, sources[0], targets, size, delta, delta + 4 * base)
            if mode == "crash":
                (root / "prepared").touch()
                os._exit(73)
            if mode == "winner":
                wait(root / "prepared")

        def drop(table):
            c.execute(f"DROP TABLE IF EXISTS GD.S.{table}")

        result = history.publish_retry(request, str(delta), build, drop=drop)
        if result != (2 if mode == "recover" else 1):
            raise ValueError(result)


def exercise(c, tmp, origin, api, other, save, fetch, size):
    root = tmp / "generations"
    history = History(root, MODELS)
    history.publish_retry(
        str(uuid4()),
        "initial",
        lambda _, __, targets: candidate(c, "sales", targets, size, 0, 0),
    )

    def register(g):
        with Session(history, c) as s:
            s.execute(f"USE GENERATION {g}")
            tables = s.tables
            for table in tables[:2]:
                c.execute(f"GRANT SELECT ON TABLE GD.S.{table} TO ROLE BI_READ")
            return g, tables, save(api, origin, tables[0], tables[:2])[1]

    old = register(0)

    def read(client, info, delta):
        g, tables, charts = info
        with protected_charts(history, g, tables):
            for chart in charts:
                rows, _ = fetch(client, chart)
                if rows != expected(size, delta):
                    raise ValueError("BI mismatch")

    port = origin.rsplit(":", 1)[1]
    key = str(uuid4())

    def child(mode, request):
        return subprocess.Popen(
            [sys.executable, "-B", __file__, str(root), port, str(size), request, mode]
        )

    with ThreadPoolExecutor(2) as pool:

        def both(info, delta):
            return [pool.submit(read, client, info, delta) for client in (api, other)]

        lost = child("crash", key)
        winner = child("winner", str(uuid4()))
        workers = [lost, winner]
        try:
            for mode in ("winner", "crash"):
                wait(root / mode)
            jobs = both(old, 0)
            (root / "start").touch()
            if lost.wait(timeout=300) != 73 or winner.wait(timeout=300) != 0:
                raise RuntimeError("publisher failure")
            for job in jobs:
                job.result()
            jobs = both(old, 0)
            recovery = child("recover", key)
            workers.append(recovery)
            if recovery.wait(timeout=300) != 0:
                raise RuntimeError("recovery failure")
            for job in jobs:
                job.result()
        finally:
            for process in workers:
                if process.poll() is None:
                    process.kill()
                process.wait()
        for g, delta in ((1, 4), (2, 6)):
            for job in both(register(g), delta):
                job.result()
    with history.write() as db:
        if (
            db.execute("SELECT count(*) FROM candidates").fetchone()[0]
            or db.execute("SELECT count(*) FROM abandoned").fetchone()[0] != 1
        ):
            raise RuntimeError("orphan cleanup")
    print(
        "PASS three models, two publishers, crash, recovery and two BI clients",
        size,
        flush=True,
    )


if __name__ == "__main__":
    writer(Path(sys.argv[1]), sys.argv[2], int(sys.argv[3]), *sys.argv[4:])
