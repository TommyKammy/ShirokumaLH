"""Measure a managed Stream after dropping a wide physical column."""

import sys
from pathlib import Path

import shirokumalh as lh
from stage3f_restart import admin_token
from stage3j_scan import measure


def run(port, pid, work):
    with lh.connect(f"http://localhost:{port}", token=admin_token(port)) as conn:
        c = conn.cursor()
        for sql in (
            "CREATE WAREHOUSE WH",
            "USE WAREHOUSE WH",
            "CREATE DATABASE GD",
            "CREATE SCHEMA GD.S",
            "USE SCHEMA GD.S",
            "ALTER SESSION SET USE_CACHED_RESULT=FALSE",
            "CREATE TABLE events(id BIGINT NOT NULL,obsolete VARCHAR,amount BIGINT)",
            """INSERT INTO events WITH d AS (SELECT * FROM (VALUES(0),(1),(2),(3),(4),(5),(6),(7),(8),(9)) t(x)),
            ids AS (SELECT a.x+10*b.x+100*c.x+1000*d1.x+10000*e.x+100000*f.x AS i
            FROM d a CROSS JOIN d b CROSS JOIN d c CROSS JOIN d d1 CROSS JOIN d e CROSS JOIN d f)
            SELECT i AS id,CAST(i AS VARCHAR) AS obsolete,i+0 AS amount FROM ids ORDER BY id""",
            "ALTER TABLE events DROP COLUMN obsolete",
            "CREATE STREAM changes ON TABLE events",
            "UPDATE events SET amount=amount+1 WHERE id=900000",
        ):
            print(sql[:80], flush=True)
            c.execute(sql)
        with measure(work, pid, "span"):
            rows = c.execute(
                "SELECT id,amount,METADATA$ACTION,METADATA$ROW_ID FROM changes ORDER BY METADATA$ACTION"
            ).fetchall()
        assert [r[:3] for r in rows] == [
            (900000, 900000, "DELETE"),
            (900000, 900001, "INSERT"),
        ] and rows[0][3] == rows[1][3]
        spans = [
            s
            for s in (work / "engine.log").read_text().splitlines()
            if s.startswith("stream ")
        ]
        print("SPANS", spans, flush=True)
        assert any("groups=1/8 columns=3/4" in s for s in spans)
        c.execute("CREATE STREAM boundary ON TABLE events")
        c.execute(
            "UPDATE events SET amount=amount+1 WHERE id BETWEEN 131071 AND 131072"
        )
        assert c.execute(
            "SELECT id,amount FROM boundary ORDER BY id,amount"
        ).fetchall() == [
            (131071, 131071),
            (131071, 131072),
            (131072, 131072),
            (131072, 131073),
        ]

        c.execute(
            "INSERT INTO events SELECT id+1000000 AS id,id+1000000 AS amount FROM events ORDER BY id"
        )
        # A separate offset includes a temporary insert/delete, forcing full comparison
        # with the same logical changes and the same stable row identifiers.
        c.execute("CREATE STREAM baseline ON TABLE events")
        c.execute("INSERT INTO events VALUES(-1,0)")
        c.execute("DELETE FROM events WHERE id=-1")
        c.execute("CREATE STREAM multi ON TABLE events")
        c.execute(
            "UPDATE events SET amount=amount+1 WHERE id BETWEEN 999950 AND 1000049"
        )
        with measure(work, pid, "multi"):
            rows = c.execute(
                "SELECT id,amount,METADATA$ACTION,METADATA$ROW_ID FROM multi ORDER BY id,METADATA$ACTION"
            ).fetchall()
        assert [r[:3] for r in rows] == [
            (i, i + d, a)
            for i in range(999950, 1000050)
            for d, a in enumerate(("DELETE", "INSERT"))
        ]
        assert all(a[3] == b[3] for a, b in zip(rows[::2], rows[1::2]))
        assert (
            "stream indexed files=2 positions=100" in (work / "engine.log").read_text()
        )

        with measure(work, pid, "full"):
            reference = c.execute(
                "SELECT id,amount,METADATA$ACTION,METADATA$ROW_ID FROM baseline ORDER BY id,METADATA$ACTION"
            ).fetchall()
        assert reference == rows
        print("FULL MATCH", len(rows), flush=True)
        c.execute("CREATE STREAM sparse ON TABLE events")
        c.execute("UPDATE events SET amount=amount+1 WHERE id IN (1,850000,1100001)")
        c.execute("UPDATE events SET amount=amount-1 WHERE id=1")
        c.execute("UPDATE events SET amount=amount+1 WHERE id=850000")
        got = c.execute("SELECT id,amount FROM sparse ORDER BY id,amount").fetchall()
        assert got == [
            (850000, 850000),
            (850000, 850002),
            (1100001, 1100001),
            (1100001, 1100002),
        ], got
        assert "positions=3 snapshots=3 ranges=3" in (work / "engine.log").read_text()


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("assertions required")
    run(int(sys.argv[1]), int(sys.argv[2]), Path(sys.argv[3]))
