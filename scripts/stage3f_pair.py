"""Atomic DB-API session on the disposable shared engine only."""

import os
import sys
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import shirokumalh as lh
from stage3f_restart import admin_token, operation

port, phase, path = sys.argv[1:]
origin = f"http://localhost:{port}"


def setup(c):
    c.execute("USE WAREHOUSE AW")
    c.execute("USE SCHEMA AD.S")


with (
    lh.connect(origin, token=os.environ["LH_MERGE_SESSION"]) as a,
    lh.connect(origin, token=admin_token(int(port))) as b,
):
    if phase == "start":
        for sql in [
            "CREATE WAREHOUSE AW",
            "USE WAREHOUSE AW",
            "CREATE DATABASE AD",
            "CREATE SCHEMA AD.S",
            "USE SCHEMA AD.S",
            "CREATE TABLE aa (id BIGINT,v BIGINT)",
            "CREATE TABLE bb (id BIGINT,v BIGINT)",
            "INSERT INTO aa VALUES (1,10),(2,30)",
            "INSERT INTO bb VALUES (1,20),(2,40)",
        ]:
            a.execute(sql)
        setup(b)
        for end in ["ROLLBACK", "COMMIT"]:
            a.begin()
            a.execute("UPDATE aa SET v=v+1 WHERE id=1")
            a.execute("UPDATE bb SET v=v+1 WHERE id=1")
            assert a.execute("SELECT v FROM aa WHERE id=1").fetchone() == (11,)
            assert b.execute("SELECT v FROM aa WHERE id=1").fetchone() == (10,)
            for table in ["aa", "bb"]:
                try:
                    b.execute(f"UPDATE {table} SET v=99 WHERE id=1")
                except lh.Error as e:
                    assert e.code == "COMMIT_CONFLICT", e
                else:
                    raise AssertionError(table)
            if end == "ROLLBACK":
                a.rollback()
            else:
                op = a.transaction_id
                Path(path).write_text(op)
                Path(os.environ["LH_ARM"]).write_text(os.environ["LH_EDGE_PAIR"])
                a.commit()
                raise AssertionError("Expected interruption")
    else:
        setup(b)
        try:
            a.execute("COMMIT", operation_id=operation())
        except lh.Error as error:
            assert error.code == "INVALID_PARAMETER_VALUE", error
        else:
            raise AssertionError("accepted a different commit ID")
        for table, old in [("aa", 10), ("bb", 20)]:
            if os.environ["LH_EDGE_PAIR"] == "before":
                assert b.execute(f"SELECT v FROM {table} WHERE id=1").fetchone() == (old,)
            try:
                b.execute(f"UPDATE {table} SET v=99 WHERE id=1")
            except lh.Error as error:
                assert error.code == "COMMIT_CONFLICT", error
            else:
                raise AssertionError("lost reservation on " + table)
        for _ in range(2):
            a.execute("COMMIT", operation_id=Path(path).read_text())
        assert b.execute("SELECT v FROM aa WHERE id=1").fetchone() == (11,)
        assert b.execute("SELECT v FROM bb WHERE id=1").fetchone() == (21,)
        print("OK atomic Edge retry", flush=True)
        for c, key, tables in [(a, 1, ["aa", "bb"]), (b, 2, ["bb", "aa"])]:
            c.begin()
            assert c.in_transaction
            for table in tables:
                c.execute(f"UPDATE {table} SET v=v+1 WHERE id={key}")
        with ThreadPoolExecutor(2) as pool:
            list(pool.map(lambda c: c.commit(), [a, b]))
        assert not a.in_transaction and not b.in_transaction
        for table, expected in [("aa", [(12,), (31,)]), ("bb", [(22,), (41,)])]:
            assert (
                a.execute(f"SELECT v FROM {table} ORDER BY id").fetchall() == expected
            )
        a.begin()
        a.execute("INSERT INTO aa (id,v) VALUES (3,50)")
        a.execute("DELETE FROM bb WHERE id=2")
        a.commit()
        assert b.execute("SELECT v FROM aa WHERE id=3").fetchall() == [(50,)]
        assert b.execute("SELECT COUNT(*) FROM bb").fetchone() == (1,)
        print("OK concurrent atomic pairs and INSERT/DELETE")
