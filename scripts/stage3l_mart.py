"""Local dbt Stream refresh and full rebuild with an independent oracle."""

import json
import os
import subprocess
import sys
import time
from pathlib import Path

import monthly
import shirokumalh as lh
from run import DuckDBAdapter, Plugin, dbtRunner
from stage3f_restart import admin_token

MODEL = """{{ config(materialized='stream_month') }}
{% if var('rebuild') %}
SELECT period,sku,COUNT(active) AS lines,COUNT(cents) AS priced,SUM(cents) AS net
FROM (SELECT period,sku,cents,1 AS active FROM GD.S.raw_orders
UNION ALL SELECT period,sku,CAST(NULL AS BIGINT),CAST(NULL AS BIGINT) FROM GD.S.changes) u
GROUP BY period,sku
{% elif var('delta') %}
SELECT period,sku, CAST(SUM(signum) AS BIGINT) AS lines,
 CAST(SUM(CASE WHEN cents IS NULL THEN 0 ELSE signum END) AS BIGINT) AS priced,
 SUM(CASE WHEN signum=1 THEN CAST(cents AS NUMBER(38,0)) ELSE -CAST(cents AS NUMBER(38,0)) END) AS net
FROM (SELECT period,sku,cents,CASE WHEN METADATA$ACTION='INSERT' THEN 1 ELSE -1 END AS signum FROM GD.S.changes) d
GROUP BY period,sku
{% else %}
SELECT period,sku,COUNT(*) AS lines,COUNT(cents) AS priced,SUM(cents) AS net FROM GD.S.raw_orders GROUP BY period,sku
{% endif %}"""

MACRO = """{% materialization stream_month, adapter='duckdb' %}
{% call statement('main') %}/*lh*/
{% if var('delta') %}
MERGE INTO GD.S.ledger t USING ({{ sql }}) s
ON (t.period=s.period OR (t.period IS NULL AND s.period IS NULL)) AND (t.sku=s.sku OR (t.sku IS NULL AND s.sku IS NULL))
{% if var('rebuild') %}
WHEN MATCHED AND s.lines=0 THEN DELETE
WHEN MATCHED THEN UPDATE SET lines=s.lines,priced=s.priced,net=s.net
{% else %}
WHEN MATCHED AND t.lines+s.lines=0 THEN DELETE
WHEN MATCHED THEN UPDATE SET lines=t.lines+s.lines,priced=t.priced+s.priced,
 net=CASE WHEN t.priced+s.priced=0 THEN NULL ELSE COALESCE(t.net,0)+COALESCE(s.net,0) END
{% endif %}
WHEN NOT MATCHED AND s.lines>0 THEN INSERT (period,sku,lines,priced,net) VALUES(s.period,s.sku,s.lines,s.priced,s.net)
{% else %}
CREATE TABLE GD.S.{{ var('dest') }} AS {{ sql }}
{% endif %}
{% endcall %}
{{ return({'relations':[this]}) }}
{% endmaterialization %}"""


def task(c):
    c.execute("CREATE TABLE src(id BIGINT,amount BIGINT)")
    c.execute("CREATE TABLE dst(id BIGINT,amount BIGINT)")
    c.execute("CREATE STREAM delta ON TABLE src")
    c.execute("INSERT INTO src VALUES(1,7),(2,9)")
    body = """MERGE INTO dst t USING (SELECT id,amount FROM delta WHERE id=1) s ON t.id=s.id
    WHEN MATCHED THEN UPDATE SET amount=t.amount+s.amount
    WHEN NOT MATCHED THEN INSERT(id,amount) VALUES(s.id,s.amount)"""
    c.execute("CREATE TASK collect WAREHOUSE=WH AS " + body)
    for count, value in enumerate((None, 5, 1), 1):
        if value:
            c.execute(f"INSERT INTO src VALUES({value},2)")
        c.execute("EXECUTE TASK collect")
        assert c.execute("SELECT * FROM dst").fetchall() == [
            (1, 9 if value == 1 else 7)
        ]
        history = c.execute(
            "SELECT STATE,ERROR_CODE FROM TABLE(INFORMATION_SCHEMA.TASK_HISTORY())"
        ).fetchall()
        assert history == [("SUCCEEDED", None)] * count, history
        assert c.execute("SELECT COUNT(*) FROM delta").fetchone() == (0,)
    # Two changes for a target row must fail without consuming either.
    c.execute("INSERT INTO src VALUES(1,3),(1,4)")
    c.execute("EXECUTE TASK collect")
    history = c.execute(
        "SELECT STATE,ERROR_CODE FROM TABLE(INFORMATION_SCHEMA.TASK_HISTORY())"
    ).fetchall()
    assert history.count(("FAILED", "INVALID_PARAMETER_VALUE")) == 1, history
    assert c.execute("SELECT * FROM dst").fetchall() == [(1, 9)]
    assert c.execute("SELECT COUNT(*) FROM delta").fetchone() == (2,)
    c.execute(
        body.replace(
            "id,amount FROM delta WHERE id=1",
            "id,SUM(amount) AS amount FROM delta GROUP BY id",
        )
    )
    assert c.execute("SELECT * FROM dst").fetchall() == [(1, 16)]
    assert c.execute("SELECT COUNT(*) FROM delta").fetchone() == (0,)
    print("OK task", flush=True)


