import os
import unittest
from unittest.mock import Mock, patch

from stage3j_scan import monitor, run, spill


class MeasurementTest(unittest.TestCase):
    def test_unbounded_spill_rejected_before_loading(self):
        with (
            patch.dict(
                os.environ, {"LH_SPILL_CHECK": "1", "LH_FLOW_ROWS": "100000000"}
            ),
            patch("stage3j_scan.stats", return_value={"memory_limit": None}),
            patch("stage3j_scan.load") as load,
            self.assertRaisesRegex(RuntimeError, "SHIROKUMA_MEMORY_LIMIT"),
        ):
            run(1, "1", None, 1)
        load.assert_not_called()

    def test_sample_failure_is_not_ignored(self):
        with (
            patch(
                "stage3j_scan.subprocess.check_output", side_effect=[b"1024", OSError()]
            ),
            self.assertRaises(OSError),
            monitor(os.getpid()),
        ):
            pass

    def test_requires_sorted_rows_spilled_and_released(self):
        cursor = Mock()
        cursor.execute.return_value = cursor
        cursor.query_id = "q"
        empty = {"spill_used": 0, "spill_files": 0, "spill_peak": 0}
        for matches, op, written, peak, used, files in [
            (10, "SortExec", 12, 8, 0, 0),
            (9, "SortExec", 12, 8, 0, 0),
            (10, "RepartitionExec", 12, 8, 0, 0),
            (10, "SortExec", 0, 8, 0, 0),
            (10, "SortExec", 12, 0, 0, 0),
            (10, "SortExec", 12, 8, 1, 0),
            (10, "SortExec", 12, 8, 0, 1),
        ]:
            cursor.fetchone.return_value = (10, matches)
            cursor.fetchall.return_value = [(op, written)]
            final = {"spill_used": used, "spill_files": files, "spill_peak": peak}
            with (
                patch("stage3j_scan.stats", side_effect=[empty, final]),
                patch("builtins.print"),
            ):
                if (
                    matches == 10
                    and op == "SortExec"
                    and written
                    and peak
                    and not used
                    and not files
                ):
                    spill(cursor, 10, 1, os.getpid())
                else:
                    with self.assertRaises(AssertionError):
                        spill(cursor, 10, 1, os.getpid())
