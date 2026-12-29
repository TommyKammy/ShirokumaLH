from __future__ import annotations

from decimal import Decimal

import pyarrow as pa
import pytest

import shirokumalh as lh
from mock_server import CLIENT_REQUEST_ID_RE, DEFAULT_QID


def connect(server, **kwargs):
    return lh.connect(server.origin, token=server.state.session_token, **kwargs)


def test_module_level_dbapi_contract():
    assert lh.apilevel == "2.0"
    assert lh.threadsafety in (1, 2, 3)
    assert lh.paramstyle == "qmark"
    assert issubclass(lh.InterfaceError, lh.Error)
    assert issubclass(lh.DatabaseError, lh.Error)
    for cls in (
        lh.DataError,
        lh.OperationalError,
        lh.IntegrityError,
        lh.InternalError,
        lh.ProgrammingError,
        lh.NotSupportedError,
    ):
        assert issubclass(cls, lh.DatabaseError)
    assert issubclass(lh.Warning, Exception)
    assert not issubclass(lh.Warning, lh.Error)
    for name in ("STRING", "BINARY", "NUMBER", "DATETIME", "ROWID"):
        assert isinstance(getattr(lh, name), lh.DBAPITypeObject)


def test_connection_and_cursor_context_lifecycle(server):
    conn = connect(server)
    assert server.state.session_token not in repr(conn)
    assert conn.closed is False
    assert conn.origin == server.origin
    pinned = server.state.session_token

    with conn.cursor() as cur:
        returned = cur.execute("SELECT 1 AS answer")
        assert returned is cur
        assert cur.fetch_arrow_table().to_pydict() == {"answer": [1]}
        assert cur.query_id == DEFAULT_QID
    assert cur.closed is True
    with pytest.raises(lh.InterfaceError):
        cur.fetchall()
    with pytest.raises(lh.InterfaceError):
        cur.execute("SELECT 1 AS answer")

    conn.close()
    assert conn.closed is True
    conn.close()
    with pytest.raises(lh.InterfaceError):
        conn.cursor()
    with pytest.raises(lh.InterfaceError):
        conn.commit()
    with pytest.raises(lh.InterfaceError):
        conn.rollback()

    with lh.connect(server.origin, token=pinned) as other:
        assert other.closed is False
        cur = other.cursor()
        cur.execute("SELECT 1 AS answer")
        assert cur.fetchall() == [(1,)]
    assert other.closed is True
    with pytest.raises(lh.InterfaceError):
        cur.fetchone()


def test_connection_execute_convenience(server):
    with connect(server) as conn:
        cur = conn.execute("SELECT 1 AS answer")
        assert isinstance(cur, lh.Cursor)
        assert cur.fetch_arrow_table().to_pydict() == {"answer": [1]}
        assert cur.fetch_arrow_all().num_rows == 1


def test_commit_rollback_are_noops(server):
    with connect(server) as conn:
        assert conn.commit() is None
        assert conn.rollback() is None
        assert conn.autocommit is True
        assert conn.in_transaction is False


def test_execute_fetch_api_and_description(server):
    with connect(server) as conn:
        cur = conn.cursor()
        cur.execute("SELECT simple")
        assert cur.query_id == DEFAULT_QID
        assert cur.rowcount == 3
        description = cur.description
        assert description is not None and len(description) == 4
        assert [entry[0] for entry in description] == ["id", "name", "amount", "flag"]
        assert description[0][1] == lh.NUMBER
        assert description[0][6] is True
        assert description[2][1] == lh.NUMBER
        assert description[2][4] == 10
        assert description[2][5] == 2
        assert all(len(entry) == 7 for entry in description)
        assert cur.lastrowid is None
        assert cur.messages == []
        cur.setinputsizes([None])
        cur.setoutputsizes(None)

        first = cur.fetch_arrow_table()
        assert isinstance(first, pa.Table)
        assert first.num_rows == 3
        assert first.column("id").to_pylist() == [1, 2, 3]
        assert first.column("amount").to_pylist() == [Decimal("10.50"), None, Decimal("-0.01")]

        assert cur.arraysize == 1
        cur.arraysize = 2
        assert cur.fetchmany() == [(1, "one", Decimal("10.50"), True), (2, "two", None, False)]
        assert cur.fetchone() == (3, "three", Decimal("-0.01"), None)
        assert cur.fetchone() is None
        assert cur.fetchmany(5) == []
        assert cur.fetchall() == []
        assert cur.fetch_arrow_table().num_rows == 3

        # A new execute resets row state and starts from the first row again.
        assert cur.execute("SELECT simple") is cur
        assert cur.fetchall() == [
            (1, "one", Decimal("10.50"), True),
            (2, "two", None, False),
            (3, "three", Decimal("-0.01"), None),
        ]
        assert cur.fetchone() is None


