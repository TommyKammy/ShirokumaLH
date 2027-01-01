import unittest

import duckdb
from quality_report import check_sql, graph, projection, run_checks


class Checks(unittest.TestCase):
    def test_graph(self):
        nodes = projection("D.S.V", "VIEW", "SELECT a+b AS c FROM D.S.T", "abc")
        self.assertEqual(
            graph(nodes, ["D.S.T.A", "D.S.T.B"])["D.S.V.C"], {"D.S.T.A", "D.S.T.B"}
        )
        for sql in [
            "SELECT * FROM D.S.T",
            "SELECT a FROM D.S.T JOIN x USING(a)",
            'SELECT "a" FROM D.S.T',
            "SELECT a FROM D.S.T;SELECT b FROM D.S.T",
        ]:
            with self.assertRaises(ValueError):
                projection("D.S.V", "VIEW", sql, "x")
        with self.assertRaises(ValueError):
            graph(nodes, [])

    def test_missing_reference_rejected_before_execution(self):
        with self.assertRaisesRegex(ValueError, "unregistered"):
            run_checks(
                None,
                ["D.S.T.A"],
                [],
                [
                    {
                        "table": "D.S.T",
                        "key": "A",
                        "column": "A",
                        "kind": "reference",
                        "reference": "D.S.P.A",
                    }
                ],
            )

    def test_nulls(self):
        with duckdb.connect() as db:
            db.execute("CREATE TABLE t(i INT,x INT)")
            db.execute("INSERT INTO t VALUES(1,NULL),(2,NULL),(3,1),(4,2)")
            db.execute("CREATE TABLE p AS SELECT 1 AS x")
            for kind, options, expected in [
                ("unique", {}, []),
                ("required", {}, [(1, None, 2), (2, None, 2)]),
                ("range", {"bounds": [1, 2]}, []),
                ("reference", {"reference": "MEMORY.MAIN.P.X"}, [(4, 2, 1)]),
            ]:
                self.assertEqual(
                    db.execute(
                        check_sql("MEMORY.MAIN.T", "I", "X", kind, **options)
                    ).fetchall(),
                    expected,
                )

    def test_sample(self):
        with duckdb.connect() as db:
            db.execute("CREATE TABLE t AS SELECT i, i%2 AS x FROM range(42) r(i)")
            rows = db.execute(check_sql("MEMORY.MAIN.T", "I", "X", "unique")).fetchall()
            self.assertEqual(rows, [(i, i % 2, 42) for i in range(20)])
        with self.assertRaises(ValueError):
            check_sql("D.S.T", "I", "X;", "required")


if __name__ == "__main__":
    unittest.main()
