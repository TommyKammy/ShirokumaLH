from __future__ import annotations

import socket
import time

import pyarrow as pa
import pytest

import shirokumalh as lh
from mock_server import json_reply
from test_dbapi import connect


def test_sql_error_body_query_id(server):
    with connect(server) as conn:
        cur = conn.cursor()
        with pytest.raises(lh.ProgrammingError) as caught:
            cur.execute("SELECT error")
        exc = caught.value
        assert isinstance(exc, lh.DatabaseError)
        assert isinstance(exc, lh.Error)
        assert exc.code == "SYNTAX_ERROR"
        assert exc.sqlstate == "42000"
        assert exc.message == "SQL compilation error."
        assert exc.query_id == "err-qid-body"
        assert exc.queryId == "err-qid-body"
        assert exc.status == 400
        assert exc.status_code == 400
        assert exc.http_status == 400
        assert cur.query_id == "err-qid-body"
        with pytest.raises(lh.ProgrammingError):
            cur.fetchall()


def test_sql_error_query_id_falls_back_to_header(server):
    with connect(server) as conn:
        cur = conn.cursor()
        with pytest.raises(lh.ProgrammingError) as caught:
            cur.execute("SELECT error_header_only")
        exc = caught.value
        assert exc.code == "OBJECT_NOT_FOUND"
        assert exc.sqlstate == "42S02"
        assert exc.query_id == "err-qid-header"
        assert cur.query_id == "err-qid-header"


def test_sql_error_without_query_id_still_has_attribute(server):
    with connect(server) as conn:
        cur = conn.cursor()
        with pytest.raises(lh.ProgrammingError) as caught:
            cur.execute("SELECT error_no_id")
        exc = caught.value
        assert exc.code == "INSUFFICIENT_PRIVILEGES"
        assert hasattr(exc, "query_id")
        assert exc.query_id is None
        assert exc.status == 403


def test_sql_error_body_query_id_preferred_over_header(server):
    with connect(server) as conn:
        cur = conn.cursor()
        with pytest.raises(lh.ProgrammingError) as caught:
            cur.execute("SELECT error_body_and_header")
        assert caught.value.query_id == "err-qid-body-wins"
        assert cur.query_id == "err-qid-body-wins"


@pytest.mark.parametrize(
    ("status", "code", "cls"),
    [
        (400, "SYNTAX_ERROR", lh.ProgrammingError),
        (403, "INSUFFICIENT_PRIVILEGES", lh.ProgrammingError),
        (404, "OBJECT_NOT_FOUND", lh.ProgrammingError),
        (409, "OBJECT_ALREADY_EXISTS", lh.IntegrityError),
        (409, "COMMIT_CONFLICT", lh.IntegrityError),
        (400, "NUMERIC_VALUE_OUT_OF_RANGE", lh.DataError),
        (400, "INVALID_VALUE_FOR_TYPE", lh.DataError),
        (400, "POLICY_VIOLATION", lh.DatabaseError),
        (429, "RESOURCE_LIMIT_EXCEEDED", lh.OperationalError),
        (499, "QUERY_CANCELLED", lh.OperationalError),
        (501, "FEATURE_NOT_SUPPORTED", lh.NotSupportedError),
        (503, "AUTHORIZATION_UNAVAILABLE", lh.OperationalError),
        (504, "STATEMENT_TIMEOUT", lh.OperationalError),
        (500, "INTERNAL_ERROR", lh.InternalError),
    ],
)
def test_error_code_mapping(server, status, code, cls):
    sql = f"SELECT map_{code}"
    server.state.error_routes[sql] = json_reply(
        status,
        {
            "code": code,
            "sqlstate": "42000",
            "message": f"{code} message",
            "query_id": f"qid-{code}",
        },
        headers={"x-shirokuma-query-id": f"qid-{code}"},
    )
    with connect(server) as conn:
        cur = conn.cursor()
        with pytest.raises(cls) as caught:
            cur.execute(sql)
        assert caught.value.code == code
        assert caught.value.query_id == f"qid-{code}"
        assert caught.value.status == status


def test_auth_failure_is_operational_error_with_query_id_attr(server):
    with lh.connect(server.origin, token="not-a-valid-token") as conn:
        cur = conn.cursor()
        with pytest.raises(lh.OperationalError) as caught:
            cur.execute("SELECT 1 AS answer")
        assert caught.value.code == "INVALID_TOKEN"
        assert caught.value.status == 401
        assert caught.value.query_id is None


