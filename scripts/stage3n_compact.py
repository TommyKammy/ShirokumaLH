"""Crash around TLC compaction; compare both Iceberg snapshots by trip ID."""

import json
import os
import sys
import time
from pathlib import Path

import shirokumalh as lh
from stage3f_publish import operation
from stage3i_external import clients, tables
from stage3j_scan import monitor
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
            count = int(os.getenv("LH_TLC_COMMITS", "1"))
            interval = float(os.getenv("LH_TLC_INTERVAL", "0"))
            assert 1 <= count <= 64 and 0 <= interval <= 6
            (original,) = c.execute(
                "SELECT cents FROM raw_orders WHERE id=11"
            ).fetchone()
            assert original is not None
            c.execute("CREATE STREAM updates ON TABLE raw_orders")
            started = time.monotonic()
            for i in range(count):
                time.sleep(max(0, started + i * interval - time.monotonic()))
                c.execute("UPDATE raw_orders SET cents=cents+1 WHERE id=11")
                if (i + 1) % 10 == 0:
                    print(
                        "UPDATES",
                        i + 1,
                        round(time.monotonic() - started, 2),
                        flush=True,
                    )
            seed = c.query_id
            c.execute("CREATE STREAM changes ON TABLE raw_orders")
            (ident,) = tables(cat)
            table = cat.load_table(ident)
            op = operation()
            path.write_text(
                json.dumps(
                    [
                        op,
                        original,
                        count,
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
        op, original, count, seed, location, ident, expected = json.loads(
            path.read_text()
        )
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
        snap = current.current_snapshot()
        props = snap.summary.additional_properties
        cursor = snap
        tail = []
        while cursor is not None:
            tail.append((cursor.snapshot_id, str(cursor.summary.operation)))
            if cursor.parent_snapshot_id is None or len(tail) >= count + 4:
                break
            cursor = current.snapshot_by_id(cursor.parent_snapshot_id)
        print("SNAPSHOT HISTORY newest first", tail, flush=True)
        print(
            "REWRITE",
            snap.summary.operation,
            props.get("deleted-records"),
            props.get("added-records"),
            flush=True,
        )
        assert int(props["deleted-records"]) == int(props["added-records"]) == n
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
        print("AGGREGATES OK", flush=True)
        assert c.execute("SELECT COUNT(*) FROM changes").fetchone() == (0,)
        delta = c.execute(
            "SELECT id,cents,METADATA$ACTION,METADATA$ROW_ID FROM updates ORDER BY METADATA$ACTION"
        ).fetchall()
        assert [(i, v, a) for i, v, a, _ in delta] == [
            (11, original, "DELETE"),
            (11, original + count, "INSERT"),
        ], delta
        assert delta[0][-1] == delta[1][-1] and delta[0][-1] is not None
        print("DELTA OK", count, flush=True)
        # The comparison may stop before COMPACT, but the durable consumer
        # must advance to the snapshot that the query actually pinned.
        c.execute("CREATE TABLE receipts(id BIGINT, cents BIGINT)")
        c.execute(
            "INSERT INTO receipts SELECT id,cents FROM updates",
            operation_id=operation(),
        )
        (receipt,) = tables(cat) - {tuple(ident)}
        receipt_props = (
            cat.load_table(receipt).current_snapshot().summary.additional_properties
        )
        ends = [
            v
            for k, v in receipt_props.items()
            if k.startswith("shirokuma.stream.") and k.endswith(".end")
        ]
        assert ends == [str(snap.snapshot_id)], ends
        assert c.execute("SELECT id,cents FROM receipts ORDER BY cents").fetchall() == [
            (11, original),
            (11, original + count),
        ]
        assert c.execute("SELECT COUNT(*) FROM updates").fetchone() == (0,)
        print("OFFSET OK", flush=True)
        log = (path.parent / "engine.log").read_text().splitlines()
        trace = [
            line
            for line in log
            if line.startswith(
                ("stream snapshots=", "stream indexed ", "stream rows=indexed ")
            )
        ]
        for line in trace:
            print(line, flush=True)
        # A pre-commit crash can add a no-data recovery fence before REPLACE.
        parent = current.snapshot_by_id(snap.parent_snapshot_id)
        fence = any(
            k.startswith("shirokuma.fence.") and v == "true"
            for k, v in parent.summary.additional_properties.items()
        )
        if fence:
            assert (
                before
                and parent.manifest_list
                == current.snapshot_by_id(parent.parent_snapshot_id).manifest_list
            )
        extra = 1 + int(fence)
        assert trace.count(f"stream snapshots={count + extra} compact_tail=1") >= 2, (
            trace
        )
        assert f"stream snapshots={extra} compact_tail=1" in trace, trace
        indexed = [
            line
            for line in trace
            for tokens in [set(line.split())]
            if "positions=1" in tokens
            and (
                {f"snapshots={count}", "ranges=1"} <= tokens
                or (count == 1 and "rows=indexed" in tokens)
            )
        ]
        assert len(indexed) >= 2, trace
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
        # Exercise actual APPEND_ONLY evaluation on a tiny mixed history.
        c.execute("CREATE TABLE audit_rows (id BIGINT)")
        c.execute("INSERT INTO audit_rows VALUES(1)")
        c.execute("CREATE STREAM audit_stream ON TABLE audit_rows APPEND_ONLY = TRUE")
        c.execute("INSERT INTO audit_rows VALUES(2)")
        c.execute("ALTER TABLE audit_rows COMPACT", operation_id=operation())
        logfile = path.parent / "engine.log"
        offset = logfile.stat().st_size
        assert c.execute("SELECT id FROM audit_stream").fetchall() == [(2,)]
        assert (
            b"stream snapshots=2 compact_tail=0"
            in logfile.read_bytes()[offset:].splitlines()
        )
        print("APPEND_ONLY OK", flush=True)
        print("COMPACT MATCH", n, "before" if before else "after", flush=True)


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("assertions required")
    if sys.argv[2] == "retry":
        with monitor(int(os.environ["LH_ENGINE_PID"])) as rss:
            run(int(sys.argv[1]), sys.argv[2], Path(sys.argv[3]))
        print("RETRY ENGINE RSS KiB", max(rss), flush=True)
    else:
        run(int(sys.argv[1]), sys.argv[2], Path(sys.argv[3]))