def test_cursor_iteration_and_fetchmany_validation(server):
    with connect(server) as conn:
        cur = conn.cursor()
        cur.execute("SELECT simple")
        assert [row[0] for row in cur] == [1, 2, 3]

        cur.execute("SELECT simple")
        assert cur.fetchmany(0) == []
        assert cur.fetchmany(1) == [(1, "one", Decimal("10.50"), True)]
        with pytest.raises(lh.ProgrammingError):
            cur.fetchmany(-1)
        with pytest.raises(lh.ProgrammingError):
            cur.fetchmany("2")  # type: ignore[arg-type]
        assert cur.fetchall()[0][0] == 2


def test_rowcount_for_dml_and_control_status(server):
    with connect(server) as conn:
        cur = conn.cursor()
        cur.execute("SELECT dml_insert")
        assert cur.rowcount == 3
        assert cur.fetchall() == [(3,)]
        assert cur.description[0][0] == "number of rows inserted"

        cur.execute("SHOW TABLES")
        assert cur.rowcount == 2
        assert [entry[0] for entry in cur.description] == ["name", "rows", "ok", "created"]


def test_parameter_binding_qmark_positional_and_mapping(server):
    with connect(server) as conn:
        cur = conn.cursor()
        cur.execute("SELECT ?, ?", (None, "O'Reilly\\x"))
        assert cur.fetchall() == [("SELECT NULL, 'O''Reilly\\\\x'",)]
        cur.execute("SELECT %s, %s", (42, True))
        assert cur.fetchall() == [("SELECT 42, TRUE",)]
        cur.execute("SELECT %(a)s, %(b)s", {"a": Decimal("1.20"), "b": False})
        assert cur.fetchall() == [("SELECT 1.20, FALSE",)]
        # Placeholders inside strings and comments are not substituted.
        cur.execute("SELECT '?' -- ?\n, ?", (7,))
        assert cur.fetchall() == [("SELECT '?' -- ?\n, 7",)]
        cur.execute("SELECT $$?$$, $tag$?$tag$, ?", (9,))
        assert cur.fetchall() == [("SELECT $$?$$, $tag$?$tag$, 9",)]
        with pytest.raises(lh.ProgrammingError):
            cur.execute("SELECT ?, ?", (1,))
        with pytest.raises(lh.ProgrammingError):
            cur.execute("SELECT ?", (1, 2))
        with pytest.raises(lh.ProgrammingError):
            cur.execute("SELECT ?", {"x": 1})
        with pytest.raises(lh.ProgrammingError):
            cur.execute("SELECT %(missing)s", {"a": 1})
        with pytest.raises(lh.ProgrammingError):
            cur.execute("SELECT ?", "abc")
        count_before = len(server.state.sql_requests)
        with pytest.raises(lh.ProgrammingError):
            cur.execute(123)  # type: ignore[arg-type]
        assert len(server.state.sql_requests) == count_before


def test_executemany_executes_each_row_set(server):
    with connect(server) as conn:
        cur = conn.cursor()
        returned = cur.executemany("INSERT INTO t VALUES (?)", [(1,), (2,), (3,)])
        assert returned is cur
        assert cur.rowcount == 3
        inserts = [r for r in server.state.sql_requests if r["body"]["sql"].startswith("INSERT")]
        assert len(inserts) == 3
        assert [r["body"]["sql"] for r in inserts] == [
            "INSERT INTO t VALUES (1)",
            "INSERT INTO t VALUES (2)",
            "INSERT INTO t VALUES (3)",
        ]
        with pytest.raises(lh.ProgrammingError):
            cur.executemany("INSERT INTO t VALUES (?)", "abc")
        cur.executemany("INSERT INTO t VALUES (?)", [])
        with pytest.raises(lh.ProgrammingError):
            cur.fetchone()


def test_execute_options_and_validation(server):
    with connect(server) as conn:
        cur = conn.cursor()
        cur.execute(
            "SELECT paged",
            page_size=10,
            operation_id="01890000-0000-7000-8000-000000000001",
            expected_version=2,
            warehouse_id="0123456789abcdef0123456789abcdef",
        )
        body = server.state.sql_requests[-1]["body"]
        assert body["page_size"] == 10
        assert body["operation_id"] == "01890000-0000-7000-8000-000000000001"
        assert body["expected_version"] == 2
        assert body["warehouse_id"] == "0123456789abcdef0123456789abcdef"
        assert cur.fetch_arrow_table().num_rows == 25

        for bad in (0, 65537, True, "10"):
            before = len(server.state.sql_requests)
            with pytest.raises(lh.ProgrammingError):
                cur.execute("SELECT 1 AS answer", page_size=bad)  # type: ignore[arg-type]
            assert len(server.state.sql_requests) == before
        with pytest.raises(lh.ProgrammingError):
            cur.execute("SELECT 1 AS answer", expected_version=-1)
        with pytest.raises(lh.ProgrammingError):
            cur.execute("SELECT 1 AS answer", operation_id="")


