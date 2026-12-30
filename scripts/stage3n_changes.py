"""Local corrections on a projection of pinned Yellow Taxi records."""

import os
import subprocess
import sys
import time
from pathlib import Path

import pyarrow as pa
import shirokumalh as lh
from pyiceberg.io.pyarrow import PyArrowFileIO
from stage3f_restart import admin_token
from stage3i_external import clients, tables
from stage3j_scan import measure
from stage3n_source import inputs


def load(c, n):
    cat, db = clients()
    old = tables(cat)
    for sql in (
        "CREATE WAREHOUSE WH",
        "USE WAREHOUSE WH",
        "CREATE DATABASE GD",
        "CREATE SCHEMA GD.S",
        "USE SCHEMA GD.S",
        "ALTER SESSION SET USE_CACHED_RESULT=FALSE",
        "CREATE TABLE raw_orders(id BIGINT NOT NULL,period BIGINT,sku BIGINT,cents BIGINT)",
    ):
        c.execute(sql)
    (ident,) = tables(cat) - old
    table = cat.load_table(ident)
    db.execute("SET threads=1")
    paths = list(inputs(Path(os.environ["LH_TLC_DIR"])))
    db.read_parquet(list(map(str, paths))).limit(n).create_view("raw")
    source = db.execute("""SELECT year(tpep_pickup_datetime)*100+month(tpep_pickup_datetime) AS period,
        payment_type AS sku,CAST(round(total_amount*100) AS BIGINT) AS cents FROM raw""").fetch_record_batch(
        1000000
    )
    size = 0
    for b in source:
        ids = pa.array(range(size, size + len(b)), type=pa.int64())
        schema = table.schema().as_arrow()
        batch = pa.Table.from_arrays(
            [ids, *b.columns, ids.cast(pa.string())], names=schema.names
        ).cast(schema)
        table.io = PyArrowFileIO(cat.properties)
        table.append(batch)
        size += len(b)
        if size % 10000000 == 0:
            print("LOAD", size, flush=True)
    assert size == n
    assert c.execute("SELECT COUNT(*) FROM raw_orders").fetchone() == (n,)


def benchmark(c, pid, work):
    c.execute("CREATE STREAM reference ON TABLE raw_orders")
    c.execute("INSERT INTO raw_orders VALUES(-1,201901,1,10)")
    c.execute("DELETE FROM raw_orders WHERE id=-1")
    c.execute("CREATE STREAM indexed_changes ON TABLE raw_orders")
    c.execute("UPDATE raw_orders SET cents=cents+1 WHERE id IN (10,900010)")
    c.execute("UPDATE raw_orders SET cents=cents+1 WHERE id IN (10,1000010)")
    query = "SELECT id,period,sku,cents,METADATA$ACTION,METADATA$ROW_ID FROM {} ORDER BY id,METADATA$ACTION"
    with measure(work, pid, "indexed"):
        rows = c.execute(query.format("indexed_changes")).fetchall()
    with measure(work, pid, "reference"):
        assert c.execute(query.format("reference")).fetchall() == rows
    assert len(rows) == 6
    assert "positions=3 snapshots=2 ranges=3" in (work / "engine.log").read_text()
    print("FULL MATCH", len(rows), flush=True)
    for count in (100, 10000, 100000):
        for freq in (1, 4):
            original = c.execute(
                f"SELECT id,period,sku,cents FROM raw_orders WHERE id>=200000 AND id<{200000 + count} ORDER BY id",
                page_size=65536,
            ).fetchall()
            assert len(original) == count
            c.execute(f"CREATE STREAM s{count}_{freq} ON TABLE raw_orders")
            start = time.monotonic()
            for j in range(freq):
                lo = 200000 + j * (count // freq)
                assert (
                    c.execute(
                        f"UPDATE raw_orders SET cents=cents+1 WHERE id>={lo} AND id<{lo + count // freq}"
                    ).fetchone()[0]
                    == count // freq
                )
            print("WRITE", count, freq, time.monotonic() - start, flush=True)
            with measure(work, pid, f"read-{count}-{freq}"):
                got = c.execute(
                    f"""SELECT COUNT(*),SUM(CASE WHEN METADATA$ACTION='INSERT' THEN cents ELSE -cents END) FROM s{count}_{freq}"""
                ).fetchone()
            assert got == (count * 2, count), got
            # Outside the timed aggregate, check each row against its input.
            detail = c.execute(query.format(f"s{count}_{freq}"), page_size=65536)
            for k, (rid, period, sku, cents) in enumerate(original):
                assert rid == 200000 + k
                for delta, action in enumerate(("DELETE", "INSERT")):
                    row = detail.fetchone()
                    assert row == (rid, period, sku, cents + delta, action, str(rid)), (
                        rid,
                        row,
                    )
            assert detail.fetchone() is None
            print("DETAIL MATCH", count, freq, flush=True)


def run(port, pid, work):
    n = int(os.environ["LH_TLC_ROWS"])
    assert n in (2000000, 100000000)
    with lh.connect(f"http://localhost:{port}", token=admin_token(port)) as conn:
        c = conn.cursor()
        load(c, n)
        benchmark(c, pid, work)
        subprocess.run(
            ["python3", "-B", "scripts/stage3n_increment.py", str(port), str(work)],
            env=dict(
                os.environ,
                PYTHONPATH="clients/python:clients/dbt",
                DBT_SEND_ANONYMOUS_USAGE_STATS="false",
            ),
            check=True,
        )


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("assertions required")
    run(int(sys.argv[1]), int(sys.argv[2]), Path(sys.argv[3]))
