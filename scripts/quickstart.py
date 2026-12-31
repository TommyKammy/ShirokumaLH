"""Local Native walkthrough. Only invoked with an isolated Edge."""

import sys

import duckdb
import shirokumalh as lh
from stage3f_restart import admin_token

COLUMNS = "id BIGINT, category BIGINT, cents BIGINT"
ALL = "SELECT id, category, cents FROM sales ORDER BY id"
TOTALS = "SELECT category, COUNT(*), SUM(cents) FROM sales GROUP BY category ORDER BY category NULLS LAST"


def check(actual, expected, label):
    if actual != expected:
        raise RuntimeError(f"{label}: mismatch ({len(actual)} vs {len(expected)} rows)")
    print(f"PASS {label}: {len(actual)} rows", flush=True)


def compare(c, db, label):
    for query in (ALL, TOTALS):
        expected = db.execute(query).fetchall()
        actual = c.execute(query).fetchall()
        check(actual, expected, f"{label} {query}")
        if query == TOTALS:
            print("category | rows | cents", *actual, sep="\n")


def source(db, tlc):
    db.execute(f"CREATE TABLE sales ({COLUMNS})")
    if tlc:
        from pathlib import Path

        from stage3n_source import inputs

        root = Path("target/lh-quickstart")
        root.mkdir(parents=True, exist_ok=True)
        path = next(inputs(root, fetch=True))
        # Stable IDs by file offset, no dependency on row group scheduling.
        db.execute(
            """INSERT INTO sales SELECT file_row_number+1, payment_type,
                   CAST(round(total_amount*100) AS BIGINT)
                   FROM read_parquet(?, file_row_number=true)
                   WHERE file_row_number < 10000""",
            [str(path)],
        )
    else:
        db.execute("""INSERT INTO sales SELECT i, i%4,
                 CASE WHEN i%97=0 THEN NULL ELSE 100+i%500 END FROM range(1,1001) t(i)""")
    return db.execute(ALL).fetchall()


def load(c, db, tlc):
    rows = source(db, tlc)
    c.execute(f"CREATE TABLE sales ({COLUMNS})")
    if len(rows) != (10000 if tlc else 1000):
        raise RuntimeError("Unexpected source length")
    for start in range(0, len(rows), 250):
        values = ",".join(
            "(" + ",".join("NULL" if n is None else str(int(n)) for n in row) + ")"
            for row in rows[start : start + 250]
        )
        c.execute("INSERT INTO sales VALUES " + values)
    return c.query_id


def run(port, mode):
    token = admin_token(port)
    with (
        duckdb.connect() as db,
        lh.connect(f"http://127.0.0.1:{port}", token=token) as conn,
    ):
        c = conn.cursor()
        for sql in (
            "CREATE WAREHOUSE WH",
            "USE WAREHOUSE WH",
            "CREATE DATABASE GD",
            "CREATE SCHEMA GD.S",
            "USE SCHEMA GD.S",
            "ALTER SESSION SET USE_CACHED_RESULT=FALSE",
        ):
            c.execute(sql)
        scale = {
            "demo-bi-10m-tlc": 10000000,
            "demo-dbt-1m-tlc": 1000000,
            "demo-dbt-10m-tlc": 10000000,
        }.get(mode)
        verify = None
        if scale:
            from quickstart_scale import load_large

            verify = load_large(c, db, scale)
        else:
            seed = load(c, db, mode.endswith("-tlc"))
        if mode.startswith(("demo-dbt", "demo-bi")):
            from quickstart_dbt import run_mart

            run_mart(
                port,
                token,
                c,
                db,
                mode.endswith("-tlc"),
                scale,
                verify,
                bi=mode.startswith("demo-bi"),
            )
            return
        if mode.startswith("demo-python"):
            from quickstart_notebook import run_notebook

            run_notebook(port, mode.endswith("-tlc"))
            return
        compare(c, db, "initial")
        db.execute("CREATE TABLE baseline AS SELECT * FROM sales")
        c.execute("CREATE TABLE baseline CLONE sales")
        c.execute("CREATE STREAM delta ON TABLE sales")
        update = "UPDATE sales SET cents=cents+1 WHERE id=1"
        c.execute(update)
        db.execute(update)
        c.execute("""MERGE INTO sales t USING (SELECT 2 AS id) s ON t.id=s.id
                     WHEN MATCHED THEN UPDATE SET cents=t.cents+5""")
        db.execute("UPDATE sales SET cents=cents+5 WHERE id=2")
        compare(c, db, "updated")
        old = db.execute(ALL.replace("sales", "baseline")).fetchall()
        check(c.execute(ALL.replace("sales", "baseline")).fetchall(), old, "CLONE")
        check(
            c.execute(
                ALL.replace("sales", f"sales AT (STATEMENT => '{seed}')")
            ).fetchall(),
            old,
            "Time Travel",
        )
        delta = c.execute(
            "SELECT id,cents,METADATA$ACTION FROM delta ORDER BY id,METADATA$ACTION"
        ).fetchall()
        expected = db.execute("""SELECT id,cents,'DELETE' AS action FROM baseline WHERE id IN (1,2)
            UNION ALL SELECT id,cents,'INSERT' FROM sales WHERE id IN (1,2) ORDER BY id,action""").fetchall()
        check(delta, expected, "Stream")
        if mode == "demo-test":
            from quickstart_replay import verify_replay

            verify_replay(port, token, c)
            db.execute("UPDATE sales SET cents=cents+7 WHERE id=1")
            compare(c, db, "replayed")
        print("PASS Quickstart", mode)


if __name__ == "__main__":
    if sys.argv[2].startswith("demo-bi"):
        import signal

        def cancel_demo(signum, frame):
            # Let the BI coordinator unwind and stop its private process group.
            raise SystemExit(128 + signum)

        signal.signal(signal.SIGTERM, cancel_demo)
    run(int(sys.argv[1]), sys.argv[2])
