"""Crash around TLC compaction; compare both Iceberg snapshots by trip ID."""

import json
import os
import sys
from pathlib import Path

import shirokumalh as lh
from stage3f_publish import operation
from stage3i_external import clients, tables
from stage3n_changes import load

SQL = "ALTER TABLE raw_orders COMPACT"
SUMMARY = "SELECT period,sku,COUNT(*),SUM(cents) FROM raw_orders GROUP BY period,sku ORDER BY period,sku"


def run(port, phase, path):
    n = int(os.environ["LH_TLC_ROWS"])
    assert n in (2000000, 100000000)
    cat, db = clients()
    with lh.connect(
        f"http://localhost:{port}", token=os.environ["LH_MERGE_SESSION"]
    ) as conn:
        c = conn.cursor()
        if phase == "start":
            load(c, n)
            c.execute("UPDATE raw_orders SET cents=cents+1 WHERE id=11")
            seed = c.query_id
            c.execute("CREATE STREAM changes ON TABLE raw_orders")
            (ident,) = tables(cat)
            table = cat.load_table(ident)
            op = operation()
            path.write_text(
                json.dumps(
                    [
                        op,
                        seed,
                        table.metadata_location,
                        ident,
                        c.execute(SUMMARY).fetchall(),
                    ],
                    default=str,
                )
            )
            arm = Path(os.environ["LH_ARM"])
            arm.with_suffix(".table").write_text(ident[-1])
            arm.touch()
            try:
                c.execute(SQL, operation_id=op)
            except lh.Error as e:
                assert e.code == "OPERATION_OUTCOME_UNKNOWN", e
                print("INTERRUPTED", e.code, flush=True)
                return
            raise AssertionError("unexpected success")
        op, seed, location, ident, expected = json.loads(path.read_text())
        before = bool(os.getenv("LH_BEFORE"))
        assert (cat.load_table(tuple(ident)).metadata_location == location) == before
        try:
            c.execute(SQL, operation_id=op)
        except lh.Error as e:
            assert before and e.code == "COMMIT_CONFLICT", e
            op = operation()
            c.execute(SQL, operation_id=op)
        else:
            assert not before
        current = cat.load_table(tuple(ident))
        assert current.metadata_location != location
        c.execute(SQL, operation_id=op)
        assert (
            cat.load_table(tuple(ident)).current_snapshot().snapshot_id
            == current.current_snapshot().snapshot_id
        )
        c.execute("ALTER SESSION SET USE_CACHED_RESULT=FALSE")
        for sql in (
            SUMMARY,
            SUMMARY.replace("raw_orders", f"raw_orders AT (STATEMENT => '{seed}')"),
        ):
            assert (
                json.loads(json.dumps(c.execute(sql).fetchall(), default=str))
                == expected
            )
        assert c.execute("SELECT COUNT(*) FROM changes").fetchone() == (0,)
        print("HISTORY OK", len(expected), flush=True)
        db.execute("SET threads=4;SET memory_limit='2GB'")
        db.execute(
            "CREATE TEMP TABLE original AS SELECT * FROM iceberg_scan(?)", [location]
        )
        mismatch = db.execute(
            """SELECT COUNT(*),COUNT(*) FILTER (WHERE a.id IS NULL OR b.id IS NULL OR a.period IS DISTINCT FROM b.period OR a.sku IS DISTINCT FROM b.sku OR a.cents IS DISTINCT FROM b.cents OR a.shiroKuma_row_id IS DISTINCT FROM b.shiroKuma_row_id)
        FROM original a FULL JOIN iceberg_scan(?) b ON a.id=b.id""",
            [current.metadata_location],
        ).fetchone()
        assert mismatch == (n, 0), mismatch
        print("COMPACT MATCH", n, "before" if before else "after", flush=True)


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("assertions required")
    run(int(sys.argv[1]), sys.argv[2], Path(sys.argv[3]))