def test_invalid_response_and_transfer_errors(server):
    with connect(server) as conn:
        cur = conn.cursor()
        with pytest.raises(lh.OperationalError) as caught:
            cur.execute("SELECT invalid_json")
        assert caught.value.code == "INVALID_RESPONSE"
        assert caught.value.query_id == "cccccccc-cccc-4ccc-8ccc-cccccccccccc"

        with pytest.raises(lh.NotSupportedError) as caught:
            cur.execute("SELECT transfer")
        assert caught.value.code == "FEATURE_NOT_SUPPORTED"
        assert caught.value.query_id == "dddddddd-dddd-4ddd-8ddd-dddddddddddd"

        with pytest.raises(lh.OperationalError) as caught:
            cur.execute("SELECT unexpected_type")
        assert caught.value.code == "INVALID_RESPONSE"
        assert caught.value.query_id == "eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee"


def test_json_result_malformed_is_rejected(server):
    server.state.error_routes["SELECT malformed_rows"] = json_reply(
        200,
        {
            "columns": [{"name": "a", "type": "text"}],
            "rows": [["one", "extra"]],
        },
        headers={"x-shirokuma-query-id": "malformed-qid"},
    )
    with connect(server) as conn:
        cur = conn.cursor()
        with pytest.raises(lh.OperationalError) as caught:
            cur.execute("SELECT malformed_rows")
        assert caught.value.code == "INVALID_RESPONSE"
        assert caught.value.query_id == "malformed-qid"

    server.state.error_routes["SELECT unknown_type"] = json_reply(
        200,
        {
            "columns": [{"name": "a", "type": "not-a-type"}],
            "rows": [["one"]],
        },
        headers={"x-shirokuma-query-id": "unknown-type-qid"},
    )
    with connect(server) as conn:
        cur = conn.cursor()
        with pytest.raises(lh.OperationalError) as caught:
            cur.execute("SELECT unknown_type")
        assert caught.value.code == "INVALID_RESPONSE"
        assert caught.value.query_id == "unknown-type-qid"


def test_network_error_and_timeout(server):
    # Reserve a loopback port and close it so the connection is refused.
    sock = socket.socket()
    sock.bind(("127.0.0.1", 0))
    port = sock.getsockname()[1]
    sock.close()
    with lh.connect(f"http://127.0.0.1:{port}", token="token") as conn:
        cur = conn.cursor()
        with pytest.raises(lh.OperationalError) as caught:
            cur.execute("SELECT 1 AS answer")
        assert caught.value.code == "NETWORK_ERROR"
        assert caught.value.query_id is None

    server.state.sleep_sql = 0.6
    with lh.connect(server.origin, token=server.state.session_token, timeout=0.1) as conn:
        cur = conn.cursor()
        started = time.monotonic()
        with pytest.raises(lh.OperationalError) as caught:
            cur.execute("SELECT sleep")
        assert caught.value.code == "TIMEOUT"
        assert caught.value.query_id is None
        assert time.monotonic() - started < 1.0


def test_url_and_token_validation():
    for bad in ("", "ftp://localhost", "http://example.test", "https://user:pass@example.test",
                "https://example.test/path", "https://example.test/?q=1", "https://example.test/#f"):
        with pytest.raises(lh.InterfaceError):
            lh.connect(bad, token="token")
    with pytest.raises(lh.InterfaceError):
        lh.connect("http://127.0.0.1:1", token="bad token")
    with pytest.raises(lh.InterfaceError):
        lh.connect("http://127.0.0.1:1", token="line\r\nbreak")
    with pytest.raises(lh.InterfaceError):
        lh.connect("http://127.0.0.1:1", token="")
    with pytest.raises(lh.InterfaceError):
        lh.connect("http://127.0.0.1:1", token="a", pat="b")
    # HTTPS origins are accepted without connecting; loopback HTTP is accepted.
    conn = lh.Connection("https://example.invalid", "token")
    assert conn.origin == "https://example.invalid"
    conn.close()
    conn = lh.Connection("http://localhost:8000/", "token")
    assert conn.origin == "http://localhost:8000"
    conn.close()


def test_error_attributes_on_client_constructed_exception():
    e = lh.ProgrammingError("message")
    assert e.message == "message"
    assert e.code is None
    assert e.sqlstate is None
    assert e.query_id is None
    assert e.status is None
