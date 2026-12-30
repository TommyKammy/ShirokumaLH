"""Bounded verification of the generated, immutable, flat sales fixture."""

import os
import struct
import subprocess
from datetime import date
from decimal import Decimal
from pathlib import Path

import numpy as np
import pyarrow as pa
import pyarrow.compute as pc
import pyarrow.parquet as pq
from stage3i import CATEGORIES
from stage3i_external import pin, tables

NAMES = ["ID", "SOLD_MONTH", "CATEGORY", "UNITS", "NET_SALES"]
MONTHS = pa.array(
    [date(2024 + i // 12, i % 12 + 1, 1) for i in range(24)], type=pa.date32()
)
AMOUNTS = pa.array(
    [Decimal(i + 1) / 100 for i in range(997)], type=pa.decimal128(12, 2)
)
BATCH = 200_000


def check(batches, n):
    # One bit per ID. Check duplicates within each batch separately because
    # vectorized indexed assignments do not accumulate repeated indices.
    seen = np.zeros((n + 7) // 8, dtype=np.uint8)
    total = 0
    for b in batches:
        assert b.schema.names == NAMES and all(not col.null_count for col in b.columns)
        assert b.schema.field("NET_SALES").type == AMOUNTS.type
        ids = b.column(0).to_numpy()
        assert ids.dtype == np.int64 and np.all((ids >= 0) & (ids < n))
        assert len(np.unique(ids)) == len(ids)
        idx = ids >> 3
        mask = np.left_shift(np.uint8(1), (ids & 7).astype(np.uint8))
        assert not np.any(seen[idx] & mask)
        np.bitwise_or.at(seen, idx, mask)
        assert b.column(1).equals(pc.take(MONTHS, ids % 24))
        assert (
            b.column(2).cast(pa.string()).equals(pc.take(pa.array(CATEGORIES), ids % 5))
        )
        assert b.column(3).equals(pa.array(ids % 7 + 1))
        assert b.column(4).equals(pc.take(AMOUNTS, ids % 997))
        total += len(ids)
    assert total == n, (total, n)


def native(c, n):
    for low in range(0, n, BATCH):
        high = min(n, low + BATCH)
        result = c.execute(
            f"SELECT * FROM mart_sales WHERE id>={low} AND id<{high}"
        ).fetch_arrow_table()
        assert len(result) == high - low
        limits = pc.min_max(result.column("ID")).as_py()
        assert limits["min"] == low and limits["max"] == high - 1
        yield from result.to_batches()


def parquet(t, tasks):
    for task in tasks:
        with t.io.new_input(task.file.file_path).open() as f:
            yield from pq.ParquetFile(f).iter_batches(
                batch_size=BATCH, columns=NAMES, use_threads=False
            )


def verify(c, cat, db, old, n, phase, previous, sizes):
    (name,) = tables(cat) - old
    t = pin(cat, name)
    tasks = list(t.scan().plan_files())
    assert tasks and not any(x.delete_files for x in tasks)
    snap = t.current_snapshot()
    layout = {x.file.file_path: x.file.file_size_in_bytes for x in tasks}
    assert len(layout) == len(tasks)
    if previous is not None:
        prior, old_layout = previous
        assert snap.snapshot_id != prior and snap.parent_snapshot_id == prior
        assert layout.keys().isdisjoint(old_layout)
        for prefix, data in (("", old_layout), ("output_", layout)):
            assert len(data) == int(sizes[prefix + "files"])
            assert sum(data.values()) == int(sizes[prefix + "bytes"])
    print("PIN", phase, snap.snapshot_id, len(layout), flush=True)
    binary = (
        Path(os.getenv("CARGO_TARGET_DIR", "target")) / "release/examples/mart_decode"
    )
    with subprocess.Popen(
        [binary], stdin=subprocess.PIPE, stdout=subprocess.PIPE
    ) as child:
        for task in tasks:
            file = task.file
            assert 0 < file.file_size_in_bytes <= 256 << 20
            with t.io.new_input(file.file_path).open() as src:
                child.stdin.write(struct.pack("<Q", file.file_size_in_bytes))
                while block := src.read(1024 * 1024):
                    child.stdin.write(block)
        child.stdin.close()
        files, rows, us = map(int, child.stdout.read().split())
        assert child.wait() == 0 and files == len(tasks) and rows == n
    print("DECODE", phase, files, rows, us / 1000, flush=True)
    db.execute("SET memory_limit='512MB';SET preserve_insertion_order=false")
    for label, read in [
        ("Native", lambda: native(c, n)),
        (
            "PyIceberg",
            lambda: t.scan(selected_fields=tuple(NAMES)).to_arrow_batch_reader(),
        ),
        (
            "DuckDB",
            lambda: db.execute(
                "SELECT " + ",".join(NAMES) + " FROM iceberg_scan(?)",
                [t.metadata_location],
            ).fetch_record_batch(BATCH),
        ),
        ("PyArrow", lambda: parquet(t, tasks)),
    ]:
        check(read(), n)
        print("MATCH", phase, label, n, flush=True)
    return snap.snapshot_id, layout
