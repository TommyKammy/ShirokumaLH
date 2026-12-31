"""Offline contract tests for the Quickstart publication and chart checks."""

import json
import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock

from quickstart_bi import fetch, measure, save


class DashboardTest(unittest.TestCase):
    def test_summary_counts_source_rows(self):
        api = Mock()
        api.create_database.return_value = {"id": 1}
        api.request.return_value = {"id": 2}
        api.create_chart.side_effect = [3, 4]
        api.get_chart.return_value = {"uuid": "demo"}
        api.create_dataset.side_effect = [
            {
                "id": i,
                "data": {
                    "columns": [
                        {"column_name": key, "type": "BIGINT"} for key in fields
                    ]
                },
            }
            for i, fields in enumerate(
                (("CATEGORY", "CENTS"), ("CATEGORY", "N", "TOTAL")), 1
            )
        ]
        self.assertEqual(save(api, "http://localhost:1234", "sales"), (2, [3, 4]))
        _, _, params, ctx = api.create_chart.call_args.args
        self.assertEqual(params["metrics"], ctx["queries"][0]["metrics"])
        self.assertEqual(
            [(m["aggregate"], m["column"]["column_name"]) for m in params["metrics"]],
            [("SUM", "N"), ("SUM", "TOTAL")],
        )

    def test_reject_cached_or_ignored_filter(self):
        api = Mock()
        api.get_chart.return_value = {"query_context": "{}"}
        for cached, query in [(True, "CATEGORY < 1111"), (False, "SELECT 1")]:
            api.post_chart_data.return_value = {
                "is_cached": cached,
                "query": query,
                "data": [],
            }
            with self.assertRaises(ValueError):
                fetch(api, 1, 1111)

    def test_reject_partial_or_reverted_snapshot(self):
        old = [[1, 4, 200], [2, 3, 150]]
        new = [[1, 3, 180], [2, 4, 170]]
        for sequence in ([[old[0], new[1]]], [old, new, old]):
            with tempfile.TemporaryDirectory() as folder:
                tmp = Path(folder)
                (tmp / "expected.json").write_text(json.dumps([old, new]))
                api = Mock()
                api.get_chart.return_value = {"query_context": "{}"}
                api.post_chart_data.return_value = {
                    "data": [
                        dict(zip(("CATEGORY", "count", "cents"), r, strict=True))
                        for r in old
                    ]
                }
                cur = Mock()
                cur.execute.return_value.fetchall.side_effect = sequence
                with self.assertRaises(ValueError):
                    measure(api, api, [1, 2], cur, tmp)


if __name__ == "__main__":
    unittest.main()
