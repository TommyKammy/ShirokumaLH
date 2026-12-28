import json
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import Mock
from uuid import UUID

from stage3f_publish import monthly_transaction, publish, save


class PublicationTest(unittest.TestCase):
    def setUp(self):
        tmp = TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.path = Path(tmp.name) / "state.json"
        save(self.path, {"high": 1})
        self.batch = {"low": 1, "high": 2, "model": "build", "tests": "checks"}
        self.cur = Mock()

    def run_batch(self):
        return publish(self.cur, self.path, self.batch)

    def test_rollback_and_no_reset_after_intent(self):
        with self.assertRaises(ValueError), monthly_transaction(self.cur, self.path):
            raise ValueError("quality check failed")
        self.assertEqual(self.cur.execute.call_count, 2)
        self.assertEqual(
            self.cur.execute.call_args_list[0], self.cur.execute.call_args_list[1]
        )
        self.cur.reset_mock()
        with self.assertRaises(TimeoutError), monthly_transaction(self.cur, self.path):
            save(self.path, {"high": 1, "pending": self.batch})
            raise TimeoutError
        self.assertEqual(self.cur.execute.call_count, 1)
        with self.assertRaises(RuntimeError), monthly_transaction(self.cur, self.path):
            self.fail("pending intent allowed new writes")
        self.assertEqual(self.cur.execute.call_count, 1)

    def test_source_version_advanced_only_after_commit(self):
        self.batch["source"] = "new"
        save(self.path, {"high": 1, "source": "old"})
        self.cur.execute.side_effect = TimeoutError
        with self.assertRaises(TimeoutError):
            self.run_batch()
        state = json.loads(self.path.read_text())
        self.assertEqual(state["source"], "old")
        self.cur.execute.side_effect = None
        self.cur.execute.return_value.fetchall.return_value = [
            (state["operation"], "INSERT OVERWRITE", "COMMITTED")
        ]
        self.assertEqual(self.run_batch()["source"], "new")

    def test_unknown_never_resends(self):
        self.cur.execute.side_effect = TimeoutError
        with self.assertRaises(TimeoutError):
            self.run_batch()
        pending = json.loads(self.path.read_text())
        self.assertEqual(pending["high"], 1)
        op = pending["operation"]
        self.assertEqual(UUID(op).version, 7)
        self.cur.execute.side_effect = None
        for rows in (
            [],
            [(op, "DELETE", "COMMITTED")],
            [(op, "INSERT OVERWRITE", "RUNNING")],
            [(op, "INSERT OVERWRITE", "FAILED")],
            [("other", "INSERT OVERWRITE", "COMMITTED")],
        ):
            self.cur.execute.return_value.fetchall.return_value = rows
            with self.assertRaises(RuntimeError):
                self.run_batch()
        self.cur.execute.return_value.fetchall.return_value = [
            (op, "INSERT OVERWRITE", "COMMITTED")
        ]
        self.assertEqual(self.run_batch()["high"], 2)
        self.assertEqual(self.run_batch()["operation"], op)
        self.assertEqual(
            sum(
                c.args[0].startswith("INSERT") for c in self.cur.execute.call_args_list
            ),
            1,
        )

    def test_gaps_and_different_pending_batch_stop_before_sql(self):
        with self.assertRaises(ValueError):
            publish(self.cur, self.path, dict(self.batch, low=3))
        save(self.path, {"high": 1, "pending": self.batch})
        with self.assertRaises(RuntimeError):
            publish(self.cur, self.path, dict(self.batch, model="another"))
        self.cur.execute.assert_not_called()


if __name__ == "__main__":
    unittest.main()
