"""Offline negative checks for the three singular tests and equivalence guard."""

import unittest

import duckdb
from quickstart_dbt import ROOT, TESTS, snapshot


class MartTests(unittest.TestCase):
    def setUp(self):
        self.db = duckdb.connect()
        self.addCleanup(self.db.close)
        self.db.execute("""
            create table sales(id bigint, category bigint, cents bigint);
            insert into sales values (1,1,200),(2,1,null);
            create table fact as select * from sales;
            create table by_category as select 1 as category,2 as n,1 as priced,200 as total
        """)

    def failures(self):
        failed = set()
        for name in TESTS:
            sql = (ROOT / "samples/quickstart/dbt/tests" / (name + ".sql")).read_text()
            for table in ("fact", "by_category"):
                sql = sql.replace("{{ ref('" + table + "').identifier }}", table)
            if self.db.execute(sql).fetchall():
                failed.add(name)
        return failed

    def test_nullable_amounts(self):
        self.assertFalse(self.failures())
        snapshot(self.db, self.db, "valid")

    def test_duplicate(self):
        self.db.execute("insert into fact values (1,1,200)")
        self.assertEqual(self.failures(), {"fact_keys", "reconcile"})

    def test_invalid_count(self):
        self.db.execute("update by_category set priced=3")
        self.assertEqual(self.failures(), {"category_counts", "reconcile"})

    def test_changed_null_without_count_change(self):
        self.db.execute("update fact set cents=0 where cents is null")
        with self.assertRaisesRegex(RuntimeError, "mismatch"):
            snapshot(self.db, self.db, "NULL drift")

    def test_total_drift(self):
        self.db.execute("update by_category set total=201")
        self.assertEqual(self.failures(), {"reconcile"})
        with self.assertRaisesRegex(RuntimeError, "mismatch"):
            snapshot(self.db, self.db, "wrong total")
