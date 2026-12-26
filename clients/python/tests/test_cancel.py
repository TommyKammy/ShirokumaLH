from __future__ import annotations

import threading
import time

import pytest

import shirokumalh as lh
from mock_server import CLIENT_REQUEST_ID_RE, WAREHOUSE_ID
from test_dbapi import connect

UNRELATED_CLIENT_REQUEST_ID = "12345678-1234-4123-8123-123456789abc"
UNRELATED_QUERY_ID = "99999999-9999-4999-8999-999999999999"


def cancel_sql_requests(server):
    return [
        req
        for req in server.state.sql_requests
        if isinstance(req.get("body"), dict)
        and str(req["body"].get("sql", "")).startswith("SELECT SYSTEM$CANCEL_QUERY('")
    ]


def assert_no_query_tag_mutation(server):
    assert all(req["path"] != "/v1/session" for req in server.state.requests)
    assert all(
        "ALTER SESSION" not in str((req.get("body") or {}).get("sql", "")).upper()
        for req in server.state.sql_requests
    )


def test_cancel_running_query_matches_client_request_id_and_cancels(server):
    result: dict[str, object] = {}

    def worker(cur):
        try:
            cur.execute("SELECT slow_cancel")
            result["rows"] = cur.fetchall()
        except BaseException as exc:  # noqa: BLE001
            result["error"] = exc

    with connect(server) as conn:
        cur = conn.cursor()
        thread = threading.Thread(target=worker, args=(cur,), daemon=True)
        thread.start()
        slow = server.wait_slow_started()
        try:
            request = next(
                req for req in server.state.sql_requests if req["body"]["sql"] == "SELECT slow_cancel"
            )
            cid = request["body"]["client_request_id"]
            assert CLIENT_REQUEST_ID_RE.fullmatch(cid)
            assert cur.client_request_id == cid
            assert slow.client_request_id == cid

            assert cur.cancel() is True
            thread.join(timeout=5.0)
            assert not thread.is_alive()
        finally:
            slow.finished.wait(timeout=2.0)

        exc = result.get("error")
        assert isinstance(exc, lh.OperationalError)
        assert exc.code == "QUERY_CANCELLED"
        assert exc.sqlstate == "57014"
        assert exc.query_id == slow.query_id
        assert exc.status == 499
        assert cur.query_id == slow.query_id
        assert "rows" not in result

        assert len(server.state.active_requests) >= 1
        assert all(req["authorization"] == server.state.session_token for req in server.state.active_requests)
        cancels = cancel_sql_requests(server)
        assert len(cancels) == 1
        assert cancels[0]["body"]["sql"] == f"SELECT SYSTEM$CANCEL_QUERY('{slow.query_id}')"
        cancel_cid = cancels[0]["body"]["client_request_id"]
        assert CLIENT_REQUEST_ID_RE.fullmatch(cancel_cid)
        assert cancel_cid != cid
        assert_no_query_tag_mutation(server)


def test_cancel_matches_only_client_request_id_when_unrelated_queries_share_tag(server):
    server.state.extra_active = [
        {
            "query_id": UNRELATED_QUERY_ID,
            "query_tag": "shared",
            "warehouse_id": WAREHOUSE_ID,
            "client_request_id": UNRELATED_CLIENT_REQUEST_ID,
        }
    ]
    server.state.query_tag = "shared"
    server.state.slow_query_tag = "shared"
    result: dict[str, object] = {}

    def worker(cur):
        try:
            cur.execute("SELECT slow_cancel")
        except BaseException as exc:  # noqa: BLE001
            result["error"] = exc

    with connect(server) as conn:
        cur = conn.cursor()
        thread = threading.Thread(target=worker, args=(cur,), daemon=True)
        thread.start()
        slow = server.wait_slow_started()
        assert cur.cancel() is True
        thread.join(timeout=5.0)
        exc = result.get("error")
        assert isinstance(exc, lh.OperationalError)
        assert exc.code == "QUERY_CANCELLED"
        assert exc.query_id == slow.query_id

        cancels = cancel_sql_requests(server)
        assert len(cancels) == 1
        assert cancels[0]["body"]["sql"] == f"SELECT SYSTEM$CANCEL_QUERY('{slow.query_id}')"
        assert UNRELATED_QUERY_ID not in cancels[0]["body"]["sql"]
        assert server.state.query_tag == "shared"
        assert_no_query_tag_mutation(server)


