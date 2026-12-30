"""Isolated Native benchmark. Run each RSS case in a fresh client process."""

import resource
import subprocess
import sys
import time

import shirokumalh as lh
from stage3f_restart import admin_token


def typed(port):
    from datetime import UTC, datetime
    from decimal import Decimal

    instant = datetime(2024, 1, 1, tzinfo=UTC)
    sql = """SELECT id, CAST(v AS NUMBER(38,0)) AS amount, TO_TIMESTAMP_TZ(z) AS stamp,txt
        FROM (VALUES (1,'99999999999999999999999999999999999999','2024-01-01T05:45:00+05:45','雪'),
        (2,'-1','2023-12-31T20:30:00-03:30','氷'),(3,NULL,NULL,NULL)) t(id,v,z,txt) ORDER BY id"""
    with lh.connect(f"http://localhost:{port}", token=admin_token(port)) as conn:
        c = conn.cursor()
        c.execute("USE WAREHOUSE WH")
        for mode in ("rows", "pandas", "polars"):
            c.execute_batches(sql, page_size=2)
            assert c.description[1][4:6] == (38, 0)
            if mode == "rows":
                rows = c.fetchall()
                assert all(x[2] == instant for x in rows[:2])
                assert [x[2].utcoffset().total_seconds() for x in rows[:2]] == [
                    20700,
                    -12600,
                ]
            else:
                frames = list(getattr(c, "fetch_" + mode + "_batches")())
                assert sum(len(frame) for frame in frames) == 3
                if mode == "pandas":
                    import pyarrow as pa

                    assert all(
                        frame.dtypes.iloc[1].pyarrow_dtype == pa.decimal128(38, 0)
                        for frame in frames
                    )
                    rows = [
                        tuple(r.values())
                        for frame in frames
                        for r in pa.Table.from_pandas(
                            frame, preserve_index=False
                        ).to_pylist()
                    ]
                else:
                    import polars as pl

                    assert all(frame.dtypes[1] == pl.Decimal(38, 0) for frame in frames)
                    rows = [r for frame in frames for r in frame.rows()]
                assert [x[2]["__lh_offset_minutes"] for x in rows[:2]] == [345, -210]
                assert rows[0][2]["__lh_utc_us"] == rows[1][2]["__lh_utc_us"] == instant
            assert all(isinstance(r[1], Decimal) for r in rows[:2])
            assert [(x[0], x[1], x[3]) for x in rows] == [
                (1, Decimal("9" * 38), "雪"),
                (2, Decimal(-1), "氷"),
                (3, None, None),
            ]
            assert rows[2][2] is None
            print("TYPED", mode, flush=True)
        c.execute_batches(sql, page_size=1)
        next(c.fetch_arrow_batches())
        c.close()
        assert conn.cursor().execute("SELECT 1").fetchone() == (1,)


def measure(port, mode, digits):
    import numpy as np
    import pyarrow as pa

    wide = mode.startswith("wide-")
    mode = mode.removeprefix("wide-")
    size = 10**digits
    sources = " CROSS JOIN ".join(f"d a{i}" for i in range(digits))
    expr = "+".join(f"{10**i}*a{i}.x" for i in range(digits))
    sql = f"""WITH d AS (SELECT * FROM (VALUES (0),(1),(2),(3),(4),(5),(6),(7),(8),(9)) t(x))
    SELECT CAST({expr} AS BIGINT) AS id FROM {sources} ORDER BY id"""
    if wide:
        from decimal import Decimal

        value = Decimal("9" * 32 + ".123456")
        sql = f"""SELECT id, CAST('{value}' AS NUMBER(38,6)) AS amount,
            CASE WHEN id%2=0 THEN '雪' ELSE NULL END AS category, -id AS refund
            FROM ({sql}) s ORDER BY id"""
    with lh.connect(f"http://localhost:{port}", token=admin_token(port)) as conn:
        c = conn.cursor()
        c.execute("USE WAREHOUSE WH")
        c.execute("ALTER SESSION SET USE_CACHED_RESULT=FALSE")
        start = time.monotonic()
        if mode == "eager":
            batches = c.execute(sql, page_size=65536).fetch_arrow_table().to_batches()
        else:
            cur = c.execute_batches(sql)
            batches = getattr(
                cur, "fetch_" + ("arrow" if mode == "batch" else mode) + "_batches"
            )()
        n = 0
        for batch in batches:
            if not n:
                first = time.monotonic() - start
            if mode == "pandas":
                batch = (
                    pa.Table.from_pandas(batch, preserve_index=False)
                    .combine_chunks()
                    .to_batches()[0]
                )
            elif mode == "polars":
                batch = batch.to_arrow().combine_chunks().to_batches()[0]
            end = n + len(batch)
            assert len(batch) <= 65536 and batch.column(0).equals(
                pa.array(np.arange(n, end, dtype=np.int64))
            )
            if wide:
                ids = np.arange(n, end, dtype=np.int64)
                assert batch.column(1).equals(
                    pa.repeat(pa.scalar(value, type=pa.decimal128(38, 6)), len(batch))
                )
                assert (
                    batch.column(2)
                    .cast(pa.string())
                    .equals(
                        pa.array(np.where(ids % 2 == 0, "雪", None), type=pa.string())
                    )
                )
                assert batch.column(3).equals(pa.array(-ids))
            n = end
        assert n == size
        rss = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss / (
            1024**2 if sys.platform == "darwin" else 1024
        )
        print(
            "WIDE" if wide else "CLIENT",
            mode,
            n,
            first,
            time.monotonic() - start,
            rss,
            flush=True,
        )


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("assertions required")
    port = int(sys.argv[1])
    if len(sys.argv) > 2:
        measure(port, sys.argv[2], int(sys.argv[3]))
    else:
        with lh.connect(f"http://localhost:{port}", token=admin_token(port)) as conn:
            conn.execute("CREATE WAREHOUSE WH")
        typed(port)
        for digits in (6, 7):
            peaks = {}
            for mode in ("batch", "eager", "pandas", "polars"):
                output = subprocess.check_output(
                    [
                        sys.executable,
                        "-B",
                        __file__,
                        str(port),
                        "wide-" + mode,
                        str(digits),
                    ],
                    text=True,
                )
                print(output, end="", flush=True)
                peaks[mode] = float(output.split()[-1])
            if digits == 7:
                for mode in ("batch", "pandas", "polars"):
                    assert peaks[mode] < peaks["eager"], peaks
        for digits in (6, 7):
            for mode in ("batch", "eager"):
                subprocess.run(
                    [sys.executable, "-B", __file__, str(port), mode, str(digits)],
                    check=True,
                )
