import unittest
from unittest.mock import Mock

from stage6_ids import checked_id, diagnose, verify_ids
from stage6_io import scan_directory, summarize


class ProfileTest(unittest.TestCase):
    def test_ranges_and_multipart(self):
        report = summarize(
            [
                "data GET d:a 12 206",
                "data GET d:a 9 206",
                "data PUT d:b 32 200",
                "data PUT d:b 4 200",
            ],
            "stream span groups=1/4 columns=2/3\nstream span groups=1/4 columns=2/3\nstream indexed files=1",
            "d",
        )
        self.assertEqual(report["data_GET"], {"files": 1, "bytes": 21, "requests": 2})
        self.assertEqual(report["data_PUT"], {"files": 1, "bytes": 36, "requests": 2})
        self.assertEqual(report["span_groups"], [2, 8])
        self.assertEqual(report["routes"], ["indexed:verified_positions"])

    def test_concurrent_flush(self):
        lines = ["data GET d:a 12 206", "data GET d:b 9 206", "data PUT audit:c 4 200"]
        directory = scan_directory(lines, 2)
        report = summarize(lines, "", directory)
        self.assertNotIn("data_PUT", report)
        self.assertEqual(report["other_data_PUT"]["bytes"], 4)
        with self.assertRaises(ValueError):
            scan_directory(lines + ["data GET e:x 3 200", "data GET e:y 3 200"], 2)

    def test_missing_and_failed(self):
        self.assertEqual(summarize([], "", "d"), {})
        for line in [
            "data_error GET a 0 503",
            "metadata_aborted PUT a 1 200",
            "data GET d:a 10 404",
        ]:
            with self.assertRaises(ValueError):
                summarize([line], "", "d")

    def test_fallback(self):
        for reason, marker in [
            ("depth_limit", "depth_exceeded=true"),
            ("range_budget", "paired=true"),
            ("no_usable_index", "depth_exceeded=false"),
        ]:
            report = summarize([], "stream full snapshots=3 " + marker, "d")
            self.assertEqual(report, {"routes": ["full:" + reason]})

    def test_visible_metrics(self):
        c = Mock()
        c.execute.return_value.fetchall.return_value = [
            (
                "q",
                '{"nodes":[{"op":"SortExec","spill_bytes":0}],"edge":{"source":"engine"}}',
            )
        ]
        info = diagnose(c, "q")
        self.assertEqual(info["operators"], [{"op": "SortExec", "spill_bytes": 0}])
        c.execute.return_value.fetchall.return_value = [("q", None)]
        self.assertIsNone(diagnose(c, "q")["edge"])

        c.execute.return_value.fetchall.return_value = [("q", '{"nodes":null}')]
        self.assertEqual(diagnose(c, "q")["operators"], [])

    def test_invalid_operator_id(self):
        for raw in ("x'", " ", None, "a" * 129):
            with self.assertRaises(ValueError):
                checked_id(raw)

    def test_history_mismatch(self):
        c = Mock()
        c.execute.return_value.fetchall.return_value = [("different",)]
        for ids in [[], ["same", "same"], ["'"], ["actual"]]:
            with self.assertRaises(ValueError):
                verify_ids(c, "test", ids)


if __name__ == "__main__":
    unittest.main()
