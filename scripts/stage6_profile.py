"""Read Native timing by query ID after a cold read, cache hit and UPDATE."""

import json
import sys

import shirokumalh as lh
from stage3f_restart import admin_token


def run(port):
    if not __debug__:
        raise RuntimeError("assertions required")
    with lh.connect(f"http://localhost:{port}", token=admin_token(port)) as conn:
        c = conn.cursor()
        for sql in (
            "CREATE WAREHOUSE WH",
            "USE WAREHOUSE WH",
            "CREATE DATABASE GD",
            "CREATE SCHEMA GD.S",
            "USE SCHEMA GD.S",
            "CREATE TABLE sales(id BIGINT, amount BIGINT)",
            "INSERT INTO sales VALUES (1,10),(2,20)",
            "ALTER SESSION SET USE_CACHED_RESULT=TRUE",
        ):
            c.execute(sql)

        def read(total):
            assert c.execute("SELECT SUM(amount) FROM sales").fetchall() == [(total,)]
            assert c.query_id
            return c.query_id

        ids = [read(30), read(30)]
        c.execute("UPDATE sales SET amount=amount+1 WHERE id=1")
        ids.append(read(31))
        assert len(set(ids)) == 3
        for q, source in zip(ids, ["engine", "result_cache", "engine"], strict=True):
            rows = c.execute(
                f"SELECT QUERY_ID, PROFILE, QUERY_PLAN FROM TABLE(INFORMATION_SCHEMA.QUERY_HISTORY_BY_USER(QUERY_ID => '{q}'))"
            ).fetchall()
            assert len(rows) == 1 and rows[0][0] == q, rows
            _, profile, plan = rows[0]
            print(q, profile, flush=True)
            edge = json.loads(profile)["edge"]
            assert edge.pop("source") == source
            assert set(edge) == (
                {"lookup_ms"}
                if source == "result_cache"
                else {
                    "preflight_ms",
                    "queue_ms",
                    "setup_ms",
                    "admission_ms",
                    "engine_wait_ms",
                }
            )
            assert all(type(v) is int and v >= 0 for v in edge.values())
            assert "edge" not in json.loads(plan)
        print("PASS query profile")


if __name__ == "__main__":
    run(int(sys.argv[1]))
