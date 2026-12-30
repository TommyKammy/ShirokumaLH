"""Monthly routing tests, without dbt or a running warehouse."""

import unittest
from unittest.mock import Mock

from clients.dbt import monthly


class MonthlyTests(unittest.TestCase):
    def test_boundary(self):
        for images, expected in [
            (0, "reuse"),
            (1, "incremental"),
            (99_999, "incremental"),
            (100_000, "rebuild"),
            (10_000_001, "rebuild"),
        ]:
            self.assertEqual(monthly.strategy(images, 10_000_000), expected)
        for images, rows in [(-1, 10), (1, 0)]:
            with self.assertRaises(ValueError):
                monthly.strategy(images, rows)

    def test_no_change_skips_dbt(self):
        cur, build = Mock(), Mock()
        cur.execute.return_value.fetchone.return_value = (0,)
        self.assertEqual(monthly.refresh(cur, 10, build), "reuse")
        build.assert_not_called()

    def test_change_during_read_discards_old_totals(self):
        cur = Mock()
        cur.execute.return_value.fetchone.side_effect = [(False,), (True,)]
        cur.execute.return_value.fetchall.side_effect = [[(1, 10)], [(1, 20)]]
        self.assertEqual(monthly.read(cur), ("raw", [(1, 20)]))
        self.assertEqual(cur.execute.call_args.args, (monthly.RAW,))

    def test_dirty_skips_ledger(self):
        cur = Mock()
        cur.execute.return_value.fetchone.return_value = (True,)
        cur.execute.return_value.fetchall.return_value = [(None, None)]
        self.assertEqual(monthly.read(cur), ("raw", [(None, None)]))
        self.assertEqual(cur.execute.call_count, 2)

    def test_no_stream_count_even_when_hint_stale(self):
        for images, full in [(None, False), (0, False), (9, False), (10, True)]:
            cur, build = Mock(), Mock()
            cur.execute.return_value.fetchone.return_value = (True,)
            monthly.refresh(cur, 1000, build, images=images)
            cur.execute.assert_called_once_with(
                "SELECT SYSTEM$STREAM_HAS_DATA('GD.S.CHANGES')"
            )
            build.assert_called_once_with("ledger", True, full)

    def test_filtered_shapes(self):
        for value in (True, 1.2, "1", 2**63):
            with self.assertRaises(ValueError):
                monthly.queries(sku=value)
        raw, ledger = monthly.queries(start=1, stop=5, sku=0, counts=True, by_sku=True)
        for sql in (raw, ledger):
            self.assertIn("period>=1 AND period<5 AND sku=0", sql)
            self.assertIn("GROUP BY period,sku", sql)
