from __future__ import annotations

import datetime as dt
import decimal
import os
import platform
import re
import sys
import threading
import time
import warnings
from pathlib import Path

import pyarrow as pa
import pytest
from adbc_driver_manager import dbapi

from conftest import http_json


UUID4_LOWER = re.compile(
    r"^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$"
)


def token_from_requests(server) -> list[str | None]:
    with server.state.lock:
        return [r["token"] for r in server.state.requests]


def sql_post_bodies(server) -> list[dict]:
    with server.state.lock:
        return [
            r["body"]
            for r in server.state.requests
            if r["method"] == "POST"
            and r["path"] == "/v1/sql"
            and isinstance(r["body"], dict)
            and isinstance(r["body"].get("sql"), str)
        ]


def cancel_sql_bodies(server) -> list[dict]:
    return [
        body
        for body in sql_post_bodies(server)
        if "SYSTEM$CANCEL_QUERY" in body["sql"].upper()
    ]


def wait_for_active_count(server, count: int, timeout: float = 5.0) -> list[dict]:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        with server.state.lock:
            if len(server.state.active) >= count:
                return [dict(value) for value in server.state.active.values()]
        time.sleep(0.02)
    raise AssertionError(f"timed out waiting for {count} active queries")


def connect(adbc_library: Path, server, token: str, **extra):
    kwargs = {"token": token}
    kwargs.update(extra)
    return dbapi.connect(
        driver=str(adbc_library),
        uri=server.url,
        db_kwargs=kwargs,
    )


def test_load_with_standard_manager_and_preserve_types(
    adbc_library, server, issue_pat
):
    _session, pat, _pat_id = issue_pat()
    conn = connect(adbc_library, server, pat)
    try:
        cur = conn.cursor()
        assert cur.execute("SELECT TYPES") is cur
        table = cur.fetch_arrow_table()
        assert isinstance(table, pa.Table)
        assert table.num_rows == 2
        assert table.schema.metadata == {b"fixture": b"types"}
        assert table.schema.field("id").type == pa.int64()
        assert table.schema.field("null_text").type == pa.string()
        assert table.schema.field("amount").type == pa.decimal128(38, 9)
        assert table.schema.field("ratio").type == pa.float64()
        assert table.schema.field("active").type == pa.bool_()
        assert table.schema.field("day").type == pa.date32()
        assert table.schema.field("moment").type == pa.time64("us")
        assert table.schema.field("ts_ntz").type == pa.timestamp("us")
        assert table.schema.field("ts_utc").type == pa.timestamp("us", tz="UTC")
        payload = table.schema.field("payload")
        assert payload.type == pa.string()
        assert payload.metadata == {b"shirokuma.logical_type": b"VARIANT"}
        assert table.schema.field("raw").type == pa.binary()
        assert table.schema.field("vec").type == pa.list_(pa.float32())
        values = table.to_pylist()
        assert values[0]["id"] == 9007199254740993
        assert values[0]["amount"] == decimal.Decimal(
            "12345678901234567890123456789.123456789"
        )
        assert values[0]["day"] == dt.date(2026, 12, 26)
        assert values[0]["ts_utc"] == dt.datetime(
            2026, 12, 26, 1, 2, 3, 456789, tzinfo=dt.timezone.utc
        )
        assert values[0]["raw"] == b"\x00\x01\xff"
        assert values[0]["vec"] == [1.0, 2.0, 3.0]
        assert values[1]["id"] is None
        assert values[1]["amount"] is None
        assert values[1]["payload"] is None
        description = cur.description
        assert description is not None
        assert [column[0] for column in description] == [
            field.name for field in table.schema
        ]
        assert pat in token_from_requests(server)
        cur.close()
    finally:
        conn.close()


def test_control_json_arrow_conversion_and_cursor_reuse(
    adbc_library, server, issue_pat
):
    _session, pat, _pat_id = issue_pat()
    conn = connect(adbc_library, server, pat)
    try:
        cur = conn.cursor()
        cur.execute("SELECT CONTROL")
        table = cur.fetch_arrow_table()
        assert table.schema.field("txt").type == pa.string()
        assert table.schema.field("n").type == pa.int64()
        assert table.schema.field("flag").type == pa.bool_()
        assert table.schema.field("ts").type == pa.timestamp("us", tz="UTC")
        rows = table.to_pylist()
        assert rows[0]["txt"] == "a"
        assert rows[0]["n"] == 42
        assert rows[0]["flag"] is True
        assert rows[0]["ts"] == dt.datetime(
            2026, 12, 26, 0, 0, tzinfo=dt.timezone.utc
        )
        assert rows[1] == {"txt": None, "n": None, "flag": None, "ts": None}

        # Reuse the same cursor for a different query.
        cur.execute("SELECT TYPES")
        batch_reader = cur.fetch_record_batch()
        assert batch_reader.read_all().num_rows == 2
        conn.commit()
        conn.rollback()
        cur.close()
    finally:
        conn.close()


