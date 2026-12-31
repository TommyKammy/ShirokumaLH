"""Read only the managed Iceberg tables in an isolated local test stack."""

import os
import statistics
import sys
import time
from concurrent.futures import ThreadPoolExecutor
from datetime import date, datetime, timedelta, timezone
from decimal import Decimal

import duckdb
import pyarrow as pa
import pyarrow.compute as pc
import pyarrow.parquet as pq
import shirokumalh as lh
from pyiceberg.catalog import load_catalog
from pyiceberg.table import StaticTable
from stage3f_restart import admin_token
from stage3i import load


def local_catalog():
    env = os.environ
    uri = env["SHIROKUMA_CATALOG_URI"]
    endpoint = env["SHIROKUMA_S3_ENDPOINT"]
    if not __debug__ or not all(
        url.startswith("http://127.0.0.1:") for url in (uri, endpoint)
    ):
        raise RuntimeError("requires isolated stack with assertions")
    key = env["SHIROKUMA_S3_ACCESS_KEY_ID"]
    secret = env["SHIROKUMA_S3_SECRET_ACCESS_KEY"]
    catalog = load_catalog(
        "local",
        type="rest",
        uri=uri,
        warehouse=env["SHIROKUMA_WAREHOUSE"],
        **{
            "py-io-impl": "pyiceberg.io.pyarrow.PyArrowFileIO",
            "s3.endpoint": endpoint,
            "s3.access-key-id": key,
            "s3.secret-access-key": secret,
            "s3.region": "us-east-1",
        },
    )
    return catalog


def clients():
    catalog = local_catalog()
    endpoint = catalog.properties["s3.endpoint"]
    key = catalog.properties["s3.access-key-id"]
    secret = catalog.properties["s3.secret-access-key"]
    db = duckdb.connect()
    db.execute(
        "SET autoinstall_known_extensions=false;LOAD iceberg;LOAD httpfs;SET timezone='UTC';SET threads=8"
    )
    db.execute(f"""CREATE SECRET (TYPE S3, KEY_ID '{key}', SECRET '{secret}', REGION 'us-east-1',
        ENDPOINT '{endpoint[7:]}',URL_STYLE 'path',USE_SSL false)""")
    return catalog, db


def tables(cat):
    return {
        i
        for ns in cat.list_namespaces()
        if ns[0].startswith("d_")
        for i in cat.list_tables(ns)
    }


def pin(cat, identifier):
    return StaticTable.from_metadata(
        cat.load_table(identifier).metadata_location, properties=cat.properties
    )


def arrow_scan(t, names):
    # Use the Iceberg manifest, never a recursive directory scan. Old files
    # can still use dropped names or be live only in older snapshots.
    schema = t.schema().as_arrow()
    fields = [schema.field(name) for name in names]

    def read(task):
        if task.delete_files:
            raise ValueError(
                "Raw Parquet check does not implement Iceberg delete files"
            )
        with t.io.new_input(task.file.file_path).open() as source:
            parquet = pq.ParquetFile(source)
            by_id = {
                f.metadata[b"PARQUET:field_id"]: f.name for f in parquet.schema_arrow
            }
            cols = [by_id.get(f.metadata[b"PARQUET:field_id"]) for f in fields]
            data = parquet.read(columns=[col for col in cols if col], use_threads=False)
            return pa.Table.from_arrays(
                [
                    data[col].cast(f.type)
                    if col
                    else pa.nulls(parquet.metadata.num_rows, f.type)
                    for f, col in zip(fields, cols)
                ],
                schema=pa.schema(fields),
            )

    with ThreadPoolExecutor(8) as pool:
        return pa.concat_tables(list(pool.map(read, t.scan().plan_files())))


