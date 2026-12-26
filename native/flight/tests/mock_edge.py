"""Synthetic local edge HTTP server for Flight SQL sidecar tests.

This server implements the subset of the Native edge SQL HTTP API used by the
sidecar. It is intentionally independent from the repository's real edge.
"""

from __future__ import annotations

import datetime
import decimal
import json
import secrets
import threading
import time
import urllib.parse
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any, Callable

import pyarrow as pa


def _ipc_bytes(table: pa.Table) -> bytes:
    sink = pa.BufferOutputStream()
    with pa.ipc.new_stream(sink, table.schema) as writer:
        writer.write_table(table)
    return sink.getvalue().to_pybytes()


def _rows_result(columns: list[dict[str, str]], rows: list[list[Any]]) -> dict[str, Any]:
    return {"route": "control", "version": 1, "columns": columns, "rows": rows}


class FakeEdgeState:
    SESSION_TOKEN = "synthetic-interactive-session"
    ADMIN = "ACCOUNTADMIN"
    ANALYST = "ANALYST"
    WAREHOUSE_ID = "a" * 32
    CREATED_ON = 1_700_000_000_000_000

    def __init__(self) -> None:
        self.lock = threading.RLock()
        self.pats: dict[str, dict[str, Any]] = {}
        self.pat_by_id: dict[str, dict[str, Any]] = {}
        self.requests: list[dict[str, Any]] = []
        self.sql_audit: list[dict[str, Any]] = []
        self.page_requests: list[dict[str, Any]] = []
        self.active_queries: dict[str, dict[str, Any]] = {}
        self.pages: dict[str, list[bytes]] = {}
        self.page_hook: Callable[[int, str], None] | None = None
        self.visible_dbs: dict[str, list[str]] = {
            self.ADMIN: ["SALES", "SECRET"],
            self.ANALYST: ["SALES"],
        }
        self.visible_schemas: dict[str, list[tuple[str, str]]] = {
            self.ADMIN: [("SALES", "RAW"), ("SALES", "MARTS"), ("SECRET", "PRIVATE")],
            self.ANALYST: [("SALES", "RAW"), ("SALES", "MARTS")],
        }
        self.objects: dict[tuple[str, str, str], dict[str, Any]] = {
            ("SALES", "RAW", "ORDERS"): {
                "type": "TABLE",
                "roles": {self.ADMIN, self.ANALYST},
                "columns": [
                    ("ID", "NUMBER", False, True),
                    ("AMOUNT", "NUMBER(10,2)", True, False),
                    ("CREATED", "TIMESTAMP_TZ", True, False),
                    ("DAY", "DATE", True, False),
                    ("PAYLOAD", "VARIANT", True, False),
                    ("NOTE", "VARCHAR(100)", True, False),
                ],
            },
            ("SALES", "RAW", "CUSTOMERS"): {
                "type": "TABLE",
                "roles": {self.ADMIN},
                "columns": [
                    ("ID", "BIGINT", False, True),
                    ("EMAIL", "VARCHAR(200)", True, False),
                ],
            },
            ("SALES", "MARTS", "ACTIVE_ORDERS"): {
                "type": "VIEW",
                "roles": {self.ADMIN, self.ANALYST},
                "columns": [
                    ("ID", "NUMBER", True, False),
                    ("AMOUNT", "NUMBER(10,2)", True, False),
                ],
            },
            ("SECRET", "PRIVATE", "SECRET_TABLE"): {
                "type": "TABLE",
                "roles": {self.ADMIN},
                "columns": [
                    ("ID", "BIGINT", True, False),
                    ("SECRET", "VARCHAR", True, False),
                ],
            },
        }
        self.deny_role_sql: set[str] = set()
        self.token_role: dict[str, str] = {}

    def reset_requests(self) -> None:
        with self.lock:
            self.requests.clear()
            self.sql_audit.clear()
            self.page_requests.clear()

    def issue_pat_record(self, role: str, expires_at_ms: int, purpose: str = "read") -> dict[str, Any]:
        with self.lock:
            pid = str(uuid.uuid4())
            token = "pat-" + secrets.token_urlsafe(18)
            record = {
                "id": pid,
                "token": token,
                "role": role,
                "expires_at": int(expires_at_ms),
                "purpose": purpose,
                "revoked": False,
            }
            self.pat_by_id[pid] = record
            self.pats[token] = record
            return dict(record)

    def revoke_pat(self, pid: str) -> None:
        with self.lock:
            record = self.pat_by_id.get(pid)
            if record is not None:
                record["revoked"] = True

    def authorize(self, authorization: str | None) -> dict[str, Any] | None:
        if not authorization:
            return None
        parts = authorization.split()
        if len(parts) != 2 or parts[0].lower() != "bearer":
            return None
        token = parts[1]
        if token == self.SESSION_TOKEN:
            return {"token_id": "interactive-session", "role": self.ADMIN, "purpose": "session"}
        with self.lock:
            record = self.pats.get(token)
            if record is None:
                return None
            if record["revoked"]:
                return {"error": ("PAT_REVOKED", "28000", "The token was revoked.")}
            if int(time.time() * 1000) >= int(record["expires_at"]):
                return {"error": ("PAT_EXPIRED", "28000", "The token has expired.")}
            if record["purpose"] != "read":
                return {"error": ("INSUFFICIENT_PRIVILEGES", "42501", "The token purpose is not readable.")}
            return {"token_id": record["id"], "role": record["role"], "purpose": record["purpose"]}

    def can_see_object(self, role: str, cat: str, schema: str, name: str) -> bool:
        rec = self.objects.get((cat, schema, name))
        return rec is not None and role in rec["roles"]

    def visible_objects(self, role: str, kind: str | None = None) -> list[tuple[str, str, str, dict[str, Any]]]:
        out = []
        with self.lock:
            for (cat, schema, name), rec in sorted(self.objects.items()):
                if kind is not None and rec["type"] != kind:
                    continue
                if role in rec["roles"] and cat in self.visible_dbs.get(role, []):
                    out.append((cat, schema, name, rec))
        return out


class MockEdgeHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    server_version = "SyntheticEdge/1"

    @property
    def state(self) -> FakeEdgeState:
        return self.server.state  # type: ignore[attr-defined]

    def log_message(self, format: str, *args: Any) -> None:  # noqa: A003
        return

    def _record(self, method: str, path: str, body: Any = None) -> None:
        with self.state.lock:
            self.state.requests.append(
                {
                    "method": method,
                    "path": path,
                    "authorization_present": bool(self.headers.get("Authorization")),
                    "body": body,
                }
            )

    def _send_json(
        self,
        status: int,
        obj: Any,
        headers: dict[str, str] | None = None,
    ) -> None:
        data = json.dumps(obj).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.send_header("Cache-Control", "no-store")
        for k, v in (headers or {}).items():
            self.send_header(k, v)
        self.end_headers()
        self.wfile.write(data)
        self.wfile.flush()

    def _send_bytes(
        self,
        status: int,
        data: bytes,
        content_type: str,
        headers: dict[str, str] | None = None,
    ) -> None:
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(data)))
        for k, v in (headers or {}).items():
            self.send_header(k, v)
        self.end_headers()
        self.wfile.write(data)
        self.wfile.flush()

    def _send_error_json(
        self,
        status: int,
        code: str,
        sqlstate: str,
        message: str,
        headers: dict[str, str] | None = None,
    ) -> None:
        self._send_json(
            status,
            {"code": code, "sqlstate": sqlstate, "message": message},
            headers=headers,
        )

    def _authenticate(self) -> dict[str, Any] | None:
        auth = self.state.authorize(self.headers.get("Authorization"))
        if auth is None:
            self._send_error_json(401, "INVALID_TOKEN", "28000", "The token is invalid.")
            return None
        if "error" in auth:
            code, sqlstate, message = auth["error"]
            self._send_error_json(401, code, sqlstate, message)
            return None
        return auth

    def _read_body(self) -> Any:
        length = int(self.headers.get("Content-Length") or "0")
        raw = self.rfile.read(length) if length > 0 else b""
        if not raw:
            return None
        try:
            return json.loads(raw.decode("utf-8"))
        except Exception:
            return None

    # ---- GET ----

    def do_GET(self) -> None:  # noqa: N802
        path = urllib.parse.urlsplit(self.path).path
        self._record("GET", path)
        if path == "/v1/session":
            auth = self._authenticate()
            if auth is None:
                return
            self._send_json(
                200,
                {
                    "user": "TEST_USER",
                    "role": auth["role"],
                    "roles": [auth["role"]],
                    "warehouse": "WH",
                    "warehouse_id": self.state.WAREHOUSE_ID,
                },
            )
            return
        if path == "/v1/queries/active":
            auth = self._authenticate()
            if auth is None:
                return
            with self.state.lock:
                queries = []
                for qid, q in self.state.active_queries.items():
                    if q.get("role") != auth["role"]:
                        continue
                    row = {
                        "query_id": qid,
                        "query_tag": q.get("query_tag", ""),
                        "warehouse_id": self.state.WAREHOUSE_ID,
                    }
                    if isinstance(q.get("client_request_id"), str):
                        row["client_request_id"] = q["client_request_id"]
                    queries.append(row)
            self._send_json(200, {"queries": queries})
            return
        if path.startswith("/v1/query-results/"):
            auth = self._authenticate()
            if auth is None:
                return
            parts = path.split("/")
            # ['', 'v1', 'query-results', '<warehouse>', '<id>', 'pages', '<index>']
            if len(parts) != 7 or parts[2] != "query-results" or parts[5] != "pages":
                self._send_error_json(404, "OBJECT_NOT_FOUND", "42S02", "Query result not found.")
                return
            warehouse, query_id, index_text = parts[3], parts[4], parts[6]
            if warehouse != self.state.WAREHOUSE_ID:
                self._send_error_json(404, "OBJECT_NOT_FOUND", "42S02", "Query result not found.")
                return
            try:
                index = int(index_text)
            except ValueError:
                self._send_error_json(404, "OBJECT_NOT_FOUND", "42S02", "Query result not found.")
                return
            with self.state.lock:
                self.state.page_requests.append(
                    {
                        "query_id": query_id,
                        "index": index,
                        "token_id": auth["token_id"],
                        "role": auth["role"],
                    }
                )
                hook = self.state.page_hook
            if hook is not None:
                hook(index, query_id)
            with self.state.lock:
                pages = self.state.pages.get(query_id)
            if pages is None or index >= len(pages):
                self._send_error_json(404, "OBJECT_NOT_FOUND", "42S02", "Query result not found.")
                return
            headers = {"x-shirokuma-query-id": query_id}
            if index + 1 < len(pages):
                headers["x-shirokuma-next-page"] = self._page_path(query_id, index + 1)
            self._send_bytes(200, pages[index], "application/vnd.apache.arrow.stream", headers=headers)
            return
        self._send_error_json(404, "OBJECT_NOT_FOUND", "42S02", "Not found.")

    # ---- POST ----

    def do_POST(self) -> None:  # noqa: N802
        path = urllib.parse.urlsplit(self.path).path
        body = self._read_body()
        self._record("POST", path, body)
        if path == "/v1/pats":
            auth = self._authenticate()
            if auth is None:
                return
            if auth["purpose"] != "session":
                self._send_error_json(403, "INSUFFICIENT_PRIVILEGES", "42501", "Interactive session required.")
                return
            if not isinstance(body, dict):
                self._send_json(400, {"error": "invalid request"})
                return
            role = body.get("role")
            expires_at = body.get("expires_at")
            purpose = body.get("purpose")
            if (
                not isinstance(role, str)
                or not role
                or not isinstance(expires_at, int)
                or purpose != "read"
            ):
                self._send_json(400, {"error": "invalid pat request"})
                return
            record = self.state.issue_pat_record(role, expires_at, purpose)
            self._send_json(
                201,
                {
                    "token": record["token"],
                    "id": record["id"],
                    "role": record["role"],
                    "expires_at": record["expires_at"],
                    "purpose": record["purpose"],
                },
            )
            return
        if path == "/v1/sql":
            auth = self._authenticate()
            if auth is None:
                return
            if not isinstance(body, dict) or not isinstance(body.get("sql"), str):
                self._send_json(400, {"error": "sql must be a string"})
                return
            self._handle_sql(auth, body)
            return
        self._send_error_json(404, "OBJECT_NOT_FOUND", "42S02", "Not found.")

    # ---- DELETE ----

    def do_DELETE(self) -> None:  # noqa: N802
        path = urllib.parse.urlsplit(self.path).path
        self._record("DELETE", path)
        if path.startswith("/v1/pats/"):
            auth = self._authenticate()
            if auth is None:
                return
            if auth["purpose"] != "session":
                self._send_error_json(403, "INSUFFICIENT_PRIVILEGES", "42501", "Interactive session required.")
                return
            pid = path[len("/v1/pats/") :]
            with self.state.lock:
                record = self.state.pat_by_id.get(pid)
            if record is None:
                self._send_error_json(404, "OBJECT_NOT_FOUND", "42S02", "PAT not found.")
                return
            self.state.revoke_pat(pid)
            self.send_response(204)
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        self._send_error_json(404, "OBJECT_NOT_FOUND", "42S02", "Not found.")

    # ---- SQL dispatch ----

    def _audit(
        self,
        auth: dict[str, Any],
        sql: str,
        status: str,
        query_id: str | None = None,
        page_size: int | None = None,
    ) -> None:
        with self.state.lock:
            self.state.sql_audit.append(
                {
                    "query_id": query_id,
                    "sql": sql,
                    "role": auth["role"],
                    "token_id": auth["token_id"],
                    "status": status,
                    "page_size": page_size,
                }
            )

    def _handle_sql(self, auth: dict[str, Any], body: dict[str, Any]) -> None:
        sql = body["sql"]
        upper = " ".join(sql.strip().split()).upper()
        page_size = body.get("page_size")
        role = auth["role"]

        if upper.startswith("SELECT SYSTEM$CANCEL_QUERY("):
            query_id = sql[sql.find("'") + 1 : sql.rfind("'")]
            with self.state.lock:
                active = self.state.active_queries.get(query_id.lower())
            if active is None:
                self._audit(auth, sql, "FAIL", page_size=page_size)
                self._send_error_json(404, "OBJECT_NOT_FOUND", "42S02", "Active query not found.")
                return
            active["cancel"].set()
            self._audit(auth, sql, "SUCCESS", query_id=query_id.lower(), page_size=page_size)
            self._send_json(
                200,
                _rows_result(
                    [{"name": "SYSTEM$CANCEL_QUERY", "type": "text"}],
                    [[query_id]],
                ),
            )
            return

        if "SELECT SLOW" in upper:
            query_id = str(uuid.uuid4())
            cancel_event = threading.Event()
            with self.state.lock:
                self.state.active_queries[query_id] = {
                    "role": role,
                    "cancel": cancel_event,
                    "query_tag": "",
                    "client_request_id": body.get("client_request_id"),
                }
            try:
                canceled = cancel_event.wait(timeout=10.0)
            finally:
                with self.state.lock:
                    self.state.active_queries.pop(query_id, None)
            if canceled:
                self._audit(auth, sql, "CANCELLED", query_id=query_id, page_size=page_size)
                self._send_error_json(
                    499,
                    "QUERY_CANCELLED",
                    "57014",
                    "The statement was cancelled.",
                    headers={"x-shirokuma-query-id": query_id},
                )
                return
            self._audit(auth, sql, "FAIL", query_id=query_id, page_size=page_size)
            self._send_error_json(
                504,
                "STATEMENT_TIMEOUT",
                "57014",
                "The statement timed out.",
                headers={"x-shirokuma-query-id": query_id},
            )
            return

        if upper == "SELECT TYPES":
            table = self._types_table()
            query_id = str(uuid.uuid4())
            self._audit(auth, sql, "SUCCESS", query_id=query_id, page_size=page_size)
            self._send_bytes(
                200,
                _ipc_bytes(table),
                "application/vnd.apache.arrow.stream",
                headers={
                    "x-shirokuma-query-id": query_id,
                    "x-shirokuma-route": "warehouse",
                    "x-shirokuma-authz-version": "1",
                },
            )
            return

        if upper == "SELECT PAGED":
            table = pa.table({"id": list(range(10)), "label": [f"row-{i}" for i in range(10)]})
            query_id = str(uuid.uuid4())
            self._audit(auth, sql, "SUCCESS", query_id=query_id, page_size=page_size)
            self._send_paged(table, query_id, page_size)
            return

        if upper == "SELECT RESTRICTED":
            if role in self.state.deny_role_sql or role != self.state.ADMIN:
                self._audit(auth, sql, "FAIL", page_size=page_size)
                self._send_error_json(403, "INSUFFICIENT_PRIVILEGES", "42501", "The request is not allowed.")
                return
            table = pa.table({"secret": pa.array([42], type=pa.int64())})
            query_id = str(uuid.uuid4())
            self._audit(auth, sql, "SUCCESS", query_id=query_id, page_size=page_size)
            self._send_bytes(
                200,
                _ipc_bytes(table),
                "application/vnd.apache.arrow.stream",
                headers={"x-shirokuma-query-id": query_id, "x-shirokuma-route": "warehouse"},
            )
            return

        if upper == "SELECT SYNTAX":
            self._audit(auth, sql, "FAIL", page_size=page_size)
            self._send_error_json(400, "SYNTAX_ERROR", "42000", "SQL syntax error.")
            return

        if upper.startswith("INSERT INTO "):
            table = pa.table({"number of rows inserted": pa.array([1], type=pa.int64())})
            query_id = str(uuid.uuid4())
            self._audit(auth, sql, "SUCCESS", query_id=query_id, page_size=page_size)
            self._send_bytes(
                200,
                _ipc_bytes(table),
                "application/vnd.apache.arrow.stream",
                headers={
                    "x-shirokuma-query-id": query_id,
                    "x-shirokuma-route": "warehouse",
                    "x-shirokuma-operation-id": str(uuid.uuid4()),
                },
            )
            return

        if upper == "SHOW DATABASES":
            self._handle_show_databases(auth, sql, page_size)
            return
        if upper == "SHOW SCHEMAS IN ACCOUNT":
            self._handle_show_schemas(auth, sql, page_size)
            return
        if upper == "SHOW TABLES IN ACCOUNT":
            self._handle_show_objects(auth, sql, "TABLE", page_size)
            return
        if upper == "SHOW VIEWS IN ACCOUNT":
            self._handle_show_objects(auth, sql, "VIEW", page_size)
            return
        if upper.startswith("DESCRIBE TABLE ") or upper.startswith("DESCRIBE VIEW "):
            self._handle_describe(auth, sql, page_size)
            return

        # A simple fallback query keeps connection-level smoke tests deterministic.
        if upper.startswith("SELECT "):
            table = pa.table({"value": pa.array([1], type=pa.int64())})
            query_id = str(uuid.uuid4())
            self._audit(auth, sql, "SUCCESS", query_id=query_id, page_size=page_size)
            self._send_bytes(
                200,
                _ipc_bytes(table),
                "application/vnd.apache.arrow.stream",
                headers={"x-shirokuma-query-id": query_id, "x-shirokuma-route": "warehouse"},
            )
            return

        self._audit(auth, sql, "FAIL", page_size=page_size)
        self._send_error_json(400, "SYNTAX_ERROR", "42000", "Unsupported synthetic SQL.")

    def _types_table(self) -> pa.Table:
        variant_field = pa.field(
            "PAYLOAD",
            pa.string(),
            nullable=True,
            metadata={b"shirokuma.logical_type": b"VARIANT"},
        )
        schema = pa.schema(
            [
                pa.field("ID", pa.int64(), nullable=True),
                pa.field("NULLABLE_INT", pa.int64(), nullable=True),
                pa.field("AMOUNT", pa.decimal128(38, 9), nullable=True),
                pa.field("FLAG", pa.bool_(), nullable=True),
                pa.field("NOTE", pa.string(), nullable=True),
                pa.field("BIN", pa.binary(), nullable=True),
                pa.field("DAY", pa.date32(), nullable=True),
                pa.field("TS_UTC", pa.timestamp("us", tz="UTC"), nullable=True),
                pa.field("TS_LOCAL", pa.timestamp("us", tz="Asia/Tokyo"), nullable=True),
                variant_field,
            ]
        )
        row1 = [
            1,
            None,
            decimal.Decimal("12345678901234567890123456789.123456789"),
            True,
            "hello",
            b"\x00\x01\xff",
            datetime.date(2026, 1, 2),
            datetime.datetime(2026, 1, 2, 3, 4, 5, 678901, tzinfo=datetime.timezone.utc),
            datetime.datetime(
                2026,
                1,
                2,
                3,
                4,
                5,
                678901,
                tzinfo=datetime.timezone(datetime.timedelta(hours=9)),
            ),
            '{"a":1,"b":null}',
        ]
        row2 = [2, None, None, None, None, None, None, None, None, None]
        arrays = []
        for i, field in enumerate(schema):
            arrays.append(pa.array([row1[i], row2[i]], type=field.type))
        return pa.Table.from_arrays(arrays, schema=schema)

    def _send_paged(self, table: pa.Table, query_id: str, page_size: Any) -> None:
        rows_per_page = page_size if isinstance(page_size, int) and page_size > 0 else len(table)
        pages: list[bytes] = []
        if len(table) == 0:
            pages.append(_ipc_bytes(table))
        else:
            for start in range(0, len(table), rows_per_page):
                pages.append(_ipc_bytes(table.slice(start, rows_per_page)))
        with self.state.lock:
            self.state.pages[query_id] = pages
        headers = {
            "x-shirokuma-query-id": query_id,
            "x-shirokuma-route": "warehouse",
            "x-shirokuma-authz-version": "1",
            "x-shirokuma-first-page": self._page_path(query_id, 0),
        }
        if len(pages) > 1:
            headers["x-shirokuma-next-page"] = self._page_path(query_id, 1)
        self._send_bytes(
            200,
            pages[0],
            "application/vnd.apache.arrow.stream",
            headers=headers,
        )

    def _page_path(self, query_id: str, index: int) -> str:
        return f"/v1/query-results/{self.state.WAREHOUSE_ID}/{query_id}/pages/{index}"

    def _handle_show_databases(self, auth: dict[str, Any], sql: str, page_size: Any) -> None:
        names = list(self.state.visible_dbs.get(auth["role"], []))
        columns = [
            {"name": "created_on", "type": "timestamp"},
            {"name": "name", "type": "text"},
            {"name": "is_default", "type": "text"},
            {"name": "is_current", "type": "text"},
            {"name": "owner", "type": "text"},
            {"name": "comment", "type": "text"},
            {"name": "options", "type": "text"},
            {"name": "retention_time", "type": "int"},
            {"name": "kind", "type": "text"},
        ]
        rows = [
            [
                self.state.CREATED_ON,
                name,
                "Y" if i == 0 else "N",
                "N",
                "ACCOUNTADMIN",
                None,
                "",
                1,
                "STANDARD",
            ]
            for i, name in enumerate(names)
        ]
        self._audit(auth, sql, "SUCCESS", page_size=page_size)
        self._send_json(200, _rows_result(columns, rows))

    def _handle_show_schemas(self, auth: dict[str, Any], sql: str, page_size: Any) -> None:
        schemas = list(self.state.visible_schemas.get(auth["role"], []))
        columns = [
            {"name": "created_on", "type": "timestamp"},
            {"name": "name", "type": "text"},
            {"name": "is_default", "type": "text"},
            {"name": "is_current", "type": "text"},
            {"name": "database_name", "type": "text"},
            {"name": "owner", "type": "text"},
            {"name": "comment", "type": "text"},
            {"name": "options", "type": "text"},
            {"name": "retention_time", "type": "int"},
        ]
        rows = [
            [self.state.CREATED_ON, schema, "N", "N", db, "ACCOUNTADMIN", None, "", 1]
            for db, schema in schemas
        ]
        self._audit(auth, sql, "SUCCESS", page_size=page_size)
        self._send_json(200, _rows_result(columns, rows))

    def _handle_show_objects(self, auth: dict[str, Any], sql: str, kind: str, page_size: Any) -> None:
        objects = self.state.visible_objects(auth["role"], kind)
        if kind == "TABLE":
            columns = [
                {"name": "created_on", "type": "timestamp"},
                {"name": "name", "type": "text"},
                {"name": "database_name", "type": "text"},
                {"name": "schema_name", "type": "text"},
                {"name": "kind", "type": "text"},
                {"name": "comment", "type": "text"},
                {"name": "owner", "type": "text"},
                {"name": "retention_time", "type": "int"},
            ]
            rows = [
                [self.state.CREATED_ON, name, cat, schema, "TABLE", None, "ACCOUNTADMIN", 1]
                for cat, schema, name, _ in objects
            ]
        else:
            columns = [
                {"name": "created_on", "type": "timestamp"},
                {"name": "name", "type": "text"},
                {"name": "kind", "type": "text"},
                {"name": "database_name", "type": "text"},
                {"name": "schema_name", "type": "text"},
                {"name": "owner", "type": "text"},
                {"name": "comment", "type": "text"},
                {"name": "text", "type": "text"},
                {"name": "is_secure", "type": "bool"},
                {"name": "is_materialized", "type": "bool"},
            ]
            rows = [
                [self.state.CREATED_ON, name, "VIEW", cat, schema, "ACCOUNTADMIN", None, "SELECT 1", False, False]
                for cat, schema, name, _ in objects
            ]
        self._audit(auth, sql, "SUCCESS", page_size=page_size)
        self._send_json(200, _rows_result(columns, rows))

    def _handle_describe(self, auth: dict[str, Any], sql: str, page_size: Any) -> None:
        import re

        m = re.match(r'^DESCRIBE (TABLE|VIEW) "([^"]+)"\."([^"]+)"\."([^"]+)"$', sql.strip(), re.IGNORECASE)
        if not m:
            self._audit(auth, sql, "FAIL", page_size=page_size)
            self._send_error_json(400, "SYNTAX_ERROR", "42000", "Invalid DESCRIBE statement.")
            return
        kind, cat, schema, name = m.group(1).upper(), m.group(2), m.group(3), m.group(4)
        rec = self.state.objects.get((cat, schema, name))
        if rec is None or rec["type"] != kind or not self.state.can_see_object(auth["role"], cat, schema, name):
            self._audit(auth, sql, "FAIL", page_size=page_size)
            self._send_error_json(404, "OBJECT_NOT_FOUND", "42S02", "Object does not exist.")
            return
        columns = [
            {"name": "name", "type": "text"},
            {"name": "type", "type": "text"},
            {"name": "kind", "type": "text"},
            {"name": "null?", "type": "text"},
            {"name": "default", "type": "text"},
            {"name": "primary key", "type": "text"},
            {"name": "unique key", "type": "text"},
            {"name": "check", "type": "text"},
            {"name": "expression", "type": "text"},
            {"name": "comment", "type": "text"},
            {"name": "policy name", "type": "text"},
            {"name": "privacy domain", "type": "text"},
            {"name": "row access policy", "type": "text"},
        ]
        rows = []
        for col_name, logical, nullable, pk in rec["columns"]:
            rows.append(
                [
                    col_name,
                    logical,
                    "COLUMN",
                    "Y" if nullable else "N",
                    None,
                    "Y" if pk else "N",
                    "N",
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                ]
            )
        self._audit(auth, sql, "SUCCESS", page_size=page_size)
        self._send_json(200, _rows_result(columns, rows))


class FakeEdgeServer:
    def __init__(self) -> None:
        self.state = FakeEdgeState()
        self.httpd = ThreadingHTTPServer(("127.0.0.1", 0), MockEdgeHandler)
        self.httpd.state = self.state  # type: ignore[attr-defined]
        self.port = self.httpd.server_address[1]
        self.thread = threading.Thread(target=self.httpd.serve_forever, daemon=True)

    @property
    def url(self) -> str:
        return f"http://127.0.0.1:{self.port}"

    def start(self) -> None:
        self.thread.start()

    def stop(self) -> None:
        self.httpd.shutdown()
        self.httpd.server_close()
        self.thread.join(timeout=5)
