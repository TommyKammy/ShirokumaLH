"""Run with the same PYTHONPATH and packages as stage3f-native.sh."""
from collections import Counter
from decimal import Decimal
import unittest
from unittest.mock import Mock

import shirokumalh as lh
from stage3f_contention import update, validate_read
from stage3f_million import CATEGORIES


class ContentionTests(unittest.TestCase):
    def test_only_whole_successful_updates_are_visible(self):
        initial = {label: (1, Decimal(10)) for label in CATEGORIES}
        deltas = {"a": Counter({0: 100, 1: 100}), "b": Counter({0: 700, 1: 700})}

        def check(a, b, left, right):
            sample = dict(a=a, b=b)
            observed = initial.copy()
            observed[CATEGORIES[0]] = 1, Decimal(10+left)
            observed[CATEGORIES[1]] = 1, Decimal(10+right)
            validate_read(initial, Counter(), deltas, sample, observed)
            return sample["seen"]

        for n, state in [(0, "before"), (1, "before+a"), (7, "before+b"), (8, "before+a+b")]:
            self.assertEqual(check("ok", "ok", n, n), state)
        for args in [("ok", "ok", 1, 7), ("ok", "pending_fence", 8, 8),
                     ("COMMIT_CONFLICT", "ok", 1, 1), ("pending_fence", "pending_fence", 0, 0)]:
            with self.assertRaises(AssertionError):
                check(*args)

    def test_do_not_hide_unknown_outcomes(self):
        cur = Mock()
        for code, state, message, expected in [
            ("COMMIT_CONFLICT", "40001", "", "COMMIT_CONFLICT"),
            ("CATALOG_VERSION_CHANGED", "40001", "", "CATALOG_VERSION_CHANGED"),
            ("OPERATION_OUTCOME_UNKNOWN", "40003",
             "A pending commit on this table requires reconciliation.", "pending_fence"),
        ]:
            cur.execute.side_effect = lh.Error(message, code=code, sqlstate=state)
            self.assertEqual(update(cur, (1, 2), 1), expected)
        cur.execute.side_effect = lh.Error("unconfirmed", code="OPERATION_OUTCOME_UNKNOWN", sqlstate="40003")
        with self.assertRaises(lh.Error):
            update(cur, (1, 2), 1)


if __name__ == "__main__":
    unittest.main()
