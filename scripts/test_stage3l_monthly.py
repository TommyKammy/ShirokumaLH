"""Monthly routing tests, without dbt or a running warehouse."""

import unittest
from unittest.mock import Mock

from clients.dbt import monthly


class MonthlyTests(unittest.TestCase):
    def test_writer_tracks_growth_shrinkage_and_retry(self):
        cur, build = Mock(), Mock()
        cur.execute.return_value.fetchone.return_value = (True,)
        estimate = monthly.WriterEstimate(rows=1000)
        estimate.record("INSERT", 10)
        self.assertEqual(estimate.refresh(cur, build), "incremental")
        estimate.record("DELETE", 10)
        build.side_effect = RuntimeError("interrupted")
        with self.assertRaises(RuntimeError):
            estimate.refresh(cur, build)
        self.assertEqual((estimate.rows, estimate.images), (1000, 10))
        build.side_effect = None
        self.assertEqual(estimate.refresh(cur, build), "rebuild")
        estimate.record("UPDATE", 4)
        self.assertEqual((estimate.rows, estimate.images), (1000, 8))
        estimate.record("DELETE", 1000)
        self.assertEqual(estimate.refresh(cur, build), "rebuild")
        self.assertEqual((estimate.rows, estimate.images), (0, 0))
        with self.assertRaises(ValueError):
            estimate.record("DELETE", 1)

    def test_zero_estimate_defers_to_persistent_stream(self):
        for dirty in (False, True):
            cur, build = Mock(), Mock()
            cur.execute.return_value.fetchone.return_value = (dirty,)
            mode = monthly.WriterEstimate(rows=1000).refresh(cur, build)
            cur.execute.assert_called_once_with(
                "SELECT SYSTEM$STREAM_HAS_DATA('GD.S.CHANGES')"
            )
            if dirty:
                self.assertEqual(mode, "incremental")
                build.assert_called_once_with("ledger", True, False)
            else:
                self.assertEqual(mode, "reuse")
                build.assert_not_called()

    def test_explain_threshold_and_stream_override(self):
        for images, pending, mode, reason, effective in [
            (11, False, "reuse", "STREAM_CLEAN", 0),
            (None, True, "incremental", "STREAM_DIRTY_ASSUME_ONE", 1),
            (0, True, "incremental", "STREAM_DIRTY_ASSUME_ONE", 1),
            (10, True, "incremental", "BELOW_ONE_PERCENT", 10),
            (11, True, "rebuild", "AT_OR_ABOVE_ONE_PERCENT", 11),
        ]:
            decision = monthly.explain_refresh(1001, images, pending=pending)
            self.assertEqual(
                decision,
                monthly.RefreshDecision(mode, reason, 1001, images, effective, 11),
            )

    def test_negative_hint_is_rejected(self):
        with self.assertRaises(ValueError):
            monthly.explain_refresh(1001, -1, pending=True)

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
