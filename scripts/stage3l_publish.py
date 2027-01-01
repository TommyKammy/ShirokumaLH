"""Publish one sales/refund/stock adjustment with a progress row atomically."""

import os
import sys
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from threading import Event

import shirokumalh as lh
from mart_reader import names, pin
from stage3f_restart import admin_token
from stage3l_quality import adjustments, settlement_lineage

TABLES = ("sales", "refunds", "inventory", "progress")
READ = """SELECT s.val,r.val,i.val,p.val FROM sales s JOIN refunds r ON s.id=r.id
JOIN inventory i ON s.id=i.id JOIN progress p ON s.id=p.id WHERE s.id=1"""


def expected(version):
    return (1000 - 10 * version, 10 * version, 5 + version, version)


def stage(writer):
    writer.begin()
    try:
        # Non-idempotent arithmetic makes accidental duplicate commits observable.
        rows = writer.execute("CONSUME STREAM events").fetchall()
        last = writer.execute("SELECT val FROM progress WHERE id=1").fetchone()[0]
        for table, change in zip(TABLES, adjustments(rows, last), strict=True):
            writer.execute(f"UPDATE {table} SET val=val{change:+d} WHERE id=1")
    except Exception:
        writer.rollback()
        raise


def run(port, phase, path):
    if not __debug__:
        raise RuntimeError("assertions required")
    origin = f"http://localhost:{port}"
    with (
        lh.connect(origin, token=os.environ["LH_MERGE_SESSION"]) as a,
        lh.connect(origin, token=admin_token(port)) as b,
    ):

        def candidate(version):
            if not os.getenv("LH_PIN_TEST"):
                return
            for target, source, change in zip(
                names(version, tables=TABLES), TABLES, (-10, 10, 1, 1), strict=True
            ):
                a.execute(f"CREATE TABLE {target} CLONE {source}")
                if version:
                    a.execute(f"UPDATE {target} SET val=val{change:+d} WHERE id=1")

        if phase == "start":
            for sql in (
                "CREATE WAREHOUSE wh",
                "USE WAREHOUSE wh",
                "CREATE DATABASE gd",
                "CREATE SCHEMA gd.s",
                "USE SCHEMA gd.s",
            ):
                a.execute(sql)
            for table, value in zip(TABLES, expected(0)):
                marker = (
                    f",marker_{table} BIGINT" if os.getenv("LH_EXTERNAL_MARKER") else ""
                )
                a.execute(f"CREATE TABLE {table}(id BIGINT,val BIGINT{marker})")
                a.execute(f"INSERT INTO {table}(id,val) VALUES(1,{value})")
            if os.getenv("LH_PIN_TEST"):
                # Candidate rows are private until the progress update commits.
                a.execute("CREATE TABLE versions(batch_id BIGINT)")
                a.execute(
                    "INSERT INTO versions VALUES(1),(2),(3),(4),(5),(6),(7),(8),(9)"
                )
                a.execute(
                    "CREATE VIEW mart_done AS SELECT batch_id FROM versions JOIN progress ON batch_id<=val WHERE id=1"
                )
                candidate(0)
                candidate(1)
        b.execute("USE WAREHOUSE wh")
        b.execute("USE SCHEMA gd.s")
        b.execute("ALTER SESSION SET USE_CACHED_RESULT=FALSE")

        def publication(version):
            if not os.getenv("LH_PIN_TEST"):
                return
            assert pin(b, tables=TABLES) == names(version, tables=TABLES)
            for i in range(version + 1):
                tables = pin(b, tables=TABLES, generation=i)
                assert tuple(
                    b.execute(f"SELECT val FROM {t} WHERE id=1").fetchone()[0]
                    for t in tables
                ) == expected(i)
            if version == 0:
                try:
                    pin(b, tables=TABLES, generation=1)
                except ValueError:
                    return
                raise AssertionError("candidate visible")

        def snapshot():
            rows = b.execute(READ).fetchall()
            assert len(rows) == 1
            row = rows[0]
            assert row == expected(row[-1]), row
            return row[-1]

        if phase == "start":
            a.execute(
                "CREATE TABLE adjustments(id BIGINT, paid BIGINT, refund BIGINT, units BIGINT)"
            )
            a.execute("CREATE STREAM events ON TABLE adjustments")
            a.execute("CREATE STREAM alternate ON TABLE adjustments")
            a.execute("INSERT INTO adjustments VALUES(1,100,101,1)")
            try:
                stage(a)
            except ValueError as e:
                assert "invalid refund" in str(e), e
            else:
                raise AssertionError("over-refund accepted")
            assert len(b.execute("SELECT * FROM events").fetchall()) == 1
            a.execute("UPDATE adjustments SET refund=NULL WHERE id=1")
            try:
                stage(a)
            except ValueError as e:
                assert "missing" in str(e)
            else:
                raise AssertionError("NULL refund accepted")
            a.execute("UPDATE adjustments SET refund=10 WHERE id=1")
            stage(a)
            assert snapshot() == 0
            if os.getenv("LH_N3_OBSERVE"):
                import time

                work = Path(os.environ["LH_N3_OBSERVE"])
                (work / "observe").touch()
                for _ in range(600):
                    if all(
                        (work / f"{label}.ready").exists() for label in ("python", "bi")
                    ):
                        break
                    time.sleep(0.1)
                else:
                    raise TimeoutError("readers not ready")
            publication(0)
            path.write_text(a.transaction_id)
            Path(os.environ["LH_ARM"]).write_text(os.environ["LH_EDGE_PAIR"])
            a.commit()
            raise AssertionError("expected interruption")
        assert snapshot() == (0 if os.environ["LH_EDGE_PAIR"] == "before" else 1)
        publication(snapshot())
        b.execute("INSERT INTO adjustments VALUES(2,100,10,1)")
        for _ in range(2):
            a.execute("COMMIT", operation_id=path.read_text())
            assert snapshot() == 1
            publication(1)
            assert b.execute("SELECT id FROM events").fetchall() == [(2,)]
        paths = settlement_lineage(a.execute("SHOW LAST STREAM COMMIT").fetchall())
        assert paths["SALES.VAL"][0] == path.read_text()
        assert paths["INVENTORY.VAL"][2] == "EVENTS.UNITS"
        assert b.execute("SHOW LAST STREAM COMMIT").fetchall() == []
        # Identical writes with another input cannot borrow a prior receipt.
        b.begin()
        b.execute("CONSUME STREAM alternate").fetchall()
        for table, change in zip(TABLES, (-10, 10, 1, 1), strict=True):
            b.execute(f"UPDATE {table} SET val=val{change:+d} WHERE id=1")
        try:
            b.execute("COMMIT", operation_id=path.read_text())
        except lh.Error as error:
            assert error.code == "COMMIT_CONFLICT", error
            b.rollback()
        else:
            raise AssertionError("reused receipt across Streams")
        assert len(b.execute("SELECT * FROM alternate").fetchall()) == 2
        done = Event()
        ready = Event()

        def observe():
            seen = [snapshot()]
            ready.set()
            while not done.is_set():
                value = snapshot()
                assert seen[-1] <= value <= 9
                seen.append(value)
            return seen

        with ThreadPoolExecutor(1) as pool:
            result = pool.submit(observe)
            try:
                assert ready.wait(20)
                for version in range(2, 10):
                    if version > 2:
                        a.execute(f"INSERT INTO adjustments VALUES({version},100,10,1)")
                    candidate(version)
                    stage(a)
                    a.commit()
            finally:
                done.set()
            seen = result.result()
        assert b.execute("SELECT * FROM events").fetchall() == []
        publication(9)
        assert snapshot() == 9 and len(set(seen)) > 1, seen
        a.execute("INSERT INTO adjustments VALUES(1,100,10,1)")
        try:
            stage(a)
        except ValueError as e:
            assert "duplicate" in str(e)
        else:
            raise AssertionError("duplicate settlement accepted")
        assert snapshot() == 9
        assert b.execute("SELECT id FROM events").fetchall() == [(1,)]
        print(
            "OK four-table publish",
            os.environ["LH_EDGE_PAIR"],
            len(seen),
            sorted(set(seen)),
        )


if __name__ == "__main__":
    run(int(sys.argv[1]), sys.argv[2], Path(sys.argv[3]))
