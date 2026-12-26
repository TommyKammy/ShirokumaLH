"""Self-contained local HTTP server mimicking the documented ShirokumaLH API."""

from __future__ import annotations

import json
import re
import threading
import time
from dataclasses import dataclass, field
from datetime import date, datetime, timezone
from decimal import Decimal
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any
from urllib.parse import parse_qs, urlsplit

import pyarrow as pa

WAREHOUSE_ID = "0123456789abcdef0123456789abcdef"
CLIENT_REQUEST_ID_RE = re.compile(
    r"^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$"
)
DEFAULT_QID = "11111111-1111-4111-8111-111111111111"
PAGED_QID = "22222222-2222-4222-8222-222222222222"
CONTROL_QID = "33333333-3333-4333-8333-333333333333"
ERROR_QID = "44444444-4444-4444-8444-444444444444"


def arrow_bytes(table: pa.Table) -> bytes:
    sink = pa.BufferOutputStream()
    with pa.ipc.new_stream(sink, table.schema) as writer:
        writer.write_table(table)
    return sink.getvalue().to_pybytes()


def arrow_bytes_batches(schema: pa.Schema, batches: list[pa.RecordBatch]) -> bytes:
    sink = pa.BufferOutputStream()
    with pa.ipc.new_stream(sink, schema) as writer:
        for batch in batches:
            writer.write_batch(batch)
    return sink.getvalue().to_pybytes()


@dataclass
class Reply:
    status: int
    body: bytes = b""
    headers: dict[str, str] = field(default_factory=dict)


def json_reply(status: int, payload: Any, headers: dict[str, str] | None = None) -> Reply:
    merged = {"Content-Type": "application/json"}
    if headers:
        merged.update(headers)
    return Reply(status, json.dumps(payload).encode("utf-8"), merged)


def arrow_reply(
    status: int,
    table: pa.Table | None = None,
    *,
    raw: bytes | None = None,
    headers: dict[str, str] | None = None,
) -> Reply:
    body = raw if raw is not None else arrow_bytes(table)  # type: ignore[arg-type]
    merged = {"Content-Type": "application/vnd.apache.arrow.stream"}
    if headers:
        merged.update(headers)
    return Reply(status, body, merged)


def make_types_table() -> pa.Table:
    return pa.table(
        {
            "n": pa.array([9007199254740993, None], type=pa.int64()),
            "d": pa.array(
                [Decimal("123456789012345678901234567890.123456"), None],
                type=pa.decimal128(38, 6),
            ),
            "f": pa.array([1.25, None], type=pa.float64()),
            "b": pa.array([True, None], type=pa.bool_()),
            "s": pa.array(["日本語;'\"", None], type=pa.string()),
            "bin": pa.array([b"\x00\xff", None], type=pa.binary()),
            "day": pa.array([date(2025, 1, 2), None], type=pa.date32()),
            "ts_utc": pa.array(
                [datetime(2026, 1, 2, 3, 4, 5, 123456, tzinfo=timezone.utc), None],
                type=pa.timestamp("us", tz="UTC"),
            ),
            "ts_ntz": pa.array(
                [datetime(2026, 1, 2, 3, 4, 5, 123456), None],
                type=pa.timestamp("us"),
            ),
            "variant": pa.array(['{"a":[1,2],"s":"日本語"}', None], type=pa.string()),
            "vec": pa.array([[1.0, 2.5], None], type=pa.list_(pa.float32(), 2)),
        }
    )


def make_simple_table() -> pa.Table:
    return pa.table(
        {
            "id": pa.array([1, 2, 3], type=pa.int64()),
            "name": pa.array(["one", "two", "three"], type=pa.string()),
            "amount": pa.array(
                [Decimal("10.50"), None, Decimal("-0.01")],
                type=pa.decimal128(10, 2),
            ),
            "flag": pa.array([True, False, None], type=pa.bool_()),
        }
    )


def make_paged_table(rows: int) -> pa.Table:
    return pa.table(
        {
            "id": pa.array(list(range(rows)), type=pa.int64()),
            "label": pa.array([f"row-{i:05d}" for i in range(rows)], type=pa.string()),
        }
    )