def test_cancel_ambiguous_duplicate_client_request_id_rejected(server):
    result: dict[str, object] = {}

    def worker(cur):
        try:
            cur.execute("SELECT slow_cancel")
        except BaseException as exc:  # noqa: BLE001
            result["error"] = exc

    with connect(server) as conn:
        cur = conn.cursor()
        thread = threading.Thread(target=worker, args=(cur,), daemon=True)
        thread.start()
        slow = server.wait_slow_started()
        cid = slow.client_request_id
        server.state.extra_active = [
            {
                "query_id": UNRELATED_QUERY_ID,
                "query_tag": "",
                "warehouse_id": WAREHOUSE_ID,
                "client_request_id": cid,
            }
        ]
        try:
            with pytest.raises(lh.OperationalError) as caught:
                cur.cancel()
            assert caught.value.code == "AMBIGUOUS_CLIENT_REQUEST_ID"
            assert cancel_sql_requests(server) == []
            assert not slow.cancelled.is_set()
        finally:
            slow.cancelled.set()
            thread.join(timeout=5.0)
        exc = result.get("error")
        assert isinstance(exc, lh.OperationalError)
        assert exc.code == "QUERY_CANCELLED"


def test_cancel_old_server_without_client_request_id_rejected(server):
    server.state.active_include_client_request_id = False
    result: dict[str, object] = {}

    def worker(cur):
        try:
            cur.execute("SELECT slow_cancel")
        except BaseException as exc:  # noqa: BLE001
            result["error"] = exc

    with connect(server) as conn:
        cur = conn.cursor()
        thread = threading.Thread(target=worker, args=(cur,), daemon=True)
        thread.start()
        slow = server.wait_slow_started()
        try:
            with pytest.raises(lh.OperationalError) as caught:
                cur.cancel()
            assert caught.value.code == "CLIENT_REQUEST_ID_UNSUPPORTED"
            assert cancel_sql_requests(server) == []
            assert not slow.cancelled.is_set()
        finally:
            slow.cancelled.set()
            thread.join(timeout=5.0)
        exc = result.get("error")
        assert isinstance(exc, lh.OperationalError)
        assert exc.code == "QUERY_CANCELLED"


def test_cancel_waits_for_delayed_client_request_id_match(server):
    server.state.slow_hidden_polls = 2
    server.state.extra_active = [
        {
            "query_id": UNRELATED_QUERY_ID,
            "query_tag": "shared",
            "warehouse_id": WAREHOUSE_ID,
            "client_request_id": UNRELATED_CLIENT_REQUEST_ID,
        }
    ]
    server.state.query_tag = "shared"
    server.state.slow_query_tag = "shared"
    result: dict[str, object] = {}

    def worker(cur):
        try:
            cur.execute("SELECT slow_cancel")
        except BaseException as exc:  # noqa: BLE001
            result["error"] = exc

    with connect(server) as conn:
        cur = conn.cursor()
        thread = threading.Thread(target=worker, args=(cur,), daemon=True)
        thread.start()
        slow = server.wait_slow_started()
        assert cur.cancel() is True
        thread.join(timeout=5.0)
        exc = result.get("error")
        assert isinstance(exc, lh.OperationalError)
        assert exc.code == "QUERY_CANCELLED"
        assert exc.query_id == slow.query_id
        assert server.state.active_poll_count >= 3
        cancels = cancel_sql_requests(server)
        assert len(cancels) == 1
        assert cancels[0]["body"]["sql"] == f"SELECT SYSTEM$CANCEL_QUERY('{slow.query_id}')"
        assert_no_query_tag_mutation(server)


def test_cancel_timeout_is_explicit_and_cancels_nothing(server):
    server.state.slow_hidden_polls = 10_000
    server.state.extra_active = [
        {
            "query_id": UNRELATED_QUERY_ID,
            "query_tag": "",
            "warehouse_id": WAREHOUSE_ID,
            "client_request_id": UNRELATED_CLIENT_REQUEST_ID,
        }
    ]
    result: dict[str, object] = {}

    def worker(cur):
        try:
            cur.execute("SELECT slow_cancel")
        except BaseException as exc:  # noqa: BLE001
            result["error"] = exc

    with connect(server, cancel_timeout=0.2) as conn:
        cur = conn.cursor()
        thread = threading.Thread(target=worker, args=(cur,), daemon=True)
        thread.start()
        slow = server.wait_slow_started()
        try:
            started = time.monotonic()
            with pytest.raises(lh.OperationalError) as caught:
                cur.cancel()
            elapsed = time.monotonic() - started
            assert caught.value.code == "CANCEL_TARGET_NOT_FOUND"
            assert elapsed >= 0.15
            assert elapsed < 1.5
            assert cancel_sql_requests(server) == []
            assert not slow.cancelled.is_set()
            assert server.state.active_poll_count >= 1
        finally:
            slow.cancelled.set()
            thread.join(timeout=5.0)
        exc = result.get("error")
        assert isinstance(exc, lh.OperationalError)
        assert exc.code == "QUERY_CANCELLED"


