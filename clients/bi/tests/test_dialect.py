"""Regression tests for the SQLAlchemy 1.4 dialect and DB-API adapter.

Install the local package first (regular PEP 517 wheel, no external fetch), then
run with the Superset environment (SQLAlchemy 1.4 + pyarrow; no pytest needed):

    uv pip install --python "$BI_PYTHON" --no-deps --no-build-isolation --offline clients/bi
    "$BI_PYTHON" clients/bi/tests/test_dialect.py -v
"""

from __future__ import annotations

import datetime as dt
import decimal
import importlib.metadata
import os
import sys
import types
import unittest
from pathlib import Path
from unittest.mock import patch

HERE = Path(__file__).resolve().parent
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))
STUBS_DIR = HERE / "stubs"
if str(STUBS_DIR) not in sys.path:
    sys.path.insert(0, str(STUBS_DIR))

import pyarrow as pa  # noqa: E402
import sqlalchemy as sa  # noqa: E402
from sqlalchemy.exc import ArgumentError, NoSuchTableError, OperationalError  # noqa: E402

from fixture_sql_api import CATALOG, SCHEMA, FixtureSqlApi  # noqa: E402
from shirokumalh_bi import dbapi  # noqa: E402
from shirokumalh_bi.dialect import ShirokumaDialect, _parse_logical_type  # noqa: E402


