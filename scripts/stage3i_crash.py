"""Crash the isolated engine and Edge around a COMPACT catalog commit."""

import os
import sys
from pathlib import Path

import shirokumalh as lh
from stage3f_publish import operation
from stage3f_restart import admin_token

SQL = "ALTER TABLE items COMPACT"
HISTORY = "SELECT COUNT(*) FROM TABLE(INFORMATION_SCHEMA.TABLE_SNAPSHOTS('ITEMS'))"


def main(port, phase, path):
    if not __debug__:
        raise RuntimeError("Assertions required")
    origin = f"http://localhost:{port}"
    with lh.connect(origin, token=os.environ["LH_MERGE_SESSION"]) as conn:
        cur = conn.cursor()
        if phase == "start":
            for sql in (
                "CREATE WAREHOUSE cw",
                "USE WAREHOUSE cw",
                "CREATE DATABASE cd",
                "CREATE SCHEMA cd.s",
                "USE SCHEMA cd.s",
                "CREATE TABLE items (id BIGINT, amount BIGINT)",
                "INSERT INTO items VALUES (1,10)",
                "INSERT INTO items VALUES (2,20)",
                "CREATE STREAM changes ON TABLE items",
            ):
                cur.execute(sql)
            op = operation()
            path.write_text(op)
            Path(os.environ["LH_ARM"]).touch()
            try:
                cur.execute(SQL, operation_id=op)
            except lh.Error as exc:
                print("interrupted", exc.code, flush=True)
                assert exc.code == "OPERATION_OUTCOME_UNKNOWN", exc
                return
            raise AssertionError("unexpected acknowledgement")

        before = bool(os.environ.get("LH_BEFORE"))
        op = path.read_text()
        with lh.connect(origin, token=admin_token(port)) as reader:
            r = reader.cursor()
            r.execute("USE WAREHOUSE cw")
            r.execute("USE SCHEMA cd.s")

            def check(n):
                actual = r.execute(HISTORY).fetchone()
                assert actual == (n,), (actual, n)
                assert r.execute("SELECT * FROM items ORDER BY id").fetchall() == [
                    (1, 10),
                    (2, 20),
                ]
                assert r.execute("SELECT COUNT(*) FROM changes").fetchone() == (0,)

            # TABLE_SNAPSHOTS lists acknowledged mappings only. Even a
            # successful catalog POST is pending until replay resolves it.
            check(2)
            writer = operation()
            update = "UPDATE items SET amount=amount+1 WHERE id=1"
            try:
                r.execute(update, operation_id=writer)
            except lh.Error as exc:
                print("pending writer", exc.code, flush=True)
                assert exc.code == "OPERATION_OUTCOME_UNKNOWN", exc
            else:
                raise AssertionError("write passed pending maintenance")
            check(2)
            try:
                cur.execute(SQL, operation_id=op)
            except lh.Error as exc:
                print("replay", exc.code, flush=True)
                assert before and exc.code == "COMMIT_CONFLICT", exc
                proof = r.execute(f"SHOW OPERATIONS ID = '{op}'").fetchall()
                assert (
                    len(proof) == 1
                    and proof[0][:3] == (op, "COMPACT", "FAILED")
                    and proof[0][-1] == "RETRY_WITH_NEW_ID"
                ), proof
                check(2)
                op = operation()
                cur.execute(SQL, operation_id=op)
            else:
                assert not before, "unforwarded operation reported success"
            check(3)
            cur.execute(SQL, operation_id=op)
            check(3)
            proof = r.execute(f"SHOW OPERATIONS ID = '{op}'").fetchall()
            assert len(proof) == 1 and proof[0][:3] == (op, "COMPACT", "COMMITTED"), (
                proof
            )
            r.execute(update, operation_id=writer)
            r.execute(update, operation_id=writer)
            r.execute("BEGIN")
            r.execute(update)
            r.execute("ROLLBACK")
            assert r.execute("SELECT amount FROM items WHERE id=1").fetchone() == (11,)
            print("OK single COMPACT publication after restart", flush=True)


if __name__ == "__main__":
    main(int(sys.argv[1]), sys.argv[2], Path(sys.argv[3]))
