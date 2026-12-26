from __future__ import annotations

import pytest

import shirokumalh as lh
from mock_server import json_reply


def test_device_login_pending_then_approved(server):
    lines: list[str] = []
    sleeps: list[float] = []
    token = lh.login(
        server.origin,
        "sql:read",
        show=lines.append,
        sleep=sleeps.append,
    )
    assert token == server.state.device_token
    assert sleeps == [0.01, 0.01]
    joined = "\n".join(lines)
    assert "verification_uri: " + server.origin + "/?device=1" in joined
    assert "user_code: " + server.state.user_code in joined
    assert "scope: sql:read" in joined
    assert server.state.device_code not in joined
    assert token not in joined

    assert len(server.state.device_requests) == 1
    device_req = server.state.device_requests[0]
    assert device_req["form"] == {"client_id": ["shirokumalh-cli"], "scope": ["sql:read"]}
    assert device_req["content_type"].startswith("application/x-www-form-urlencoded")
    assert "authorization" not in device_req["headers"]

    assert len(server.state.token_requests) == 2
    for req in server.state.token_requests:
        assert req["form"] == {
            "client_id": ["shirokumalh-cli"],
            "device_code": [server.state.device_code],
            "grant_type": ["urn:ietf:params:oauth:grant-type:device_code"],
        }
        assert "authorization" not in req["headers"]

    assert server.state.device_poll_count == 2
    with lh.connect(server.origin, token=token) as conn:
        cur = conn.cursor()
        cur.execute("SELECT 1 AS answer")
        assert cur.fetchall() == [(1,)]
    assert server.state.sql_requests[-1]["authorization"] == token


def test_connect_without_token_uses_device_login(server):
    lines: list[str] = []
    sleeps: list[float] = []
    conn = lh.connect(
        server.origin,
        scope=["sql:read", "sql:write"],
        show=lines.append,
        sleep=sleeps.append,
    )
    try:
        cur = conn.cursor()
        cur.execute("SELECT 1 AS answer")
        assert cur.fetchall() == [(1,)]
        assert server.state.sql_requests[-1]["authorization"] == server.state.device_token
    finally:
        conn.close()
    assert "scope: sql:read sql:write" in "\n".join(lines)


def test_device_login_slow_down_and_error_cases(server):
    server.state.device_sequence = [
        {"status": 400, "body": {"error": "slow_down"}},
        {
            "status": 200,
            "body": {
                "access_token": server.state.device_token,
                "token_type": "Bearer",
                "scope": None,
                "expires_in": 3600,
            },
        },
    ]
    sleeps: list[float] = []
    token = lh.login(server.origin, show=lambda _: None, sleep=sleeps.append)
    assert token == server.state.device_token
    assert sleeps == [0.01, 5.01]

    server.state.device_sequence = [{"status": 400, "body": {"error": "access_denied"}}]
    server.state.device_poll_count = 0
    with pytest.raises(lh.OperationalError) as caught:
        lh.login(server.origin, show=lambda _: None, sleep=lambda _: None)
    assert caught.value.code == "ACCESS_DENIED"

    server.state.device_sequence = [{"status": 400, "body": {"error": "expired_token"}}]
    server.state.device_poll_count = 0
    with pytest.raises(lh.OperationalError) as caught:
        lh.login(server.origin, show=lambda _: None, sleep=lambda _: None)
    assert caught.value.code == "EXPIRED_TOKEN"


def test_device_login_expiry_without_poll(server):
    server.state.device_expires_in = 0.001
    server.state.device_interval = 0.01
    server.state.device_poll_count = 0
    with pytest.raises(lh.OperationalError) as caught:
        lh.login(server.origin, show=lambda _: None, sleep=lambda _: None)
    assert caught.value.code == "EXPIRED_TOKEN"
    assert server.state.device_poll_count == 0


