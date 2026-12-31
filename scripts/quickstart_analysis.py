"""Typed local analysis for the two Quickstart fixtures."""

from decimal import Decimal

import duckdb
import pandas as pd
import polars as pl
import pyarrow as pa
import shirokumalh as lh
from quickstart import source
from sqlalchemy import create_engine
from stage3f_restart import admin_token

DETAIL = """SELECT id, category, cents,
 CAST(CASE WHEN id % 101 = 0 THEN NULL ELSE cents END AS DECIMAL(38,2)) AS probe
 FROM sales ORDER BY id"""
SUMMARY = """SELECT category, CAST(COUNT(*) AS BIGINT) AS n,
 CAST(COUNT(cents) AS BIGINT) AS priced,
 CAST(SUM(cents) AS BIGINT) AS total FROM sales GROUP BY category ORDER BY category NULLS LAST"""
BOUNDARY = """SELECT CAST('999999999999999999999999999999999999.99' AS DECIMAL(38,2)) AS exact_value,
 CAST(NULL AS BIGINT) AS missing"""


def check_table(label, actual, expected):
    names = [name.lower() for name in actual.column_names]
    if names != expected.column_names or actual.schema.types != expected.schema.types:
        raise ValueError(
            f"{label}: schema mismatch {actual.schema} vs {expected.schema}"
        )
    if actual.num_rows != expected.num_rows:
        raise ValueError(f"{label}: row count mismatch")
    for name, got, want in zip(names, actual.columns, expected.columns, strict=True):
        if not got.is_null().equals(want.is_null()):
            raise ValueError(f"{label}: NULL mismatch in {name}")
        if not got.equals(want):
            raise ValueError(f"{label}: value mismatch in {name}")


def check_result(result, expected):
    description = result.cursor.description
    names = list(map(str.lower, result.keys()))
    types = [item[1] for item in description]
    expected_types = [
        "BIGINT" if t == pa.int64() else f"NUMERIC({t.precision}, {t.scale})"
        for t in expected.schema.types
    ]
    if names != expected.column_names or types != expected_types:
        raise ValueError(f"SQLAlchemy types: {names} {types}")
    rows = result.fetchall()
    if len(rows) != expected.num_rows:
        raise ValueError("SQLAlchemy row count")
    for row, want in zip(rows, expected.to_pylist(), strict=True):
        for value, reference in zip(row, want.values(), strict=True):
            if (
                type(value) is not type(reference)
                or value != reference
                or (
                    isinstance(value, Decimal)
                    and value.as_tuple().exponent != reference.as_tuple().exponent
                )
            ):
                raise ValueError("SQLAlchemy scalar type, value or NULL mismatch")


def analyze(port, tlc):
    url = f"http://127.0.0.1:{port}"
    engine = create_engine(
        f"shirokumalh://127.0.0.1:{port}/GD/S?protocol=http",
        connect_args={"token": admin_token(port)},
    )
    try:
        with (
            duckdb.connect() as db,
            lh.connect(url, token=admin_token(port)) as conn,
            engine.connect() as sa,
        ):
            source(db, tlc)
            cur = conn.cursor()
            for stmt in (
                "USE WAREHOUSE WH",
                "USE SCHEMA GD.S",
                "ALTER SESSION SET USE_CACHED_RESULT=FALSE",
            ):
                cur.execute(stmt)
                sa.exec_driver_sql(stmt)
            for name, sql in (
                ("detail", DETAIL),
                ("category", SUMMARY),
                ("boundary", BOUNDARY),
            ):
                expected = db.execute(sql).fetch_arrow_table()
                for kind in ("arrow", "pandas", "polars"):
                    cur.execute_batches(sql, page_size=256)
                    batches = list(getattr(cur, f"fetch_{kind}_batches")())
                    if name == "detail" and len(batches) < 2:
                        raise ValueError(f"{kind}: expected multiple pages")
                    if kind == "arrow":
                        actual = pa.Table.from_batches(batches)
                        if name == "detail":
                            detail = actual
                    elif kind == "pandas":
                        frame = pd.concat(batches, ignore_index=True)
                        actual = pa.Table.from_pandas(frame, preserve_index=False)
                    else:
                        polar = pl.concat(batches)
                        actual = polar.to_arrow()
                    check_table(kind, actual, expected)
                check_result(sa.exec_driver_sql(sql), expected)
                print(
                    "PASS",
                    name,
                    expected.num_rows,
                    expected.schema.types,
                    [col.null_count for col in expected.columns],
                    flush=True,
                )
                if name == "detail":
                    pd_frame = frame.rename(columns=str.lower)
                    pl_frame = polar.rename(str.lower)
                if name == "category":
                    totals = expected
            return pd_frame, pl_frame, detail, totals
    finally:
        engine.dispose()