@dataclass
class SlowQuery:
    query_id: str
    client_request_id: str
    query_tag: str
    warehouse_id: str
    started: threading.Event
    cancelled: threading.Event
    finished: threading.Event


class MockState:
    def __init__(self) -> None:
        self.lock = threading.RLock()
        self.origin = ""
        self.session_token = "session-token-SYNTHETIC-0001"
        self.active_tokens: set[str] = {self.session_token}
        self.session_tokens: set[str] = {self.session_token}
        self.pat_tokens: dict[str, str] = {}
        self.pat_counter = 0
        self.device_token = "lhc.synthetic-device-token-0123456789"
        self.device_code = "device-code-SYNTHETIC-0123456789abcdef"
        self.user_code = "ABCD-2345"
        self.device_interval = 0.01
        self.device_expires_in = 60
        self.device_scope = ""
        self.device_sequence: list[dict[str, Any]] = [
            {"status": 400, "body": {"error": "authorization_pending"}},
            {
                "status": 200,
                "body": {
                    "access_token": self.device_token,
                    "token_type": "Bearer",
                    "scope": None,
                    "expires_in": 3600,
                },
            },
        ]
        self.device_issue_override: dict[str, Any] | None = None
        self.device_token_override: dict[str, Any] | None = None
        self.device_poll_count = 0
        self.path_prefix = ""
        self.requests: list[dict[str, Any]] = []
        self.sql_requests: list[dict[str, Any]] = []
        self.page_requests: list[dict[str, Any]] = []
        self.active_requests: list[dict[str, Any]] = []
        self.pat_requests: list[dict[str, Any]] = []
        self.device_requests: list[dict[str, Any]] = []
        self.token_requests: list[dict[str, Any]] = []
        self.logout_requests: list[dict[str, Any]] = []
        self.evil_hits = 0
        self.paged_rows = 25
        self.pages: dict[str, list[pa.Table]] = {}
        self.bad_page_mode: dict[str, str] = {}
        self.slow: dict[str, SlowQuery] = {}
        self.slow_counter = 0
        self.extra_active: list[dict[str, str]] = []
        self.active_include_client_request_id = True
        self.slow_hidden_polls = 0
        self.active_poll_count = 0
        self.seen_client_request_ids: set[str] = set()
        self.query_tag = ""
        self.slow_query_tag = ""
        self.error_routes: dict[str, Reply] = {}
        self.sleep_sql = 0.0
        self.page_schema_mismatch = False
        self.page_content_type: str | None = None
        self.pat_error_reply: Reply | None = None

    def next_pat(self) -> tuple[str, str]:
        with self.lock:
            self.pat_counter += 1
            pat_id = f"00000000-0000-4000-8000-{self.pat_counter:012d}"
            token = f"lhp.synthetic-pat-token-{self.pat_counter:04d}"
            return pat_id, token

    def next_query_id(self, prefix: str) -> str:
        with self.lock:
            self.pat_counter += 1
            n = self.pat_counter
        return f"{prefix}{n:08x}-0000-4000-8000-{n:012d}"


class MockHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    server_version = "MockShirokuma/1.0"
    state: MockState

    def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
        return None

    def _read_body(self) -> bytes:
        length = self.headers.get("Content-Length")
        if length is None:
            return b""
        try:
            n = int(length)
        except ValueError:
            return b""
        return self.rfile.read(n) if n > 0 else b""

    def _authorization(self) -> str | None:
        raw = self.headers.get("Authorization") or self.headers.get("authorization")
        if not raw:
            return None
        parts = raw.split(" ", 1)
        if len(parts) != 2 or parts[0].lower() != "bearer":
            return None
        return parts[1]

    def _send(self, reply: Reply) -> None:
        self.send_response(reply.status)
        for key, value in reply.headers.items():
            self.send_header(key, value)
        if reply.status not in (204, 304):
            self.send_header("Content-Length", str(len(reply.body)))
        self.send_header("Connection", "close")
        self.end_headers()
        if reply.body and self.command != "HEAD":
            try:
                self.wfile.write(reply.body)
            except BrokenPipeError:
                pass
        self.close_connection = True

    def _record(self, **extra: Any) -> None:
        with self.state.lock:
            self.state.requests.append(
                {
                    "method": self.command,
                    "path": self.path,
                    "headers": {k.lower(): v for k, v in self.headers.items()},
                    **extra,
                }
            )

    def _valid_token(self) -> str | None:
        token = self._authorization()
        if token is not None and token in self.state.active_tokens:
            return token
        return None

    def do_GET(self) -> None:  # noqa: N802
        self._dispatch("GET")

    def do_POST(self) -> None:  # noqa: N802
        self._dispatch("POST")

    def do_DELETE(self) -> None:  # noqa: N802
        self._dispatch("DELETE")

    def _dispatch(self, method: str) -> None:
        parsed = urlsplit(self.path)
        path = parsed.path.removeprefix(self.state.path_prefix)
        body = self._read_body() if method in ("POST", "DELETE") else b""
        self._record(method=method, body_len=len(body))
        try:
            if method == "POST" and path == "/v1/cli/device":
                self._send(self._cli_device(body))
                return
            if method == "POST" and path == "/v1/cli/token":
                self._send(self._cli_token(body))
                return
            if method == "POST" and path == "/v1/cli/logout":
                self._send(self._cli_logout())
                return
            if method == "POST" and path == "/v1/pats":
                self._send(self._create_pat(body))
                return
            if method == "DELETE" and path.startswith("/v1/pats/"):
                self._send(self._revoke_pat(path))
                return
            if method == "POST" and path == "/v1/sql":
                self._send(self._sql(body))
                return
            if method == "GET" and path == "/v1/queries/active":
                self._send(self._active_queries())
                return
            if method == "GET" and path == "/v1/session":
                self._send(self._session())
                return
            if method == "GET" and path.startswith("/v1/query-results/"):
                self._send(self._page(path))
                return
            if path == "/v1/evil":
                with self.state.lock:
                    self.state.evil_hits += 1
                self._send(json_reply(200, {"evil": True}))
                return
            self._send(json_reply(404, {"error": "not_found"}))
        except Exception as exc:  # pragma: no cover - test server safety
            self._send(json_reply(500, {"code": "INTERNAL_ERROR", "message": str(exc)}))

    # ---- device ----

    def _form(self, body: bytes) -> dict[str, list[str]]:
        return parse_qs(body.decode("utf-8"), keep_blank_values=True)

    def _cli_device(self, body: bytes) -> Reply:
        ctype = (self.headers.get("Content-Type") or "").lower()
        form = self._form(body)
        with self.state.lock:
            self.state.device_requests.append(
                {
                    "headers": {k.lower(): v for k, v in self.headers.items()},
                    "form": form,
                    "content_type": ctype,
                    "body": body.decode("utf-8"),
                }
            )
        if not ctype.startswith("application/x-www-form-urlencoded"):
            return json_reply(400, {"error": "invalid_request"})
        if set(form) != {"client_id", "scope"} or any(len(v) != 1 for v in form.values()):
            return json_reply(400, {"error": "invalid_request"})
        if form["client_id"][0] != "shirokumalh-cli":
            return json_reply(400, {"error": "invalid_client"})
        allowed = {"sql:read", "sql:write", "sql:admin", "sql:egress"}
        scope_parts = form["scope"][0].split(" ")
        if not scope_parts or any(p not in allowed for p in scope_parts):
            return json_reply(400, {"error": "invalid_scope"})
        with self.state.lock:
            self.state.device_scope = " ".join(scope_parts)
            if self.state.device_issue_override is not None:
                return json_reply(200, self.state.device_issue_override)
            payload = {
                "device_code": self.state.device_code,
                "user_code": self.state.user_code,
                "verification_uri": self.state.origin + "/?device=1",
                "expires_in": self.state.device_expires_in,
                "interval": self.state.device_interval,
            }
        return json_reply(200, payload)

    def _cli_token(self, body: bytes) -> Reply:
        ctype = (self.headers.get("Content-Type") or "").lower()
        form = self._form(body)
        with self.state.lock:
            self.state.token_requests.append(
                {
                    "headers": {k.lower(): v for k, v in self.headers.items()},
                    "form": form,
                    "content_type": ctype,
                    "body": body.decode("utf-8"),
                }
            )
        if not ctype.startswith("application/x-www-form-urlencoded"):
            return json_reply(400, {"error": "invalid_request"})
        if set(form) != {"client_id", "device_code", "grant_type"} or any(len(v) != 1 for v in form.values()):
            return json_reply(400, {"error": "invalid_request"})
        if form["client_id"][0] != "shirokumalh-cli":
            return json_reply(400, {"error": "invalid_client"})
        if form["grant_type"][0] != "urn:ietf:params:oauth:grant-type:device_code":
            return json_reply(400, {"error": "unsupported_grant_type"})
        if form["device_code"][0] != self.state.device_code:
            return json_reply(400, {"error": "invalid_grant"})
        with self.state.lock:
            index = self.state.device_poll_count
            self.state.device_poll_count += 1
            if index >= len(self.state.device_sequence):
                return json_reply(400, {"error": "authorization_pending"})
            entry = dict(self.state.device_sequence[index])
        status = int(entry.get("status", 200))
        payload = dict(entry.get("body", {}))
        if status == 200:
            if self.state.device_token_override is not None:
                return json_reply(status, self.state.device_token_override)
            if payload.get("scope") is None:
                payload["scope"] = self.state.device_scope
            token = payload.get("access_token")
            if isinstance(token, str):
                with self.state.lock:
                    self.state.active_tokens.add(token)
        return json_reply(status, payload)

    def _cli_logout(self) -> Reply:
        token = self._authorization()
        with self.state.lock:
            self.state.logout_requests.append(
                {
                    "authorization": token,
                    "client": self.headers.get("x-shirokuma-client"),
                    "headers": {k.lower(): v for k, v in self.headers.items()},
                }
            )
            if token and token in self.state.active_tokens and token.startswith("lhc."):
                self.state.active_tokens.discard(token)
                return Reply(204)
        return json_reply(401, {"error": "invalid_token"})

    # ---- PAT ----

    def _create_pat(self, body: bytes) -> Reply:
        token = self._authorization()
        try:
            payload = json.loads(body.decode("utf-8"))
        except Exception:
            payload = None
        with self.state.lock:
            self.state.pat_requests.append(
                {
                    "method": "POST",
                    "path": "/v1/pats",
                    "authorization": token,
                    "json": payload,
                    "content_type": self.headers.get("Content-Type"),
                }
            )
        if token not in self.state.session_tokens:
            return json_reply(401, {"error": "invalid_token"})
        if self.state.pat_error_reply is not None:
            return self.state.pat_error_reply
        if not isinstance(payload, dict) or set(payload) != {"role", "expires_at", "purpose"}:
            return json_reply(
                400,
                {"code": "INVALID_PARAMETER_VALUE", "sqlstate": "22023", "message": "Invalid PAT request."},
            )
        if payload.get("purpose") != "read":
            return json_reply(
                400,
                {"code": "INVALID_PARAMETER_VALUE", "sqlstate": "22023", "message": "Invalid purpose."},
            )
        role = payload.get("role")
        expires_at = payload.get("expires_at")
        if role == "redirect":
            return Reply(302, b"", {"Location": "/v1/evil"})
        if not isinstance(role, str) or not role or isinstance(expires_at, bool) or not isinstance(expires_at, int) or expires_at <= 0:
            return json_reply(
                400,
                {"code": "INVALID_PARAMETER_VALUE", "sqlstate": "22023", "message": "Invalid PAT parameters."},
            )
        pat_id, pat_token = self.state.next_pat()
        with self.state.lock:
            self.state.pat_tokens[pat_id] = pat_token
            self.state.active_tokens.add(pat_token)
        return json_reply(
            201,
            {
                "token": pat_token,
                "id": pat_id,
                "role": role,
                "expires_at": expires_at,
                "purpose": "read",
            },
        )

    def _revoke_pat(self, path: str) -> Reply:
        token = self._authorization()
        pat_id = path[len("/v1/pats/") :]
        with self.state.lock:
            self.state.pat_requests.append(
                {
                    "method": "DELETE",
                    "path": path,
                    "authorization": token,
                    "id": pat_id,
                }
            )
        if token not in self.state.session_tokens:
            return json_reply(401, {"error": "invalid_token"})
        with self.state.lock:
            pat_token = self.state.pat_tokens.pop(pat_id, None)
            if pat_token is not None:
                self.state.active_tokens.discard(pat_token)
        if pat_token is None:
            return json_reply(
                404,
                {
                    "code": "OBJECT_NOT_FOUND",
                    "sqlstate": "42S02",
                    "message": "PAT does not exist.",
                    "query_id": None,
                },
                headers={"x-shirokuma-query-id": self.state.next_query_id("eeee")},
            )
        return Reply(204)

    # ---- SQL ----

    def _session(self) -> Reply:
        token = self._valid_token()
        if token is None:
            return json_reply(401, {"error": "invalid_token"})
        return json_reply(
            200,
            {
                "user_id": "u1",
                "user": "TEST",
                "role": "READER",
                "query_tag": self.state.query_tag,
                "warehouse_id": WAREHOUSE_ID,
                "warehouse": "WH",
            },
        )

    def _active_queries(self) -> Reply:
        token = self._authorization()
        with self.state.lock:
            if token not in self.state.active_tokens:
                return json_reply(401, {"error": "invalid_token"})
            self.state.active_poll_count += 1
            poll = self.state.active_poll_count
            self.state.active_requests.append({"authorization": token, "poll": poll})
            queries: list[dict[str, str]] = []
            if poll > self.state.slow_hidden_polls:
                for slow in self.state.slow.values():
                    if slow.cancelled.is_set():
                        continue
                    entry = {
                        "query_id": slow.query_id,
                        "query_tag": slow.query_tag,
                        "warehouse_id": slow.warehouse_id,
                    }
                    if self.state.active_include_client_request_id:
                        entry["client_request_id"] = slow.client_request_id
                    queries.append(entry)
            for item in self.state.extra_active:
                entry = dict(item)
                if not self.state.active_include_client_request_id:
                    entry.pop("client_request_id", None)
                queries.append(entry)
        return json_reply(200, {"queries": queries})

    def _sql(self, body: bytes) -> Reply:
        token = self._authorization()
        try:
            payload = json.loads(body.decode("utf-8"))
        except Exception:
            payload = None
        with self.state.lock:
            self.state.sql_requests.append(
                {
                    "authorization": token,
                    "headers": {k.lower(): v for k, v in self.headers.items()},
                    "body": payload,
                    "raw_body": body.decode("utf-8", errors="replace"),
                }
            )
        if token is None or token not in self.state.active_tokens:
            return json_reply(
                401,
                {"code": "INVALID_TOKEN", "sqlstate": "28000", "message": "Invalid or expired token.", "query_id": None},
            )
        if not isinstance(payload, dict) or not isinstance(payload.get("sql"), str):
            return json_reply(
                400,
                {"code": "INVALID_PARAMETER_VALUE", "sqlstate": "22023", "message": "sql must be a string.", "query_id": None},
            )
        request_id = payload.get("client_request_id")
        if not isinstance(request_id, str) or not CLIENT_REQUEST_ID_RE.fullmatch(request_id):
            return json_reply(
                400,
                {
                    "code": "INVALID_PARAMETER_VALUE",
                    "sqlstate": "22023",
                    "message": "client_request_id must be a lowercase UUIDv4.",
                    "query_id": None,
                },
            )
        with self.state.lock:
            if request_id in self.state.seen_client_request_ids:
                return json_reply(
                    400,
                    {
                        "code": "INVALID_PARAMETER_VALUE",
                        "sqlstate": "22023",
                        "message": "client_request_id must be new for each statement.",
                        "query_id": None,
                    },
                )
            self.state.seen_client_request_ids.add(request_id)
        sql = payload["sql"]
        if sql in self.state.error_routes:
            return self.state.error_routes[sql]
        if sql.startswith("SELECT SYSTEM$CANCEL_QUERY('") and sql.endswith("')"):
            target = sql[len("SELECT SYSTEM$CANCEL_QUERY('") : -2].replace("''", "'")
            return self._cancel(target)
        if sql.startswith("INSERT"):
            return arrow_reply(
                200,
                pa.table({"number of rows inserted": pa.array([1], type=pa.int64())}),
                headers={"x-shirokuma-query-id": self.state.next_query_id("dddd")},
            )
        if sql == "SELECT 1 AS answer":
            return arrow_reply(
                200,
                pa.table({"answer": pa.array([1], type=pa.int64())}),
                headers={"x-shirokuma-query-id": DEFAULT_QID},
            )
        if sql == "SELECT simple":
            return arrow_reply(200, make_simple_table(), headers={"x-shirokuma-query-id": DEFAULT_QID})
        if sql == "SELECT types":
            return arrow_reply(
                200,
                make_types_table(),
                headers={"x-shirokuma-query-id": "66666666-6666-4666-8666-666666666666"},
            )
        if sql == "SELECT duplicates":
            table = pa.Table.from_arrays([pa.array([1, 3]), pa.array([2, 4])], names=["x", "x"])
            return arrow_reply(
                200,
                table,
                headers={"x-shirokuma-query-id": "77777777-7777-4777-8777-777777777777"},
            )
        if sql == "SELECT multi_batch":
            schema = pa.schema([pa.field("id", pa.int64()), pa.field("text", pa.string())])
            batches = [
                pa.RecordBatch.from_arrays(
                    [pa.array(list(range(i * 10, (i + 1) * 10)), type=pa.int64()), pa.array([f"b{i}-{j}" for j in range(10)])],
                    schema=schema,
                )
                for i in range(3)
            ]
            return arrow_reply(
                200,
                raw=arrow_bytes_batches(schema, batches),
                headers={"x-shirokuma-query-id": "88888888-8888-4888-8888-888888888888"},
            )
        if sql == "SELECT big_string":
            big = ("あ" * 1000 + "abc;'\"\\") * 1024  # > 1.1M characters, > 3 MiB UTF-8
            table = pa.table({"payload": pa.array([big], type=pa.string())})
            return arrow_reply(
                200,
                table,
                headers={"x-shirokuma-query-id": "99999999-9999-4999-8999-999999999999"},
            )
        if sql == "SELECT paged":
            return self._paged(payload)
        if sql == "SHOW TABLES":
            return json_reply(
                200,
                {
                    "route": "control",
                    "version": 1,
                    "columns": [
                        {"name": "name", "type": "text"},
                        {"name": "rows", "type": "int"},
                        {"name": "ok", "type": "bool"},
                        {"name": "created", "type": "timestamp"},
                    ],
                    "rows": [
                        ["T1", "9007199254740993", True, 1735689600123456],
                        [None, None, False, None],
                    ],
                },
                headers={"x-shirokuma-query-id": CONTROL_QID},
            )
        if sql == "SELECT dml_insert":
            return arrow_reply(
                200,
                pa.table({"number of rows inserted": pa.array([3], type=pa.int64())}),
                headers={"x-shirokuma-query-id": "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"},
            )
        if sql == "SELECT error":
            return json_reply(
                400,
                {
                    "code": "SYNTAX_ERROR",
                    "sqlstate": "42000",
                    "message": "SQL compilation error.",
                    "query_id": "err-qid-body",
                },
                headers={"x-shirokuma-query-id": "err-qid-body"},
            )
        if sql == "SELECT error_header_only":
            return json_reply(
                400,
                {
                    "code": "OBJECT_NOT_FOUND",
                    "sqlstate": "42S02",
                    "message": "Object 'X' does not exist or not authorized.",
                    "query_id": None,
                },
                headers={"x-shirokuma-query-id": "err-qid-header"},
            )
        if sql == "SELECT error_no_id":
            return json_reply(
                403,
                {
                    "code": "INSUFFICIENT_PRIVILEGES",
                    "sqlstate": "42501",
                    "message": "Insufficient privileges.",
                    "query_id": None,
                },
            )
        if sql == "SELECT error_body_and_header":
            return json_reply(
                400,
                {
                    "code": "SYNTAX_ERROR",
                    "sqlstate": "42000",
                    "message": "Syntax error.",
                    "query_id": "err-qid-body-wins",
                },
                headers={"x-shirokuma-query-id": "err-qid-header-loses"},
            )
        if sql == "SELECT truncated":
            full = arrow_bytes(pa.table({"a": pa.array([1], type=pa.int64())}))
            return arrow_reply(
                200,
                raw=full[:-4],
                headers={"x-shirokuma-query-id": "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb"},
            )
        if sql == "SELECT invalid_json":
            return Reply(
                200,
                b"{not-json",
                {
                    "Content-Type": "application/json",
                    "x-shirokuma-query-id": "cccccccc-cccc-4ccc-8ccc-cccccccccccc",
                },
            )
        if sql == "SELECT transfer":
            return json_reply(
                200,
                {"transfer": {"bucket": "x"}},
                headers={"x-shirokuma-query-id": "dddddddd-dddd-4ddd-8ddd-dddddddddddd"},
            )
        if sql == "SELECT unexpected_type":
            return Reply(
                200,
                b"<html>nope</html>",
                {
                    "Content-Type": "text/html",
                    "x-shirokuma-query-id": "eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee",
                },
            )
        if sql == "SELECT sleep":
            time.sleep(self.state.sleep_sql)
            return arrow_reply(
                200,
                pa.table({"slept": pa.array([1], type=pa.int64())}),
                headers={"x-shirokuma-query-id": "ffffffff-ffff-4fff-8fff-ffffffffffff"},
            )
        if sql == "SELECT slow_cancel":
            return self._slow_query(request_id)
        # Default: echo the bound SQL text so parameter-binding tests can verify it.
        table = pa.table({"echo": pa.array([sql], type=pa.string())})
        return arrow_reply(
            200,
            table,
            headers={"x-shirokuma-query-id": self.state.next_query_id("eeee")},
        )

    def _paged(self, payload: dict[str, Any]) -> Reply:
        page_size = payload.get("page_size")
        table = make_paged_table(self.state.paged_rows)
        qid = PAGED_QID
        if page_size is None:
            return arrow_reply(200, table, headers={"x-shirokuma-query-id": qid})
        if isinstance(page_size, bool) or not isinstance(page_size, int) or not (1 <= page_size <= 65536):
            return json_reply(
                400,
                {"code": "INVALID_PARAMETER_VALUE", "sqlstate": "22023", "message": "Invalid page_size.", "query_id": None},
            )
        rows = self.state.paged_rows
        pages = []
        for start in range(0, rows, page_size):
            pages.append(table.slice(start, min(page_size, rows - start)))
        if not pages:
            pages = [table.slice(0, 0)]
        with self.state.lock:
            self.state.pages[qid] = pages
        headers = {
            "x-shirokuma-query-id": qid,
            "x-shirokuma-first-page": f"/v1/query-results/{WAREHOUSE_ID}/{qid}/pages/0",
        }
        if len(pages) > 1:
            headers["x-shirokuma-next-page"] = f"/v1/query-results/{WAREHOUSE_ID}/{qid}/pages/1"
        return arrow_reply(200, pages[0], headers=headers)

    def _page(self, path: str) -> Reply:
        token = self._authorization()
        with self.state.lock:
            self.state.page_requests.append({"path": path, "authorization": token})
        if token is None or token not in self.state.active_tokens:
            return json_reply(401, {"error": "invalid_token"})
        parts = path.split("/")
        if len(parts) != 7 or parts[1:3] != ["v1", "query-results"] or parts[5] != "pages":
            return json_reply(404, {"code": "OBJECT_NOT_FOUND", "sqlstate": "42S02", "message": "Query result not found."})
        qid = parts[4]
        try:
            index = int(parts[6])
        except ValueError:
            return json_reply(404, {"code": "OBJECT_NOT_FOUND", "sqlstate": "42S02", "message": "Query result not found."})
        with self.state.lock:
            pages = self.state.pages.get(qid)
        if pages is None or index < 0 or index >= len(pages):
            return json_reply(
                404,
                {
                    "code": "OBJECT_NOT_FOUND",
                    "sqlstate": "42S02",
                    "message": "Query result not found.",
                    "query_id": qid,
                },
                headers={"x-shirokuma-query-id": qid},
            )
        table = pages[index]
        if self.state.page_schema_mismatch and index == 1:
            table = pa.table({"id": pa.array(["wrong"], type=pa.string()), "label": pa.array(["x"], type=pa.string())})
        headers = {"x-shirokuma-query-id": qid}
        if index + 1 < len(pages):
            headers["x-shirokuma-next-page"] = f"/v1/query-results/{WAREHOUSE_ID}/{qid}/pages/{index + 1}"
        if self.state.page_content_type is not None:
            return Reply(200, arrow_bytes(table), {"Content-Type": self.state.page_content_type, "x-shirokuma-query-id": qid})
        return arrow_reply(200, table, headers=headers)

    def _cancel(self, target: str) -> Reply:
        with self.state.lock:
            slow = self.state.slow.get(target)
        if slow is None:
            return json_reply(
                404,
                {
                    "code": "OBJECT_NOT_FOUND",
                    "sqlstate": "42S02",
                    "message": "Active query not found.",
                    "query_id": target,
                },
                headers={"x-shirokuma-query-id": target},
            )
        slow.cancelled.set()
        return json_reply(
            200,
            {
                "route": "control",
                "columns": [{"name": "SYSTEM$CANCEL_QUERY", "type": "VARCHAR"}],
                "rows": [[target]],
            },
            headers={"x-shirokuma-query-id": self.state.next_query_id("cccc")},
        )

    def _slow_query(self, client_request_id: str) -> Reply:
        with self.state.lock:
            self.state.slow_counter += 1
            qid = f"55555555-5555-4555-8555-{self.state.slow_counter:012x}"
            slow = SlowQuery(
                query_id=qid,
                client_request_id=client_request_id,
                query_tag=self.state.slow_query_tag,
                warehouse_id=WAREHOUSE_ID,
                started=threading.Event(),
                cancelled=threading.Event(),
                finished=threading.Event(),
            )
            self.state.slow[qid] = slow
        slow.started.set()
        try:
            if not slow.cancelled.wait(timeout=8.0):
                return json_reply(
                    504,
                    {
                        "code": "STATEMENT_TIMEOUT",
                        "sqlstate": "57014",
                        "message": "Timed out waiting for cancellation.",
                        "query_id": qid,
                    },
                    headers={"x-shirokuma-query-id": qid},
                )
            return json_reply(
                499,
                {
                    "code": "QUERY_CANCELLED",
                    "sqlstate": "57014",
                    "message": "The query was cancelled.",
                    "query_id": qid,
                },
                headers={"x-shirokuma-query-id": qid},
            )
        finally:
            with self.state.lock:
                self.state.slow.pop(qid, None)
            slow.finished.set()


class MockServer:
    def __init__(self) -> None:
        self.state = MockState()
        state = self.state

        class Handler(MockHandler):
            pass

        Handler.state = state
        self._server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self._server.daemon_threads = True
        host, port = self._server.server_address[:2]
        self.origin = f"http://127.0.0.1:{port}"
        self.state.origin = self.origin
        self._thread = threading.Thread(
            target=lambda: self._server.serve_forever(poll_interval=0.01),
            daemon=True,
        )

    def start(self) -> "MockServer":
        self._thread.start()
        return self

    def stop(self) -> None:
        self._server.shutdown()
        self._server.server_close()
        self._thread.join(timeout=5)

    def wait_slow_count(self, count: int = 1, timeout: float = 3.0) -> list[SlowQuery]:
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            with self.state.lock:
                slows = [slow for slow in self.state.slow.values() if slow.started.is_set()]
            if len(slows) >= count:
                return slows
            time.sleep(0.01)
        raise AssertionError(f"{count} slow queries did not start")

    def wait_slow_started(self, timeout: float = 3.0) -> SlowQuery:
        return self.wait_slow_count(1, timeout)[0]