def test_device_login_rejects_invalid_issue_and_token_responses(server):
    server.state.device_issue_override = {
        "device_code": server.state.device_code,
        "user_code": server.state.user_code,
        "verification_uri": "https://other.invalid/?device=1",
        "expires_in": 60,
        "interval": 0.01,
    }
    with pytest.raises(lh.OperationalError) as caught:
        lh.login(server.origin, show=lambda _: None, sleep=lambda _: None)
    assert caught.value.code == "INVALID_RESPONSE"
    server.state.device_issue_override = None

    server.state.device_issue_override = {
        "device_code": server.state.device_code,
        "user_code": server.state.user_code,
        "verification_uri": server.origin + "/?device=1&code=" + server.state.device_code,
        "expires_in": 60,
        "interval": 0.01,
    }
    with pytest.raises(lh.OperationalError) as caught:
        lh.login(server.origin, show=lambda _: None, sleep=lambda _: None)
    assert caught.value.code == "INVALID_RESPONSE"
    server.state.device_issue_override = None

    server.state.device_issue_override = {
        "device_code": server.state.device_code,
        "user_code": "bad",
        "verification_uri": server.origin + "/?device=1",
        "expires_in": 60,
        "interval": 0.01,
    }
    with pytest.raises(lh.OperationalError) as caught:
        lh.login(server.origin, show=lambda _: None, sleep=lambda _: None)
    assert caught.value.code == "INVALID_RESPONSE"
    server.state.device_issue_override = None

    server.state.device_sequence = [
        {
            "status": 200,
            "body": {
                "access_token": server.state.device_token,
                "token_type": "Bearer",
                "scope": "sql:admin",
                "expires_in": 3600,
            },
        }
    ]
    server.state.device_poll_count = 0
    with pytest.raises(lh.OperationalError) as caught:
        lh.login(server.origin, "sql:read", show=lambda _: None, sleep=lambda _: None)
    assert caught.value.code == "INVALID_RESPONSE"

    server.state.device_sequence = [
        {
            "status": 200,
            "body": {
                "access_token": server.state.device_token,
                "token_type": "Basic",
                "scope": None,
                "expires_in": 3600,
            },
        }
    ]
    server.state.device_poll_count = 0
    with pytest.raises(lh.OperationalError) as caught:
        lh.login(server.origin, "sql:read", show=lambda _: None, sleep=lambda _: None)
    assert caught.value.code == "INVALID_RESPONSE"


def test_logout_revokes_device_token(server):
    token = lh.login(server.origin, show=lambda _: None, sleep=lambda _: None)
    conn = lh.connect(server.origin, token=token)
    cur = conn.cursor()
    cur.execute("SELECT 1 AS answer")
    assert cur.fetchall() == [(1,)]
    lh.logout(server.origin, token)
    assert server.state.logout_requests[-1]["authorization"] == token
    assert server.state.logout_requests[-1]["client"] == "CLI"
    with pytest.raises(lh.OperationalError):
        cur.execute("SELECT 1 AS answer")
    # A second logout is accepted as already logged out.
    lh.logout(server.origin, token)
    conn.close()


def test_device_login_token_cannot_issue_pat(server):
    token = lh.login(server.origin, show=lambda _: None, sleep=lambda _: None)
    assert token.startswith("lhc.")
    before = len(server.state.pat_requests)
    with pytest.raises(lh.OperationalError) as caught:
        lh.create_pat(server.origin, token, role="READER", expires_at=1735689600000)
    assert caught.value.status == 401
    assert server.state.pat_requests[-1]["authorization"] == token
    assert server.state.pat_tokens == {}
    with lh.connect(server.origin, token=token) as conn:
        with pytest.raises(lh.OperationalError) as caught:
            conn.create_pat(role="READER", expires_at=1735689600000)
        assert caught.value.status == 401
    assert server.state.pat_tokens == {}
    assert len(server.state.pat_requests) == before + 2
    # Issuance succeeds only with the interactive SQL session Bearer token.
    pat = lh.create_pat(server.origin, server.state.session_token, "READER", 1735689600000)
    assert pat["token"].startswith("lhp.")


