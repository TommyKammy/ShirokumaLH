"""Run the local dbt Stream materialization and independent full CTAS."""

import json
import os
import sys
import time
from pathlib import Path

import shirokumalh as lh
from run import DuckDBAdapter, Plugin, dbtRunner
from stage3f_restart import admin_token
from stage3l_mart import MACRO, MODEL


def compact(c):
    c.execute("CREATE TABLE sample_trips AS SELECT * FROM raw_orders WHERE id<100000")
    c.execute(
        "INSERT INTO sample_trips SELECT * FROM raw_orders WHERE id>=100000 AND id<200000"
    )
    seed = c.query_id
    initial = c.execute(
        "SELECT id,cents FROM sample_trips WHERE id IN (11,180001) ORDER BY id"
    ).fetchall()
    assert [i for i, _ in initial] == [11, 180001]
    c.execute("CREATE STREAM pending ON TABLE sample_trips")
    c.execute("UPDATE sample_trips SET cents=cents+1 WHERE id IN (11,180001)")
    updated = c.query_id
    c.execute("CREATE STREAM clean_changes ON TABLE sample_trips")
    query = "SELECT id,cents,METADATA$ACTION,METADATA$ROW_ID FROM pending ORDER BY id,METADATA$ACTION"
    before = c.execute(query).fetchall()
    assert [row[:3] for row in before] == [
        (i, v + d, a) for i, v in initial for d, a in enumerate(("DELETE", "INSERT"))
    ]
    assert before[0][3] == before[1][3] != before[2][3] == before[3][3]
    c.execute("ALTER TABLE sample_trips COMPACT")
    assert c.execute(query).fetchall() == before
    assert c.execute("SELECT COUNT(*) FROM clean_changes").fetchone() == (0,)
    old = f"sample_trips AT (STATEMENT => '{updated}')"
    for a, b in ((old, "sample_trips"), ("sample_trips", old)):
        assert c.execute(
            f"SELECT COUNT(*) FROM (SELECT * FROM {a} AS lhs EXCEPT ALL SELECT * FROM {b} AS rhs) diff"
        ).fetchone() == (0,)
    assert (
        c.execute(
            f"SELECT id,cents FROM sample_trips AT (STATEMENT => '{seed}') WHERE id IN (11,180001) ORDER BY id"
        ).fetchall()
        == initial
    )
    c.execute("UPDATE sample_trips SET cents=cents-1 WHERE id=11")
    assert c.execute(query).fetchall() == [r for r in before if r[0] != 11]
    print("HISTORY MATCH", flush=True)


def run(port, work):
    token = admin_token(port)
    os.environ.update(LH_PORT=str(port), LH_TOKEN=token, LH_DBT_WAREHOUSE="WH")
    Plugin.adapter = DuckDBAdapter
    project = work / "orders"
    for folder in ("models", "macros"):
        (project / folder).mkdir(parents=True)
    (project / "dbt_project.yml").write_text(
        "name: orders\nversion: '1.0'\nprofile: lh_sales\n"
    )
    (project / "models/orders.sql").write_text(MODEL)
    (project / "macros/build.sql").write_text(MACRO)
    runner = dbtRunner()

    def build(dest, delta):
        t = time.monotonic()
        result = runner.invoke(
            [
                "run",
                "--project-dir",
                str(project),
                "--profiles-dir",
                str(Path("clients/dbt").resolve()),
                "--vars",
                json.dumps({"dest": dest, "delta": delta, "rebuild": False}),
            ]
        )
        assert result.success and len(result.result.results) == 1, result.exception
        print("DBT", dest, delta, time.monotonic() - t, flush=True)

    with lh.connect(f"http://localhost:{port}", token=token) as conn:
        c = conn.cursor()
        c.execute("USE WAREHOUSE WH")
        c.execute("USE SCHEMA GD.S")
        c.execute("ALTER SESSION SET USE_CACHED_RESULT=FALSE")
        c.execute("CREATE STREAM changes ON TABLE raw_orders")
        build("ledger", False)
        for i, statements in enumerate(
            [
                [
                    "UPDATE raw_orders SET cents=cents+25 WHERE id IN (101,900101)",
                    "UPDATE raw_orders SET cents=cents-5 WHERE id=101",
                ],
                [
                    "DELETE FROM raw_orders WHERE id=123",
                    "INSERT INTO raw_orders VALUES(-2,201812,1,1234)",
                ],
            ]
        ):
            for sql in statements:
                c.execute(sql)
            assert c.execute("SELECT COUNT(*) FROM changes").fetchone() == (
                (4 if i == 0 else 2),
            )
            build("ledger", True)
            assert c.execute("SELECT COUNT(*) FROM changes").fetchone() == (0,)
            build(f"rebuilt{i}", False)

            def rows(name):
                return c.execute(
                    f"SELECT period,sku,lines,priced,net FROM {name} ORDER BY period,sku"
                ).fetchall()

            actual = rows("ledger")
            assert actual == rows(f"rebuilt{i}")
            print("LEDGER MATCH", i, len(actual), flush=True)
        compact(c)


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("assertions required")
    run(int(sys.argv[1]), Path(sys.argv[2]))
