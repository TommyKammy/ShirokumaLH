"""Exact integers and pinned sales publications on a disposable Native stack."""

import os
import sys
from decimal import Decimal
from uuid import uuid4

import pyarrow as pa
import shirokumalh as lh
from mart_generation import History
from sales_fixture import load
from stage3f_restart import admin_token


def expect(actual, expected):
    if actual != expected:
        raise AssertionError((actual, expected))


def numeric(c):
    amount = 10**37 + 123
    c.execute("ALTER SESSION SET INTEGER_MODE = 'NUMBER38'")
    try:
        c.execute("ALTER SESSION SET USE_CACHED_RESULT=FALSE")
        probe = "SELECT TRY_CAST('9223372036854775808' AS INT)"
        expect(c.execute(probe).fetchone(), (Decimal(2**63),))
        c.execute("CREATE TABLE balances (amount BIGINT)")
        c.execute(f"INSERT INTO balances VALUES ('{amount}'), (NULL)")
        rows = c.execute(
            "SELECT amount, amount + '2', amount * 2 FROM balances ORDER BY amount NULLS LAST"
        ).fetchall()
        expect(
            rows,
            [
                (Decimal(amount), Decimal(amount + 2), Decimal(amount * 2)),
                (None, None, None),
            ],
        )
        expect([type(v) for v in rows[0]], [Decimal] * 3)
        expect(c.arrow_table.schema.types, [pa.decimal128(38, 0)] * 3)
        print("NUMBER38 | amount, +2, x2", *rows[0], flush=True)
        try:
            c.execute("SELECT amount * 10 FROM balances").fetchall()
        except lh.Error as exc:
            expect(exc.code, "NUMERIC_VALUE_OUT_OF_RANGE")
            print("Overflow rejected:", exc.code, flush=True)
        else:
            raise AssertionError("39 digits accepted")
    finally:
        c.execute("RESET PUBLICATION SESSION")
    c.execute("ALTER SESSION SET USE_CACHED_RESULT=FALSE")
    expect(c.execute(probe).fetchone(), (None,))


def generation(c, reader):
    size = 500_000
    load(c, size, categories=True)
    history = History(
        os.environ["SHIROKUMA_GENERATIONS"], ("ORDERS", "BY_CATEGORY", "CONTROL_TOTALS")
    )
    total = sum(i % 997 for i in range(size))

    def prepare(base, sources, targets):
        orders, groups, control = targets
        if base == -1:
            c.execute(f"CREATE TABLE {orders} CLONE sales")
        else:
            expect(base, 0)
            c.execute(f"CREATE TABLE {orders} CLONE {sources[0]}")
            c.execute(f"UPDATE {orders} SET cents=cents+25 WHERE id=1")
        c.execute(
            f"CREATE TABLE {groups} AS SELECT category,COUNT(*) AS n,SUM(cents) AS amount FROM {orders} GROUP BY category"
        )
        c.execute(
            f"CREATE TABLE {control} AS SELECT SUM(n) AS records_total,SUM(amount) AS amount FROM {groups}"
        )
        expect(
            c.execute(f"SELECT * FROM {control}").fetchall(),
            [(size, total + (25 if base == 0 else 0))],
        )

    def check(label, delta, pinned):
        with history.write() as db:
            expect(db.execute("SELECT g FROM native_pins").fetchall(), [(pinned,)])
        wanted = [(size, total + delta)]
        for sql in (
            "SELECT COUNT(*),SUM(cents) FROM ORDERS",
            "SELECT SUM(n),SUM(amount) FROM BY_CATEGORY",
            "SELECT records_total,amount FROM CONTROL_TOTALS",
        ):
            expect(reader.execute(sql).fetchall(), wanted)
        print(label, "| orders, cents:", *wanted[0], flush=True)

    expect(history.publish_retry(str(uuid4()), "initial", prepare), 0)
    reader.execute("USE GENERATION LATEST")
    try:
        check("Generation 0", 0, 0)
        key = str(uuid4())
        expect(history.publish_retry(key, "adjustment", prepare), 1)

        def duplicate(*_):
            raise AssertionError("publication replayed")

        expect(history.publish_retry(key, "adjustment", duplicate), 1)
        check("Still pinned to 0 after publication and retry", 0, 0)
        reader.execute("USE GENERATION 1")
        check("Generation 1", 25, 1)
    finally:
        reader.execute("RESET PUBLICATION SESSION")
    reader.execute("ALTER SESSION SET USE_CACHED_RESULT=FALSE")
    for model in ("ORDERS", "BY_CATEGORY", "CONTROL_TOTALS"):
        try:
            reader.execute(f"SELECT COUNT(*) FROM {model}").fetchall()
        except lh.Error as exc:
            expect(exc.code, "OBJECT_NOT_FOUND")
        else:
            raise AssertionError(f"{model} still bound after reset")
    with history.write() as db:
        expect(db.execute("SELECT COUNT(*) FROM native_pins").fetchone()[0], 0)
        expect(db.execute("SELECT COUNT(*) FROM history").fetchone()[0], 2)


def run(port, mode):
    def connect():
        return lh.connect(f"http://localhost:{port}", token=admin_token(port))

    with connect() as writer:
        c = writer.cursor()
        for sql in (
            "CREATE WAREHOUSE WH",
            "USE WAREHOUSE WH",
            "CREATE DATABASE GD",
            "CREATE SCHEMA GD.S",
            "USE SCHEMA GD.S",
        ):
            c.execute(sql)
        if mode == "demo-numeric":
            numeric(c)
        elif mode == "demo-generation":
            with connect() as connection:
                reader = connection.cursor()
                for sql in (
                    "USE WAREHOUSE WH",
                    "USE SCHEMA GD.S",
                    "ALTER SESSION SET USE_CACHED_RESULT=FALSE",
                ):
                    reader.execute(sql)
                generation(c, reader)
        else:
            raise ValueError(mode)
    print("PASS", mode, flush=True)


if __name__ == "__main__":
    run(int(sys.argv[1]), sys.argv[2])
