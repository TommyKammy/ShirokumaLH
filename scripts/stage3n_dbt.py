"""Replay the same stream MERGE after killing both local processes."""

import os
import sys
import time
from pathlib import Path

import shirokumalh as lh
from stage3f_publish import operation
from stage3f_restart import admin_token

SQL = """MERGE INTO monthly t USING (SELECT id, amount FROM changes) s ON t.id=s.id
WHEN MATCHED THEN UPDATE SET amount=t.amount+s.amount
WHEN NOT MATCHED THEN INSERT(id,amount) VALUES(s.id,s.amount)"""


def merge(port, project, op):
    from run import DuckDBAdapter, Plugin, dbtRunner

    os.environ.update(
        LH_PORT=str(port),
        LH_TOKEN=os.environ["LH_MERGE_SESSION"],
        LH_DBT_OPERATION=op,
        LH_DBT_WAREHOUSE="CW",
    )
    if os.getenv("LH_N4_JOB"):
        os.environ.pop("LH_DBT_OPERATION")
        os.environ.update(
            LH_DBT_JOB=op,
            LH_DBT_SCOPE="cd.s.monthly",
            LH_DBT_MERGE_JOURNAL=str(project / "runs.sqlite"),
        )
    Plugin.adapter = DuckDBAdapter
    result = dbtRunner().invoke(
        [
            "run",
            "--quiet",
            "--project-dir",
            str(project),
            "--profiles-dir",
            str(Path("clients/dbt").resolve()),
        ]
    )
    assert result.success and len(result.result) == 1, result.exception


def compare_batches(c):
    """One bounded input window. Each batch gets a stable replay key."""
    events = [(i, i % 5 - 2) for i in range(1, 33)]
    for size in (1, 8, 32):
        table = f"events_{size}"
        c.execute(f"CREATE TABLE {table}(id BIGINT,amount BIGINT)")
        c.execute(f"CREATE STREAM delta_{size} ON TABLE {table}")
        writes = []
        for offset in range(0, len(events), size):
            values = ",".join(f"({i},{a})" for i, a in events[offset : offset + size])
            writes.append((f"INSERT INTO {table} VALUES " + values, operation()))
        start = time.perf_counter()
        for sql, op in writes:
            c.execute(sql, operation_id=op)
        elapsed = time.perf_counter() - start
        c.execute(writes[-1][0], operation_id=writes[-1][1])
        for source in (table, f"delta_{size}"):
            assert (
                c.execute(f"SELECT id,amount FROM {source} ORDER BY id").fetchall()
                == events
            )
        print("BATCH", size, len(writes), round(elapsed, 3), flush=True)


def run(port, phase, path):
    if not __debug__:
        raise RuntimeError("assertions required")
    origin = f"http://localhost:{port}"
    with lh.connect(origin, token=os.environ["LH_MERGE_SESSION"]) as writer:
        c = writer.cursor()
        project = path.parent / "recovery"
        if phase == "start":
            for sql in (
                "CREATE WAREHOUSE cw",
                "USE WAREHOUSE cw",
                "CREATE DATABASE cd",
                "CREATE SCHEMA cd.s",
                "USE SCHEMA cd.s",
                "CREATE TABLE items(id BIGINT,amount BIGINT)",
                "CREATE TABLE competing(id BIGINT,amount BIGINT)",
                "CREATE TABLE monthly(id BIGINT,amount BIGINT)",
                "INSERT INTO monthly VALUES(1,10)",
                "CREATE STREAM changes ON TABLE items",
                "INSERT INTO items VALUES(1,2)",
            ):
                c.execute(sql)
            op = operation()
            path.write_text(op)
            for folder in ("models", "macros"):
                (project / folder).mkdir(parents=True)
            (project / "dbt_project.yml").write_text(
                "name: recovery\nversion: '1.0'\nprofile: lh_sales\n"
            )
            (
                project / "macros/apply.sql"
            ).write_text("""{% materialization apply_changes, adapter='duckdb' %}
{% call statement('main') %}/*lh*/
{{ sql }}
{% endcall %}
{{ return({'relations':[this]}) }}
{% endmaterialization %}""")
            (project / "models/monthly.sql").write_text(
                "{{ config(materialized='apply_changes') }}\n" + SQL
            )
            Path(os.environ["LH_ARM"]).touch()
            merge(port, project, op)
            raise AssertionError("unexpected acknowledgement")
        with lh.connect(origin, token=admin_token(port)) as reader:
            r = reader.cursor()
            r.execute("USE WAREHOUSE cw")
            r.execute("USE SCHEMA cd.s")

            def reserved(expected):
                state = r.execute(
                    "SELECT SHIROKUMA$STREAM_IS_RESERVED('cd.s.changes') AS busy"
                ).fetchone()
                assert state == (expected,), state
                print("RESERVED", expected, flush=True)

            def check(value, pending):
                assert r.execute("SELECT id,amount FROM monthly").fetchall() == [
                    (1, value)
                ]
                assert r.execute("SELECT COUNT(*) FROM changes").fetchone() == (
                    pending,
                )

            before = bool(os.getenv("LH_BEFORE"))
            op = path.read_text()
            if not os.getenv("LH_N4_JOB"):
                try:
                    c.execute(SQL, operation_id=op)
                except lh.Error as e:
                    assert before and e.code == "COMMIT_CONFLICT", e
                    check(10, 1)
                    op = operation()
                else:
                    assert not before, "uncommitted operation reported success"
            else:
                # Catalog commit and durable Stream acknowledgement are distinct.
                pending = r.execute("SELECT COUNT(*) FROM changes").fetchone()[0]
                print("PRE-REPLAY PENDING", pending, flush=True)
                assert pending == 1, "expected a visible reserved interval"
                check(10 if before else 12, pending)
                reserved(True)
                for stmt in (
                    "INSERT INTO competing SELECT id,amount FROM changes",
                    SQL.replace("monthly", "competing"),
                ):
                    try:
                        r.execute(stmt, operation_id=operation())
                    except lh.Error as exc:
                        print("COMPETING", stmt.split()[0], exc.code, flush=True)
                        assert exc.code == "COMMIT_CONFLICT", exc
                    else:
                        raise AssertionError("concurrent consumption succeeded")
                assert r.execute("SELECT COUNT(*) FROM competing").fetchone() == (0,)
                check(10 if before else 12, pending)
            merge(port, project, op)
            check(12, 0)
            if os.getenv("LH_N4_JOB"):
                reserved(False)
            r.execute("INSERT INTO items VALUES(1,3)")
            merge(port, project, op)
            check(12, 1)
            merge(port, project, operation())
            check(15, 0)
            if os.getenv("LH_N4_JOB"):
                r.execute("INSERT INTO items VALUES(2,7)")
                r.execute(
                    "INSERT INTO competing SELECT id,amount FROM changes",
                    operation_id=operation(),
                )
                assert r.execute("SELECT id,amount FROM competing").fetchall() == [
                    (2, 7)
                ]
                check(15, 0)
            compare_batches(r)
            print("OK stream MERGE recovery", "before" if before else "after")


if __name__ == "__main__":
    run(int(sys.argv[1]), sys.argv[2], Path(sys.argv[3]))
