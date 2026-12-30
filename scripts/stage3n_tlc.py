import json
import os
import subprocess
import sys
import time
from pathlib import Path

import pyarrow as pa
import pyarrow.compute as pc
import pyarrow.parquet as pq
import shirokumalh as lh
from stage3f_restart import admin_token
from stage3i_external import clients, tables
from stage3n_source import inputs


def run(port, pid, work):
    cat, db = clients()
    root = Path(os.environ["LH_TLC_DIR"])
    schema = pq.read_schema(root / "01.parquet")
    types = {
        "int64": "BIGINT",
        "timestamp[us]": "TIMESTAMP_NTZ",
        "double": "DOUBLE",
        "null": "DOUBLE",
        "string": "VARCHAR",
    }
    ddl = ",".join(f"{f.name} {types[str(f.type)]}" for f in schema)
    with lh.connect(f"http://localhost:{port}", token=admin_token(port)) as conn:
        c = conn.cursor()
        old = tables(cat)
        for sql in (
            "CREATE WAREHOUSE WH",
            "USE WAREHOUSE WH",
            "CREATE DATABASE GD",
            "CREATE SCHEMA GD.S",
            "USE SCHEMA GD.S",
            "ALTER SESSION SET USE_CACHED_RESULT=FALSE",
            f"CREATE TABLE trips(rid BIGINT,{ddl})",
        ):
            c.execute(sql)
        (ident,) = tables(cat) - old
        table = cat.load_table(ident)
        from pyiceberg.io.pyarrow import PyArrowFileIO

        table.io = PyArrowFileIO(cat.properties)
        target = table.schema().as_arrow()
        n = int(os.environ["LH_TLC_ROWS"])
        t = time.monotonic()
        offset = 0
        files = []
        for f in inputs(root):
            if offset >= n:
                break
            if not pq.read_schema(f).equals(schema):
                raise ValueError(f"unexpected schema {f}")
            files.append(f)
            for b in pq.ParquetFile(f).iter_batches(1000000):
                if offset >= n:
                    break
                b = b.slice(0, n - offset)
                ids = pa.array(range(offset, offset + len(b)), type=pa.int64())
                batch = pa.Table.from_arrays(
                    [ids, *b.columns, pc.cast(ids, pa.string())], names=target.names
                ).cast(target)
                table.io = PyArrowFileIO(cat.properties)
                table.append(batch)
                offset += len(b)
                print("LOAD", offset, round(time.monotonic() - t, 2), flush=True)
        assert offset == n
        subprocess.run(
            [
                sys.executable,
                "-B",
                __file__,
                "duck",
                table.metadata_location,
                str(work),
            ],
            check=True,
        )
        analyze(c, table, db, files, n, work, pid, port)


def duck(location, work):
    from stage3j_scan import measure

    _, db = clients()
    db.execute("SET threads=4; SET enable_external_file_cache=false")
    db.execute(
        "CREATE VIEW trips AS SELECT * FROM iceberg_scan('"
        + location.replace("'", "''")
        + "')"
    )
    for name, sql in QUERIES.items():
        for attempt in range(2):
            with measure(work, os.getpid(), f"DUCK-{name}-{attempt}"):
                rows = db.execute(sql).fetchall()
            (work / f"{name}-{attempt}.json").write_text(json.dumps(rows, default=str))


def clients_check(port, work, rows):
    (work / "expected.json").write_text(json.dumps(rows))
    for python, mode, path in (
        ("python3", "dbt", "clients/python:clients/dbt"),
        (
            os.environ["LH_BI_PYTHON"],
            "bi",
            "clients/python:clients/bi:clients/bi/tests",
        ),
    ):
        subprocess.run(
            [python, "-B", "scripts/stage3n_clients.py", mode, str(port), str(work)],
            check=True,
            env=dict(
                os.environ, PYTHONPATH=path, DBT_SEND_ANONYMOUS_USAGE_STATS="false"
            ),
        )


PAY = """SELECT CAST(payment_type AS VARCHAR) AS category,COUNT(*) AS lines,
 SUM(CAST(ROUND(total_amount*100) AS BIGINT)) AS net FROM trips GROUP BY payment_type"""
