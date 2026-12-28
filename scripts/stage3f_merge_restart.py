"""One local session across a lost MERGE acknowledgement and process death."""

import os
import sys
from pathlib import Path

import shirokumalh as lh
from stage3f_publish import operation
from stage3f_restart import admin_token


def main(port, phase, path):
    origin = f"http://localhost:{port}"
    with lh.connect(origin, token=os.environ["LH_MERGE_SESSION"]) as conn:
        c = conn.cursor()
        if phase == "start":
            for sql in (
                "CREATE WAREHOUSE MW",
                "USE WAREHOUSE MW",
                "CREATE DATABASE MD",
                "CREATE SCHEMA MD.S",
                "USE SCHEMA MD.S",
                "CREATE TABLE mt (id BIGINT,v BIGINT)",
                "INSERT INTO mt VALUES (1,10),(2,20)",
                "BEGIN",
                "UPDATE mt SET v=v+1 WHERE id BETWEEN 1 AND 2",
            ):
                c.execute(sql)
            op = operation()
            path.write_text(op)
            Path(os.environ["LH_ARM"]).touch()
            try:
                c.execute("COMMIT", operation_id=op)
            except lh.Error as e:
                assert e.code == "OPERATION_OUTCOME_UNKNOWN", e
                print("interrupted", e.code, flush=True)
            else:
                raise AssertionError("commit unexpectedly acknowledged")
            return
        op = path.read_text()
        with lh.connect(origin, token=admin_token(port)) as reader:
            r = reader.cursor()
            r.execute("USE WAREHOUSE MW")
            r.execute("USE SCHEMA MD.S")

            def reserve():
                r.execute("BEGIN")
                try:
                    r.execute("UPDATE mt SET v=v+1 WHERE id=1")
                finally:
                    r.execute("ROLLBACK")

            try:
                reserve()
            except lh.Error as e:
                assert e.code == "COMMIT_CONFLICT", e
            else:
                raise AssertionError("lost pending reservation")
            before = bool(os.getenv("LH_BEFORE"))
            try:
                c.execute("COMMIT", operation_id=op)
            except lh.Error as e:
                print("retry", e.code, flush=True)
                if not before:
                    raise
                assert e.code == "COMMIT_CONFLICT", e
                c.execute("ROLLBACK")
            else:
                assert not before
                c.execute("COMMIT", operation_id=op)
            proof = r.execute(f"SHOW OPERATIONS ID = '{op}'").fetchall()
            assert len(proof) == 1 and proof[0][:3] == (
                op,
                "MERGE",
                "FAILED" if before else "COMMITTED",
            ), proof
            assert r.execute("SELECT * FROM mt ORDER BY id").fetchall() == (
                [(1, 10), (2, 20)] if before else [(1, 11), (2, 21)]
            )
            reserve()
            print("OK MERGE restart and reservation release", proof[0][2])


if __name__ == "__main__":
    main(int(sys.argv[1]), sys.argv[2], Path(sys.argv[3]))
