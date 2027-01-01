"""Local publication invariants, including incomplete clone pairs."""

import unittest

import duckdb
from mart_resume import names, pin, verify_pair
from quickstart_dbt import mark_done


class GenerationTests(unittest.TestCase):
    def setUp(self):
        self.db = duckdb.connect()
        self.addCleanup(self.db.close)
        self.db.execute("""
        create table sales(id bigint,category bigint,cents bigint);
        insert into sales values (1,1,5),(2,1,null);
        create table pub_fact_1 as select * from sales;
        create table pub_summary_1 as select 1 category,2 n,1 priced,5 total;
        create table mart_done(batch_id bigint);
        create table mart_inbox as select 1 batch_id,1 id,1 category;
        create table mart_stream as select * from sales where false
        """)

    def test_multi_table_pin(self):
        for tables in ((), ("a", "A"), ("a.b",), ("a b",), ("a;",), "sales"):
            with self.assertRaises(ValueError):
                pin(self.db, tables=tables)
        self.assertEqual(
            pin(self.db, tables=("sales", "stock", "returns")),
            ("PUB_SALES_0", "PUB_STOCK_0", "PUB_RETURNS_0"),
        )

    def test_explicit_pin(self):
        for value in (True, -1, 1, 0.0, "0"):
            with self.assertRaises(ValueError):
                pin(self.db, generation=value)
        self.db.execute("insert into mart_done values (1),(2)")
        for value in range(3):
            self.assertEqual(pin(self.db, generation=value), names(value))
        self.db.execute("insert into mart_done values (4)")
        with self.assertRaises(RuntimeError):
            pin(self.db, generation=1)

    def test_pin_survives_cutover(self):
        before = pin(self.db)
        verify_pair(self.db, names(1))
        mark_done(self.db, 1)
        self.assertEqual(before, names(0))
        self.assertEqual(pin(self.db), names(1))

    def test_reject_bad_pair(self):
        for sql in [
            "delete from pub_fact_1 where id=1",
            "insert into pub_fact_1 values (1,1,5)",
            "update pub_fact_1 set cents=0 where id=2",
            "update pub_summary_1 set priced=2",
            "delete from pub_summary_1",
        ]:
            with self.subTest(sql=sql):
                self.db.execute("begin")
                self.db.execute(sql)
                with self.assertRaises(RuntimeError):
                    verify_pair(self.db, names(1))
                self.assertEqual(pin(self.db), names(0))
                self.db.execute("rollback")

    def test_incomplete_pair_is_invisible(self):
        self.db.execute("drop table pub_summary_1")
        with self.assertRaises(duckdb.CatalogException):
            verify_pair(self.db, names(1))
        self.assertEqual(pin(self.db), names(0))

    def test_invalid_generation(self):
        for value in [None, True, -1, "0"]:
            with self.assertRaises(ValueError):
                names(value)
        for values in ["(1),(1)", "(2)", "(null)", "(0)"]:
            self.db.execute("begin")
            self.db.execute(f"insert into mart_done values {values}")
            with self.assertRaises(RuntimeError):
                pin(self.db)
            self.db.execute("rollback")

    def test_retry_prepared_pair_repairs_both_grants(self):
        from mart_resume import freeze

        db = self.db
        grants = []

        class Catalog:
            def execute(self, sql):
                if sql.startswith("SHOW TABLES"):
                    return db.execute(
                        "select 0, upper(table_name) from information_schema.tables"
                    )
                if sql.startswith("GRANT SELECT"):
                    grants.append(sql)
                    return None
                return db.execute(sql)

        freeze(Catalog(), 1)
        self.assertEqual(
            grants,
            [
                "GRANT SELECT ON TABLE GD.S.PUB_FACT_1 TO ROLE BI_READ",
                "GRANT SELECT ON TABLE GD.S.PUB_SUMMARY_1 TO ROLE BI_READ",
            ],
        )
        self.assertEqual(pin(db), names(0))
