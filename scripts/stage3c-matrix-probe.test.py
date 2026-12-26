#!/usr/bin/env python3
"""Unit tests for the 3C matrix probe helpers (no server or external access)."""
from __future__ import annotations

import datetime as dt
import decimal
import importlib.util
import json
import pathlib
import sys
import threading
import types
import unittest

HERE = pathlib.Path(__file__).resolve().parent
PROBE = HERE / "stage3c-matrix-probe.py"
spec = importlib.util.spec_from_file_location("stage3c_matrix_probe", PROBE)
assert spec is not None and spec.loader is not None
probe = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = probe
spec.loader.exec_module(probe)
pa = probe.pa


class HelperTests(unittest.TestCase):
    def setUp(self) -> None:
        probe.SECRETS.clear()

    def test_loopback_url_validation(self) -> None:
        self.assertEqual(probe.validate_loopback_url("http://127.0.0.1:8948"), "http://127.0.0.1:8948")
        self.assertEqual(probe.validate_loopback_url("http://localhost:8949/"), "http://localhost:8949")
        self.assertEqual(probe.validate_loopback_url("http://[::1]:8950"), "http://[::1]:8950")
        for bad in (
            "https://localhost:8948", "http://example.com:8948",
            "http://user:pass@localhost:8948", "http://localhost:8948/path",
            "http://localhost:8948?x=1", "http://localhost:8948#x", "",
        ):
            with self.assertRaises(probe.MatrixError):
                probe.validate_loopback_url(bad)

    def test_qualified_table_and_siblings(self) -> None:
        parts = probe.parse_qualified_table("S3C_DB.S.SHARED")
        self.assertEqual(parts["database"], "S3C_DB")
        self.assertEqual(parts["schema"], "S")
        self.assertEqual(parts["object"], "SHARED")
        self.assertEqual(parts["records"], "S3C_DB.S.RECORDS")
        self.assertEqual(parts["types"], "S3C_DB.S.TYPES")
        for bad in (
            "S3C_DB.S", "S3C_DB.S.shared", "S3C_DB.S.SHARED; DROP TABLE x",
            "S3C_DB.S.A.B", "", "S3C_DB..SHARED",
        ):
            with self.assertRaises(probe.MatrixError):
                probe.parse_qualified_table(bad)

    def test_client_request_id_is_fresh_lowercase_uuidv4(self) -> None:
        ids = [probe.new_client_request_id() for _ in range(100)]
        self.assertEqual(len(set(ids)), 100)
        for value in ids:
            self.assertRegex(value, probe.UUID4_LOWER_RE)
            self.assertEqual(probe.validate_client_request_id(value), value)
        for bad in (
            "not-a-uuid", ids[0].upper(), "12345678-1234-1123-8123-123456789abc",
            "12345678-1234-4123-0123-123456789abc", " " + ids[0], ids[0] + " ",
        ):
            with self.assertRaises(probe.MatrixError):
                probe.validate_client_request_id(bad)

    def test_active_query_matching_uses_only_exact_client_request_id(self) -> None:
        cid = "12345678-1234-4123-8123-123456789abc"
        other = "22345678-1234-4123-8123-123456789abc"
        qid = "11111111-1111-4111-8111-111111111111"
        other_qid = "22222222-2222-4222-8222-222222222222"
        matching = {
            "query_id": qid, "client_request_id": cid, "query_tag": "shared",
            "warehouse_id": "a" * 32,
        }
        unrelated_same_tag = {
            "query_id": other_qid, "client_request_id": other, "query_tag": "shared",
            "warehouse_id": "a" * 32,
        }
        self.assertEqual(probe.match_active_queries([unrelated_same_tag, matching], cid), matching)
        self.assertIsNone(probe.match_active_queries([unrelated_same_tag], cid))
        self.assertIsNone(probe.match_active_queries([], cid))

        with self.assertRaises(probe.MatrixError) as ambiguous:
            probe.match_active_queries([matching, dict(matching)], cid)
        self.assertIn("AMBIGUOUS_CLIENT_REQUEST_ID", str(ambiguous.exception))

        # Old server without client_request_id must never fall back to a
        # singleton or query_tag; cancellation is refused before any request.
        old_entry = {"query_id": qid, "query_tag": "shared", "warehouse_id": "a" * 32}
        with self.assertRaises(probe.MatrixError) as unsupported:
            probe.match_active_queries([old_entry], cid)
        self.assertIn("CLIENT_REQUEST_ID_UNSUPPORTED", str(unsupported.exception))
        bad_entry = {**old_entry, "client_request_id": None}
        with self.assertRaises(probe.MatrixError) as unsupported_null:
            probe.match_active_queries([bad_entry], cid)
        self.assertIn("CLIENT_REQUEST_ID_UNSUPPORTED", str(unsupported_null.exception))
        upper_entry = {**old_entry, "client_request_id": cid.upper()}
        with self.assertRaises(probe.MatrixError):
            probe.match_active_queries([upper_entry], cid)
        # A unique exact match is usable even if an unrelated malformed entry exists.
        self.assertEqual(probe.match_active_queries([matching, old_entry], cid), matching)

    def test_cancel_target_selection_and_entry_validation(self) -> None:
        cid = "12345678-1234-4123-8123-123456789abc"
        qid = "11111111-1111-4111-8111-111111111111"
        entry = {"query_id": qid, "client_request_id": cid, "query_tag": ""}
        self.assertEqual(probe.select_cancel_target(direct_query_id=qid), qid)
        self.assertEqual(probe.select_cancel_target(queries=[entry], client_request_id=cid), qid)
        self.assertIsNone(probe.select_cancel_target(queries=[], client_request_id=cid))
        with self.assertRaises(probe.MatrixError):
            probe.select_cancel_target(direct_query_id="not-a-uuid")
        with self.assertRaises(probe.MatrixError):
            probe.select_cancel_target(queries=[entry])
        self.assertEqual(probe.validate_active_entry(entry), entry)
        with self.assertRaises(probe.MatrixError):
            probe.validate_active_entry({"query_id": qid})
        with self.assertRaises(probe.MatrixError):
            probe.assert_all_active_have_client_request_id(
                [{"query_id": qid, "query_tag": ""}], "test"
            )

    def test_redaction_and_decimal_formatting(self) -> None:
        probe.register_secret("SECRET_LONG")
        probe.register_secret("SECRET")
        text = probe.redact_text(
            "a=SECRET_LONG b=SECRET h=Bearer abc.DEF-123 p=lhp.abcdef tail"
        )
        self.assertNotIn("SECRET_LONG", text)
        self.assertNotIn("SECRET", text)
        self.assertNotIn("abc.DEF-123", text)
        self.assertNotIn("lhp.abcdef", text)
        self.assertIn("Bearer [redacted]", text)
        self.assertTrue(text.endswith("tail"))
        self.assertEqual(probe.format_decimal("123456789012345678901234567890", 10),
                         "12345678901234567890.1234567890")
        self.assertEqual(probe.format_decimal("-12345", 4), "-1.2345")
        self.assertEqual(probe.format_decimal("5", 3), "0.005")
        self.assertEqual(probe.format_decimal("42", 0), "42")
        with self.assertRaises(probe.MatrixError):
            probe.format_decimal("1e3", 2)

    def test_sql_generators_are_bounded_shapes(self) -> None:
        paged = probe.build_paged_sql()
        self.assertIn("VALUES (0)", paged)
        self.assertEqual(paged.count("AS a (x)"), 1)
        self.assertEqual(paged.count("AS d (x)"), 1)
        self.assertIn("ORDER BY ID", paged)
        heavy = probe.build_heavy_sql()
        self.assertIn("SUM(", heavy)
        for alias in "abcde":
            self.assertEqual(heavy.count(f"AS {alias} (x)"), 1)
        self.assertEqual(heavy.count("(99)"), 5)

    def test_control_and_error_response_helpers(self) -> None:
        body = {"columns": [{"name": "NAME", "type": "text"}, {"name": "KIND", "type": "text"}],
                "rows": [["SHARED", "TABLE"]]}
        resp = probe.parse_sql_response(probe.HttpResponse(
            200, {"content-type": "application/json"}, json.dumps(body).encode()
        ))
        self.assertEqual(probe.extract_control(resp, ["name", "kind"], "t"),
                         [("SHARED", "TABLE")])
        with self.assertRaises(probe.MatrixError):
            probe.extract_control(resp, ["MISSING"], "t")
        err = probe.parse_sql_response(probe.HttpResponse(
            404, {"content-type": "application/json"},
            json.dumps({"code": "OBJECT_NOT_FOUND", "query_id": "x"}).encode(),
        ))
        self.assertEqual(err.error_code, "OBJECT_NOT_FOUND")
        self.assertEqual(err.query_id, "x")
        probe.expect_denied(err, "denied", (404,), ("OBJECT_NOT_FOUND",))
        with self.assertRaises(probe.MatrixError):
            probe.expect_denied(err, "denied", (403,))

    def test_pat_issue_get_and_delete_raw_json_responses_are_parsed(self) -> None:
        class FakeWeb(probe.WebClient):
            def __init__(self, responses):
                super().__init__("http://127.0.0.1:1")
                self.responses = list(responses)
                self.calls = []

            def request(self, method, path, *, token=None, body=None, headers=None, timeout=probe.HTTP_TIMEOUT_S):
                self.calls.append((method, path, token, body))
                return self.responses.pop(0)

        token = "lhp.unit-new-token"
        issuer = "lhp.unit-issuer-token"
        probe.register_secret(issuer)
        pat_body = {
            "token": token, "id": "11111111-1111-4111-8111-111111111111",
            "role": "ROLE_A", "user": "USER_A", "expires_at": 1_800_000_060_000,
            "purpose": "read",
        }
        fixed_now = 1_800_000_000
        original_time = probe.time.time
        probe.time.time = lambda: float(fixed_now)
        try:
            web = FakeWeb([probe.HttpResponse(
                201, {"content-type": "application/json"}, json.dumps(pat_body).encode()
            )])
            ctx = types.SimpleNamespace(
                cfg=types.SimpleNamespace(),
                web=web,
                issuer={"token": issuer, "role": "ROLE_A", "user": "USER_A"},
                created_pats=[],
            )
            rec = probe.issue_pat(ctx, "unit-pat", 60_000)
            self.assertEqual(rec.token, token)
            self.assertEqual(rec.id, pat_body["id"])
            self.assertIn(token, probe.SECRETS)
            self.assertEqual(ctx.created_pats, [rec])
            self.assertEqual(web.calls[0][0:3], ("POST", "/v1/pats", issuer))
            self.assertEqual(web.calls[0][3]["purpose"], "read")
            self.assertEqual(web.calls[0][3]["expires_at"], 1_800_000_060_000)
        finally:
            probe.time.time = original_time

        active_web = FakeWeb([probe.HttpResponse(
            200, {"content-type": "application/json"}, json.dumps({"queries": []}).encode()
        )])
        self.assertEqual(active_web.get_active("token"), {"queries": []})

        delete_ok_web = FakeWeb([probe.HttpResponse(204, {}, b"")])
        cleanup_ctx = types.SimpleNamespace(
            web=delete_ok_web,
            created_pats=[probe.CreatedPat(
                label="unit", token=token, id=pat_body["id"], owner_token=issuer,
                role="ROLE_A", expires_at=1_800_000_060_000, revoked=False,
            )],
            dedicated_created=False, dedicated=None, sidecar=None,
        )
        self.assertEqual(probe.cleanup(cleanup_ctx), [])
        self.assertTrue(cleanup_ctx.created_pats[0].revoked)
        self.assertEqual(delete_ok_web.calls[0][0:2], ("DELETE", f"/v1/pats/{pat_body['id']}"))

        delete_err_web = FakeWeb([probe.HttpResponse(
            403, {"content-type": "application/json"},
            json.dumps({"error": "invalid_token"}).encode(),
        )])
        cleanup_ctx2 = types.SimpleNamespace(
            web=delete_err_web,
            created_pats=[probe.CreatedPat(
                label="unit", token=token, id=pat_body["id"], owner_token=issuer,
                role="ROLE_A", expires_at=1_800_000_060_000, revoked=False,
            )],
            dedicated_created=False, dedicated=None, sidecar=None,
        )
        notes = probe.cleanup(cleanup_ctx2)
        self.assertEqual(len(notes), 1)
        self.assertIn("invalid_token", notes[0])
        self.assertFalse(cleanup_ctx2.created_pats[0].revoked)

    def test_get_objects_columns_flight_missing_xdbc_type_name_fallback(self) -> None:
        expected = [("ID", "BIGINT", "false"), ("NOTE", "VARCHAR", "true")]
        missing = [
            {"column_name": "ID", "ordinal_position": 1, "xdbc_type_name": None},
            {"column_name": "NOTE", "ordinal_position": 2, "xdbc_type_name": None},
        ]
        with self.assertRaises(probe.MatrixError):
            probe.verify_get_objects_columns(
                missing, expected, allow_missing_xdbc=False, label="ADBC missing"
            )
        with self.assertRaises(probe.MatrixError):
            probe.verify_get_objects_columns(
                missing, expected, allow_missing_xdbc=True, flight_show_columns=None, label="Flight no fallback"
            )
        self.assertTrue(probe.verify_get_objects_columns(
            missing, expected, allow_missing_xdbc=True,
            flight_show_columns=expected, label="Flight fallback",
        ))
        bad_show = [("ID", "INTEGER", "false"), ("NOTE", "VARCHAR", "true")]
        with self.assertRaises(probe.MatrixError):
            probe.verify_get_objects_columns(
                missing, expected, allow_missing_xdbc=True,
                flight_show_columns=bad_show, label="Flight bad SQL type",
            )
        present = [
            {"column_name": "ID", "ordinal_position": 1, "xdbc_type_name": "BIGINT"},
            {"column_name": "NOTE", "ordinal_position": 2, "xdbc_type_name": "VARCHAR"},
        ]
        self.assertFalse(probe.verify_get_objects_columns(
            present, expected, allow_missing_xdbc=False, label="ADBC present"
        ))
        bad_present = [dict(item) for item in present]
        bad_present[0]["xdbc_type_name"] = "INTEGER"
        with self.assertRaises(probe.MatrixError):
            probe.verify_get_objects_columns(
                bad_present, expected, allow_missing_xdbc=False, label="ADBC bad type"
            )
        partial = [dict(item) for item in missing]
        partial[0]["xdbc_type_name"] = "BIGINT"
        with self.assertRaises(probe.MatrixError):
            probe.verify_get_objects_columns(
                partial, expected, allow_missing_xdbc=True,
                flight_show_columns=expected, label="partial",
            )
        bad_ordinal = [dict(item) for item in present]
        bad_ordinal[1]["ordinal_position"] = 3
        with self.assertRaises(probe.MatrixError):
            probe.verify_get_objects_columns(
                bad_ordinal, expected, allow_missing_xdbc=False, label="ordinal"
            )
        bad_names = [dict(item) for item in present]
        bad_names[1]["column_name"] = "OTHER"
        with self.assertRaises(probe.MatrixError):
            probe.verify_get_objects_columns(
                bad_names, expected, allow_missing_xdbc=False, label="names"
            )

    @unittest.skipUnless(pa is not None, "pyarrow unavailable")
    def test_extract_show_columns_table(self) -> None:
        table = pa.table({
            "table_name": ["T"], "schema_name": ["S"], "column_name": ["ID"],
            "data_type": ["BIGINT"], "null?": ["false"],
        })
        self.assertEqual(
            probe.extract_show_columns_table(table, "show columns"),
            [("ID", "BIGINT", "false")],
        )
        with self.assertRaises(probe.MatrixError):
            probe.extract_show_columns_table(pa.table({"column_name": ["ID"]}), "missing")

    def test_find_active_by_query_id_allows_normal_query_and_guards_contract(self) -> None:
        class ActiveWeb:
            def __init__(self, pages):
                self.pages = list(pages)

            def get_active(self, token):
                return self.pages.pop(0)

        cid1 = "12345678-1234-4123-8123-123456789abc"
        cid2 = "22345678-1234-4123-8123-123456789abc"
        qid1 = "11111111-1111-4111-8111-111111111111"
        qid2 = "22222222-2222-4222-8222-222222222222"
        tag = "USER_TAG"
        target = {"query_id": qid1, "client_request_id": cid1, "query_tag": tag}
        normal = {"query_id": qid2, "client_request_id": cid2, "query_tag": tag}
        web = ActiveWeb([{"queries": [normal, target]}])
        self.assertEqual(
            probe.find_active_by_query_id(web, "tok", qid1, user_tag=tag, timeout_s=0.1, label="t"),
            target,
        )
        with self.assertRaises(probe.MatrixError):
            probe.find_active_by_query_id(
                ActiveWeb([{"queries": [normal]}]),
                "tok", qid1, user_tag=tag, timeout_s=0, label="t",
            )
        mutated = {**target, "query_tag": "OVERWRITTEN"}
        with self.assertRaises(probe.MatrixError) as exc:
            probe.find_active_by_query_id(
                ActiveWeb([{"queries": [mutated]}]),
                "tok", qid1, user_tag=tag, timeout_s=0.1, label="t",
            )
        self.assertIn("QUERY_TAG_MUTATED", str(exc.exception))
        old = {"query_id": qid1, "query_tag": tag}
        with self.assertRaises(probe.MatrixError) as exc:
            probe.find_active_by_query_id(
                ActiveWeb([{"queries": [old]}]),
                "tok", qid1, user_tag=tag, timeout_s=0.1, label="t",
            )
        self.assertIn("CLIENT_REQUEST_ID_UNSUPPORTED", str(exc.exception))

    @unittest.skipUnless(pa is not None, "pyarrow unavailable")
    def test_normal_sql_thread_result_verification(self) -> None:
        qid = "11111111-1111-4111-8111-111111111111"
        slow_qid = "22222222-2222-4222-8222-222222222222"
        table = pa.table({"N": [1]})
        normal = probe.WebQuery(table=table, query_id=qid, pages=1, page_sizes=[1])
        thread, holder = probe.start_worker(lambda: normal)
        self.assertIs(
            probe.join_normal_sql_and_verify(thread, holder, slow_qid, "normal test"),
            normal,
        )
        same_id = probe.WebQuery(table=table, query_id=slow_qid, pages=1, page_sizes=[1])
        thread2, holder2 = probe.start_worker(lambda: same_id)
        with self.assertRaises(probe.MatrixError):
            probe.join_normal_sql_and_verify(thread2, holder2, slow_qid, "normal same id")
        wrong = probe.WebQuery(table=pa.table({"N": [2]}), query_id=qid, pages=1, page_sizes=[1])
        thread3, holder3 = probe.start_worker(lambda: wrong)
        with self.assertRaises(probe.MatrixError):
            probe.join_normal_sql_and_verify(thread3, holder3, slow_qid, "normal wrong value")
        def fail():
            raise probe.MatrixError("boom")
        thread4, holder4 = probe.start_worker(fail)
        with self.assertRaises(probe.MatrixError) as exc:
            probe.join_normal_sql_and_verify(thread4, holder4, slow_qid, "normal error")
        self.assertIn("boom", str(exc.exception))

    @unittest.skipUnless(pa is not None, "pyarrow unavailable")
    def test_arrow_ipc_sql_response_decoding(self) -> None:
        table = pa.table({"ID": [1, 2], "LABEL": ["one", "two"]})
        sink = pa.BufferOutputStream()
        with probe.pa_ipc.new_stream(sink, table.schema) as writer:
            writer.write_table(table)
        raw = sink.getvalue().to_pybytes()
        resp = probe.parse_sql_response(probe.HttpResponse(
            200, {"content-type": probe.ARROW_STREAM,
                  "x-shirokuma-query-id": "11111111-1111-4111-8111-111111111111"},
            raw,
        ))
        self.assertTrue(resp.arrow)
        self.assertEqual(resp.query_id, "11111111-1111-4111-8111-111111111111")
        probe.assert_arrow_equal(resp.table, table, "ipc")

    @unittest.skipUnless(pa is not None, "pyarrow unavailable")
    def test_arrow_schema_and_table_comparison(self) -> None:
        table = pa.table({"ID": [1, 2], "NAME": ["a", None]})
        probe.assert_arrow_equal(table, table, "same")
        diff_nullable = pa.table({"ID": [1, 2], "NAME": ["a", None]},
                                 schema=pa.schema([
                                     pa.field("ID", pa.int64(), nullable=False),
                                     pa.field("NAME", pa.string(), nullable=True),
                                 ]))
        with self.assertRaises(probe.MatrixError):
            probe.assert_arrow_equal(diff_nullable, table, "nullable")
        with self.assertRaises(probe.MatrixError):
            probe.assert_arrow_equal(pa.table({"ID": [1, 2], "NAME": ["a", "b"]}), table, "rows")
        meta_a = pa.schema([pa.field("X", pa.string(), metadata={b"k": b"v"})])
        meta_b = pa.schema([pa.field("X", pa.string())])
        self.assertFalse(probe.schema_types_metadata_equal(meta_a, meta_b))
        self.assertTrue(probe.schema_types_metadata_equal(
            meta_a, pa.schema([pa.field("X", pa.string(), nullable=False, metadata={b"k": b"v"})])
        ))
        expected = pa.schema([
            pa.field("ID", pa.int64()),
            pa.field("PAYLOAD", pa.string(), metadata={b"shirokuma.logical_type": b"VARIANT"}),
        ])
        with_field_id = pa.schema([
            pa.field("ID", pa.int64(), metadata={b"PARQUET:field_id": b"1"}),
            pa.field("PAYLOAD", pa.string(), metadata={
                b"PARQUET:field_id": b"2", b"shirokuma.logical_type": b"VARIANT",
            }),
        ])
        self.assertFalse(probe.schema_types_metadata_equal(with_field_id, expected))
        self.assertTrue(probe.schema_types_metadata_equal(
            with_field_id, expected, ignore_metadata_keys=probe.PARQUET_FIELD_ID_KEYS
        ))
        bad_variant = pa.schema([
            pa.field("ID", pa.int64(), metadata={b"PARQUET:field_id": b"1"}),
            pa.field("PAYLOAD", pa.string(), metadata={
                b"PARQUET:field_id": b"2", b"shirokuma.logical_type": b"OBJECT",
            }),
        ])
        self.assertFalse(probe.schema_types_metadata_equal(
            bad_variant, expected, ignore_metadata_keys=probe.PARQUET_FIELD_ID_KEYS
        ))
        bad_metadata = pa.schema([
            pa.field("ID", pa.int64(), metadata={b"PARQUET:field_id": b"1", b"other": b"x"}),
            pa.field("PAYLOAD", pa.string(), metadata={
                b"PARQUET:field_id": b"2", b"shirokuma.logical_type": b"VARIANT",
            }),
        ])
        self.assertFalse(probe.schema_types_metadata_equal(
            bad_metadata, expected, ignore_metadata_keys=probe.PARQUET_FIELD_ID_KEYS
        ))
        bad_name = pa.schema([
            pa.field("OTHER", pa.int64(), metadata={b"PARQUET:field_id": b"1"}),
            pa.field("PAYLOAD", pa.string(), metadata={
                b"PARQUET:field_id": b"2", b"shirokuma.logical_type": b"VARIANT",
            }),
        ])
        self.assertFalse(probe.schema_types_metadata_equal(
            bad_name, expected, ignore_metadata_keys=probe.PARQUET_FIELD_ID_KEYS
        ))
        bad_type = pa.schema([
            pa.field("ID", pa.string(), metadata={b"PARQUET:field_id": b"1"}),
            pa.field("PAYLOAD", pa.string(), metadata={
                b"PARQUET:field_id": b"2", b"shirokuma.logical_type": b"VARIANT",
            }),
        ])
        self.assertFalse(probe.schema_types_metadata_equal(
            bad_type, expected, ignore_metadata_keys=probe.PARQUET_FIELD_ID_KEYS
        ))

    @unittest.skipUnless(pa is not None, "pyarrow unavailable")
    def test_types_table_contract_check(self) -> None:
        schema = pa.schema([
            pa.field("ID", pa.int64()),
            pa.field("DEC_VALUE", pa.decimal128(38, 10)),
            pa.field("NULL_VALUE", pa.string()),
            pa.field("DATE_VALUE", pa.date32()),
            pa.field("TZ_VALUE", pa.timestamp("us", tz="UTC")),
            pa.field("LTZ_VALUE", pa.timestamp("us", tz="UTC")),
            pa.field("VARIANT_VALUE", pa.string()),
        ])
        ts = dt.datetime(2026, 12, 8, 18, 4, 5, 123456, tzinfo=dt.timezone.utc)
        rows = [
            {
                "ID": 1,
                "DEC_VALUE": decimal.Decimal("12345678901234567890.1234567890"),
                "NULL_VALUE": None,
                "DATE_VALUE": dt.date(2026, 12, 9),
                "TZ_VALUE": ts,
                "LTZ_VALUE": ts,
                "VARIANT_VALUE": '{"big":9007199254740993,"text":"雪","nil":null}',
            },
            {
                "ID": 2, "DEC_VALUE": None, "NULL_VALUE": "present",
                "DATE_VALUE": None, "TZ_VALUE": None, "LTZ_VALUE": None,
                "VARIANT_VALUE": None,
            },
        ]
        table = pa.Table.from_pylist(rows, schema=schema)
        probe.check_types_table(table, "types")
        bad_schema = pa.schema([
            pa.field("ID", pa.int64()),
            pa.field("DEC_VALUE", pa.decimal128(38, 9)),
            *list(schema)[2:],
        ])
        bad_rows = [dict(row) for row in rows]
        bad_table = pa.Table.from_pylist(bad_rows, schema=bad_schema)
        with self.assertRaises(probe.MatrixError):
            probe.check_types_table(bad_table, "bad types")

    @unittest.skipUnless(pa is not None, "pyarrow unavailable")
    def test_paged_and_lh_table_checks(self) -> None:
        ids = list(range(probe.PAGED_ROWS))
        totals = [sum(int(ch) for ch in f"{i:04d}") for i in ids]
        table = pa.table({"ID": ids, "TOTAL": totals})
        probe.verify_paged_table(table, "paged")
        with self.assertRaises(probe.MatrixError):
            probe.verify_paged_table(table.slice(0, 10), "short")
        probe.verify_lh_table_baseline(pa.table({"ID": [1, 2], "LABEL": ["a", "b"]}), "lh")
        with self.assertRaises(probe.MatrixError):
            probe.verify_lh_table_baseline(pa.table({"ID": ["1"], "LABEL": ["a"]}), "lh bad")


if __name__ == "__main__":
    unittest.main(verbosity=2)