def concurrent(port, work, c, size, expected, build):
    c.execute(
        "CREATE DYNAMIC TABLE GD.S.MART_SALES TARGET_LAG='1 MINUTE' WAREHOUSE=WH AS SELECT category,COUNT(*) AS lines,SUM(cents) AS net FROM GD.S.RAW_ORDERS GROUP BY category"
    )
    env = dict(os.environ, PYTHONPATH="clients/python:clients/bi/tests")
    env.pop("LH_TOKEN", None)
    child = subprocess.Popen(
        [
            os.environ["LH_BI_PYTHON"],
            "-B",
            "scripts/stage3l_bi.py",
            str(port),
            str(work),
            str(size),
        ],
        env=env,
    )
    try:
        deadline = time.monotonic() + 120
        while not (work / "ready").exists():
            if child.poll() is not None or time.monotonic() > deadline:
                raise RuntimeError("BI not ready")
            time.sleep(0.2)
        c.execute("UPDATE raw_orders SET cents=cents+1 WHERE period=4")
        for sku in range(10):
            count, net = expected[4, sku]
            expected[4, sku] = (count, net + count)
        os.environ["LH_READ_BARRIER"] = str(work)
        try:
            delta = build("ledger", True)
        finally:
            os.environ.pop("LH_READ_BARRIER")
        offset = time.time() - time.monotonic()
        start, end = (
            offset + int(x) / 1e9 for x in (work / "merge").read_text().split()
        )
        (work / "done").touch()
        assert child.wait(150) == 0
        runs = json.loads((work / "reads").read_text())
        windows = [
            tuple(float(x) / 1000 for x in line.split()[1:])
            for line in (work / "edge.log").read_text().splitlines()
            if line.startswith("TASK_WINDOW ")
        ]
        print("TASK WINDOW", windows, "dbt", start, end, flush=True)
        assert len(windows) == 1, windows
        start = max(start, windows[0][0])
        end = min(end, windows[0][1])
        assert start < end
        for run in runs:
            assert any(a < end and b > start for a, b, _ in run)
        print(
            "BI",
            [
                (
                    len(r),
                    sum(a < end and b > start for a, b, _ in r),
                    round(max(b - a for a, b, _ in r), 3),
                )
                for r in runs
            ],
            flush=True,
        )
        assert delta == build("rebuilt", False)
        assert c.execute("SELECT COUNT(*) FROM changes").fetchone() == (0,)
        assert c.execute("SELECT COUNT(*) FROM mart_sales_lh_changes").fetchone() == (
            0,
        )
        print("OK concurrent", size * 20, flush=True)
    finally:
        if child.poll() is None:
            child.terminate()
            child.wait(15)


