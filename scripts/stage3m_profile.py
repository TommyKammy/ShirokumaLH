"""Compare two Stream MERGEs against the same source snapshots on isolated Native."""

import http.client
import json
import os
import sys
import time
from contextlib import contextmanager
from pathlib import Path

import monthly
import shirokumalh as lh
from run import DuckDBAdapter, Plugin, dbtRunner
from stage3f_restart import admin_token
from stage3j_scan import monitor
from stage3l_mart import MACRO, MODEL


@contextmanager
def measure(work, pid, label):
    log = work / "io"

    def boundary():
        port = int((work / "io.port").read_text().split(":")[-1])
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=30)
        try:
            conn.request("GET", "/__lh_meter_boundary")
            assert conn.getresponse().status == 204
            return log.stat().st_size
        finally:
            conn.close()

    offset = boundary()
    with monitor(pid) as rss:
        t = time.perf_counter()
        yield
        elapsed = time.perf_counter() - t
    end = boundary()
    counts = {"data": [0, 0], "metadata": [0, 0]}
    with log.open("rb") as f:
        f.seek(offset)
        for line in f.read(end - offset).decode().splitlines():
            kind, size, _ = line.split()
            counts[kind][0] += 1
            counts[kind][1] += int(size)
    print(
        "PROFILE",
        label,
        round(elapsed, 4),
        [round(x / 1024, 1) for x in (rss[0], max(rss), max(rss) - rss[0])],
        counts,
        flush=True,
    )


def run(port, pid, work, n):
    assert n in (1000000, 10000000, 100000000)
    token = admin_token(port)
    os.environ.update(LH_PORT=str(port), LH_TOKEN=token)
    Plugin.adapter = DuckDBAdapter
    project = work / "profile"
    for sub in ("models", "macros"):
        (project / sub).mkdir(parents=True)
    (project / "dbt_project.yml").write_text(
        "name: profile_mart\nversion: '1.0'\nprofile: lh_sales\n"
    )
    (project / "models/orders.sql").write_text(
        MODEL.replace("GD.S.changes", "GD.S.{{ var('stream') }}")
    )
    (project / "macros/build.sql").write_text(
        MACRO.replace("GD.S.ledger", "GD.S.{{ var('dest') }}")
    )
    runner = dbtRunner()

    def build(dest, delta, rebuild=False):
        stream = "changes" if dest == "ledger" else "mirror_changes"
        args = {"stream": stream, "dest": dest, "delta": delta, "rebuild": rebuild}
        result = runner.invoke(
            [
                "run",
                "--project-dir",
                str(project),
                "--profiles-dir",
                str(Path("clients/dbt").resolve()),
                "--vars",
                json.dumps(args),
            ]
        )
        assert result.success and len(result.result.results) == 1, result.exception

    with lh.connect(f"http://localhost:{port}", token=token) as con:
        c = con.cursor()
        for sql in [
            "CREATE WAREHOUSE WH",
            "USE WAREHOUSE WH",
            "CREATE DATABASE GD",
            "CREATE SCHEMA GD.S",
            "USE SCHEMA GD.S",
            "ALTER SESSION SET USE_CACHED_RESULT=FALSE",
            "CREATE TABLE raw_orders(id BIGINT NOT NULL,period BIGINT,sku BIGINT NOT NULL,cents BIGINT)",
        ]:
            c.execute(sql)
        size = min(n // 20, 1000000)
        for b in range(n // size):
            c.execute(f"""INSERT INTO raw_orders WITH d AS (SELECT * FROM (VALUES (0),(1),(2),(3),(4),(5),(6),(7),(8),(9)) t(x)),
            ids AS (SELECT a.x+10*b.x+100*c.x+1000*d1.x+10000*e.x+100000*f.x AS i
            FROM d a CROSS JOIN d b CROSS JOIN d c CROSS JOIN d d1 CROSS JOIN d e CROSS JOIN d f)
            SELECT i+{b * size},{b % 20},i%10,CASE WHEN i%10=9 THEN NULL ELSE (i%10+1)*100 END FROM ids WHERE i<{size}""")
        print("LOADED", n, flush=True)
        for dest, stream in [("ledger", "changes"), ("mirror", "mirror_changes")]:
            build(dest, False)
            c.execute(f"CREATE STREAM {stream} ON TABLE raw_orders")
        for count, reverse in [
            (k, r) for k in (1000, min(size, 100000)) for r in (False, True)
        ]:
            updated = c.execute(
                f"UPDATE raw_orders SET cents=cents+({-1 if reverse else 1}) WHERE id<{count}"
            ).fetchone()[0]
            assert updated == count
            assert monthly.dirty(c)
            for dest in ["ledger", "mirror"] if not reverse else ["mirror", "ledger"]:
                rebuild = dest == "mirror"
                engine = work / "engine.log"
                offset = engine.stat().st_size
                with measure(work, pid, f"{count}-{dest}-{int(reverse)}"):
                    build(dest, True, rebuild)
                with engine.open("rb") as f:
                    f.seek(offset)
                    records = [
                        x
                        for x in f.read().decode().splitlines()
                        if x.startswith("stream rows=") and "indexed" not in x
                    ]
                print("DIFF", records, flush=True)
                assert len(records) == 1 and records[0].startswith(
                    f"stream rows={count * 2 * 9 // 10} "
                ), records
                stream = "mirror_changes" if rebuild else "changes"
                assert c.execute(
                    f"SELECT SYSTEM$STREAM_HAS_DATA('GD.S.{stream}')"
                ).fetchone() == (False,)
            raw = c.execute(
                "SELECT period,sku,COUNT(*),COUNT(cents),SUM(cents) FROM raw_orders GROUP BY period,sku ORDER BY period,sku"
            ).fetchall()
            assert len(raw) == 200 and sum(x[2] for x in raw) == n
            for dest in ("ledger", "mirror"):
                assert (
                    c.execute(
                        f"SELECT period,sku,lines,priced,net FROM {dest} ORDER BY period,sku"
                    ).fetchall()
                    == raw
                )
        for name, options in [
            ("monthly", {}),
            ("range", {"start": 2, "stop": 9, "counts": True}),
            ("sku", {"sku": 9, "counts": True}),
            ("detail", {"by_sku": True, "counts": True}),
        ]:
            for reverse in (False, True):
                for source in ("ledger", "raw") if reverse else ("raw", "ledger"):
                    with measure(work, pid, f"{name}-{source}-{int(reverse)}"):
                        if source == "raw":
                            raw = c.execute(monthly.queries(**options)[0]).fetchall()
                        else:
                            route, rows = monthly.read(c, **options)
                assert route == "ledger" and rows == raw
        lines = c.execute("EXPLAIN ANALYZE " + monthly.MONTHLY).fetchall()
        assert any("elapsed_compute_ns=" in r[0] for r in lines), lines
        print("MATCH", n, flush=True)


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("assertions required")
    run(
        int(sys.argv[1]),
        int(sys.argv[2]),
        Path(sys.argv[3]),
        int(os.environ["LH_FLOW_ROWS"]),
    )