def test_control_sql_type_names_and_fixed_decimals(
    adbc_library, server, issue_pat
):
    _session, pat, _pat_id = issue_pat()
    conn = connect(adbc_library, server, pat)
    try:
        cur = conn.cursor()
        cur.execute("SELECT CONTROL_SQL_TYPES")
        table = cur.fetch_arrow_table()
        assert table.schema.field("txt").type == pa.string()
        assert table.schema.field("txt_len").type == pa.string()
        assert table.schema.field("n").type == pa.int64()
        assert table.schema.field("big").type == pa.int64()
        assert table.schema.field("flag").type == pa.bool_()
        assert table.schema.field("ts").type == pa.timestamp("us", tz="UTC")
        assert table.schema.field("ts_ntz").type == pa.timestamp("us", tz="UTC")
        assert table.schema.field("flt").type == pa.float64()
        assert table.schema.field("fixed").type == pa.decimal128(38, 9)
        assert table.schema.field("dec").type == pa.decimal128(10, 2)
        assert table.schema.field("fixed_int").type == pa.decimal128(38, 0)
        assert table.schema.field("day").type == pa.date32()
        assert table.schema.field("moment").type == pa.time64("us")
        rows = table.to_pylist()
        assert rows[0]["txt"] == "hello"
        assert rows[0]["txt_len"] == "world"
        assert rows[0]["n"] == 42
        assert rows[0]["big"] == 9007199254740993
        assert rows[0]["flag"] is True
        assert rows[0]["ts"] == dt.datetime(
            2026, 12, 26, 0, 0, tzinfo=dt.timezone.utc
        )
        assert rows[0]["flt"] == 1.5
        assert rows[0]["fixed"] == decimal.Decimal(
            "12345678901234567890123456789.123456789"
        )
        assert rows[0]["dec"] == decimal.Decimal("123.45")
        assert rows[0]["fixed_int"] == decimal.Decimal(
            "12345678901234567890123456789012345678"
        )
        assert rows[0]["day"] == dt.date(2026, 12, 26)
        assert rows[0]["moment"] == dt.time(12, 34, 56, 789012)
        assert all(value is None for value in rows[1].values())

        cur.execute("DESCRIBE TABLE TYPED")
        describe = cur.fetch_arrow_table()
        assert describe.schema.field("name").type == pa.string()
        assert describe.schema.field("type").type == pa.string()
        assert describe.to_pylist()[1]["type"] == "NUMBER(38,9)"

        cur.execute("SHOW TABLES")
        show = cur.fetch_arrow_table()
        assert show.schema.field("name").type == pa.string()
        assert show.schema.field("retention_time").type == pa.int64()
        assert "TYPED" in show.column("name").to_pylist()
        cur.close()
    finally:
        conn.close()


def test_pagination_default_and_configured_page_size(
    adbc_library, server, issue_pat
):
    _session, pat, _pat_id = issue_pat()
    conn = connect(adbc_library, server, pat)
    try:
        cur = conn.cursor()
        cur.execute("SELECT LONG 10005")
        table = cur.fetch_arrow_table()
        assert table.num_rows == 10005
        assert table.column("id")[10004].as_py() == 10004
        assert table.column("label")[10004].as_py() == "row-10004"
        sql_bodies = [
            r["body"]
            for r in server.state.sql_requests()
            if r["body"] and "SELECT LONG" in r["body"].get("sql", "")
        ]
        assert sql_bodies and sql_bodies[0]["page_size"] == 10000
        page_gets = [
            r for r in server.state.requests if r["method"] == "GET" and "/pages/" in r["path"]
        ]
        assert [r["path"].rsplit("/", 1)[-1] for r in page_gets] == ["1"]
        assert all(r["token"] == pat for r in page_gets)
        cur.close()
    finally:
        conn.close()

    server.state.clear_requests()
    conn = connect(adbc_library, server, pat, page_size="3")
    try:
        cur = conn.cursor()
        cur.execute("SELECT LONG 8")
        table = cur.fetch_arrow_table()
        assert table.column("id").to_pylist() == list(range(8))
        page_gets = [
            r for r in server.state.requests if r["method"] == "GET" and "/pages/" in r["path"]
        ]
        assert [r["path"].rsplit("/", 1)[-1] for r in page_gets] == ["1", "2"]
        sql_bodies = [
            r["body"]
            for r in server.state.sql_requests()
            if r["body"] and "SELECT LONG" in r["body"].get("sql", "")
        ]
        assert sql_bodies[-1]["page_size"] == 3
        cur.close()
    finally:
        conn.close()


