"""Single-publisher mart. Source SCD log and release use the same sequence."""

import os

COLUMNS = "batch,kind,oid,customer_id,sku,paid,refund,remaining,net,segment,valid_from,valid_to,receipt"
KEY = """t.kind=s.kind AND t.oid=s.oid
 AND (t.kind <> 'ORDER' OR t.sku=s.sku)
 AND (t.kind <> 'HISTORY' OR t.valid_from=s.valid_from)"""


def prepare(cur, current, version, history):
    if current is None:
        # Cluster the initial snapshot so sparse changes need not touch all files.
        return (
            "INSERT INTO commerce_files SELECT * FROM (SELECT * FROM candidate_release UNION ALL "
            + history
            + ") initial_rows ORDER BY oid"
        )
    # This fixture owns the complete append-only sequence interval. Recompute
    # all effective dates for affected customers, including removed boundaries.
    ids = f"(SELECT customer_id FROM customer_changes WHERE seq>{int(current)} AND seq<={int(version)})"
    cur.execute(
        "INSERT INTO candidate_release " + history + " WHERE customer_id IN " + ids
    )
    # Snapshot the old keys before MERGE. Stage tombstones separately to avoid
    # reading the target through a second binding inside the write.
    cur.execute(f"""INSERT OVERWRITE INTO release_deletes SELECT t.* FROM commerce_files t
       LEFT JOIN candidate_release s ON {KEY}
       WHERE s.oid IS NULL AND (t.kind <> 'HISTORY' OR t.oid IN {ids})""")
    values = ",".join("s." + x for x in COLUMNS.split(","))
    assignments = ",".join(
        f"{x}=s.{x}" for x in COLUMNS.split(",") if x not in ("kind", "oid")
    )
    return f"""MERGE INTO commerce_files t USING (
        SELECT *, FALSE AS removed FROM candidate_release
        UNION ALL SELECT *, TRUE AS removed FROM release_deletes
    ) s ON {KEY}
    WHEN MATCHED AND s.removed THEN DELETE
    WHEN MATCHED THEN UPDATE SET {assignments}
    WHEN NOT MATCHED AND NOT s.removed THEN INSERT ({COLUMNS}) VALUES ({values})"""


def verify_layout():
    import pyarrow.compute as pc
    import pyarrow.parquet as pq
    from stage3i_external import clients, pin, tables

    cat, db = clients()
    db.close()
    matches = []
    for name in tables(cat):
        t = pin(cat, name)
        if t.sort_order().fields and "RECEIPT" in {f.name for f in t.schema().fields}:
            matches.append(t)
    (table,) = matches
    latest = table.current_snapshot()
    assert latest.parent_snapshot_id is not None

    def files(snapshot):
        return {
            task.file.file_path: task.file.file_size_in_bytes
            for task in table.scan(snapshot_id=snapshot).plan_files()
        }

    old = files(latest.parent_snapshot_id)
    new = files(latest.snapshot_id)
    kept = old.keys() & new.keys()
    affected = set()
    for path in old:
        with table.io.new_input(path).open() as src:
            for batch in pq.ParquetFile(src).iter_batches(columns=["KIND", "OID"]):
                if pc.any(
                    pc.or_(
                        pc.not_equal(batch.column("KIND"), "HISTORY"),
                        pc.less_equal(batch.column("OID"), 2),
                    )
                ).as_py():
                    affected.add(path)
                    break
    assert affected and new.keys() - kept
    assert kept == old.keys() - affected, (len(old), len(kept), len(affected))
    # Unchanged files must survive by identity; both changed customers must
    # have been refreshed and the rest must retain the initial physical batch.
    count = 0
    for b in table.scan(
        selected_fields=("OID", "KIND", "BATCH")
    ).to_arrow_batch_reader():
        unchanged = pc.and_(
            pc.equal(b.column("KIND"), "HISTORY"), pc.greater(b.column("OID"), 2)
        )
        assert not b.column("BATCH").null_count
        assert pc.all(pc.equal(b.column("BATCH"), pc.if_else(unchanged, 1, 2))).as_py()
        count += len(b)
    assert count == 2 * int(os.getenv("LH_CUSTOMERS", "1000000")) + 126
    print(
        "REUSE",
        len(old),
        len(kept),
        len(new),
        sum(old[k] for k in kept),
        sum(new[k] for k in new.keys() - kept),
    )


if __name__ == "__main__":
    verify_layout()
