"""Local-only schema evolution, time travel and independent historical clones."""

import sys
from datetime import datetime, timezone
from decimal import Decimal

import pyarrow as pa
import shirokumalh as lh
from stage3f_restart import admin_token


def check(c, source, columns, rows):
    c.execute(f"SELECT * FROM {source} ORDER BY id")
    names = [v[0].upper() for v in c.description]
    got = c.fetchall()
    assert names == columns and got == rows, (source, names, got, columns, rows)


def run(port):
    if not __debug__:
        raise RuntimeError("Assertions required")
    with lh.connect(f"http://localhost:{port}", token=admin_token(port)) as conn:
        c = conn.cursor()
        for sql in (
            "CREATE WAREHOUSE hw",
            "USE WAREHOUSE hw",
            "CREATE DATABASE hd",
            "CREATE SCHEMA hd.s",
            "USE SCHEMA hd.s",
            "CREATE TABLE ledger (id BIGINT, label VARCHAR, amount NUMBER(12,2))",
            "INSERT INTO ledger VALUES (1,'original',12.34)",
        ):
            c.execute(sql)
        seed = c.query_id
        c.execute("ALTER TABLE ledger RENAME COLUMN label TO title")
        renamed_at = datetime.now(timezone.utc).isoformat(timespec="milliseconds")
        check(
            c,
            "ledger AT(OFFSET => 0)",
            ["ID", "TITLE", "AMOUNT"],
            [(1, "original", Decimal("12.34"))],
        )
        c.execute("ALTER TABLE ledger ALTER COLUMN amount SET DATA TYPE NUMBER(38,2)")
        c.execute(f"SELECT amount FROM ledger AT(STATEMENT => '{seed}')")
        amounts = c.fetch_arrow_table()
        assert amounts.schema.types == [pa.decimal128(38, 2)], amounts.schema
        assert amounts.column(0).to_pylist() == [Decimal("12.34")]
        try:
            c.execute(
                "ALTER TABLE ledger ALTER COLUMN amount SET DATA TYPE NUMBER(8,2)"
            )
        except lh.Error as exc:
            assert exc.code == "INVALID_PARAMETER_VALUE", exc
        else:
            raise AssertionError("unexpected precision narrowing")
        c.execute("ALTER TABLE ledger ADD COLUMN label BIGINT")
        c.execute("ALTER TABLE ledger DROP COLUMN amount")
        check(
            c,
            f"ledger AT(STATEMENT => '{seed}')",
            ["ID", "TITLE", "LABEL"],
            [(1, "original", None)],
        )
        c.execute("ALTER TABLE ledger ADD COLUMN amount VARCHAR")
        c.execute("INSERT INTO ledger VALUES (2,'second',7,'new')")
        inserted = c.query_id
        c.execute("ALTER TABLE ledger COMPACT")
        compact = c.query_id
        c.execute("UPDATE ledger SET title='changed' WHERE id=1")
        old = f"ledger AT(STATEMENT => '{seed}')"
        at = f"ledger AT(STATEMENT => '{compact}')"
        cols = ["ID", "TITLE", "LABEL", "AMOUNT"]
        first = [(1, "original", None, None)]
        both = first + [(2, "second", 7, "new")]
        check(c, "ledger", cols, [(1, "changed", None, None), both[1]])
        check(c, old, cols, first)
        assert c.execute(f"SELECT amount FROM {old}").fetchall() == [(None,)]
        check(c, f"ledger BEFORE(STATEMENT => '{seed}')", cols, [])
        check(c, f"ledger BEFORE(STATEMENT => '{inserted}')", cols, first)
        check(c, f"ledger AT(STATEMENT => '{inserted}')", cols, both)
        check(c, f"ledger BEFORE(STATEMENT => '{compact}')", cols, both)
        check(c, at, cols, both)
        assert c.execute(
            f"SELECT title FROM {old} WHERE title='original' AND amount IS NULL"
        ).fetchall() == [("original",)]
        print("OK current projection and compact history", flush=True)
        c.execute(f"CREATE TABLE original_copy CLONE {old}")
        c.execute(f"CREATE TABLE compact_copy CLONE {at}")
        original = ["ID", "LABEL", "AMOUNT"]
        check(c, "original_copy", original, [(1, "original", Decimal("12.34"))])
        check(c, "compact_copy", cols, both)
        c.execute("UPDATE original_copy SET amount=amount+1 WHERE id=1")
        c.execute("DELETE FROM compact_copy WHERE id=2")
        c.execute("ALTER TABLE ledger COMPACT")
        check(c, "original_copy", original, [(1, "original", Decimal("13.34"))])
        check(c, "compact_copy", cols, first)
        check(c, "ledger", cols, [(1, "changed", None, None), both[1]])
        check(c, old, cols, first)
        check(c, at, cols, both)
        instant = f"ledger AT(TIMESTAMP => '{renamed_at}'::TIMESTAMP_LTZ)"
        check(c, instant, cols, first)
        c.execute(f"CREATE TABLE rename_copy CLONE {instant}")
        check(
            c,
            "rename_copy",
            ["ID", "TITLE", "AMOUNT"],
            [(1, "original", Decimal("12.34"))],
        )
        c.execute("SELECT amount FROM rename_copy")
        assert c.fetch_arrow_table().schema.types == [pa.decimal128(12, 2)]
        c.execute("ALTER TABLE rename_copy ADD COLUMN label BIGINT")
        c.execute("UPDATE rename_copy SET label=8 WHERE id=1")
        check(
            c,
            "rename_copy",
            ["ID", "TITLE", "AMOUNT", "LABEL"],
            [(1, "original", Decimal("12.34"), 8)],
        )
        check(c, old, cols, first)
        print("OK independent clones", flush=True)
        c.execute(f"CREATE TABLE empty_copy CLONE ledger BEFORE(STATEMENT => '{seed}')")
        check(c, "empty_copy", original, [])
        c.execute(
            f"CREATE TABLE prior_copy CLONE ledger BEFORE(STATEMENT => '{inserted}')"
        )
        check(c, "prior_copy", cols, first)
        c.execute("ALTER TABLE prior_copy ADD COLUMN extra BIGINT")
        c.execute("ALTER TABLE prior_copy COMPACT")
        check(c, "prior_copy", cols + ["EXTRA"], [(*first[0], None)])
        check(c, at, cols, both)
        c.execute("CREATE MASKING POLICY hide AS (v VARCHAR) RETURNS VARCHAR -> '***'")
        c.execute("ALTER TABLE ledger MODIFY COLUMN title SET MASKING POLICY hide")
        assert c.execute(f"SELECT title FROM {old}").fetchall() == [("***",)]
        c.execute("ALTER TABLE ledger MODIFY COLUMN title UNSET MASKING POLICY")
        c.execute("ALTER TABLE ledger MODIFY COLUMN amount SET MASKING POLICY hide")
        try:
            c.execute(f"SELECT id FROM {old}").fetchall()
        except lh.Error as exc:
            assert exc.code == "POLICY_VIOLATION", exc
        else:
            raise AssertionError("policy bound to a different field")
        print("OK empty and pre-ALTER snapshots, policy identity", flush=True)
        c.execute("CREATE TABLE nullable_history (id BIGINT, v BIGINT)")
        c.execute("INSERT INTO nullable_history VALUES (1,NULL),(2,7)")
        old_nulls = f"nullable_history AT(STATEMENT => '{c.query_id}')"
        c.execute("UPDATE nullable_history SET v=9 WHERE id=1")
        c.execute("ALTER TABLE nullable_history ALTER COLUMN v SET NOT NULL")
        for predicate, expected in (("IS NULL", 1), ("IS NOT NULL", 2)):
            actual = c.execute(
                f"SELECT id FROM {old_nulls} WHERE v {predicate}"
            ).fetchall()
            assert actual == [(expected,)], (predicate, actual)
        print("OK nullability after SET NOT NULL", flush=True)


if __name__ == "__main__":
    run(int(sys.argv[1]))