def typed(c, cat, db):
    old = tables(cat)
    c.execute(
        "CREATE TABLE typed (id BIGINT, city VARCHAR, amt NUMBER(38,2), d DATE, nt TIMESTAMP_NTZ, ltz TIMESTAMP_LTZ, tm TIME, z TIMESTAMP_TZ, obsolete BIGINT)"
    )
    c.execute(
        """INSERT INTO typed VALUES (1,'日本語🧊',CAST('999999999999999999999999999999999999.99' AS NUMBER(38,2)),DATE '2024-02-29',CAST('2024-02-29 12:34:56.123456' AS TIMESTAMP_NTZ),TO_TIMESTAMP_LTZ(TO_TIMESTAMP_TZ('2024-02-29T12:34:56+05:45')),TIME '12:34:56',TO_TIMESTAMP_TZ('2024-02-29T12:34:56+05:45'),42)"""
    )
    c.execute("INSERT INTO typed VALUES(2,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL)")
    (identifier,) = tables(cat) - old

    def check(t, expected):
        names = list(expected[0])
        projection = ",".join(names)
        for label, data in (
            ("PyIceberg", t.scan(selected_fields=tuple(names)).to_arrow()),
            (
                "DuckDB",
                db.execute(
                    f"SELECT {projection} FROM iceberg_scan(?)", [t.metadata_location]
                ).fetch_arrow_table(),
            ),
            ("PyArrow", arrow_scan(t, names)),
        ):
            rows = sorted(data.to_pylist(), key=lambda row: row["ID"])
            assert rows == expected, (label, rows, expected)
            assert data.schema.field("AMT").type == pa.decimal128(38, 2)
            assert data.schema.field("D").type == pa.date32()
            assert data.schema.field("NT").type == pa.timestamp("us")
            assert data.schema.field("TM").type == pa.time64("us")
            ltz = data.schema.field("LTZ").type
            assert pa.types.is_timestamp(ltz) and ltz.tz and ltz.unit == "us"
            assert data.schema.field("Z").type.names == [
                "__lh_utc_us",
                "__lh_offset_minutes",
            ]

    def capture():
        rows = c.execute("SELECT * FROM typed ORDER BY id").fetchall()
        names = [col[0].upper() for col in c.description]
        expected = [dict(zip(names, row, strict=True)) for row in rows]
        assert expected[0]["AMT"] == Decimal("9" * 36 + ".99")
        assert expected[0]["D"] == date(2024, 2, 29)
        assert expected[0]["NT"].isoformat() == "2024-02-29T12:34:56.123456"
        assert expected[0]["TM"].isoformat() == "12:34:56"
        assert (
            expected[0]["LTZ"]
            == expected[0]["Z"]
            == datetime(2024, 2, 29, 6, 49, 56, tzinfo=timezone.utc)
        )
        assert all(x is None for x in rows[1][1:])
        for row in expected:
            z = row["Z"]
            if z is not None:
                assert z.utcoffset() == timedelta(
                    minutes=345 if row["ID"] == 1 else -210
                )
                row["Z"] = {
                    "__lh_utc_us": z,
                    "__lh_offset_minutes": int(z.utcoffset().total_seconds() / 60),
                }
        t = pin(cat, identifier)
        check(t, expected)
        return t, expected

    original = capture()
    c.execute("ALTER TABLE typed RENAME COLUMN city TO title")
    c.execute("ALTER TABLE typed DROP COLUMN obsolete")
    c.execute("ALTER TABLE typed ADD COLUMN obsolete VARCHAR")
    c.execute("ALTER TABLE typed ADD COLUMN city BIGINT")
    c.execute(
        """INSERT INTO typed VALUES(3,'大阪',-0.01,DATE '1970-01-01',NULL,NULL,NULL,TO_TIMESTAMP_TZ('2024-01-01T00:00:00-03:30'),'再利用',9)"""
    )
    prior = capture()
    assert prior[1][2]["CITY"] == 9 and prior[1][2]["OBSOLETE"] == "再利用"
    assert prior[1][2]["AMT"] == Decimal("-0.01")
    assert prior[1][2]["Z"]["__lh_utc_us"] == datetime(
        2024, 1, 1, 3, 30, tzinfo=timezone.utc
    )
    old_schema = original[0].schema()
    new_schema = prior[0].schema()
    assert (
        old_schema.find_field("CITY").field_id
        == new_schema.find_field("TITLE").field_id
    )
    for name in ("CITY", "OBSOLETE"):
        assert new_schema.find_field(name).field_id not in old_schema.field_ids
    assert (
        prior[1][0]["TITLE"] == "日本語🧊"
        and prior[1][0]["OBSOLETE"] is None
        and prior[1][0]["CITY"] is None
    )
    c.execute("ALTER TABLE typed COMPACT")
    current = capture()
    assert (
        current[1] == prior[1]
        and current[0].current_snapshot().snapshot_id
        != prior[0].current_snapshot().snapshot_id
    )
    check(*original)
    check(*prior)
    print("OK types, column reuse and historical metadata", flush=True)