def test_statement_page_size_option(adbc_library, server, issue_pat):
    _session, pat, _pat_id = issue_pat()
    conn = connect(adbc_library, server, pat)
    try:
        cur = conn.cursor(adbc_stmt_kwargs={"page_size": "2"})
        cur.execute("SELECT LONG 5")
        assert cur.fetch_arrow_table().num_rows == 5
        page_gets = [
            r for r in server.state.requests if r["method"] == "GET" and "/pages/" in r["path"]
        ]
        assert len(page_gets) == 2
        cur.close()
    finally:
        conn.close()


def test_cursor_row_iteration_across_pages(adbc_library, server, issue_pat):
    _session, pat, _pat_id = issue_pat()
    conn = connect(adbc_library, server, pat, page_size="2")
    try:
        cur = conn.cursor()
        cur.execute("SELECT LONG 5")
        rows = cur.fetchall()
        assert [row[0] for row in rows] == [0, 1, 2, 3, 4]
        assert rows[4][1] == "row-4"
        cur.execute("SELECT LONG 5")
        assert cur.fetchmany(3) == [(0, "row-0"), (1, "row-1"), (2, "row-2")]
        assert cur.fetchone() == (3, "row-3")
        assert cur.fetchone() == (4, "row-4")
        assert cur.fetchone() is None
        cur.close()
    finally:
        conn.close()


def test_autocommit_option_is_supported_without_warnings(
    adbc_library, server, issue_pat
):
    _session, pat, _pat_id = issue_pat()
    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always")
        conn = connect(adbc_library, server, pat)
    try:
        assert not any(
            "autocommit" in str(entry.message).lower() for entry in caught
        ), [str(entry.message) for entry in caught]
        conn.commit()
        conn.rollback()
    finally:
        conn.close()


def test_metadata_objects_schema_and_info(adbc_library, server, issue_pat):
    _session, pat, _pat_id = issue_pat()
    conn = connect(adbc_library, server, pat)
    try:
        info = conn.adbc_get_info()
        assert info["vendor_name"] == "ShirokumaLH"
        assert info["driver_name"] == "ShirokumaLH ADBC"
        assert info.get("vendor_sql", info.get(3)) is True
        assert info.get("vendor_substrait", info.get(4)) is False
        assert info["driver_adbc_version"] == 1_001_000
        assert conn.adbc_get_table_types() == ["TABLE", "VIEW"]
        assert conn.adbc_get_statistic_names().read_all().num_rows == 0
        assert conn.adbc_get_statistics().read_all().num_rows == 0

        reader = conn.adbc_get_objects()
        objects = reader.read_all()
        assert objects.schema.field("catalog_name").type == pa.string()
        payload = objects.to_pylist()
        catalog_names = [row["catalog_name"] for row in payload]
        assert "ANALYTICS" in catalog_names
        analytics = next(row for row in payload if row["catalog_name"] == "ANALYTICS")
        public = next(
            schema
            for schema in analytics["catalog_db_schemas"]
            if schema["db_schema_name"] == "PUBLIC"
        )
        tables = {table["table_name"]: table for table in public["db_schema_tables"]}
        assert tables["TYPED"]["table_type"] == "TABLE"
        assert tables["TYPED_VIEW"]["table_type"] == "VIEW"
        typed_cols = {c["column_name"]: c for c in tables["TYPED"]["table_columns"]}
        assert typed_cols["ID"]["ordinal_position"] == 1
        assert typed_cols["ID"]["xdbc_type_name"] == "BIGINT"
        assert typed_cols["AMOUNT"]["xdbc_type_name"] == "NUMBER(38,9)"
        assert typed_cols["ID"]["remarks"] == "identifier"
        assert typed_cols["ID"]["xdbc_is_nullable"] == "NO"
        assert typed_cols["NAME"]["xdbc_is_nullable"] == "YES"

        tables_only = conn.adbc_get_objects(
            depth="tables",
            catalog_filter="ANALYTICS",
            db_schema_filter="PUBLIC",
            table_name_filter="TYPED",
        ).read_all().to_pylist()
        assert len(tables_only) == 1
        assert [
            t["table_name"] for t in tables_only[0]["catalog_db_schemas"][0]["db_schema_tables"]
        ] == ["TYPED"]
        assert tables_only[0]["catalog_db_schemas"][0]["db_schema_tables"][0]["table_columns"] == []

        views_only = conn.adbc_get_objects(
            depth="tables", table_types_filter=["VIEW"]
        ).read_all().to_pylist()
        view_names = [
            t["table_name"]
            for catalog in views_only
            for schema in catalog["catalog_db_schemas"]
            for t in schema["db_schema_tables"]
        ]
        assert view_names == ["TYPED_VIEW"]

        catalogs_only = conn.adbc_get_objects(depth="catalogs").read_all().to_pylist()
        assert all(row["catalog_db_schemas"] == [] for row in catalogs_only)
        db_schemas_only = conn.adbc_get_objects(depth="db_schemas").read_all().to_pylist()
        assert any(
            schema["db_schema_name"] == "PUBLIC"
            and schema["db_schema_tables"] == []
            for catalog in db_schemas_only
            for schema in catalog["catalog_db_schemas"]
        )
        none_objects = conn.adbc_get_objects(catalog_filter="NOPE").read_all()
        assert none_objects.num_rows == 0

        filtered_columns = conn.adbc_get_objects(
            depth="columns",
            catalog_filter="ANALYTICS",
            db_schema_filter="PUBLIC",
            table_name_filter="TYPED",
            column_name_filter="PAY%",
        ).read_all().to_pylist()
        typed_table = next(
            t
            for t in filtered_columns[0]["catalog_db_schemas"][0]["db_schema_tables"]
            if t["table_name"] == "TYPED"
        )
        assert [c["column_name"] for c in typed_table["table_columns"]] == ["PAYLOAD"]

        schema = conn.adbc_get_table_schema(
            "TYPED", catalog_filter="ANALYTICS", db_schema_filter="PUBLIC"
        )
        assert schema.field("ID").type == pa.int64()
        assert not schema.field("ID").nullable
        assert schema.field("AMOUNT").type == pa.decimal128(38, 9)
        assert schema.field("NAME").type == pa.string()
        assert schema.field("PAYLOAD").type == pa.string()
        assert schema.field("PAYLOAD").metadata == {
            b"shirokuma.logical_type": b"VARIANT"
        }
        assert schema.field("TS").type == pa.timestamp("us", tz="UTC")
        assert schema.field("TS_UTC").type == pa.timestamp("us", tz="UTC")
        assert schema.field("VEC").type == pa.list_(
            pa.field("item", pa.float32(), nullable=False), 3
        )
        assert schema.field("RAW").type == pa.binary()
        assert schema.field("DAY").type == pa.date32()
        assert schema.field("MOMENT").type == pa.time64("us")
        sql_texts = [
            r["body"]["sql"]
            for r in server.state.sql_requests()
            if r["body"] and "sql" in r["body"]
        ]
        assert any(sql.startswith("SHOW DATABASES") for sql in sql_texts)
        assert not any(sql.upper().startswith("SELECT * FROM") for sql in sql_texts)
    finally:
        conn.close()


