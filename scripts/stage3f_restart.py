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
        try:
            cur.execute("INSERT INTO sales VALUES (1)", operation_id=op)
        except lh.Error:
            if phase != "engine" or not os.getenv("LH_BEFORE"):
                raise
            proof = cur.execute(f"SHOW OPERATIONS ID = '{op}'").fetchall()
            assert (
                len(proof) == 1
                and proof[0][:3] == (op, "INSERT", "FAILED")
                and proof[0][-1] == "RETRY_WITH_NEW_ID"
            ), proof
            assert cur.execute("SELECT id FROM sales").fetchall() == []
            op = operation()
            path.write_text(op)
            cur.execute("INSERT INTO sales VALUES (1)", operation_id=op)
            print("OK precommit failure confirmed before new operation", flush=True)
        else:
            if phase == "engine" and os.getenv("LH_BEFORE"):
                raise AssertionError("expected precommit failure on replay")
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
                if os.getenv("SHIROKUMA_SESSION_TX") == "1":
                    cur.execute("CREATE TABLE points (id BIGINT, amount BIGINT)")
                    cur.execute("INSERT INTO points VALUES (1,10), (2,20), (3,30)")
                    cur.execute("BEGIN TRANSACTION")
                    cur.execute("UPDATE points SET amount=amount+5 WHERE id=1")
                    cur.execute("DELETE FROM points WHERE id=2")
                    assert cur.execute(
                        "SELECT id, amount FROM points WHERE id=1"
                    ).fetchall() == [(1, 15)]
                    assert not cur.execute(
                        "SELECT id, amount FROM points WHERE id=2"
                    ).fetchall()
                    assert reader.execute(
                        "SELECT amount FROM points WHERE id=1"
                    ).fetchall() == [(10,)]
                    reader.execute("BEGIN")
                    try:
                        reader.execute("DELETE FROM points WHERE id=1")
                    except lh.Error as e:
                        assert e.code == "COMMIT_CONFLICT", e.code
                    else:
                        raise AssertionError("conflict was missed")
                    reader.execute("ROLLBACK")
                    cur.execute("COMMIT", operation_id=operation())
                    assert reader.execute(
                        "SELECT * FROM points ORDER BY id"
                    ).fetchall() == [(1, 15), (3, 30)]
                    cur.execute("BEGIN")
                    cur.execute("UPDATE points SET amount=amount+1 WHERE id=1")
                    for direct in (
                        "/*update*/ UPDATE TEST_DB.S.points SET amount=0",
                        "DELETE FROM points WHERE id=3",
                        "INSERT INTO points VALUES (4,11)",
                        "MERGE INTO points t USING (SELECT 1 AS id) s ON t.id=s.id WHEN MATCHED THEN DELETE",
                    ):
                        try:
                            reader.execute(direct)
                        except lh.Error as err:
                            assert err.code == "COMMIT_CONFLICT", err
                        else:
                            raise AssertionError(direct)
                    reader.execute("UPDATE sales SET id=4 WHERE id=4")
                    cur.execute("ROLLBACK")
                    reader.execute("UPDATE points SET amount=15 WHERE id=1")
                    print("OK direct DML exclusion", flush=True)
                    print("OK native point transaction", flush=True)
                    for action in ("ROLLBACK", "COMMIT"):
                        cur.execute("BEGIN")
                        cur.execute("INSERT INTO points (id,amount) VALUES (2,20)")
                        cur.execute(
                            "UPDATE points SET amount=amount+3 WHERE id BETWEEN 1 AND 3"
                        )
                        cur.execute("UPDATE points SET amount=amount-1 WHERE id=2")
                        cur.execute("UPDATE points SET amount=amount+1 WHERE id=1")
                        assert cur.execute(
                            "SELECT SUM(amount) FROM points WHERE id BETWEEN 1 AND 3"
                        ).fetchone() == (74,)
                        assert sorted(
                            cur.execute(
                                "SELECT id,amount FROM points WHERE id BETWEEN 1 AND 3"
                            ).fetchall()
                        ) == [(1, 19), (2, 22), (3, 33)]
                        assert reader.execute(
                            "SELECT COUNT(*) FROM points"
                        ).fetchone() == (2,)
                        cur.execute(action)
                    assert reader.execute(
                        "SELECT * FROM points ORDER BY id"
                    ).fetchall() == [(1, 19), (2, 22), (3, 33)]
                    cur.execute("BEGIN")
                    cur.execute("DELETE FROM points WHERE id BETWEEN 1 AND 2")
                    assert cur.execute(
                        "SELECT COUNT(*) FROM points WHERE id BETWEEN 1 AND 3"
                    ).fetchone() == (1,)
                    cur.execute("ROLLBACK")
                    cur.execute("BEGIN")
                    try:
                        cur.execute("INSERT INTO points (id,amount) VALUES (2,999)")
                    except lh.Error as e:
                        assert e.code == "COMMIT_CONFLICT", e
                    else:
                        raise AssertionError("duplicate insert")
                    cur.execute("ROLLBACK")
                    print("OK session mixed writes, ranges and reads", flush=True)
                    cur.execute(
                        "CREATE TABLE typed (id BIGINT, label VARCHAR, sold DATE, net NUMBER(12,2))"
                    )
                    cur.execute(
                        "INSERT INTO typed VALUES (1,'old',DATE '2024-01-01',10.20),(3,'other',DATE '2024-02-01',3.00)"
                    )
                    cur.execute("BEGIN")
                    cur.execute(
                        "INSERT INTO typed (label,id,sold,net) VALUES ('雪''山',2,DATE '2024-02-29',12.30)"
                    )
                    cur.execute("UPDATE typed SET label='雪''山' WHERE id=1")
                    cur.execute("UPDATE typed SET sold=DATE '2024-02-29' WHERE id=1")
                    cur.execute("UPDATE typed SET net=net+0.15 WHERE id IN (2,1,1)")
                    from datetime import date
                    from decimal import Decimal

                    wanted = [
                        (1, "雪'山", date(2024, 2, 29), Decimal("10.35")),
                        (2, "雪'山", date(2024, 2, 29), Decimal("12.45")),
                    ]
                    sql = "SELECT id,label,sold,net FROM typed WHERE id IN (1,2)"
                    assert sorted(cur.execute(sql).fetchall()) == wanted
                    assert cur.execute(
                        "SELECT label,COUNT(*),SUM(net) FROM typed WHERE sold=DATE '2024-02-29' GROUP BY label"
                    ).fetchall() == [("雪'山", 2, Decimal("22.80"))]
                    assert cur.execute(
                        "SELECT MIN(net),MAX(net) FROM typed WHERE net>10.00"
                    ).fetchall() == [(Decimal("10.35"), Decimal("12.45"))]
                    cur.execute("COMMIT")
                    assert sorted(reader.execute(sql).fetchall()) == wanted
                    cur.execute("BEGIN")
                    cur.execute("INSERT INTO typed (id,label,sold,net) VALUES (4,NULL,NULL,5.50),(5,'test',DATE '2024-02-28',NULL)")
                    cur.execute("UPDATE typed SET label=NULL,net=net+1 WHERE id IN (3,4)")
                    check = "SELECT id,label,net FROM typed WHERE label IS NULL"
                    expected = [(3,None,Decimal("4.00")),(4,None,Decimal("6.50"))]
                    assert sorted(cur.execute(check).fetchall()) == expected
                    assert cur.execute("SELECT COUNT(*) FROM typed WHERE net IS NOT NULL").fetchone() == (4,)
                    cur.execute("COMMIT")
                    assert sorted(reader.execute(check).fetchall()) == expected
                    assert reader.execute("SELECT net FROM typed WHERE id=5").fetchone() == (None,)
                    print("OK multi-row, multi-column and nulls",flush=True)
                    from shirokumalh.recovery import TableGroup
                    for name in ("multi_a","multi_b"):
                        cur.execute(f"CREATE TABLE {name} (id BIGINT,v BIGINT)")
                        cur.execute(f"INSERT INTO {name} VALUES "+",".join(f"({i},0)" for i in range(256)))
                    for finish in ("rollback","commit"):
                        group=TableGroup({"a":cur,"b":reader}).begin()
                        cur.execute("UPDATE multi_a SET v=v+1 WHERE id BETWEEN 0 AND 255")
                        reader.execute("UPDATE multi_b SET v=v+2 WHERE id BETWEEN 0 AND 255")
                        assert cur.execute("SELECT SUM(v) FROM multi_b").fetchone()==(0,)
                        assert cur.execute("SELECT SUM(v) FROM multi_a").fetchone()==(256,)
                        getattr(group,finish)()
                        expected=0 if finish=="rollback" else 256
                        assert reader.execute("SELECT SUM(v) FROM multi_a").fetchone()==(expected,)
                        assert cur.execute("SELECT SUM(v) FROM multi_b").fetchone()==(expected*2,)
                    print("OK independent two-table group, 256 keys",flush=True)
                    print("OK typed writes, IN and GROUP BY", flush=True)
                print("OK session rollback, commit and stale snapshot", flush=True)
        print("OK replay", phase, flush=True)


if __name__ == "__main__":
    probe(int(sys.argv[1]), sys.argv[2], Path(sys.argv[3]))
