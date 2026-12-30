"""Local oracles for the skewed mart workload. Run with external-reader Python."""

import unittest
from collections import defaultdict
from decimal import Decimal

import duckdb
from stage3i import CATEGORIES
from stage3j_concurrent import expected, summary
from stage3j_load import check, sqls


class WorkloadTest(unittest.TestCase):
    def test_join_equivalence(self):
        with duckdb.connect() as db:
            for n in (1000, 1400, 5100, 20000):
                db.execute(
                    f"CREATE OR REPLACE TABLE mart_sales AS SELECT i AS id,i%7+1 AS units FROM range({n}) t(i)"
                )
                for label, sql in sqls(n).items():
                    rows = db.execute(sql).fetchall()
                    check(label, n, rows)
                    with self.assertRaises(AssertionError):
                        check(label, n, rows[:-1])

    def test_skew_is_not_just_a_row_count(self):
        with self.assertRaises(AssertionError):
            check("skew", 1000, [(11, 1000, 9)])
        with self.assertRaises(AssertionError):
            check("cardinality", 1000, [(50, 1000, 19, 21)])

    def test_two_file_update(self):
        for n in (1000, 5000, 12300):
            data = defaultdict(lambda: (0, Decimal(0)))
            for i in range(n):
                category = CATEGORIES[i % 5]
                count, total = data[category]
                data[category] = (
                    count + 1,
                    total + Decimal(i % 997 + 1) / 100 + (3 if i in (1, n - 2) else 0),
                )
            self.assertEqual(expected(n, 3), data)
            self.assertNotEqual(expected(n, 2), data)

    def test_nearest_rank(self):
        self.assertEqual(summary(list(range(20, 0, -1))), [20, 10.5, 19])