def test_table_schema_uses_session_timezone(adbc_library, server, issue_pat):
    server.state.session_timezone = "Asia/Tokyo"
    _session, pat, _pat_id = issue_pat()
    conn = connect(adbc_library, server, pat)
    try:
        schema = conn.adbc_get_table_schema(
            "TYPED", catalog_filter="ANALYTICS", db_schema_filter="PUBLIC"
        )
        assert schema.field("TS").type == pa.timestamp("us", tz="Asia/Tokyo")
        assert schema.field("TS_UTC").type == pa.timestamp("us", tz="UTC")
    finally:
        conn.close()


def test_error_includes_code_sqlstate_and_query_id(
    adbc_library, server, issue_pat
):
    _session, pat, _pat_id = issue_pat()
    conn = connect(adbc_library, server, pat)
    try:
        cur = conn.cursor()
        with pytest.raises(dbapi.Error) as excinfo:
            cur.execute("SELECT ERROR")
        message = str(excinfo.value)
        assert "SYNTAX_ERROR" in message
        assert "query_id=11111111-1111-4111-8111-111111111111" in message
        assert getattr(excinfo.value, "sqlstate", None) == "42000"
        assert pat not in message

        with pytest.raises(dbapi.Error) as header_only:
            cur.execute("SELECT ERROR_HEADER_ONLY")
        assert "query_id=22222222-2222-4222-8222-222222222222" in str(header_only.value)

        with pytest.raises(dbapi.Error) as body_only:
            cur.execute("SELECT ERROR_BODY_ONLY")
        assert "OBJECT_NOT_FOUND" in str(body_only.value)
        assert "query_id=33333333-3333-4333-8333-333333333333" in str(body_only.value)

        cur.execute("SELECT CONTROL")
        assert cur.fetch_arrow_table().num_rows == 2
        cur.close()
    finally:
        conn.close()


