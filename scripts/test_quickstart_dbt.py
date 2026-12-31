"""Offline negative checks for the three singular tests and equivalence guard."""

import unittest

import duckdb
from quickstart_dbt import (
    ROOT,
    TESTS,
    batch_state,
    changed_keys,
    mark_done,
    next_batch,
    snapshot,
)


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

    def test_move_and_repeat(self):
        self.db.execute("""create table mart_inbox(batch_id bigint,id bigint,category bigint);
         insert into mart_inbox values (1,10,2),(1,10,5),(1,10,2),(2,3,4)""")
        self.assertEqual(changed_keys(self.db, 1), {"ids": [10], "categories": [2, 5]})
        self.assertEqual(changed_keys(self.db, 2), {"ids": [3], "categories": [4]})
        with self.assertRaises(ValueError):
            changed_keys(self.db, 3)

    def test_missing_key(self):
        self.db.execute("""create table mart_inbox(batch_id bigint,id bigint,category bigint);
         insert into mart_inbox values (1,10,null)""")
        with self.assertRaises(ValueError):
            changed_keys(self.db, 1)


class BatchTests(unittest.TestCase):
    def setUp(self):
        self.db = duckdb.connect()
        self.addCleanup(self.db.close)
        self.db.execute("""
            create table mart_inbox(batch_id bigint,id bigint,category bigint);
            create table mart_done(batch_id bigint);
            create table mart_stream(id bigint,category bigint);
            insert into mart_inbox values (1,7,2),(1,7,4),(1,7,4)
        """)

    def test_pending_move_and_acknowledgement_retry(self):
        expected = (1, {"ids": [7], "categories": [2, 4]})
        self.assertEqual(next_batch(self.db), expected)
        self.assertEqual(next_batch(self.db), expected)
        mark_done(self.db, 1)
        mark_done(self.db, 1)
        self.assertEqual(batch_state(self.db), (1, None))
        self.assertIsNone(next_batch(self.db))
        self.db.execute("insert into mart_inbox values (2,8,3)")
        mark_done(self.db, 1)
        self.assertEqual(next_batch(self.db), (2, {"ids": [8], "categories": [3]}))
        with self.assertRaises(RuntimeError):
            mark_done(self.db, 3)

    def test_source_drift_blocks_ack_and_consumption(self):
        self.db.execute("insert into mart_stream values (9,4)")
        with self.assertRaisesRegex(RuntimeError, "Sales changed"):
            next_batch(self.db)
        with self.assertRaisesRegex(RuntimeError, "Sales changed"):
            mark_done(self.db, 1)
        self.assertEqual(batch_state(self.db), (0, 1))
        self.assertEqual(
            self.db.execute("select * from mart_stream").fetchall(), [(9, 4)]
        )

    def test_invalid_histories_fail_closed(self):
        for sql in [
            "insert into mart_done values (2)",
            "insert into mart_done values (1),(1)",
            "insert into mart_inbox values (3,8,4)",
            "insert into mart_inbox values (2,8,4)",
            "insert into mart_done values (null)",
        ]:
            with self.subTest(sql=sql):
                self.db.execute("begin")
                self.db.execute(sql)
                with self.assertRaisesRegex(RuntimeError, "Inconsistent"):
                    next_batch(self.db)
                self.db.execute("rollback")

    def test_lost_completion_response(self):
        db = self.db

        class DropReply:
            def execute(self, sql):
                result = db.execute(sql)
                if sql.startswith("INSERT INTO mart_done"):
                    raise ConnectionError("committed, response lost")
                return result

        with self.assertRaises(ConnectionError):
            mark_done(DropReply(), 1)
        mark_done(db, 1)
        self.assertEqual(db.execute("select * from mart_done").fetchall(), [(1,)])
        self.assertIsNone(next_batch(db))

    def test_fresh_window_and_incomplete_consumption(self):
        db = self.db
        mark_done(db, 1)
        db.execute("insert into mart_stream values (2,5), (2,6)")

        class Stream:
            def __init__(self, copy, consume):
                self.copy, self.consume = copy, consume

            def execute(self, sql):
                if sql.startswith("INSERT INTO mart_inbox"):
                    if self.copy:
                        db.execute(sql)
                    if self.consume:
                        db.execute("delete from mart_stream")
                    return db
                return db.execute(sql)

        for copy in (False, True):
            db.execute("begin")
            with self.assertRaisesRegex(RuntimeError, "Stream window not consumed"):
                next_batch(Stream(copy, False))
            db.execute("rollback")
        self.assertEqual(
            next_batch(Stream(True, True)), (2, {"ids": [2], "categories": [5, 6]})
        )
        self.assertEqual(batch_state(db), (1, 2))

    def test_invalid_acknowledgement(self):
        for value in [0, -1, True, None]:
            with self.subTest(value=value), self.assertRaises(ValueError):
                mark_done(self.db, value)
        mark_done(self.db, 1)
        with self.assertRaises(RuntimeError):
            mark_done(self.db, 2)

    def test_invalid_inbox(self):
        for row in ["null,8,4", "0,8,4", "1,null,4", "1,8,null"]:
            self.db.execute("begin")
            self.db.execute(f"insert into mart_inbox values ({row})")
            with self.assertRaises((ValueError, RuntimeError)):
                mark_done(self.db, 1)
            self.assertEqual(self.db.execute("select * from mart_done").fetchall(), [])
            self.db.execute("rollback")
