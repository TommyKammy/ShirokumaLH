import unittest
from unittest.mock import Mock

from stage3f_history import changed, extract, latest, totals


class HistoryTests(unittest.TestCase):
    def test_deletion_insert_amount_and_count(self):
        before = {"a": (1, 10), "b": (2, 20), "c": (1, 10), "d": (2, 1)}
        after = {"a": (1, 10), "b": (1, 20), "c": (1, 11), "e": (2, 1)}
        self.assertEqual(changed(before, after), list("bcde"))

    def test_no_change_or_unusable_history(self):
        cur = Mock()
        rows = cur.execute.return_value
        rows.fetchall.return_value = [(3, "same")]
        self.assertEqual(extract(cur, "same", 2), ("same", 0))
        cur.execute.assert_called_once()
        for history in ([], [(3, "a"), (3, "b")]):
            rows.fetchall.return_value = history
            with self.assertRaises(RuntimeError):
                latest(cur)
        with self.assertRaises(ValueError):
            totals(cur, "bad cursor")