QUERIES = {
    "payment": PAY,
    "daily": "SELECT CAST(tpep_pickup_datetime AS DATE),COUNT(*),COUNT(passenger_count),COUNT(airport_fee) FROM trips GROUP BY CAST(tpep_pickup_datetime AS DATE)",
    "zone": "SELECT PULocationID, COUNT(*),SUM(CASE WHEN total_amount<0 THEN 1 ELSE 0 END) FROM trips GROUP BY PULocationID",
    "routes": "SELECT PULocationID,DOLocationID,COUNT(*) AS qty FROM trips GROUP BY PULocationID,DOLocationID ORDER BY qty DESC,PULocationID,DOLocationID LIMIT 20",
}


def analyze(c, table, db, files, n, work, pid, port):
    from stage3j_scan import measure

    db.execute("SET threads=1")
    db.read_parquet([str(f) for f in files]).limit(n).create_view("raw")
    for name, sql in QUERIES.items():
        expected = db.execute(sql.replace("FROM trips", "FROM raw")).fetchall()
        for attempt in range(2):
            with measure(work, pid, f"LH-{name}-{attempt}"):
                rows = c.execute(sql).fetchall()
            other = json.loads((work / f"{name}-{attempt}.json").read_text())
            assert sorted(rows) == sorted(expected), (name, rows[:3], expected[:3])
            assert sorted(other) == sorted(
                json.loads(json.dumps(expected, default=str))
            ), name
        print("MATCH", name, len(rows), flush=True)
    verify_columns(table, files, n)
    verify_sql(c, db, n)
    clients_check(
        port, work, db.execute(PAY.replace("FROM trips", "FROM raw")).fetchall()
    )


def verify_sql(c, db, n):
    start = time.monotonic()
    source = db.execute("SELECT * FROM raw").fetch_record_batch(1000000)
    offset = 0
    for batch in source:
        end = offset + len(batch)
        query = f"SELECT * FROM trips WHERE RID>={offset} AND RID<{end} ORDER BY RID"
        actual = pa.Table.from_batches(c.execute_batches(query).fetch_arrow_batches())
        expected = pa.Table.from_batches([batch])
        ids = pa.chunked_array([pa.array(range(offset, end), type=pa.int64())])
        assert actual["RID"].equals(ids)
        assert len(expected.column_names) == 19 and actual.num_columns == 20
        for col in expected.column_names:
            a = actual[col.upper()]
            b = expected[col]
            if pa.types.is_null(b.type):
                assert a.null_count == len(batch)
            else:
                assert a.cast(b.type).equals(b), (offset, col)
        offset = end
        if offset % 10000000 == 0:
            print("SQL CHECK", offset, round(time.monotonic() - start, 2), flush=True)
    assert offset == n
    print("SQL ALL COLUMNS", offset, round(time.monotonic() - start, 2), flush=True)


def verify_columns(table, files, n):
    import duckdb

    ref = duckdb.connect()
    ref.execute("SET threads=1")
    source = (
        ref.read_parquet([str(f) for f in files]).limit(n).fetch_record_batch(100000)
    )
    tasks = list(table.scan().plan_files())
    assert all(not t.delete_files for t in tasks)
    offset = 0
    left = None
    for task in sorted(
        tasks,
        key=lambda t: int.from_bytes(t.file.lower_bounds[1], "little", signed=True),
    ):
        with table.io.new_input(task.file.file_path).open() as data:
            for batch in pq.ParquetFile(data).iter_batches(100000):
                actual = pa.Table.from_batches([batch])
                pieces = []
                remaining = len(batch)
                while remaining:
                    if left is None or not len(left):
                        left = next(source)
                    piece = left.slice(0, remaining)
                    pieces.append(piece)
                    left = left.slice(len(piece))
                    remaining -= len(piece)
                    offset += len(piece)
                expected = pa.Table.from_batches(pieces)
                ids = pa.chunked_array(
                    [pa.array(range(offset - len(batch), offset), type=pa.int64())]
                )
                assert actual["RID"].equals(ids)
                for col in expected.column_names:
                    a = actual[col.upper()]
                    b = expected[col].cast(a.type)
                    assert a.equals(b), (offset, col)
    assert offset == n and not len(left) and next(source, None) is None
    print("ALL COLUMNS", offset, len(expected.column_names), flush=True)


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("assertions required")
    if sys.argv[1] == "duck":
        duck(sys.argv[2], Path(sys.argv[3]))
    else:
        run(int(sys.argv[1]), int(sys.argv[2]), Path(sys.argv[3]))
