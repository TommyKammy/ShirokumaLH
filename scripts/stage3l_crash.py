"""Replay the same stream MERGE after killing both local processes."""

import os
import sys
from pathlib import Path

import shirokumalh as lh
from stage3f_publish import operation
from stage3f_restart import admin_token

SQL = """MERGE INTO totals t USING (SELECT id, amount FROM changes) s ON t.id=s.id
WHEN MATCHED THEN UPDATE SET amount=t.amount+s.amount
WHEN NOT MATCHED THEN INSERT(id,amount) VALUES(s.id,s.amount)"""


def run(port, phase, path):
    if not __debug__:
        raise RuntimeError("assertions required")
    origin = f"http://localhost:{port}"
    with lh.connect(origin, token=os.environ["LH_MERGE_SESSION"]) as writer:
        c = writer.cursor()
        if phase == "start":
            for sql in (
                "CREATE WAREHOUSE cw",
                "USE WAREHOUSE cw",
                "CREATE DATABASE cd",
                "CREATE SCHEMA cd.s",
                "USE SCHEMA cd.s",
                "CREATE TABLE items(id BIGINT,amount BIGINT)",
                "CREATE TABLE totals(id BIGINT,amount BIGINT)",
                "INSERT INTO totals VALUES(1,10)",
                "CREATE STREAM changes ON TABLE items",
                "INSERT INTO items VALUES(1,2)",
            ):
                c.execute(sql)
            op = operation()
            path.write_text(op)
            Path(os.environ["LH_ARM"]).touch()
            try:
                c.execute(SQL, operation_id=op)
            except lh.Error as e:
                assert e.code == "OPERATION_OUTCOME_UNKNOWN", e
                print("interrupted", e.code, flush=True)
                return
            raise AssertionError("unexpected acknowledgement")
        with lh.connect(origin, token=admin_token(port)) as reader:
            r = reader.cursor()
            r.execute("USE WAREHOUSE cw")
            r.execute("USE SCHEMA cd.s")

            def check(value, pending):
                assert r.execute("SELECT id,amount FROM totals").fetchall() == [
                    (1, value)
                ]
                assert r.execute("SELECT COUNT(*) FROM changes").fetchone() == (
                    pending,
                )

            before = bool(os.getenv("LH_BEFORE"))
            op = path.read_text()
            try:
                c.execute(SQL, operation_id=op)
            except lh.Error as e:
                assert before and e.code == "COMMIT_CONFLICT", e
                check(10, 1)
                op = operation()
                c.execute(SQL, operation_id=op)
            else:
                assert not before, "uncommitted operation reported success"
            check(12, 0)
            r.execute("INSERT INTO items VALUES(1,3)")
            c.execute(SQL, operation_id=op)
            check(12, 1)
            r.execute(SQL, operation_id=operation())
            check(15, 0)
            print("OK stream MERGE recovery", "before" if before else "after")


if __name__ == "__main__":
    run(int(sys.argv[1]), sys.argv[2], Path(sys.argv[3]))
