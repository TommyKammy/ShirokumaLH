"""Local generation index, read leases, GC retry and writer serialization."""

import tempfile
import unittest
from concurrent.futures import ThreadPoolExecutor
from threading import Barrier
from uuid import uuid4

from mart_generation import Conflict, History, Session, pair


class Tests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.h = History(tmp.name)
        self.op = str(uuid4())
        self.h.publish(-1, self.op, "zero", lambda _: None)

    def test_racing_publishers(self):
        gate = Barrier(8)

        def worker(i):
            op = str(uuid4())
            gate.wait(10)
            try:
                self.h.publish(0, op, str(i), lambda _: None)
                return op
            except Conflict:
                return None

        with ThreadPoolExecutor(8) as pool:
            (winner,) = [v for v in pool.map(worker, range(8)) if v]
        with Session(self.h, None) as s:
            self.assertEqual(s.execute("USE GENERATION LATEST"), 1)
            self.assertEqual(s.tables, pair(winner))

    def test_bind_only_used_relations(self):
        from unittest.mock import Mock

        cursor = Mock()
        with Session(self.h, cursor) as s:
            s.execute("USE GENERATION 0")
            s.execute("SELECT 'SUMMARY' FROM (SELECT * FROM FACT) t")
            sql = cursor.execute.call_args.args[0]
            self.assertIn("PUB_FACT_", sql)
            self.assertNotIn("PUB_SUMMARY_", sql)
            s.execute("SELECT 1")
            cursor.execute.assert_called_with("SELECT 1")

    def test_gc(self):
        with Session(self.h, None) as s:
            s.execute("USE GENERATION 0")
            self.h.publish(0, str(uuid4()), "one", lambda _: None)
            self.assertEqual(self.h.collect(1, self.fail), 0)
            self.assertEqual(s.tables, pair(self.op))
        with self.assertRaises(OSError):
            self.h.collect(1, lambda _: (_ for _ in ()).throw(OSError()))
        with self.assertRaises(ValueError):
            s.execute("USE GENERATION 0")
        dropped = []
        self.assertEqual(History(self.h.root).collect(1, dropped.append), 1)
        self.assertEqual(tuple(dropped), pair(self.op))
        self.assertEqual(self.h.publish(-1, self.op, "zero", self.fail), 0)
        with self.assertRaises(Conflict):
            self.h.publish(-1, self.op, "changed", self.fail)
        with self.assertRaises(ValueError):
            s.execute("SELECT * FROM FACT")

    def test_rollback(self):
        with self.assertRaises(AssertionError):
            self.h.publish(0, str(uuid4()), "bad", self.fail)
        with Session(self.h, None) as s:
            for sql in (
                "USE GENERATION -1",
                "USE GENERATION 1",
                "USE GENERATION 1; DROP TABLE x",
            ):
                with self.assertRaises(ValueError):
                    s.execute(sql)
            self.assertEqual(s.execute("USE GENERATION LATEST"), 0)

    def test_switch_failure_preserves_lease_and_drop_allows_pins(self):
        with Session(self.h, None) as s:
            s.execute("USE GENERATION 0")
            self.h.publish(0, str(uuid4()), "one", lambda _: None)
            with self.assertRaises(ValueError):
                s.execute("USE GENERATION 2")
            self.assertEqual(s.tables, pair(self.op))
            self.assertEqual(self.h.collect(1, self.fail), 0)
            s.execute("USE GENERATION 0")
            self.assertEqual(self.h.collect(1, self.fail), 0)

        def drop(_):
            with Session(self.h, None) as fresh:
                self.assertEqual(fresh.execute("USE GENERATION LATEST"), 1)
                with self.assertRaises(ValueError):
                    fresh.execute("USE GENERATION 0")

        self.assertEqual(self.h.collect(1, drop), 1)

    def test_chart_lifetime(self):
        from mart_generation import protected_charts

        with self.assertRaises(OSError), protected_charts(self.h, 0, pair(self.op)):
            self.h.publish(0, str(uuid4()), "next", lambda _: None)
            self.assertEqual(self.h.collect(1, self.fail), 0)
            raise OSError("interrupted chart")
        self.assertEqual(self.h.collect(1, lambda _: None), 1)

    def test_abandoned(self):
        key = str(uuid4())
        lost = []

        def fail(base, sources, targets):
            lost.extend(targets)
            self.assertEqual(self.h.reap(self.fail), 0)
            raise OSError("interrupted")

        with self.assertRaises(OSError):
            self.h.publish_retry(key, "test", fail)
        dropped = []
        self.assertEqual(self.h.reap(dropped.append), 1)
        self.assertEqual(dropped, lost)
        self.assertEqual(self.h.publish_retry(key, "test", lambda *_: None), 1)
        self.assertEqual(self.h.publish_retry(key, "test", self.fail), 1)
        with self.assertRaises(Conflict):
            self.h.publish_retry(key, "other", self.fail)

    def test_verification_does_not_hold_publication_lock(self):
        def verify(_):
            with Session(self.h, None) as reader:
                self.assertEqual(reader.execute("USE GENERATION LATEST"), 0)
            self.h.publish(0, str(uuid4()), "winner", lambda _: None)

        with self.assertRaises(Conflict):
            self.h.publish(0, str(uuid4()), "loser", verify)

    def test_cleanup_failure_preserves_receipt(self):
        from unittest.mock import patch

        key = str(uuid4())
        with (
            patch.object(self.h, "reap", side_effect=OSError("offline")),
            self.assertLogs("mart_generation", level="ERROR"),
        ):
            g = self.h.publish_retry(key, "input", lambda *_: None, drop=lambda _: None)
        self.assertEqual(g, 1)
        self.assertEqual(self.h.publish_retry(key, "input", self.fail), g)

    def test_custom_models_and_automatic_sweep(self):
        with tempfile.TemporaryDirectory() as root:
            h = History(root, ("orders", "daily", "stock"))
            seen = []

            def failed(_, __, tables):
                seen.extend(tables)
                raise OSError("stopped")

            with self.assertRaises(OSError):
                h.publish_retry(str(uuid4()), "input", failed)
            removed = []
            h = History(root)
            h.publish_retry(str(uuid4()), "next", lambda *_: None, drop=removed.append)
            self.assertEqual(removed, seen)
            with Session(h, None) as s:
                self.assertEqual(s.execute("USE GENERATION 0"), 0)
                self.assertEqual(
                    [name.split("_")[1] for name in s.tables],
                    ["ORDERS", "DAILY", "STOCK"],
                )
            with self.assertRaises(ValueError):
                History(root, ("other",))

    def test_model_validation(self):
        for models in ((), ("a", "A"), ("a.b",), ("a);",), ("1foo",)):
            with tempfile.TemporaryDirectory() as root, self.assertRaises(ValueError):
                History(root, models)