def test_pat_revocation_and_expiry_are_reflected(adbc_library, server, issue_pat):
    session, pat, pat_id = issue_pat()
    conn = connect(adbc_library, server, pat)
    try:
        cur = conn.cursor()
        cur.execute("SELECT CONTROL")
        assert cur.fetch_arrow_table().num_rows == 2
        status, payload = http_json(
            server.url + "/v1/pats/" + pat_id, "DELETE", session
        )
        assert status == 204, payload
        with pytest.raises(dbapi.Error) as revoked:
            cur.execute("SELECT CONTROL")
        assert "invalid_token" in str(revoked.value)
        assert pat not in str(revoked.value)
        cur.close()
    finally:
        conn.close()

    # A new connection with the revoked PAT is rejected as well.
    conn = connect(adbc_library, server, pat)
    try:
        with pytest.raises(dbapi.Error) as revoked_new:
            conn.cursor().execute("SELECT CONTROL")
        assert "invalid_token" in str(revoked_new.value)
    finally:
        conn.close()

    # An expired PAT is rejected on the next statement.
    _session, short_pat, _short_id = issue_pat(expires_in_ms=150)
    conn = connect(adbc_library, server, short_pat)
    try:
        cur = conn.cursor()
        cur.execute("SELECT CONTROL")
        assert cur.fetch_arrow_table().num_rows == 2
        time.sleep(0.25)
        with pytest.raises(dbapi.Error) as expired:
            cur.execute("SELECT CONTROL")
        assert "invalid_token" in str(expired.value)
        cur.close()
    finally:
        conn.close()


def test_pat_revocation_between_pages_is_reflected(adbc_library, server, issue_pat):
    session, pat, pat_id = issue_pat()
    conn = connect(adbc_library, server, pat, page_size="2")
    try:
        cur = conn.cursor()
        cur.execute("SELECT LONG 6")
        status, payload = http_json(
            server.url + "/v1/pats/" + pat_id, "DELETE", session
        )
        assert status == 204, payload
        with pytest.raises(Exception) as excinfo:
            cur.fetch_arrow_table()
        assert "invalid_token" in str(excinfo.value)
        assert pat not in str(excinfo.value)
        page_gets = [
            r for r in server.state.requests if r["method"] == "GET" and "/pages/" in r["path"]
        ]
        assert page_gets, "next page was not requested"
        cur.close()
    finally:
        conn.close()


def test_cancel_sends_cancel_query_and_reports_cancelled(
    adbc_library, server, issue_pat
):
    _session, pat, _pat_id = issue_pat()
    conn = connect(adbc_library, server, pat)
    try:
        cur = conn.cursor()
        # Cancel while idle is a harmless no-op and must not affect the next execute.
        cur.adbc_cancel()
        server.state.slow_started.clear()
        result: dict[str, BaseException | None] = {"error": None}

        def run_slow() -> None:
            try:
                cur.execute("SELECT SLOW")
            except BaseException as error:  # noqa: BLE001
                result["error"] = error

        worker = threading.Thread(target=run_slow, daemon=True)
        worker.start()
        assert server.state.slow_started.wait(timeout=5), "slow query did not start"
        cur.adbc_cancel()
        worker.join(timeout=5)
        assert not worker.is_alive(), "execute did not observe cancellation"
        error = result["error"]
        assert error is not None
        message = str(error)
        assert "QUERY_CANCELLED" in message
        assert "query_id=" in message
        assert getattr(error, "sqlstate", None) == "57014"
        sqls = [body["sql"] for body in sql_post_bodies(server)]
        assert any("SYSTEM$CANCEL_QUERY" in sql.upper() for sql in sqls)
        assert not any(
            sql.strip().upper().startswith("ALTER SESSION SET QUERY_TAG")
            for sql in sqls
        )
        slow_bodies = [body for body in sql_post_bodies(server) if body["sql"] == "SELECT SLOW"]
        assert len(slow_bodies) == 1
        assert UUID4_LOWER.fullmatch(slow_bodies[0]["client_request_id"])
        assert not server.state.active
        # The connection/cursor remains usable after cancellation.
        cur.execute("SELECT CONTROL")
        assert cur.fetch_arrow_table().num_rows == 2
        cur.close()
    finally:
        conn.close()


def test_client_request_id_is_fresh_uuidv4_for_each_statement(
    adbc_library, server, issue_pat
):
    _session, pat, _pat_id = issue_pat()
    conn = connect(adbc_library, server, pat)
    try:
        server.state.clear_requests()
        cur = conn.cursor()
        cur.execute("SELECT CONTROL")
        cur.fetch_arrow_table()
        cur.execute("SELECT TYPES")
        cur.fetch_arrow_table()
        conn.adbc_get_objects(depth="catalogs").read_all()
        bodies = sql_post_bodies(server)
        assert len(bodies) >= 3
        ids = [body.get("client_request_id") for body in bodies]
        assert all(isinstance(value, str) and UUID4_LOWER.fullmatch(value) for value in ids)
        assert len(set(ids)) == len(ids)
        assert not any(
            body["sql"].strip().upper().startswith("ALTER SESSION SET QUERY_TAG")
            for body in bodies
        )
        cur.close()
    finally:
        conn.close()


