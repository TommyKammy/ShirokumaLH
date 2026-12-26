"""Real-package checks for the JupySQL and IPython SQL client paths.

Install the local package first, then run with the SQL-client environment
(JupySQL 0.11.1 + IPython 9.x + SQLAlchemy 1.4 + pyarrow; no pytest required):

    uv pip install --python "$SQL_PYTHON" --no-deps --no-build-isolation --offline clients/bi
    "$SQL_PYTHON" clients/bi/tests/test_sql_clients.py -v
"""

from __future__ import annotations

import contextlib
import io
import os
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))
STUBS_DIR = HERE / "stubs"
if str(STUBS_DIR) not in sys.path:
    sys.path.insert(0, str(STUBS_DIR))


class SqlClientTests(unittest.TestCase):
    def setUp(self) -> None:
        os.environ.setdefault("IPYTHONDIR", tempfile.mkdtemp(prefix="lh-bi-ipython-"))
        from fixture_sql_api import FixtureSqlApi

        self.fixture = FixtureSqlApi().start()
        self.pat = self.fixture.issue_pat()
        self.admin_token = self.fixture.issue_admin_token()
        self._old_pat = os.environ.get("LH_PAT")
        os.environ["LH_PAT"] = self.pat
        port = self.fixture._server.server_address[1]
        self.url = f"shirokumalh://127.0.0.1:{port}/LH_DEMO/PUBLIC?protocol=http"

    def tearDown(self) -> None:
        if self._old_pat is None:
            os.environ.pop("LH_PAT", None)
        else:
            os.environ["LH_PAT"] = self._old_pat
        self.fixture.close()

    def _insert_west_25(self) -> None:
        import shirokumalh as lh

        connection = lh.connect(self.fixture.url, token=self.admin_token)
        try:
            cursor = connection.cursor().execute(
                'INSERT INTO "LH_DEMO"."PUBLIC"."SALES" ("ID", "REGION", "AMOUNT") VALUES (4, \'WEST\', 25)'
            )
            self.assertTrue(cursor.query_id)
            cursor.fetch_arrow_table()
        finally:
            connection.close()

    def test_jupysql_magic_aggregate_and_refetch_after_update(self) -> None:
        from IPython.core.interactiveshell import InteractiveShell

        import sql as jupysql  # actual JupySQL package (top-level module name is ``sql``)

        self.assertEqual(jupysql.__version__, "0.11.1")
        shell = InteractiveShell.instance()
        captured = io.StringIO()
        with contextlib.redirect_stdout(captured), contextlib.redirect_stderr(captured):
            shell.run_line_magic("load_ext", "sql")
            shell.run_line_magic("sql", self.url)
            first = shell.run_cell(
                'q1 = %sql SELECT REGION, COUNT(*) AS cnt, SUM(AMOUNT) AS total '
                'FROM LH_DEMO.PUBLIC.SALES GROUP BY REGION ORDER BY REGION'
            )
        self.assertTrue(first.success, first.error_in_exec)
        self.assertNotIn(self.pat, captured.getvalue())
        first_text = str(shell.user_ns["q1"])
        self.assertIn("EAST", first_text)
        self.assertIn("WEST", first_text)
        self.assertIn("|   30", first_text)
        self.assertIn("|   5", first_text)

        self._insert_west_25()
        captured2 = io.StringIO()
        with contextlib.redirect_stdout(captured2), contextlib.redirect_stderr(captured2):
            second = shell.run_cell(
                'q2 = %sql SELECT REGION, COUNT(*) AS cnt, SUM(AMOUNT) AS total '
                'FROM LH_DEMO.PUBLIC.SALES GROUP BY REGION ORDER BY REGION'
            )
        self.assertTrue(second.success, second.error_in_exec)
        self.assertNotIn(self.pat, captured2.getvalue())
        second_text = str(shell.user_ns["q2"])
        # After insertion WEST has count 2 and total 30.
        rows = [line for line in second_text.splitlines() if "WEST" in line]
        self.assertTrue(rows, second_text)
        self.assertIn("2", rows[0])
        self.assertIn("30", rows[0])
        self.assertNotIn("|   5", second_text)

    def test_ipython_direct_sqlalchemy_aggregate_and_refetch(self) -> None:
        from IPython.core.interactiveshell import InteractiveShell

        shell = InteractiveShell.instance()
        captured = io.StringIO()
        code = (
            "from sqlalchemy import create_engine, text\n"
            f"eng = create_engine({self.url!r})\n"
            "with eng.connect() as con:\n"
            "    rows1 = con.execute(text('SELECT REGION, COUNT(*) AS cnt, SUM(AMOUNT) AS total "
            "FROM LH_DEMO.PUBLIC.SALES GROUP BY REGION ORDER BY REGION')).fetchall()\n"
            "eng.dispose()\n"
        )
        with contextlib.redirect_stdout(captured), contextlib.redirect_stderr(captured):
            first = shell.run_cell(code)
        self.assertTrue(first.success, first.error_in_exec)
        self.assertNotIn(self.pat, captured.getvalue())
        self.assertEqual(shell.user_ns["rows1"], [("EAST", 2, 30), ("WEST", 1, 5)])

        self._insert_west_25()
        captured2 = io.StringIO()
        code2 = (
            f"eng2 = create_engine({self.url!r})\n"
            "with eng2.connect() as con:\n"
            "    rows2 = con.execute(text('SELECT REGION, COUNT(*) AS cnt, SUM(AMOUNT) AS total "
            "FROM LH_DEMO.PUBLIC.SALES GROUP BY REGION ORDER BY REGION')).fetchall()\n"
            "eng2.dispose()\n"
        )
        with contextlib.redirect_stdout(captured2), contextlib.redirect_stderr(captured2):
            second = shell.run_cell(code2)
        self.assertTrue(second.success, second.error_in_exec)
        self.assertNotIn(self.pat, captured2.getvalue())
        self.assertEqual(shell.user_ns["rows2"], [("EAST", 2, 30), ("WEST", 2, 30)])

    def test_versions_are_real_packages(self) -> None:
        import IPython
        import sqlalchemy as sa

        self.assertEqual(sa.__version__, "1.4.54")
        self.assertTrue(IPython.__version__.startswith("9."))


if __name__ == "__main__":
    unittest.main()