def benchmark(c, source, expected):
    """Same monthly totals, no result cache. Sample engine RSS in KiB."""
    from statistics import median
    from threading import Event, Thread

    def rss():
        return int(
            subprocess.check_output(
                ["ps", "-o", "rss=", "-p", os.environ["LH_ENGINE_PID"]]
            )
        )

    samples = [rss()]
    stop = Event()

    def monitor(stop=stop, samples=samples):
        while not stop.wait(0.02):
            samples.append(rss())

    worker = Thread(target=monitor)
    worker.start()
    times = []
    try:
        for _ in range(5):
            start = time.monotonic()
            if source == "raw":
                rows = c.execute(monthly.RAW).fetchall()
            else:
                route, rows = monthly.read(c)
                assert route == "ledger"
            times.append(time.monotonic() - start)
            assert expected == json.dumps(rows, default=str)
    finally:
        stop.set()
        worker.join()
    samples.append(rss())
    print(
        "BI",
        source,
        times[0],
        median(times),
        max(samples),
        max(samples) - samples[0],
        flush=True,
    )


def run(port, work):
    n = int(os.getenv("LH_FLOW_ROWS", "10000000"))
    if not __debug__:
        raise RuntimeError("assertions required")
    assert 200 <= n <= 10000000 and n % 200 == 0
    size = n // 20
    token = admin_token(port)
    os.environ.update(LH_PORT=str(port), LH_TOKEN=token)
    Plugin.adapter = DuckDBAdapter
    project = work / "orders"
    for folder in ("models", "macros"):
        (project / folder).mkdir(parents=True)
    (project / "dbt_project.yml").write_text(
        "name: orders\nversion: '1.0'\nprofile: lh_sales\n"
    )
    (project / "models/orders.sql").write_text(MODEL)
    (project / "macros/build.sql").write_text(MACRO)
    profiles = Path(__file__).resolve().parents[1] / "clients/dbt"
    runner = dbtRunner()
    with lh.connect(f"http://localhost:{port}", token=token) as conn:
        c = conn.cursor()
        live = bool(os.getenv("LH_3L_LIVE"))
        sku_rule = "" if os.getenv("LH_NULL_SKU") else " NOT NULL"
        extra = ",category VARCHAR" if live else ""
        group = ",CAST(i%10 AS VARCHAR) AS category" if live else ""
        for sql in [
            "CREATE WAREHOUSE WH",
            "USE WAREHOUSE WH",
            "CREATE DATABASE GD",
            "CREATE SCHEMA GD.S",
            "USE SCHEMA GD.S",
            "ALTER SESSION SET USE_CACHED_RESULT=FALSE",
            f"CREATE TABLE raw_orders(id BIGINT NOT NULL, period BIGINT, sku BIGINT{sku_rule}, cents BIGINT{extra})",
        ]:
            c.execute(sql)

        if os.getenv("LH_SUM_ONLY"):
            task(c)
            return
        expected = {}

        def build(dest, delta, rebuild=False):
            start = time.monotonic()
            result = runner.invoke(
                [
                    "run",
                    "--project-dir",
                    str(project),
                    "--profiles-dir",
                    str(profiles),
                    "--vars",
                    json.dumps({"dest": dest, "delta": delta, "rebuild": rebuild}),
                ]
            )
            assert result.success and len(result.result.results) == 1, result.exception
            rows = c.execute(
                f"SELECT period,sku,lines,net,priced FROM {dest} ORDER BY period,sku"
            ).fetchall()
            assert (
                len(rows) == len(expected)
                and {(a, b): (q, v) for a, b, q, v, _ in rows} == expected
            ), rows[:3]
            print(
                "CHECK",
                dest,
                delta,
                len(rows),
                sum(r[2] for r in rows),
                time.monotonic() - start,
                flush=True,
            )
            return rows, c.description

        estimate = monthly.WriterEstimate()

        def write(sql):
            affected = c.execute(sql).fetchone()[0]
            estimate.record(sql.split()[0], affected)

        digits = ",".join(f"({i})" for i in range(10))
        for b in range(21):
            write(f"""INSERT INTO raw_orders WITH d AS (SELECT * FROM (VALUES {digits}) t(x)),
              ids AS (SELECT a.x+10*b.x+100*c.x+1000*d1.x+10000*e.x+100000*f.x AS i
              FROM d a CROSS JOIN d b CROSS JOIN d c CROSS JOIN d d1 CROSS JOIN d e CROSS JOIN d f)
              SELECT i+{b * size}, {0 if b == 18 else b}, i%10, {"CAST(NULL AS BIGINT)" if b == 20 else f"(i%10+1)*{-100 if b == 18 else 100}"}{group} FROM ids WHERE i<{size}""")
            for sku in range(10):
                expected[0 if b == 18 else b, sku] = (
                    (size // 5, 0)
                    if b == 18
                    else (size // 10, size // 10 * (sku + 1) * 100)
                )
            if b == 19:
                build("ledger", False)
                estimate.images = 0
                c.execute("CREATE STREAM changes ON TABLE raw_orders")
                if live:
                    return concurrent(port, work, c, size, expected, build)
                write("DELETE FROM raw_orders WHERE period=1")
                for sku in range(10):
                    del expected[1, sku]
        for sku in range(10):
            expected[20, sku] = (size // 10, None)
        write("UPDATE raw_orders SET period=NULL WHERE period=2")
        for sku in range(10):
            expected[None, sku] = expected.pop((2, sku))

        def verify(name, images):
            if os.getenv("LH_AUTO"):
                assert monthly.read(c)[0] == "raw"
                assert estimate.images == images, (estimate, images)
                rows = sum(lines for lines, _ in expected.values())
                assert estimate.rows == rows
                mode = estimate.refresh(c, build)
                assert mode == ("rebuild" if images * 100 >= rows else "incremental"), (
                    images,
                    mode,
                )
                assert estimate.refresh(c, build) == "reuse"
                assert monthly.read(c) == ("ledger", c.execute(monthly.RAW).fetchall())
                assert (
                    c.execute(
                        "SELECT period,sku,lines,net,priced FROM ledger ORDER BY period,sku"
                    ).fetchall()
                    == build(name, False)[0]
                )
                return
            incremental = build("ledger", True)
            assert c.execute("SELECT COUNT(*) FROM changes").fetchone() == (0,)
            assert build("ledger", True) == incremental == build(name, False)

        verify("rebuilt", 4 * size)
        write("UPDATE raw_orders SET period=3 WHERE id=" + str(2 * size))
        expected[None, 0] = (size // 10 - 1, size * 10 - 100)
        if size == 10:
            del expected[None, 0]
        expected[3, 0] = (size // 10 + 1, size * 10 + 100)
        write("UPDATE raw_orders SET cents=-100 WHERE id=0")
        expected[0, 0] = (size // 5, -200)
        verify("rebuilt2", 4)
        if os.getenv("LH_DELTA_COST"):
            for count in dict.fromkeys((1, size // 10, size)):
                write(
                    f"UPDATE raw_orders SET cents=cents+1 WHERE id>={4 * size} AND id<{4 * size + count}"
                )
                for sku in range(10):
                    q, v = expected[4, sku]
                    expected[4, sku] = (q, v + (count + 9 - sku) // 10)
                verify(f"full_{count}", 2 * count)
        if os.getenv("LH_NULL_SKU"):
            # A separate fixture keeps the standard benchmark unchanged.
            write("INSERT INTO raw_orders VALUES(-1,NULL,NULL,7)")
            expected[None, None] = (1, 7)
            verify("null_insert", 1)
            write("UPDATE raw_orders SET cents=9 WHERE id=-1")
            expected[None, None] = (1, 9)
            verify("null_update", 2)
            write("DELETE FROM raw_orders WHERE id=-1")
            del expected[None, None]
            verify("null_delete", 1)
        if os.getenv("LH_AUTO"):
            (work / "oracle.json").write_text(
                json.dumps(c.execute(monthly.RAW).fetchall(), default=str)
            )
        task(c)
        print("MATCH", n, flush=True)


if __name__ == "__main__":
    port, work = int(sys.argv[1]), Path(sys.argv[2])
    if len(sys.argv) == 3:
        run(port, work)
    else:
        if not __debug__:
            raise RuntimeError("assertions required")
        with lh.connect(f"http://localhost:{port}", token=admin_token(port)) as conn:
            c = conn.cursor()
            c.execute("USE WAREHOUSE WH")
            c.execute("USE SCHEMA GD.S")
            c.execute("ALTER SESSION SET USE_CACHED_RESULT=FALSE")
            if os.getenv("LH_HARD_RESTART"):
                assert not monthly.dirty(c)
            benchmark(c, sys.argv[3], (work / "oracle.json").read_text())
