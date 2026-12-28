"""Only invoked on the isolated native stack. No session survives in this client."""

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
            assert len(rows) == 1 and rows[0][2] == "COMMITTED", rows
        cur.execute("INSERT INTO sales VALUES (1)", operation_id=op)
        assert cur.execute("SELECT id FROM sales").fetchall() == [(1,)]
        print("OK replay", phase, flush=True)


if __name__ == "__main__":
    probe(int(sys.argv[1]), sys.argv[2], Path(sys.argv[3]))
