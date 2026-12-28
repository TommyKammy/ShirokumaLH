"""Only invoked on the isolated native stack. No session survives in this client."""

import os
import runpy
import sys
from pathlib import Path

import shirokumalh as lh
from stage3f_publish import operation

admin_token = runpy.run_path(str(Path(__file__).with_name("stage3f-native.py")))[
    "admin_token"
]


def probe(port, phase, path):
    with lh.connect(f"http://localhost:{port}", token=admin_token(port)) as conn:
        cur = conn.cursor()
        if phase == "init":
            cur.execute("CREATE WAREHOUSE TEST_WH")
            cur.execute("CREATE DATABASE TEST_DB")
            cur.execute("CREATE SCHEMA TEST_DB.S")
        cur.execute("USE WAREHOUSE TEST_WH")
        cur.execute("USE SCHEMA TEST_DB.S")
        if phase == "init":
            cur.execute("CREATE TABLE sales (id BIGINT)")
            path.write_text(operation())
        op = path.read_text()
        if phase != "init":
            rows = cur.execute(f"SHOW OPERATIONS ID = '{op}'").fetchall()
            if phase == "engine" and "LH_ARM" in os.environ:
                assert len(rows) == 1 and rows[0][2] in ("UNKNOWN", "COMMITTED"), rows
            else:
                assert len(rows) == 1 and rows[0][2] == "COMMITTED", rows
        if phase == "init" and "LH_ARM" in os.environ:
            arm = Path(os.environ["LH_ARM"])
            arm.touch()
            try:
                cur.execute("INSERT INTO sales VALUES (1)", operation_id=op)
            except lh.Error as error:
                assert error.code == "OPERATION_OUTCOME_UNKNOWN", error.code
                print("Lost acknowledgement", error.code, flush=True)
            assert arm.with_suffix(".lost").exists()
            return
        cur.execute("INSERT INTO sales VALUES (1)", operation_id=op)
        assert cur.execute("SELECT id FROM sales").fetchall() == [(1,)]
        assert cur.execute(f"SHOW OPERATIONS ID = '{op}'").fetchone()[2] == "COMMITTED"
        if phase == "edge":
            block = "BEGIN TRANSACTION; INSERT INTO sales VALUES (2); INSERT INTO sales VALUES (3); "
            cur.execute(block + "ROLLBACK", operation_id=operation())
            assert cur.execute("SELECT id FROM sales").fetchall() == [(1,)]
            try:
                cur.execute(
                    "BEGIN; INSERT INTO sales VALUES (2); INSERT INTO sales VALUES ('bad'); COMMIT",
                    operation_id=operation(),
                )
            except lh.Error:
                pass
            else:
                raise AssertionError("bad row committed")
            assert cur.execute("SELECT id FROM sales").fetchall() == [(1,)]
            batch = operation()
            for _ in range(2):
                cur.execute(block + "COMMIT", operation_id=batch)
            assert cur.execute("SELECT id FROM sales ORDER BY id").fetchall() == [
                (1,),
                (2,),
                (3,),
            ]
            print("OK transaction", flush=True)
            cur.execute("CREATE STREAM sale_changes ON TABLE sales")
            cur.execute("INSERT INTO sales VALUES (4)")
            cur.execute("UPDATE sales SET id=5 WHERE id=1")
            assert cur.execute(
                "SELECT id FROM sale_changes ORDER BY id"
            ).fetchall() == [(1,), (4,), (5,)]
            print("OK stream", flush=True)
            with lh.connect(
                f"http://localhost:{port}", token=admin_token(port)
            ) as reader:
                reader.execute("USE WAREHOUSE TEST_WH")
                reader.execute("USE SCHEMA TEST_DB.S")
                select = "SELECT * FROM sales ORDER BY id"
                for commit in (False, True):
                    with conn.transaction("sales") as tx:
                        tx.execute("UPDATE sales SET id=? WHERE id=2", (10,))
                        tx.execute("DELETE FROM sales WHERE id=3")
                        assert tx.execute(select).fetchall() == [(4,), (5,), (10,)]
                        assert reader.execute(select).fetchall() == [
                            (2,),
                            (3,),
                            (4,),
                            (5,),
                        ]
                        if commit:
                            tx.commit()
                        else:
                            tx.rollback()
                assert reader.execute(select).fetchall() == [(4,), (5,), (10,)]
                with conn.transaction("sales") as tx:
                    tx.execute("DELETE FROM sales WHERE id=4")
                    reader.execute("INSERT INTO sales VALUES (11)")
                    try:
                        tx.commit()
                    except lh.OperationalError as error:
                        assert "Base snapshot changed" in str(error)
                    else:
                        raise AssertionError("stale write succeeded")
                assert reader.execute(select).fetchall() == [(4,), (5,), (10,), (11,)]
                print("OK session rollback, commit and stale snapshot", flush=True)
        print("OK replay", phase, flush=True)


if __name__ == "__main__":
    probe(int(sys.argv[1]), sys.argv[2], Path(sys.argv[3]))
