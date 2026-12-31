"""Opt-in, isolated large TLC inputs. Compare actual Iceberg rows with DuckDB."""

import tempfile
from pathlib import Path

import pyarrow as pa
import pyarrow.parquet as pq
from pyiceberg.io.pyarrow import PyArrowFileIO
from stage3i_external import local_catalog, tables
from stage3n_source import inputs


def load_large(c, db, count):
    cat = local_catalog()
    old = tables(cat)
    c.execute("CREATE TABLE sales(id BIGINT NOT NULL,category BIGINT,cents BIGINT)")
    (source,) = tables(cat) - old
    table = cat.load_table(source)
    schema = table.schema().as_arrow()
    db.execute("CREATE TABLE sales(id BIGINT,category BIGINT,cents BIGINT)")
    db.execute("SET threads=4")
    root = Path("target/lh-quickstart")
    root.mkdir(parents=True, exist_ok=True)
    first = next(inputs(root, True))
    with tempfile.TemporaryDirectory(dir=root) as tmp:
        cache = Path(tmp)
        (cache / first.name).hardlink_to(first)
        offset = 0
        paths = inputs(cache, True)
        while offset < count:
            path = next(paths)
            n = min(count - offset, pq.ParquetFile(path).metadata.num_rows)
            db.execute(
                """INSERT INTO sales SELECT file_row_number+1+?,payment_type,
                 cast(round(total_amount*100) as bigint) FROM read_parquet(?,file_row_number=true)
                 WHERE file_row_number < ?""",
                [offset, str(path), n],
            )
            offset += n
    for b in db.execute("SELECT * FROM sales ORDER BY id").fetch_record_batch(500000):
        batch = pa.Table.from_arrays(
            [*b.columns, b.column(0).cast(pa.string())], names=schema.names
        ).cast(schema)
        table.io = PyArrowFileIO(cat.properties)
        table.append(batch)
    if c.execute("SELECT COUNT(*) FROM sales").fetchone() != (count,):
        raise RuntimeError("Unexpected TLC load size")

    current = None

    def verify(phase):
        nonlocal current
        # DROP keeps prior versions for Time Travel. Only a rebuild changes identity.
        if phase == "rebuilt":
            old.add(current)
        candidates = []
        for ident in tables(cat) - old - {source}:
            if phase not in ("initial", "rebuilt") and ident != current:
                continue
            t = cat.load_table(ident)
            if t.schema().as_arrow().names == schema.names:
                candidates.append((ident, t))
        if len(candidates) != 1:
            raise RuntimeError(
                f"Ambiguous fact: {[cat.load_table(i).schema().as_arrow().names for i in tables(cat) - old]}"
            )
        current, fact = candidates[0]
        fact.io = PyArrowFileIO(cat.properties)
        db.register("actual_fact", fact.scan().to_arrow_batch_reader())
        try:
            # dbt test checks unique non-null fact keys, synthetic source IDs are unique.
            size, bad = (
                db.execute("""SELECT COUNT(*), COUNT(*) FILTER(WHERE a.id IS NULL OR s.id IS NULL
              OR a.category IS DISTINCT FROM s.category OR a.cents IS DISTINCT FROM s.cents)
              FROM actual_fact a FULL OUTER JOIN sales s ON a.id=s.id""").fetchone()
            )
        finally:
            db.unregister("actual_fact")
        if bad or size != db.execute("SELECT COUNT(*) FROM sales").fetchone()[0]:
            raise RuntimeError(f"{phase}: {bad} differing rows")
        print("PASS Iceberg vs DuckDB", phase, size, flush=True)
        return size

    return verify
