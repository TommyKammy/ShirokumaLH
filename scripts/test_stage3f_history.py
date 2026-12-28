import unittest
from unittest.mock import Mock

from stage3f_history import changed, extract, latest, totals


class HistoryTests(unittest.TestCase):
    def test_deletion_insert_amount_and_count(self):
        before = {"a": (1, 10), "b": (2, 20), "c": (1, 10), "d": (2, 1)}
        after = {"a": (1, 10), "b": (1, 20), "c": (1, 11), "e": (2, 1)}
        self.assertEqual(changed(before, after), list("bcde"))

    def test_stream_uses_both_images_without_time_travel(self):
        cur = Mock()
        cur.execute.return_value.fetchall.return_value = [(3, "current")]
        cur.execute.return_value.fetchone.side_effect = [(0,), (2,)]
        self.assertEqual(extract(cur, "prior", 2, stream=True), ("current", 2))
        calls = cur.execute.call_args_list
        self.assertEqual(len(calls), 4)
        self.assertEqual(
            calls[1].args[0],
            "INSERT INTO changed_groups SELECT DISTINCT 2, sold_month, category FROM sales_delta",
        )
        self.assertTrue(calls[1].kwargs["operation_id"])
        self.assertIn("COUNT(*) FROM sales_delta", calls[2].args[0])
        cur.execute.return_value.fetchone.side_effect = [(1,)]
        with self.assertRaises(RuntimeError):
            extract(cur, "prior", 2, stream=True)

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

    def test_stream_restart(self):
        import json
        import tempfile
        from pathlib import Path

        with tempfile.TemporaryDirectory() as d:
            path = Path(d) / "intent.json"
            cur = Mock()
            cur.execute.return_value.fetchall.return_value = [(3, "now")]
            cur.execute.return_value.fetchone.side_effect = [
                RuntimeError("stop"),
                (0,),
                (1,),
            ]

            def resume():
                return extract(cur, "prev", 2, stream=True, journal=path)

            with self.assertRaises(RuntimeError):
                resume()
            op = json.loads(path.read_text())["operation"]
            self.assertEqual(resume(), ("now", 1))
            self.assertEqual(resume(), ("now", 1))
            self.assertEqual(
                [
                    c.kwargs["operation_id"]
                    for c in cur.execute.call_args_list
                    if c.kwargs
                ],
                [op, op],
            )
            cur.execute.return_value.fetchall.return_value = [(4, "later")]
            with self.assertRaises(RuntimeError):
                resume()
