"""Generic BI flow test with an ID-only table (covers live profile selection).

The fixture Superset server is real Apache Superset 6.1.0; the SQL API and the
Python client are local fixtures.  This exercises the same ``run_flow`` code
path used by live mode when a synthetic table has no dimension column.
"""

from __future__ import annotations

import os
import sys
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO_ROOT = HERE.parents[2]
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))
STUBS_DIR = HERE / "stubs"
if str(STUBS_DIR) not in sys.path:
    sys.path.insert(0, str(STUBS_DIR))

from fixture_sql_api import CATALOG, SCHEMA, FixtureSqlApi  # noqa: E402
from superset_harness import SupersetFixtureServer  # noqa: E402

import bi_e2e  # noqa: E402


class FlowTests(unittest.TestCase):
    def test_helpers(self) -> None:
        self.assertEqual(
            bi_e2e.split_qualified_name('"LH_DEMO"."PUBLIC"."SALES"'),
            ("LH_DEMO", "PUBLIC", "SALES"),
        )
        self.assertEqual(bi_e2e.split_qualified_name("DB.S.SALES"), ("DB", "S", "SALES"))
        with self.assertRaises(ValueError):
            bi_e2e.split_qualified_name("SALES")
        uri = bi_e2e.build_live_uri("https://127.0.0.1:8443/prefix", ("DB", "SCH", "T"))
        self.assertEqual(
            uri,
            "shirokumalh://127.0.0.1:8443/DB/SCH?protocol=https&token_env=LH_PAT&path=%2Fprefix",
        )
        self.assertNotIn("secret", uri)
        profile = bi_e2e.choose_profile(
            [
                {"name": "ID", "type": "BIGINT"},
                {"name": "REGION", "type": "VARCHAR(16)"},
                {"name": "AMOUNT", "type": "NUMBER(10,2)"},
            ]
        )
        self.assertEqual(profile["id_col"]["name"], "ID")
        self.assertEqual(profile["metric_col"]["name"], "AMOUNT")
        self.assertEqual(profile["group_col"]["name"], "REGION")
        id_only = bi_e2e.choose_profile([{"name": "ID", "type": "BIGINT"}])
        self.assertIsNone(id_only["group_col"])
        self.assertEqual(id_only["metric_col"]["name"], "ID")

    def test_id_only_table_flow_without_browser(self) -> None:
        fixture = FixtureSqlApi().start()
        superset: SupersetFixtureServer | None = None
        try:
            pat = fixture.issue_pat()
            admin_token = fixture.issue_admin_token()
            old_env = os.environ.get("LH_PAT")
            os.environ["LH_PAT"] = pat
            superset = SupersetFixtureServer(bi_python=sys.executable, pat=pat)
            superset.start()
            import shirokumalh as lh_module

            port = fixture._server.server_address[1]
            uri = f"shirokumalh://127.0.0.1:{port}/{CATALOG}/{SCHEMA}?protocol=http"
            result = bi_e2e.run_flow(
                lh_module=lh_module,
                api_url=fixture.url,
                pat=pat,
                admin_token=admin_token,
                table_parts=(CATALOG, SCHEMA, "ONLY_IDS"),
                superset_server=superset,
                evidence_dir=None,
                browser=False,
                fixture=fixture,
                sqlalchemy_uri=uri,
            )
            self.assertEqual(result.before, {"None": ["2", "3"]})
            self.assertEqual(result.after, {"None": ["3", "6"]})
            self.assertEqual(result.fixtures["auth_kinds"], ["admin", "read"])
            self.assertNotIn(pat, superset.read_output())
            if old_env is None:
                os.environ.pop("LH_PAT", None)
            else:
                os.environ["LH_PAT"] = old_env
        finally:
            if superset is not None:
                superset.stop()
            fixture.close()


if __name__ == "__main__":
    unittest.main()