def test_user_query_tag_is_not_overwritten(adbc_library, server, issue_pat):
    _session, pat, _pat_id = issue_pat()
    conn = connect(adbc_library, server, pat)
    try:
        cur = conn.cursor()
        cur.execute("ALTER SESSION SET QUERY_TAG = 'user-retained-tag'")
        cur.fetch_arrow_table()
        with server.state.lock:
            assert server.state.tokens[pat]["query_tag"] == "user-retained-tag"

        server.state.clear_requests()
        cur.execute("SELECT CONTROL")
        cur.fetch_arrow_table()
        bodies = sql_post_bodies(server)
        assert [body["sql"] for body in bodies] == ["SELECT CONTROL"]
        with server.state.lock:
            assert server.state.tokens[pat]["query_tag"] == "user-retained-tag"

        server.state.slow_started.clear()
        result: dict[str, BaseException | None] = {"error": None}

        def run_slow() -> None:
            try:
                cur.execute("SELECT SLOW")
            except BaseException as error:  # noqa: BLE001
                result["error"] = error

        worker = threading.Thread(target=run_slow, daemon=True)
        worker.start()
        active = wait_for_active_count(server, 1)
        slow_bodies = [body for body in sql_post_bodies(server) if body["sql"] == "SELECT SLOW"]
        assert len(slow_bodies) == 1
        assert active[0]["query_tag"] == "user-retained-tag"
        assert active[0]["client_request_id"] == slow_bodies[0]["client_request_id"]
        cur.adbc_cancel()
        worker.join(timeout=5)
        assert not worker.is_alive()
        assert result["error"] is not None
        with server.state.lock:
            assert server.state.tokens[pat]["query_tag"] == "user-retained-tag"
        assert not any(
            body["sql"].strip().upper().startswith("ALTER SESSION SET QUERY_TAG")
            for body in sql_post_bodies(server)
            if body["sql"] != "ALTER SESSION SET QUERY_TAG = 'user-retained-tag'"
        )
        cur.close()
    finally:
        conn.close()


def release_slow_queries(server, workers) -> None:
    with server.state.lock:
        for entry in server.state.active.values():
            entry["cancel"].set()
    for worker in workers:
        worker.join(timeout=5)


def test_cancel_shared_pat_does_not_cancel_other_statement(
    adbc_library, server, issue_pat
):
    _session, pat, _pat_id = issue_pat()
    with server.state.lock:
        server.state.tokens[pat]["query_tag"] = "shared-user-tag"
    conn1 = connect(adbc_library, server, pat)
    conn2 = connect(adbc_library, server, pat)
    workers: list[threading.Thread] = []

    try:
        cur1 = conn1.cursor()
        cur2 = conn2.cursor()
        server.state.slow_started.clear()
        result1: dict[str, BaseException | None] = {"error": None}
        result2: dict[str, BaseException | None] = {"error": None}

        def run_slow(cursor, result) -> None:
            try:
                cursor.execute("SELECT SLOW")
            except BaseException as error:  # noqa: BLE001
                result["error"] = error

        worker1 = threading.Thread(target=run_slow, args=(cur1, result1), daemon=True)
        workers.append(worker1)
        worker1.start()
        first = wait_for_active_count(server, 1)
        assert len(first) == 1
        query1_id = first[0]["query_id"]
        first_request_id = first[0]["client_request_id"]
        assert UUID4_LOWER.fullmatch(first_request_id)

        worker2 = threading.Thread(target=run_slow, args=(cur2, result2), daemon=True)
        workers.append(worker2)
        worker2.start()
        active = wait_for_active_count(server, 2)
        assert len(active) == 2
        by_id = {entry["query_id"]: entry for entry in active}
        assert len(by_id) == 2
        assert query1_id in by_id
        query2 = next(entry for entry in active if entry["query_id"] != query1_id)
        query2_id = query2["query_id"]
        assert query2["client_request_id"] != first_request_id
        assert UUID4_LOWER.fullmatch(query2["client_request_id"])
        assert all(entry["query_tag"] == "shared-user-tag" for entry in active)

        cur1.adbc_cancel()
        worker1.join(timeout=5)
        assert not worker1.is_alive()
        assert result1["error"] is not None
        assert "QUERY_CANCELLED" in str(result1["error"])
        with server.state.lock:
            still_active = set(server.state.active)
        assert query1_id not in still_active
        assert query2_id in still_active
        cancels = cancel_sql_bodies(server)
        assert len(cancels) == 1
        assert query1_id in cancels[0]["sql"]
        assert query2_id not in cancels[0]["sql"]
        assert worker2.is_alive()

        cur2.adbc_cancel()
        worker2.join(timeout=5)
        assert not worker2.is_alive()
        assert result2["error"] is not None
        assert "QUERY_CANCELLED" in str(result2["error"])
        cancels = cancel_sql_bodies(server)
        assert len(cancels) == 2
        assert any(query1_id in body["sql"] for body in cancels)
        assert any(query2_id in body["sql"] for body in cancels)
        assert all(
            UUID4_LOWER.fullmatch(body["client_request_id"]) for body in cancels
        )
        slow_bodies = [
            body for body in sql_post_bodies(server) if body["sql"] == "SELECT SLOW"
        ]
        assert {
            body["client_request_id"] for body in slow_bodies
        } == {first_request_id, query2["client_request_id"]}
        assert not any(
            body["sql"].strip().upper().startswith("ALTER SESSION SET QUERY_TAG")
            for body in sql_post_bodies(server)
        )
        cur1.close()
        cur2.close()
    finally:
        release_slow_queries(server, workers)
        conn1.close()
        conn2.close()


