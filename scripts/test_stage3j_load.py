"""Local oracles for the skewed mart workload. Run with external-reader Python."""

import unittest
from collections import defaultdict
from decimal import Decimal

import duckdb
from stage3i import CATEGORIES
from stage3j_concurrent import expected, summary
from stage3j_load import check, range_checks, sqls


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

    def test_disjoint_ranges(self):
        with duckdb.connect() as db:
            n = 1200000
            db.execute(
                f"CREATE TABLE mart_sales AS SELECT i AS id,i%7+1 AS units FROM range({n}) t(i)"
            )
            phases = []
            range_checks(db, n, phases.append)
            self.assertEqual(phases, ["full", "narrow", "wide"])
            db.execute("UPDATE mart_sales SET units=0 WHERE id=0")
            with self.assertRaises(AssertionError):
                range_checks(db, n, phases.append)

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

    def test_short_phases_do_not_share_meter_events(self):
        from pathlib import Path
        from tempfile import TemporaryDirectory
        from unittest.mock import patch

        from stage3j_pressure import pressure

        with TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "io.port").write_text("127.0.0.1:1234")
            log = root / "io"
            log.touch()
            with (
                patch("stage3j_pressure.boundary"),
                patch(
                    "stage3j_pressure.stats",
                    return_value={
                        "statements_running": 0,
                        "memory_reserved": 0,
                        "spill_used": 0,
                    },
                ),
                patch(
                    "stage3j_pressure.subprocess.check_output", return_value="1 1024"
                ),
                patch("builtins.print") as output,
                pressure(directory, "123", 1) as mark,
                log.open("a") as stream,
            ):
                mark("one")
                stream.write("data 100 30\n")
                stream.flush()
                mark("two")
                stream.write("data_aborted 21 4\n")
                stream.flush()
            samples = [c.args for c in output.call_args_list if c.args[5]]
            self.assertEqual(
                [(s[2], s[6], s[8]) for s in samples], [("one", 100, 0), ("two", 21, 1)]
            )