def test_page_size_configuration_precedence(server):
    conn = lh.connect(server.origin, token=server.state.session_token, page_size=7)
    with conn:
        cur = conn.cursor()
        cur.execute("SELECT paged")
        assert server.state.sql_requests[-1]["body"]["page_size"] == 7
        assert cur.fetch_arrow_table().num_rows == 25
        cur.page_size = 5
        cur.execute("SELECT paged")
        assert server.state.sql_requests[-1]["body"]["page_size"] == 5
        cur.execute("SELECT paged", page_size=11)
        assert server.state.sql_requests[-1]["body"]["page_size"] == 11
        cur.page_size = None
        cur.execute("SELECT paged")
        assert server.state.sql_requests[-1]["body"]["page_size"] == 7
        conn.page_size = None
        cur.execute("SELECT paged")
        assert "page_size" not in server.state.sql_requests[-1]["body"]
        with pytest.raises(lh.ProgrammingError):
            conn.page_size = 0
        with pytest.raises(lh.ProgrammingError):
            cur.page_size = 70000


def test_every_sql_post_gets_fresh_lowercase_uuidv4_client_request_id(server):
    with connect(server) as conn:
        cur = conn.cursor()
        cur.execute("SELECT 1 AS answer")
        first_id = cur.client_request_id
        assert first_id is not None and CLIENT_REQUEST_ID_RE.fullmatch(first_id)
        assert server.state.sql_requests[-1]["body"]["client_request_id"] == first_id
        cur.execute("SELECT simple")
        second_id = cur.client_request_id
        assert second_id is not None and second_id != first_id
        assert CLIENT_REQUEST_ID_RE.fullmatch(second_id)
        cur.executemany("INSERT INTO t VALUES (?)", [(1,), (2,)])
        # A completed query's direct query_id can be used without active lookup,
        # and the internal cancel statement still gets its own fresh UUIDv4.
        cur.cancel()
        ids = [req["body"]["client_request_id"] for req in server.state.sql_requests]
        assert len(ids) == len(server.state.sql_requests) == 5
        assert all(isinstance(value, str) and CLIENT_REQUEST_ID_RE.fullmatch(value) for value in ids)
        assert len(set(ids)) == len(ids)
        assert cur.client_request_id == ids[3]


def test_path_prefix_applies_to_login_sql_and_pages(server):
    server.state.path_prefix = "/proxy/lake"
    server.state.paged_rows = 3
    with lh.connect(server.origin, path_prefix="/proxy/lake/", show=lambda _: None, sleep=lambda _: None) as conn:
        assert conn.origin == server.origin
        cur = conn.cursor()
        cur.execute("SELECT paged", page_size=2)
        assert len(cur.fetchall()) == 3
    assert len(server.state.page_requests) == 1
    assert all(req["path"].startswith("/proxy/lake/v1/") for req in server.state.requests)


@pytest.mark.parametrize("prefix", ["//host", "/../api", "/a/./b", "/a?b", "/a#b", "/a%2Fb"])
def test_invalid_path_prefix(prefix):
    with pytest.raises(lh.InterfaceError):
        lh.connect("https://example.invalid", token="test", path_prefix=prefix)


def test_retry_commit_keeps_operation_after_lost_reply(server, monkeypatch):
    with connect(server) as conn:
        attempts = []
        run = conn._run_sql

        def simulate(sql, **kwargs):
            if sql == "COMMIT":
                attempts.append(kwargs["operation_id"])
                if len(attempts) == 1:
                    raise lh.OperationalError("lost reply")
            return run("SELECT simple", **kwargs)

        monkeypatch.setattr(conn, "_run_sql", simulate)
        conn.begin()
        original = conn.transaction_id
        with pytest.raises(lh.OperationalError, match="lost reply"):
            conn.commit()
        assert original and conn.in_transaction and conn.transaction_id == original
        conn.commit()
        assert attempts == [original, original]
        assert not conn.in_transaction and conn.transaction_id is None
        conn.begin()
        assert conn.transaction_id != original
        conn.rollback()
        assert not conn.in_transaction and conn.transaction_id is None