def test_cancel_concurrent_slow_queries_only_cancels_matching_statement(server):
    results = [{}, {}]

    def worker(index: int, cur: lh.Cursor):
        try:
            cur.execute("SELECT slow_cancel")
        except BaseException as exc:  # noqa: BLE001
            results[index]["error"] = exc

    conn1 = connect(server)
    conn2 = connect(server)
    try:
        cur1 = conn1.cursor()
        cur2 = conn2.cursor()
        thread1 = threading.Thread(target=worker, args=(0, cur1), daemon=True)
        thread2 = threading.Thread(target=worker, args=(1, cur2), daemon=True)
        thread1.start()
        thread2.start()
        slows = server.wait_slow_count(2)
        by_cid = {slow.client_request_id: slow for slow in slows}
        cid1 = cur1.client_request_id
        cid2 = cur2.client_request_id
        assert cid1 and cid2 and cid1 != cid2
        assert set(by_cid) == {cid1, cid2}
        slow1 = by_cid[cid1]
        slow2 = by_cid[cid2]

        assert cur1.cancel() is True
        thread1.join(timeout=5.0)
        assert not thread1.is_alive()
        exc1 = results[0].get("error")
        assert isinstance(exc1, lh.OperationalError)
        assert exc1.code == "QUERY_CANCELLED"
        assert exc1.query_id == slow1.query_id
        assert slow1.cancelled.is_set()
        assert not slow2.cancelled.is_set()
        assert slow2.query_id in server.state.slow
        cancels = cancel_sql_requests(server)
        assert len(cancels) == 1
        assert cancels[0]["body"]["sql"] == f"SELECT SYSTEM$CANCEL_QUERY('{slow1.query_id}')"
    finally:
        if "slow2" in locals():
            slow2.cancelled.set()
        if "thread2" in locals():
            thread2.join(timeout=5.0)
        if "thread1" in locals():
            thread1.join(timeout=5.0)
        conn1.close()
        conn2.close()


def test_cancel_interrupts_local_wait_when_closed(server):
    server.state.slow_hidden_polls = 10_000
    conn = connect(server, cancel_timeout=10.0)
    cur = conn.cursor()
    exec_result: dict[str, object] = {}
    cancel_result: dict[str, object] = {}

    def worker():
        try:
            cur.execute("SELECT slow_cancel")
        except BaseException as exc:  # noqa: BLE001
            exec_result["error"] = exc

    def canceller():
        try:
            cur.cancel()
        except BaseException as exc:  # noqa: BLE001
            cancel_result["error"] = exc

    thread = threading.Thread(target=worker, daemon=True)
    thread.start()
    slow = server.wait_slow_started()
    cancel_thread = threading.Thread(target=canceller, daemon=True)
    cancel_thread.start()
    try:
        deadline = time.monotonic() + 2.0
        while server.state.active_poll_count == 0 and time.monotonic() < deadline:
            time.sleep(0.01)
        conn.close()
        cancel_thread.join(timeout=2.0)
        assert not cancel_thread.is_alive()
        exc = cancel_result.get("error")
        assert isinstance(exc, lh.InterfaceError)
        assert cancel_sql_requests(server) == []
    finally:
        slow.cancelled.set()
        thread.join(timeout=5.0)
        conn.close()
    assert isinstance(exec_result.get("error"), lh.Error)


def test_cancel_without_query_is_noop_and_completed_query_returns_false(server):
    with connect(server) as conn:
        cur = conn.cursor()
        assert cur.cancel() is False
        assert server.state.active_requests == []
        cur.execute("SELECT 1 AS answer")
        assert cur.query_id is not None
        first_cid = cur.client_request_id
        assert first_cid is not None
        assert cur.cancel() is False
        # A direct query_id was already known, so no active query lookup was needed.
        assert server.state.active_requests == []
        cancel_sqls = cancel_sql_requests(server)
        assert len(cancel_sqls) == 1
        assert cancel_sqls[0]["body"]["sql"] == f"SELECT SYSTEM$CANCEL_QUERY('{cur.query_id}')"
        cancel_cid = cancel_sqls[0]["body"]["client_request_id"]
        assert CLIENT_REQUEST_ID_RE.fullmatch(cancel_cid)
        assert cancel_cid != first_cid
        assert cur.client_request_id == first_cid


def test_cancel_after_cursor_close_raises_interface_error(server):
    with connect(server) as conn:
        cur = conn.cursor()
        cur.close()
        with pytest.raises(lh.InterfaceError):
            cur.cancel()
