"""Isolated Native Dynamic Table I/O and external compatibility probe."""

import sys
import time
from contextlib import contextmanager
from pathlib import Path

import shirokumalh as lh
from stage3f_restart import admin_token
from stage3i_external import clients, pin, tables
from stage3j_scan import monitor, stats
from stage6_io import boundary, scan_directory, summarize

SELECT = "SELECT bucket, COUNT(*) AS n, SUM(cents) AS gross, MAX(units) AS peak FROM GD.S.SALES GROUP BY bucket"
ORDER = " ORDER BY bucket"


def load(c, size, *, categories=False):
    key = "category" if categories else "bucket"
    group = "id%4" if categories else "CAST(FLOOR(id/10000) AS BIGINT)"
    c.execute(
        f"CREATE TABLE sales(id BIGINT,{key} BIGINT,cents BIGINT, units BIGINT, tag BIGINT)"
    )
    digits = ",".join(f"({i})" for i in range(10))
    step = 500000 if size <= 10000000 else 1000000
    source = " CROSS JOIN ".join(f"digits d{i}" for i in range(6))
    val = "+".join(f"{10**i}*d{i}.n" for i in range(6))
    for start in range(0, size, step):
        c.execute(f"""INSERT INTO sales WITH digits AS (SELECT * FROM (VALUES {digits}) t(n)), seq AS
        (SELECT {start}+{val} AS id FROM {source} WHERE {val}<{step})
        SELECT id,{group},id%997,id%7,0 FROM seq ORDER BY id""")
        if start % 10000000 == 0:
            print("loaded", start + step, flush=True)
    return size // step


def run(port, pid, work, engine, size):
    cat, db = clients()
    with db, lh.connect(f"http://localhost:{port}", token=admin_token(port)) as conn:
        c = conn.cursor()
        for sql in [
            "CREATE WAREHOUSE WH",
            "USE WAREHOUSE WH",
            "CREATE DATABASE GD",
            "CREATE SCHEMA GD.S",
            "USE SCHEMA GD.S",
            "ALTER SESSION SET USE_CACHED_RESULT=FALSE",
        ]:
            c.execute(sql)
        parts = load(c, size)
        directory = None

        @contextmanager
        def measure(label):
            nonlocal directory
            offset = boundary(work)
            trace_path = work / "engine.log"
            mark = trace_path.stat().st_size
            stats(engine, True)
            start = time.monotonic()
            with monitor(pid) as rss:
                yield
            elapsed = time.monotonic() - start
            st = stats(engine)
            end = boundary(work)
            with (work / "io").open("rb") as f:
                f.seek(offset)
                lines = f.read(end - offset).decode().splitlines()
            with trace_path.open("rb") as f:
                f.seek(mark)
                trace = f.read().decode()
            if directory is None:
                directory = scan_directory(lines, parts)
            info = summarize(lines, trace, directory)
            assert st["spill_used"] == st["spill_files"] == 0
            if label in ("point", "neutral"):
                assert info["data_GET"]["files"] == 2, info
                selected, available = info["span_groups"]
                assert 0 < selected < available, info
            if label == "spread":
                assert info["data_GET"]["files"] == min(parts, 3) + 1, info

            print(
                label,
                round(elapsed, 3),
                max(rss),
                st["memory_peak"],
                st["spill_peak"],
                info,
                flush=True,
            )

        with measure("full"):
            baseline = c.execute(SELECT + ORDER).fetchall()
        assert len(baseline) == size // 10000
        before = tables(cat)
        c.execute(
            "CREATE DYNAMIC TABLE GD.S.MART TARGET_LAG='1 MINUTE' WAREHOUSE=WH REFRESH_MODE=AUTO AS "
            + SELECT
        )
        suspend = "ALTER DYNAMIC TABLE GD.S.MART SUSPEND"
        c.execute(suspend)
        (target,) = tables(cat) - before
        read = "SELECT * FROM mart" + ORDER
        assert c.execute(read).fetchall() == baseline

        def check(label):
            expected = c.execute(SELECT + ORDER).fetchall()
            actual = c.execute(read).fetchall()
            assert actual == expected
            t = pin(cat, target)
            arrow = (
                t.scan(selected_fields=("BUCKET", "N", "GROSS", "PEAK"))
                .to_arrow()
                .sort_by([("BUCKET", "ascending")])
            )
            assert (
                list(zip(*(col.to_pylist() for col in arrow.columns), strict=True))
                == actual
            ), (arrow.schema, arrow.slice(0, 1), actual[:1])
            assert (
                db.execute(
                    "SELECT bucket,n,gross,peak FROM iceberg_scan(?) ORDER BY bucket",
                    [t.metadata_location],
                ).fetchall()
                == actual
            )
            print("MATCH", label, len(actual), flush=True)
            return t.current_snapshot().snapshot_id, {
                task.file.file_path for task in t.scan().plan_files()
            }

        snapshot = check("initial")
        for label, sql in [
            ("point", "UPDATE sales SET cents=12345 WHERE id=20"),
            ("neutral", "UPDATE sales SET tag=1 WHERE id=21"),
            (
                "spread",
                f"INSERT INTO sales VALUES (-1,1,2,3,0),(-2,{size // 20000},2,3,0),(-3,{size // 10000 - 1},2,3,0)",
            ),
            ("dense", None),
        ]:
            if sql:
                c.execute(sql)
            else:
                n = size * 9 // 100000
                for start in range(0, n, 250):
                    values = ",".join(
                        f"({-10 - k},{k},1,1,0)"
                        for k in range(start, min(start + 250, n))
                    )
                    c.execute("INSERT INTO sales VALUES " + values)
            pending = "SELECT SYSTEM$STREAM_HAS_DATA('GD.S.MART_LH_CHANGES')"
            assert c.execute(pending).fetchone() == (True,)
            with measure(label):
                c.execute("ALTER DYNAMIC TABLE GD.S.MART RESUME")
                end = time.monotonic() + 90
                while c.execute(pending).fetchone() != (False,):
                    if time.monotonic() > end:
                        raise TimeoutError(
                            c.execute(
                                "SELECT state,error_code FROM TABLE(information_schema.task_history()) LIMIT 3"
                            ).fetchall()
                        )
                    time.sleep(0.2)
                c.execute(suspend)
            new = check(label)
            # Even a no-op must commit the stream offset, not a new data file.
            assert snapshot[0] != new[0]
            if label == "neutral":
                assert snapshot[1] == new[1]
            else:
                assert snapshot[1] != new[1]
            snapshot = new


if __name__ == "__main__":
    if not __debug__ or int(sys.argv[5]) not in (1000000, 10000000, 100000000):
        raise ValueError("invalid probe")
    run(
        int(sys.argv[1]),
        int(sys.argv[2]),
        Path(sys.argv[3]),
        int(sys.argv[4]),
        int(sys.argv[5]),
    )