def reference(c, count):
    # Stay within the normal result-size limit. Compare all SQL values, not hashes.
    parts = []
    for start in range(0, count, 200_000):
        end = min(start + 200_000, count)
        data = c.execute(
            f"SELECT * FROM mart_sales WHERE id>={start} AND id<{end} ORDER BY id"
        ).fetch_arrow_table()
        assert (
            data["ID"]
            .combine_chunks()
            .equals(pa.array(range(start, end), type=pa.int64()))
        )
        parts.append(data)
    result = pa.concat_tables(parts)
    assert result.column_names == ["ID", "SOLD_MONTH", "CATEGORY", "UNITS", "NET_SALES"]
    return result


def verify(c, db, t, ref, label):
    names = ref.column_names
    source = "iceberg_scan(?)"
    params = [t.metadata_location]
    for name, read in (
        ("PyIceberg", lambda: t.scan(selected_fields=tuple(names)).to_arrow()),
        (
            "DuckDB",
            lambda: db.execute(
                f"SELECT {','.join(names)} FROM {source}", params
            ).fetch_arrow_table(),
        ),
        ("PyArrow", lambda: arrow_scan(t, names)),
    ):
        data = read()
        assert data.num_rows == ref.num_rows and data.column_names == names
        assert data.schema.field("NET_SALES").type == pa.decimal128(12, 2)
        ordered = data.sort_by("ID").cast(ref.schema)
        for col in names:
            assert ordered[col].equals(ref[col]), (label, name, col)
        del data, ordered
        print("OK", label, name, ref.num_rows, "x 5", flush=True)

    keys = ["SOLD_MONTH", "CATEGORY"]

    def aggregate(data):
        grouped = data.group_by(keys).aggregate(
            [([], "count_all"), ("NET_SALES", "sum")]
        )
        return sorted(zip(*(col.to_pylist() for col in grouped.columns), strict=True))

    def statement(relation, trial):
        return f"SELECT sold_month,category,COUNT(*),SUM(net_sales) FROM {relation} WHERE id >= {-trial} GROUP BY sold_month,category"

    expected = aggregate(ref)
    assert len(expected) == 120 and sum(row[2] for row in expected) == len(ref)
    cols = keys + ["NET_SALES", "ID"]

    def filtered(data, trial):
        return aggregate(data.filter(pc.greater_equal(data["ID"], -trial)))

    for name, query in (
        ("Native", lambda i: sorted(c.execute(statement("mart_sales", i)).fetchall())),
        (
            "DuckDB",
            lambda i: sorted(db.execute(statement(source, i), params).fetchall()),
        ),
        (
            "PyIceberg+Arrow",
            lambda i: filtered(t.scan(selected_fields=tuple(cols)).to_arrow(), i),
        ),
        ("PyArrow", lambda i: filtered(arrow_scan(t, cols), i)),
    ):
        timings = []
        for trial in range(4):
            start = time.perf_counter()
            rows = query(trial)
            timings.append(round(1000 * (time.perf_counter() - start), 1))
            assert rows == expected, (name, rows[:2], expected[:2])
        print(
            "RESULT", label, name, timings, statistics.median(timings[1:]), flush=True
        )


def benchmark(c, cat, db):
    count = int(os.getenv("LH_FLOW_ROWS", "10000000"))
    parts = int(os.getenv("LH_PARTS", "128"))
    assert 120 <= count <= 10_000_000 and 2 <= parts <= count // 2
    old = tables(cat)
    load(c, count, parts)
    (identifier,) = tables(cat) - old
    ref = reference(c, count)
    for phase in ("before", "after"):
        if phase == "after":
            c.execute("ALTER TABLE mart_sales COMPACT")
            assert reference(c, count).equals(ref)
            print("OK Native after vs before", count, "x 5", flush=True)
        t = pin(cat, identifier)
        files = len(list(t.scan().plan_files()))
        if phase == "before":
            snapshot = t.current_snapshot().snapshot_id
            initial = files
            assert files >= parts
        else:
            assert files > 0 and t.current_snapshot().snapshot_id != snapshot
            if parts >= 128:
                assert files < initial
        print("FILES", phase, files, flush=True)
        verify(c, db, t, ref, phase)


def run(port):
    cat, db = clients()
    with db, lh.connect(f"http://localhost:{port}", token=admin_token(port)) as conn:
        c = conn.cursor()
        for sql in (
            "CREATE WAREHOUSE wh",
            "USE WAREHOUSE wh",
            "CREATE DATABASE gd",
            "CREATE SCHEMA gd.s",
            "USE SCHEMA gd.s",
        ):
            c.execute(sql)
        typed(c, cat, db)
        benchmark(c, cat, db)


if __name__ == "__main__":
    run(int(sys.argv[1]))