def test_cancel_old_server_without_client_request_id_refuses(
    adbc_library, server, issue_pat
):
    _session, pat, _pat_id = issue_pat()
    server.state.include_client_request_id = False
    conn = connect(adbc_library, server, pat)
    workers: list[threading.Thread] = []
    try:
        cur = conn.cursor()
        server.state.slow_started.clear()
        result: dict[str, BaseException | None] = {"error": None}

        def run_slow() -> None:
            try:
                cur.execute("SELECT SLOW")
            except BaseException as error:  # noqa: BLE001
                result["error"] = error

        worker = threading.Thread(target=run_slow, daemon=True)
        workers.append(worker)
        worker.start()
        active = wait_for_active_count(server, 1)
        assert len(active) == 1
        with pytest.raises(dbapi.Error) as excinfo:
            cur.adbc_cancel()
        message = str(excinfo.value)
        assert "client_request_id" in message
        assert "refusing to cancel" in message
        assert cancel_sql_bodies(server) == []
        worker.join(timeout=5)
        assert not worker.is_alive()
        assert result["error"] is not None
        assert "QUERY_CANCELLED" in str(result["error"])
        cur.close()
    finally:
        release_slow_queries(server, workers)
        conn.close()


def test_cancel_ambiguous_client_request_id_refuses(
    adbc_library, server, issue_pat
):
    _session, pat, _pat_id = issue_pat()
    server.state.duplicate_active_responses = True
    conn = connect(adbc_library, server, pat)
    workers: list[threading.Thread] = []
    try:
        cur = conn.cursor()
        server.state.slow_started.clear()
        result: dict[str, BaseException | None] = {"error": None}

        def run_slow() -> None:
            try:
                cur.execute("SELECT SLOW")
            except BaseException as error:  # noqa: BLE001
                result["error"] = error

        worker = threading.Thread(target=run_slow, daemon=True)
        workers.append(worker)
        worker.start()
        wait_for_active_count(server, 1)
        with pytest.raises(dbapi.Error) as excinfo:
            cur.adbc_cancel()
        message = str(excinfo.value)
        assert "ambiguous" in message
        assert "refusing to cancel" in message
        assert cancel_sql_bodies(server) == []
        worker.join(timeout=5)
        assert not worker.is_alive()
        assert result["error"] is not None
        assert "QUERY_CANCELLED" in str(result["error"])
        cur.close()
    finally:
        release_slow_queries(server, workers)
        conn.close()


def test_cancel_failure_then_concurrent_close_is_safe(
    adbc_library, server, issue_pat
):
    _session, pat, _pat_id = issue_pat()
    server.state.include_client_request_id = False
    conn = connect(adbc_library, server, pat)
    workers: list[threading.Thread] = []
    try:
        cur = conn.cursor()
        server.state.slow_started.clear()
        result: dict[str, BaseException | None] = {"error": None}

        def run_slow() -> None:
            try:
                cur.execute("SELECT SLOW")
            except BaseException as error:  # noqa: BLE001
                result["error"] = error

        worker = threading.Thread(target=run_slow, daemon=True)
        workers.append(worker)
        worker.start()
        wait_for_active_count(server, 1)
        with pytest.raises(dbapi.Error) as excinfo:
            cur.adbc_cancel()
        assert "client_request_id" in str(excinfo.value)
        close_errors: list[BaseException] = []

        def close_connection() -> None:
            try:
                conn.close()
            except BaseException as error:  # noqa: BLE001
                close_errors.append(error)

        closer = threading.Thread(target=close_connection, daemon=True)
        closer.start()
        closer.join(timeout=5)
        worker.join(timeout=5)
        assert not closer.is_alive()
        assert not worker.is_alive()
        assert close_errors == []
        assert result["error"] is not None
        assert "QUERY_CANCELLED" in str(result["error"])
    finally:
        release_slow_queries(server, workers)
        conn.close()


