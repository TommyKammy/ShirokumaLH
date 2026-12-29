"""One local session across a lost MERGE acknowledgement and process death."""

from contextlib import closing, nullcontext
import json
import os
import sys
from collections import Counter
from pathlib import Path

import shirokumalh as lh
from shirokumalh.recovery import CommitJournal
from stage3f_publish import operation
from stage3f_restart import admin_token


def main(port, phase, path):
    mart = os.getenv("LH_RESULTS")
    setup = ("USE WAREHOUSE FOUR_WH", "USE SCHEMA FOUR_DB.S")
    update = "UPDATE mart_sales SET net_sales=net_sales+1 WHERE id=1"
    journal = (
        CommitJournal(path, "local/merge") if os.getenv("LH_CLIENT_KILL") else None
    )
    origin = f"http://localhost:{port}"
    with (
        closing(journal) if journal else nullcontext(),
        lh.connect(origin, token=os.environ["LH_MERGE_SESSION"]) as conn,
    ):
        c = conn.cursor()
        if phase == "start":
            for sql in (
                (*setup, "BEGIN", update)
                if mart
                else (
                    "CREATE WAREHOUSE MW",
                    "USE WAREHOUSE MW",
                    "CREATE DATABASE MD",
                    "CREATE SCHEMA MD.S",
                    "USE SCHEMA MD.S",
                    "CREATE TABLE mt (id BIGINT,v BIGINT)",
                    "INSERT INTO mt VALUES (1,10),(2,20)",
                    "BEGIN",
                    "UPDATE mt SET v=v+1 WHERE id BETWEEN 1 AND 2",
                )
            ):
                c.execute(sql)
            op = journal.prepare(["writer"])["writer"] if journal else operation()
            if not journal:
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
        op = journal.pending()["writer"] if journal else path.read_text()
        with lh.connect(origin, token=admin_token(port)) as reader:
            r = reader.cursor()
            for sql in setup if mart else ("USE WAREHOUSE MW", "USE SCHEMA MD.S"):
                r.execute(sql)

            def reserve():
                r.execute("BEGIN")
                try:
                    r.execute(update if mart else "UPDATE mt SET v=v+1 WHERE id=1")
                finally:
                    r.execute("ROLLBACK")

            try:
                reserve()
            except lh.Error as e:
                assert e.code == "COMMIT_CONFLICT", e
            else:
                raise AssertionError("lost pending reservation")
            if journal:
                assert journal.resume(r, {"writer": c}) == [op]
                reopened = CommitJournal(path, "local/merge")
                assert reopened.pending() == {} and reopened.resume(r, {}) == []
                reopened.close()
                print("OK durable client replay after SIGKILL", flush=True)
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
                "UPDATE" if mart else "MERGE",
                "FAILED" if before else "COMMITTED",
            ), proof
            if mart:
                from stage3f_contention import ANALYSIS, check_keys
                from stage3f_dashboard import reference, verify

                result = json.loads(Path(mart).read_text())
                changes = Counter({int(k): v for k, v in result["final_cents"].items()})
                if not before:
                    changes[1] += 100
                r.execute("ALTER SESSION SET USE_CACHED_RESULT = FALSE")
                check_keys(r, tuple(sorted(changes)), changes)
                verify(
                    r.execute(ANALYSIS).fetchall(),
                    reference(0, result["rows"], changes)[0],
                )
                assert (
                    r.execute(
                        "SELECT COUNT(*),COUNT(DISTINCT id) FROM mart_sales"
                    ).fetchone()
                    == (result["rows"],) * 2
                )
                reserve()
                result.update(recovered=proof[0][2], recovered_cents=dict(changes))
                with Path(os.environ["LH_EIGHT"]).open("x") as out:
                    json.dump(result, out, indent=2)
            else:
                assert r.execute("SELECT * FROM mt ORDER BY id").fetchall() == (
                    [(1, 10), (2, 20)] if before else [(1, 11), (2, 21)]
                )
            if not mart:
                reserve()
            print("OK MERGE restart and reservation release", proof[0][2])


if __name__ == "__main__":
    main(int(sys.argv[1]), sys.argv[2], Path(sys.argv[3]))
