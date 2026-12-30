"""Local dynamic refresh with a real scheduler and two process restarts."""

import os
import sys
from pathlib import Path
from threading import Event, Timer

import shirokumalh as lh
from shirokumalh.dynamic import DynamicTable

DDL = """CREATE DYNAMIC TABLE CD.S.TOTALS TARGET_LAG='1 SECOND' WAREHOUSE=CW
AS SELECT id, COUNT(*) AS lines, SUM(amount) AS net FROM CD.S.ITEMS GROUP BY id"""
SHOW = "SHOW DYNAMIC TABLES"
REFRESH = "ALTER DYNAMIC TABLE CD.S.TOTALS REFRESH"


def run(port, phase, path):
    if not __debug__:
        raise RuntimeError("assertions required")
    with lh.connect(
        f"http://localhost:{port}", token=os.environ["LH_MERGE_SESSION"]
    ) as conn:
        dt = DynamicTable(conn, path)
        c = conn.cursor()
        if phase == "start":
            for sql in (
                "CREATE WAREHOUSE cw",
                "USE WAREHOUSE cw",
                "CREATE DATABASE cd",
                "CREATE SCHEMA cd.s",
                "USE SCHEMA cd.s",
                "CREATE TABLE items(id BIGINT,amount BIGINT)",
                "INSERT INTO items VALUES(1,10),(2,4)",
            ):
                c.execute(sql)
            dt.execute(DDL)
            assert dt.execute(SHOW)["target_lag"] == 1
            c.execute("INSERT INTO items VALUES(1,2)")
            Path(os.environ["LH_ARM"]).touch()
            stop = Event()
            timer = Timer(30, stop.set)
            timer.start()
            try:
                dt.run(stop)
            except lh.Error as exc:
                assert exc.code == "OPERATION_OUTCOME_UNKNOWN", exc
                assert dt.execute(SHOW)["pending"]
                print("interrupted", exc.code, flush=True)
                return
            finally:
                timer.cancel()
            raise AssertionError("no interruption")
        op = dt.execute(SHOW)["pending"]
        assert op and dt.refresh_due()
        assert not dt.execute(SHOW)["pending"]
        proof = c.execute(f"SHOW OPERATIONS ID = '{op}'").fetchone()
        assert proof[2] == ("FAILED" if os.getenv("LH_BEFORE") else "COMMITTED"), proof
        assert c.execute("SELECT * FROM totals ORDER BY id").fetchall() == [
            (1, 2, 12),
            (2, 1, 4),
        ]
        assert c.execute("SELECT COUNT(*) FROM totals_lh_changes").fetchone() == (0,)
        c.execute("DELETE FROM items WHERE id=2")
        c.execute("UPDATE items SET id=NULL WHERE amount=2")
        dt.execute(REFRESH)
        assert c.execute("SELECT * FROM totals ORDER BY id NULLS LAST").fetchall() == [
            (1, 1, 10),
            (None, 1, 2),
        ]
        assert c.execute("SELECT COUNT(*) FROM totals_lh_changes").fetchone() == (0,)
        print("OK dynamic", proof[2], flush=True)


if __name__ == "__main__":
    run(int(sys.argv[1]), sys.argv[2], Path(sys.argv[3]))
