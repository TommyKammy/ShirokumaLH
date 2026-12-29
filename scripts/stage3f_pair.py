"""Atomic DB-API session on the disposable shared engine only."""

import os
import sys
from statistics import median
from time import perf_counter
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import shirokumalh as lh
from stage3f_restart import admin_token, operation

port, phase, path = sys.argv[1:]
origin = f"http://localhost:{port}"


def setup(c):
    c.execute("USE WAREHOUSE AW")
    c.execute("USE SCHEMA AD.S")


def reservation_probe(a, b):
    # Compare equal row sets on the same fixture. Time BEGIN through both
    # commits, including retry for the broader predicate.
    a.execute("CREATE TABLE probe (id BIGINT, grp BIGINT, v BIGINT)")
    a.execute("INSERT INTO probe VALUES (1,1,0),(2,2,0)")
    elapsed = {False: [], True: []}
    conflicts = {False: 0, True: 0}
    with ThreadPoolExecutor(2) as pool:
        for i in range(6):
            for narrow in (bool(i % 2), not bool(i % 2)):
                start = perf_counter()
                a.begin()
                b.begin()
                a.execute("UPDATE probe SET v=v+1 WHERE grp=1" + (" AND id=1" if narrow else ""))
                sql = "UPDATE probe SET v=v+1 WHERE grp=2" + (" AND id=2" if narrow else "")
                try:
                    b.execute(sql)
                except lh.Error as exc:
                    assert exc.code == "COMMIT_CONFLICT" and not narrow, exc
                    conflicts[narrow] += 1
                    b.rollback()
                    a.commit()
                    b.begin()
                    b.execute(sql)
                    b.commit()
                else:
                    assert narrow
                    list(pool.map(lambda c: c.commit(), [a, b]))
                elapsed[narrow].append(perf_counter() - start)
    assert a.execute("SELECT v FROM probe ORDER BY id").fetchall() == [(12,), (12,)]
    print("reservation pairs (conflicts, median ms)", {
        str(k): (conflicts[k], round(median(v)*1000, 2)) for k,v in elapsed.items()
    }, flush=True)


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
        a.execute("CREATE TABLE orders (code VARCHAR, placed DATE, v BIGINT)")
        a.execute("INSERT INTO orders VALUES ('A',DATE '2025-01-01',10),('B',DATE '2024-12-01',20),(NULL,NULL,30)")
        a.begin()
        a.execute("UPDATE orders SET v=v+5 WHERE code='A' AND placed>=DATE '2025-01-01' OR code IS NULL")
        assert a.execute("SELECT SUM(v) FROM orders").fetchone() == (70,)
        assert b.execute("SELECT SUM(v) FROM orders").fetchone() == (60,)
        a.commit()
        assert b.execute("SELECT SUM(v) FROM orders").fetchone() == (70,)
        a.begin()
        a.execute("DELETE FROM orders WHERE code='B'")
        assert a.execute("SELECT SUM(v) FROM orders").fetchone() == (50,)
        a.rollback()
        assert b.execute("SELECT SUM(v) FROM orders").fetchone() == (70,)
        a.begin()
        a.execute("UPDATE orders SET v=v+2 WHERE code='A'")
        a.execute("UPDATE orders SET v=v+3 WHERE v=17")
        a.execute("DELETE FROM orders WHERE v=20")
        assert a.execute("SELECT SUM(v) FROM orders").fetchone() == (35,)
        assert b.execute("SELECT SUM(v) FROM orders").fetchone() == (70,)
        a.commit()
        assert b.execute("SELECT SUM(v) FROM orders").fetchone() == (35,)
        a.execute("CREATE TABLE labels (id VARCHAR, region VARCHAR, v BIGINT)")
        a.begin()
        a.execute("INSERT INTO labels (id,region,v) VALUES ('sku','EU',1)")
        assert a.execute("SELECT v FROM labels WHERE id='sku'").fetchone() == (1,)
        a.commit()
        insert = "INSERT INTO labels (id,region,v) KEY (id,region) VALUES ('sku','JP',2)"
        a.begin()
        a.execute(insert)
        a.commit()
        a.begin()
        try:
            a.execute(insert)
        except lh.Error as exc:
            assert exc.code == "COMMIT_CONFLICT", exc
            a.rollback()
        else:
            raise AssertionError("accepted duplicate key")
        assert b.execute("SELECT SUM(v) FROM labels").fetchone() == (3,)
        a.begin()
        a.execute("DELETE FROM bb WHERE id=2")
        left = ("SELECT aa.id AS item, COUNT(bb.v) AS hits FROM aa LEFT JOIN bb ON aa.id=bb.id "
                "WHERE bb.v IS NULL OR aa.v>20 GROUP BY aa.id")
        assert a.execute(left).fetchall() == [(2,0)]
        assert b.execute(left).fetchall() == [(2,1)]
        a.rollback()
        a.begin()
        b.begin()
        a.execute("UPDATE aa SET v=v+1 WHERE id=1 AND v=10")
        b.execute("UPDATE aa SET v=v+2 WHERE v=30 AND id=2")
        assert a.execute("SELECT SUM(v) FROM aa").fetchone() == (41,)
        assert b.execute("SELECT SUM(v) FROM aa").fetchone() == (42,)
        a.rollback()
        b.rollback()
        a.begin()
        for _ in range(64):
            a.execute("UPDATE aa SET v=v+1 WHERE id=1 AND id>0")
        assert a.execute("SELECT v FROM aa WHERE id=1").fetchone() == (74,)
        a.commit()
        assert b.execute("SELECT v FROM aa WHERE id=1").fetchone() == (74,)
        a.execute("UPDATE aa SET v=10 WHERE id=1")
        names = [f"c{i}" for i in range(50)]
        columns = ",".join(f"{c} BIGINT" for c in names)
        a.execute(f"CREATE TABLE wide (grp VARCHAR,{columns})")
        tag = "x" * 1400
        a.execute(f"INSERT INTO wide VALUES ('{tag}',{','.join(['0']*50)})")
        a.begin()
        changes = ",".join(f"{c}=1" for c in names)
        a.execute(f"UPDATE wide SET grp='updated',{changes} WHERE grp='{tag}'")
        assert a.execute(f"SELECT {','.join(names)} FROM wide").fetchone() == (1,)*50
        a.rollback()
        # 32 different filters used to exceed the internal SQL budget at 11.
        a.begin()
        for i in range(1, 33):
            a.execute(f"UPDATE aa SET v=v+1 WHERE id>0 AND id<{i}")
        assert a.execute("SELECT SUM(v) FROM aa").fetchone() == (101,)
        a.commit()
        assert b.execute("SELECT SUM(v) FROM aa").fetchone() == (101,)
        a.execute("UPDATE aa SET v=10 WHERE id=1")
        a.execute("UPDATE aa SET v=30 WHERE id=2")
        reservation_probe(a,b)
        a.execute("CREATE TABLE copies (id BIGINT,v BIGINT)")
        for reverse in (False, True):
            mixed = ["UPDATE aa SET v=99 WHERE id=1", "INSERT INTO copies SELECT id,v FROM aa"]
            if reverse:
                mixed.reverse()
            a.begin()
            a.execute(mixed[0])
            a.execute(mixed[1])
            expected = 40 if reverse else 129
            assert a.execute("SELECT SUM(v) FROM copies").fetchone() == (expected,)
            assert b.execute("SELECT COUNT(*) FROM copies").fetchone() == (0,)
            a.commit()
            assert b.execute("SELECT SUM(v) FROM copies").fetchone() == (expected,)
            a.execute("DELETE FROM copies WHERE id>=0")
            a.execute("UPDATE aa SET v=10 WHERE id=1")
        for cancel in [True, False]:
            a.begin()
            a.execute("INSERT INTO copies SELECT id,v FROM aa")
            assert a.execute("SELECT SUM(v) FROM copies").fetchone() == (40,)
            assert b.execute("SELECT COUNT(*) FROM copies").fetchone() == (0,)
            a.rollback() if cancel else a.commit()
        for cancel in [True, False]:
            a.begin()
            a.execute("MERGE INTO copies t USING bb s ON t.id=s.id WHEN MATCHED THEN UPDATE SET v=s.v")
            a.execute("UPDATE bb SET v=99 WHERE id=1")
            assert a.execute("SELECT SUM(v) FROM copies").fetchone() == (60,)
            assert b.execute("SELECT SUM(v) FROM copies").fetchone() == (40,)
            a.rollback() if cancel else a.commit()
        assert b.execute("SELECT SUM(v) FROM copies").fetchone() == (60,)
        assert b.execute("SELECT SUM(v) FROM bb").fetchone() == (139,)
        a.execute("UPDATE bb SET v=20 WHERE id=1")
        a.begin()
        a.execute("UPDATE aa SET v=v+2 WHERE v=10")
        a.execute("UPDATE bb SET v=v-2 WHERE v=20")
        totals = "SELECT SUM(aa.v) AS l,SUM(bb.v) AS r FROM aa JOIN bb ON aa.id=bb.id"
        assert a.execute(totals).fetchone() == (42,58)
        assert b.execute(totals).fetchone() == (40,60)
        a.commit()
        assert b.execute(totals).fetchone() == (42,58)
        a.execute("UPDATE aa SET v=10 WHERE id=1")
        a.execute("UPDATE bb SET v=20 WHERE id=1")
        for end in ["ROLLBACK", "COMMIT"]:
            a.begin()
            # Exercise table reservations across a pre-publication crash and
            # keep the original point-write path for the post-publication case.
            conditional = os.environ["LH_EDGE_PAIR"] == "before"
            for table, value in [("aa", 10), ("bb", 20)]:
                predicate = f"v={value}" if conditional else "id=1"
                a.execute(f"UPDATE {table} SET v=v+1 WHERE {predicate}")
            assert a.execute(totals).fetchone() == (41,61)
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