def test_pat_create_connect_and_revoke(server):
    session_token = server.state.session_token
    with lh.connect(server.origin, token=session_token) as session_conn:
        pat = session_conn.create_pat(role="ANALYST", expires_at=1735689600123)
        assert set(pat) >= {"token", "id"}
        assert pat["token"].startswith("lhp.")
        assert pat["id"]
        create_req = server.state.pat_requests[-1]
        assert create_req["method"] == "POST"
        assert create_req["path"] == "/v1/pats"
        assert create_req["authorization"] == session_token
        assert create_req["json"] == {
            "role": "ANALYST",
            "expires_at": 1735689600123,
            "purpose": "read",
        }
        assert create_req["content_type"] == "application/json"

        with lh.connect(server.origin, token=pat["token"]) as pat_conn:
            cur = pat_conn.cursor()
            cur.execute("SELECT 1 AS answer")
            assert cur.fetchall() == [(1,)]
            assert server.state.sql_requests[-1]["authorization"] == pat["token"]
            # Direct Bearer presentation: no device or token exchange occurs.
            assert len(server.state.device_requests) == 0
            assert len(server.state.token_requests) == 0

            # A PAT is not an interactive SQL session and cannot issue another PAT.
            with pytest.raises(lh.OperationalError) as pat_issue:
                pat_conn.create_pat(role="ANALYST", expires_at=1735689600123)
            assert pat_issue.value.status == 401

            session_conn.revoke_pat(pat["id"])
            revoke_req = server.state.pat_requests[-1]
            assert revoke_req["method"] == "DELETE"
            assert revoke_req["path"] == "/v1/pats/" + pat["id"]
            assert revoke_req["authorization"] == session_token

            with pytest.raises(lh.OperationalError) as caught:
                cur.execute("SELECT 1 AS answer")
            assert caught.value.status == 401
            assert caught.value.code == "INVALID_TOKEN"
            assert hasattr(caught.value, "query_id")




def test_module_pat_helpers_and_validation(server):
    pat = lh.create_pat(
        server.origin,
        server.state.session_token,
        "READER",
        1735689600999,
        "read",
    )
    assert server.state.pat_requests[-1]["json"]["purpose"] == "read"
    with lh.connect(server.origin, token=pat["token"]) as pat_conn:
        assert pat_conn.cursor().execute("SELECT 1 AS answer").fetchall() == [(1,)]
    lh.revoke_pat(server.origin, server.state.session_token, pat["id"])
    assert server.state.pat_requests[-1]["method"] == "DELETE"
    assert server.state.pat_requests[-1]["id"] == pat["id"]
    with lh.connect(server.origin, token=pat["token"]) as revoked_conn:
        with pytest.raises(lh.OperationalError):
            revoked_conn.cursor().execute("SELECT 1 AS answer")

    before = len(server.state.pat_requests)
    with pytest.raises(lh.ProgrammingError):
        lh.create_pat(server.origin, server.state.session_token, "", 1735689600000)
    with pytest.raises(lh.ProgrammingError):
        lh.create_pat(server.origin, server.state.session_token, "R", 1735689600000, "write")
    with pytest.raises(lh.ProgrammingError):
        lh.create_pat(server.origin, server.state.session_token, "R", True)
    with pytest.raises(lh.ProgrammingError):
        lh.create_pat(server.origin, server.state.session_token, "R", -1)
    with pytest.raises(lh.ProgrammingError):
        lh.revoke_pat(server.origin, server.state.session_token, "")
    assert len(server.state.pat_requests) == before


def test_pat_server_errors_carry_query_id_and_bad_response_is_rejected(server):
    server.state.pat_error_reply = json_reply(
        400,
        {
            "code": "INVALID_PARAMETER_VALUE",
            "sqlstate": "22023",
            "message": "expires_at must be in the future.",
            "query_id": "pat-err-qid",
        },
        headers={"x-shirokuma-query-id": "pat-err-qid"},
    )
    with pytest.raises(lh.ProgrammingError) as caught:
        lh.create_pat(server.origin, server.state.session_token, "READER", 1735689600000)
    assert caught.value.code == "INVALID_PARAMETER_VALUE"
    assert caught.value.query_id == "pat-err-qid"
    server.state.pat_error_reply = None

    server.state.pat_error_reply = json_reply(
        201,
        {"id": "only-id"},
    )
    with pytest.raises(lh.OperationalError) as caught:
        lh.create_pat(server.origin, server.state.session_token, "READER", 1735689600000)
    assert caught.value.code == "INVALID_RESPONSE"
    server.state.pat_error_reply = None


def test_redirect_is_not_followed_and_token_is_not_forwarded(server):
    with pytest.raises(lh.Error):
        lh.create_pat(server.origin, server.state.session_token, "redirect", 1735689600000)
    assert server.state.evil_hits == 0
    assert all("/v1/evil" not in r["path"] for r in server.state.requests)
