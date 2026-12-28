"""Run with the same PYTHONPATH and packages as stage3f-native.sh."""
from collections import Counter
import unittest
from unittest.mock import Mock

import shirokumalh as lh
from stage3f_contention import update, validate_read
from stage3f_dashboard import reference


class ContentionTests(unittest.TestCase):
    def test_only_whole_successful_updates_are_visible(self):
        count = 1200
        initial = reference(0, count)[1]
        deltas = {"a": Counter({0: 100, 1: 100}), "b": Counter({0: 700, 1: 700})}

        def check(chart, python, corrupt=False, other=None):
            sample = dict(a="ok", b="ok")
            observed = reference(0, count, chart)[1]
            expected = reference(0, count, python)[0]
            rows = [(m, c, *v, m.year*100+m.month) for (m, c), v in expected.items()]
            if corrupt:
                rows[0] = (*rows[0][:-2], 999, rows[0][-1])
            validate_read(initial, Counter(), deltas, sample, observed, reference(0, count, other)[1], rows, count)
            return sample["seen"], sample["python_seen"]

        a, b = deltas.values()
        mixed = Counter({0: 100, 1: 700})
        self.assertEqual(check({}, a), ("before", "before+a"))
        self.assertEqual(check(b, a+b), ("before+b", "before+a+b"))
        partial = Counter({0: 100})
        for args in [(partial, {}), ({}, partial), ({}, {}, False, partial),
                     (a, {}, False, b), (b, {}, False, mixed), (mixed, a), (a, mixed), (a, b), (b, a), (a, a, True)]:
            with self.assertRaises(AssertionError):
                check(*args)

    def test_no_benchmark_resubmission(self):
        for code, state in [("COMMIT_CONFLICT", "40001"), ("CATALOG_VERSION_CHANGED", "40001"),
                            ("OPERATION_OUTCOME_UNKNOWN", "40003")]:
            cur = Mock()
            cur.execute.side_effect = lh.Error("unconfirmed", code=code, sqlstate=state)
            with self.assertRaises(lh.Error):
                update(cur, (1, 2), 1)
            cur.execute.assert_called_once()


if __name__ == "__main__":
    unittest.main()