def test_connection_cancel_handle_stops_statement(adbc_library, server, issue_pat):
    _session, pat, _pat_id = issue_pat()
    conn = connect(adbc_library, server, pat)
    try:
        cur = conn.cursor()
        server.state.slow_started.clear()
        result: dict[str, BaseException | None] = {"error": None}

        def run_slow() -> None:
            try:
                cur.execute("SELECT SLOW")
            except BaseException as error:  # noqa: BLE001
                result["error"] = error

        worker = threading.Thread(target=run_slow, daemon=True)
        worker.start()
        assert server.state.slow_started.wait(timeout=5)
        conn.adbc_cancel()
        worker.join(timeout=5)
        assert not worker.is_alive()
        assert result["error"] is not None
        assert "QUERY_CANCELLED" in str(result["error"])
        cur.close()
    finally:
        conn.close()


def test_load_via_driver_manifest(adbc_library, server, issue_pat, tmp_path):
    _session, pat, _pat_id = issue_pat()
    if sys.platform == "darwin":
        os_name = "macos"
    elif sys.platform.startswith("linux"):
        os_name = "linux"
    else:
        pytest.skip("manifest test is for macOS/Linux")
    machine = platform.machine().lower()
    arch = "arm64" if machine in ("arm64", "aarch64") else "amd64"
    manifest = tmp_path / "adbc_driver_shirokumalh.toml"
    manifest.write_text(
        "manifest_version = 1\n"
        'name = "ShirokumaLH ADBC"\n'
        'version = "0.1.0"\n'
        "[Driver]\n"
        'entrypoint = "AdbcDriverShirokumalhInit"\n'
        f"shared = {{ {os_name}_{arch} = {str(adbc_library)!r} }}\n"
        .replace("'", '"'),
        encoding="utf-8",
    )
    conn = dbapi.connect(
        driver=str(manifest),
        uri=server.url,
        db_kwargs={"token": pat},
    )
    try:
        cur = conn.cursor()
        cur.execute("SELECT CONTROL")
        assert cur.fetch_arrow_table().num_rows == 2
        cur.close()
    finally:
        conn.close()


def test_missing_options_and_unknown_option_are_rejected(adbc_library, server):
    with pytest.raises(dbapi.Error):
        dbapi.connect(driver=str(adbc_library), uri=server.url)
    with pytest.raises(dbapi.Error):
        dbapi.connect(
            driver=str(adbc_library),
            uri=server.url,
            db_kwargs={"token": "x", "bogus": "1"},
        )


@pytest.mark.parametrize("option", ["adbc_current_catalog", "adbc_current_db_schema"])
def test_unsupported_session_selection(adbc_library, server, issue_pat, option):
    _, pat, _ = issue_pat()
    with connect(adbc_library, server, pat) as conn:
        with pytest.raises(dbapi.NotSupportedError):
            setattr(conn, option, "OTHER")
        with pytest.raises(dbapi.NotSupportedError):
            getattr(conn, option)


@pytest.mark.parametrize("page", [0, 1])
def test_missing_ipc_terminator(adbc_library, server, issue_pat, page):
    _, pat, _ = issue_pat()
    server.state.truncate_page = page
    with connect(adbc_library, server, pat, page_size="2") as conn:
        with conn.cursor() as cur:
            with pytest.raises((dbapi.Error, pa.ArrowException, OSError), match="incomplete Arrow IPC"):
                cur.execute("SELECT LONG 4")
                cur.fetch_arrow_table()


@pytest.mark.parametrize("stage", ["discovery", "cancel"])
def test_stalled_cancel_request(adbc_library, server, issue_pat, stage):
    _, pat, _ = issue_pat()
    server.state.stall_cancel_at = stage
    with connect(adbc_library, server, pat) as conn:
        with conn.cursor() as cur:
            def execute():
                try:
                    cur.execute("SELECT SLOW")
                except dbapi.Error:
                    pass

            worker = threading.Thread(target=execute, daemon=True)
            worker.start()
            try:
                assert wait_for_active_count(server, 1)
                start = time.monotonic()
                with pytest.raises(dbapi.Error, match="cancellation deadline"):
                    cur.adbc_cancel()
                assert time.monotonic() - start < 4
                worker.join(timeout=1)
                assert not worker.is_alive()
            finally:
                server.state.resume_cancel.set()
                release_slow_queries(server, [worker])