class DialectTests(unittest.TestCase):
    def test_offset_timestamp_metadata_and_rows(self) -> None:
        for width in (pa.int16(), pa.int32()):
            dtype = pa.struct([("__lh_utc_us", pa.timestamp("us", tz="UTC")),
                               ("__lh_offset_minutes", width)])
            table = pa.table({"z": pa.array([(-1, 330), None, (1, -210)], type=dtype)})
            self.assertEqual(dbapi._description_from_table(table)[0][1], "TIMESTAMP_TZ")
            rows = dbapi._rows_from_table(table)
            self.assertEqual(rows[0][0].isoformat(), "1970-01-01T05:29:59.999999+05:30")
            self.assertEqual(rows[1], (None,))
            self.assertEqual(rows[2][0].isoformat(), "1969-12-31T20:30:00.000001-03:30")
            inner = pa.struct([("key", pa.int32()), ("ts", pa.list_(dtype))])
            nested = pa.table({"events": pa.array([[{"key": 7, "ts": [(1, -210), None]}], None, []], type=pa.list_(inner))})
            decoded = list(dbapi._rows_from_table(nested))
            assert decoded[0][0][0]["key"] == 7
            assert decoded[0][0][0]["ts"][0].isoformat() == "1969-12-31T20:30:00.000001-03:30"
            assert decoded[0][0][0]["ts"][1] is None
            assert decoded[1:] == [(None,), ([],)]

    def test_superset_temporal_literals(self) -> None:
        from datetime import datetime
        from importlib.util import find_spec

        if find_spec("superset") is None:
            self.skipTest("Superset environment required")
        from shirokumalh_bi.superset_engine import ShirokumaLHDBEngineSpec as spec

        stamp = datetime.fromisoformat("2024-03-01T00:30:00.123456+05:45")
        self.assertEqual(spec.convert_dttm("TIMESTAMP_NTZ(6)", stamp),
                         "TIMESTAMP '2024-02-29 18:45:00.123456'")
        self.assertEqual(spec.convert_dttm("DATE", datetime(2024, 2, 29)), "DATE '2024-02-29'")
        self.assertIsNone(spec.convert_dttm("VARCHAR", stamp))

    def test_installed_entry_points_load_dialect_and_superset_spec(self) -> None:
        self.assertEqual(importlib.metadata.version("shirokumalh-bi"), "0.1.0")
        eps = importlib.metadata.entry_points()
        dialect_eps = {
            ep.name: ep.value
            for ep in eps.select(group="sqlalchemy.dialects")
            if ep.value.startswith("shirokumalh_bi.")
        }
        self.assertEqual(
            dialect_eps,
            {
                "shirokumalh": "shirokumalh_bi.dialect:ShirokumaDialect",
                "shirokumalh.pat": "shirokumalh_bi.dialect:ShirokumaDialect",
            },
        )
        superset_eps = {
            ep.name: ep.value
            for ep in eps.select(group="superset.db_engine_specs")
            if ep.value.startswith("shirokumalh_bi.")
        }
        self.assertEqual(
            superset_eps,
            {"shirokumalh": "shirokumalh_bi.superset_engine:ShirokumaLHDBEngineSpec"},
        )
        dialect = sa.engine.url.make_url(
            f"shirokumalh://127.0.0.1:1/LH_DEMO/PUBLIC"
        ).get_dialect()
        self.assertEqual(dialect.__name__, "ShirokumaDialect")

    def setUp(self) -> None:
        self.fixture = FixtureSqlApi().start()
        self.pat = self.fixture.issue_pat()
        self.admin_token = self.fixture.issue_admin_token()
        self._old_env = {name: os.environ.get(name) for name in ("LH_PAT", "SHIROKUMA_PAT")}
        os.environ["LH_PAT"] = self.pat
        self.port = self.fixture._server.server_address[1]
        self.url = f"shirokumalh://127.0.0.1:{self.port}/{CATALOG}/{SCHEMA}?protocol=http"
        self.engine = sa.create_engine(self.url)

    def tearDown(self) -> None:
        self.engine.dispose()
        for name, value in self._old_env.items():
            if value is None:
                os.environ.pop(name, None)
            else:
                os.environ[name] = value
        self.fixture.close()

    def test_uri_rejects_userinfo_and_token_parameters(self) -> None:
        dialect = ShirokumaDialect()
        bad_urls = [
            f"shirokumalh://user:secret@127.0.0.1:{self.port}/{CATALOG}/{SCHEMA}",
            f"shirokumalh://127.0.0.1:{self.port}/{CATALOG}/{SCHEMA}?token={self.pat}",
            f"shirokumalh://127.0.0.1:{self.port}/{CATALOG}/{SCHEMA}?pat={self.pat}",
            f"shirokumalh://127.0.0.1:{self.port}/{CATALOG}/{SCHEMA}?password=secret",
            f"shirokumalh://127.0.0.1:{self.port}/{CATALOG}/{SCHEMA}?access_token=secret",
        ]
        for url in bad_urls:
            with self.subTest(url=url.split("?")[0]):
                with self.assertRaises(ArgumentError):
                    dialect.create_connect_args(sa.engine.url.make_url(url))
        _, opts = dialect.create_connect_args(sa.engine.url.make_url(self.url))
        self.assertEqual(opts["host"], "127.0.0.1")
        self.assertEqual(opts["port"], self.port)
        self.assertEqual(opts["catalog"], CATALOG)
        self.assertEqual(opts["schema"], SCHEMA)
        self.assertNotIn(self.pat, repr(opts))

    def test_missing_pat_fails_without_leaking_or_uri_fallback(self) -> None:
        os.environ.pop("LH_PAT", None)
        os.environ.pop("SHIROKUMA_PAT", None)
        engine = sa.create_engine(self.url)
        try:
            with self.assertRaises(OperationalError) as caught:
                with engine.connect() as connection:
                    connection.exec_driver_sql("SELECT 1")
            orig = getattr(caught.exception, "orig", caught.exception)
            self.assertIsInstance(orig, dbapi.OperationalError)
            self.assertIn("LH_PAT", str(orig))
            self.assertNotIn(self.pat, str(orig))
        finally:
            engine.dispose()

    def test_reflection_select_aggregate_and_query_metadata(self) -> None:
        with self.engine.connect() as connection:
            self.assertEqual(connection.exec_driver_sql("SELECT 1 AS value").fetchall(), [(1,)])
            inspector = sa.inspect(connection)
            self.assertEqual(inspector.get_schema_names(), ["PUBLIC", "ANALYTICS"])
            self.assertEqual(inspector.get_table_names(schema=SCHEMA), ["AUDIT", "ONLY_IDS", "SALES"])
            self.assertEqual(inspector.get_view_names(schema=SCHEMA), [])
            self.assertTrue(inspector.has_table("SALES", schema=SCHEMA))
            self.assertTrue(inspector.has_table("SALES_VIEW", schema=SCHEMA))
            self.assertTrue(inspector.get_columns("SALES_VIEW", schema=SCHEMA))
            self.assertFalse(inspector.has_table("MISSING_TABLE", schema=SCHEMA))
            with self.assertRaises(NoSuchTableError):
                inspector.get_columns("MISSING_TABLE", schema=SCHEMA)
            columns = inspector.get_columns("SALES", schema=SCHEMA)
            self.assertEqual(columns[0]["info"]["shirokumalh_type"], "BIGINT")
            self.assertEqual([col["name"] for col in columns], ["ID", "REGION", "AMOUNT"])
            self.assertFalse(columns[0]["nullable"])
            self.assertTrue(columns[1]["nullable"])
            self.assertEqual(str(columns[0]["type"]), "BIGINT")
            self.assertEqual(str(columns[1]["type"]), "VARCHAR(16)")
            self.assertEqual(str(columns[2]["type"]), "NUMERIC(10, 2)")
            self.assertEqual(
                inspector.get_pk_constraint("SALES", schema=SCHEMA),
                {"constrained_columns": ["ID"], "name": None},
            )
            self.assertEqual(inspector.get_table_comment("SALES", schema=SCHEMA), {"text": None})
            rows = connection.exec_driver_sql(
                'SELECT "REGION", COUNT(*) AS "count", SUM("AMOUNT") AS "total" '
                'FROM "LH_DEMO"."PUBLIC"."SALES" GROUP BY "REGION" ORDER BY "REGION"'
            ).fetchall()
            self.assertEqual(rows, [("EAST", 2, 30), ("WEST", 1, 5)])
        self.assertTrue(self.fixture.requests)
        self.assertEqual({item["auth"] for item in self.fixture.requests}, {"read"})

    def test_dynamic_catalog_schema_adjustment(self) -> None:
        with self.engine.connect() as connection:
            inspector = sa.inspect(connection)
            columns = inspector.get_columns("AUDIT", schema=SCHEMA)
            self.assertEqual([col["name"] for col in columns], ["ID", "NOTE"])
        adapted = sa.engine.url.make_url(self.url).set(database=f"{CATALOG}/{SCHEMA}")
        dialect = ShirokumaDialect()
        _, opts = dialect.create_connect_args(adapted)
        self.assertEqual((opts["catalog"], opts["schema"]), (CATALOG, SCHEMA))

    def test_read_only_pat_write_error_preserves_code_and_hides_token(self) -> None:
        with self.assertRaises(Exception) as caught:
            with self.engine.connect() as connection:
                connection.exec_driver_sql(
                    'INSERT INTO "LH_DEMO"."PUBLIC"."SALES" ("ID", "REGION", "AMOUNT") VALUES (99, \'X\', 1)'
                )
        exc = caught.exception
        orig = getattr(exc, "orig", exc)
        self.assertEqual(getattr(orig, "code", None), "INSUFFICIENT_PRIVILEGES")
        self.assertEqual(getattr(orig, "sqlstate", None), "42501")
        self.assertEqual(getattr(orig, "status", None), 403)
        self.assertTrue(getattr(orig, "query_id", None))
        self.assertNotIn(self.pat, str(exc))
        with self.engine.connect() as connection:
            count = connection.exec_driver_sql('SELECT COUNT(*) FROM "LH_DEMO"."PUBLIC"."SALES"').scalar()
            self.assertEqual(count, 3)

    def test_revoked_pat_is_rejected(self) -> None:
        self.fixture.revoke_token(self.pat)
        with self.assertRaises(OperationalError) as caught:
            with self.engine.connect() as connection:
                connection.exec_driver_sql("SELECT 1")
        orig = getattr(caught.exception, "orig", caught.exception)
        self.assertEqual(getattr(orig, "status", None), 401)
        self.assertEqual(getattr(orig, "code", None), "OBJECT_NOT_FOUND")
        self.assertNotIn(self.pat, str(caught.exception))

    def test_decimal_metadata(self) -> None:
        schema = pa.schema([pa.field("N", pa.decimal128(38, 7), nullable=False)])
        column = dbapi._description_from_table(pa.Table.from_batches([], schema))[0]
        self.assertEqual(column[4:], (38, 7, False))

    def test_arrow_types_description_and_cursor_contract(self) -> None:
        captured: dict[str, object] = {}

        class FakeCursor:
            def __init__(self) -> None:
                self.query_id = "query-arrow-types"
                self.cancelled = False
                self.closed = False
                self._table = None

            def execute(self, sql: str):
                captured["sql"] = sql
                return self

            def fetch_arrow_table(self):
                return self._table

            def cancel(self) -> None:
                self.cancelled = True
                captured["cancelled"] = True

            def close(self) -> None:
                self.closed = True

        class FakeConnection:
            def __init__(self) -> None:
                self.cursor_obj = FakeCursor()
                self.closed = False

            def cursor(self):
                return self.cursor_obj

            def close(self) -> None:
                self.closed = True

        fake_conn = FakeConnection()
        fake_cursor = fake_conn.cursor_obj
        fake_cursor._table = pa.table(
            {
                "NULL_COL": pa.array([None, None], type=pa.null()),
                "DEC_COL": pa.array([decimal.Decimal("12345678901234567890.123456"), None], type=pa.decimal128(38, 6)),
                "TS_COL": pa.array([dt.datetime(2026, 1, 2, 3, 4, 5), None], type=pa.timestamp("us")),
                "TSTZ_COL": pa.array([dt.datetime(2026, 1, 2, 3, 4, 5, tzinfo=dt.timezone.utc), None], type=pa.timestamp("us", tz="UTC")),
                "DATE_COL": pa.array([dt.date(2026, 1, 2), None], type=pa.date32()),
                "TIME_COL": pa.array([dt.time(1, 2, 3), None], type=pa.time64("us")),
                "BIN_COL": pa.array([b"\x00\xff", None], type=pa.binary()),
                "BOOL_COL": pa.array([True, None], type=pa.bool_()),
                "TEXT_COL": pa.array(["雪", None], type=pa.string()),
                "I64_COL": pa.array([2**40, None], type=pa.int64()),
                "F64_COL": pa.array([1.5, None], type=pa.float64()),
            }
        )
        fake_module = types.SimpleNamespace(connect=lambda url, token: fake_conn)
        old_module = sys.modules.get("shirokumalh")
        sys.modules["shirokumalh"] = fake_module
        try:
            connection = dbapi.connect(host="example.invalid", token="super-secret-pat")
            self.assertNotIn("super-secret-pat", repr(connection))
            cursor = connection.cursor()
            returned = cursor.execute("SELECT 1")
            self.assertIs(returned, cursor)
            self.assertEqual(captured["sql"], "SELECT 1")
            self.assertEqual(cursor.query_id, "query-arrow-types")
            self.assertIsNotNone(cursor.description)
            types_by_name = {row[0]: row[1] for row in cursor.description}
            self.assertEqual(types_by_name["NULL_COL"], "NULL")
            self.assertEqual(types_by_name["DEC_COL"], "NUMERIC(38, 6)")
            self.assertEqual(types_by_name["TS_COL"], "TIMESTAMP_NTZ")
            self.assertEqual(types_by_name["TSTZ_COL"], "TIMESTAMP_TZ")
            self.assertEqual(types_by_name["DATE_COL"], "DATE")
            self.assertEqual(types_by_name["TIME_COL"], "TIME")
            self.assertEqual(types_by_name["BIN_COL"], "BINARY")
            self.assertEqual(types_by_name["BOOL_COL"], "BOOLEAN")
            self.assertEqual(types_by_name["TEXT_COL"], "VARCHAR")
            self.assertEqual(types_by_name["I64_COL"], "BIGINT")
            self.assertEqual(types_by_name["F64_COL"], "DOUBLE")
            first = cursor.fetchone()
            self.assertIsNotNone(first)
            self.assertIsNone(first[0])
            self.assertEqual(first[1], decimal.Decimal("12345678901234567890.123456"))
            self.assertEqual(first[2], dt.datetime(2026, 1, 2, 3, 4, 5))
            self.assertEqual(first[6], b"\x00\xff")
            self.assertEqual(first[7], True)
            self.assertEqual(first[8], "雪")
            self.assertEqual(first[9], 2**40)
            self.assertEqual(first[10], 1.5)
            rest = cursor.fetchall()
            self.assertEqual(len(rest), 1)
            self.assertEqual(rest[0], (None, None, None, None, None, None, None, None, None, None, None))
            self.assertEqual(cursor.fetchone(), None)
            cursor.cancel()
            self.assertTrue(captured.get("cancelled"))
            cursor.close()
            self.assertTrue(fake_cursor.closed)
            connection.close()
            self.assertTrue(fake_conn.closed)
            with self.assertRaises(dbapi.InterfaceError):
                connection.cursor()
        finally:
            if old_module is None:
                sys.modules.pop("shirokumalh", None)
            else:
                sys.modules["shirokumalh"] = old_module

    def test_errors_redact_token_and_preserve_fields(self) -> None:
        class Boom(Exception):
            def __init__(self) -> None:
                super().__init__("failed with token super-secret-pat")
                self.code = "AUTHORIZATION_UNAVAILABLE"
                self.sqlstate = "08006"
                self.status = 503
                self.query_id = "q-1"

        class FakeConn:
            def cursor(self):
                return self

            def execute(self, sql):
                raise Boom()

        fake_module = types.SimpleNamespace(connect=lambda url, token: FakeConn())
        old_module = sys.modules.get("shirokumalh")
        sys.modules["shirokumalh"] = fake_module
        try:
            connection = dbapi.connect(host="example.invalid", token="super-secret-pat")
            cursor = connection.cursor()
            with self.assertRaises(dbapi.OperationalError) as caught:
                cursor.execute("SELECT 1")
            err = caught.exception
            self.assertNotIn("super-secret-pat", str(err))
            self.assertIn("[REDACTED]", str(err))
            self.assertEqual(err.code, "AUTHORIZATION_UNAVAILABLE")
            self.assertEqual(err.sqlstate, "08006")
            self.assertEqual(err.status, 503)
            self.assertEqual(err.query_id, "q-1")
            connection.close()
        finally:
            if old_module is None:
                sys.modules.pop("shirokumalh", None)
            else:
                sys.modules["shirokumalh"] = old_module

    def test_bi_backslash_binding(self) -> None:
        self.assertEqual(
            dbapi._bind_qmark("SELECT ?", (r"C:\new\report's",)),
            r"SELECT 'C:\\new\\report''s'",
        )

    def test_bi_empty_batch(self) -> None:
        conn = dbapi.connect(host="127.0.0.1", port=self.port, token=self.pat)
        try:
            cur = conn.cursor()
            cur.execute("SELECT 1")
            before = len(self.fixture.requests)
            for sql, batch in (("SELECT 2", []), ("SELECT ?", iter(()))):
                self.assertIs(cur.executemany(sql, batch), cur)
                self.assertEqual(len(self.fixture.requests), before)
                self.assertEqual(cur.rowcount, 0)
                self.assertIsNone(cur.description)
                self.assertIsNone(cur.fetchone())
        finally:
            conn.close()

    def test_bi_real_client_prefix(self) -> None:
        self.fixture.path_prefix = "/proxy/lake"
        # Load the real package instead of the dialect suite's stub.
        with patch.dict(sys.modules), patch.object(sys, "path", [str(HERE.parents[1] / "python"), *sys.path]):
            sys.modules.pop("shirokumalh", None)
            conn = dbapi.connect(host="127.0.0.1", port=self.port, token=self.pat, path="/proxy/lake/")
            try:
                self.assertEqual(conn._client.origin, self.fixture.url)
                self.assertEqual(conn.cursor().execute("SELECT 1").fetchone(), (1,))
                self.assertEqual(self.fixture.requests[-1]["path"], "/proxy/lake/v1/sql")
            finally:
                conn.close()

    def test_parameter_binding_and_logical_type_parser(self) -> None:
        self.assertEqual(
            dbapi._bind_qmark("SELECT $$?$$ AS label, ?, $$it's ?$$, ?", (7, 8)),
            "SELECT $$?$$ AS label, 7, $$it's ?$$, 8",
        )
        self.assertEqual(dbapi._bind_qmark("SELECT ? AS a, ? AS b", ("x'y", None)), "SELECT 'x''y' AS a, NULL AS b")
        self.assertEqual(dbapi._bind_qmark("SELECT '?' AS literal", ()), "SELECT '?' AS literal")
        with self.assertRaises(dbapi.ProgrammingError):
            dbapi._bind_qmark("SELECT '?' AS literal", ("x",))
        with self.assertRaises(dbapi.ProgrammingError):
            dbapi._bind_qmark("SELECT ?", ())
        mappings = {
            "BIGINT": "BIGINT",
            "NUMBER(10,2)": "NUMERIC(10, 2)",
            "DECIMAL(38, 0)": "NUMERIC(38, 0)",
            "VARCHAR(12)": "VARCHAR(12)",
            "DOUBLE": "FLOAT",
            "BOOLEAN": "BOOLEAN",
            "DATE": "DATE",
            "TIMESTAMP_NTZ": "TIMESTAMP",
            "TIMESTAMP_TZ": "TIMESTAMP",
            "VARIANT": "VARCHAR",
            "BINARY": "BLOB",
        }
        for logical, expected in mappings.items():
            with self.subTest(logical=logical):
                self.assertEqual(str(_parse_logical_type(logical)), expected)
        self.assertTrue(_parse_logical_type("TIMESTAMP_TZ").timezone)
        self.assertFalse(_parse_logical_type("TIMESTAMP_NTZ").timezone)


if __name__ == "__main__":
    unittest.main()
