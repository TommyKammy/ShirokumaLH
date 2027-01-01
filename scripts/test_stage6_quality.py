import unittest
import duckdb
from quality_report import check_sql, graph, projection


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

    def test_sample(self):
        with duckdb.connect() as db:
            db.execute("CREATE TABLE t AS SELECT i, i%2 AS x FROM range(42) r(i)")
            rows = db.execute(check_sql("MEMORY.MAIN.T", "I", "X", "unique")).fetchall()
            self.assertEqual(rows, [(i, i % 2, 42) for i in range(20)])
        with self.assertRaises(ValueError):
            check_sql("D.S.T", "I", "X;", "required")


if __name__ == "__main__":
    unittest.main()
