"""HTTP fixture for the ShirokumaLH HTTPS ADBC driver.

The fixture implements the public Edge SQL API shapes the driver relies on:
Authorization: Bearer PAT/session tokens, POST /v1/sql (Arrow IPC and JSON
control results, page_size + x-shirokuma-next-page), page GETs, active query
listing/cancellation through SYSTEM$CANCEL_QUERY, SHOW metadata queries, and
POST/DELETE /v1/pats. It contains synthetic data only.
"""

from __future__ import annotations

import datetime as dt
import decimal
import json
import re
import threading
import time
import uuid
from decimal import Decimal
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any
from urllib.parse import urlsplit

import pyarrow as pa
import pyarrow.ipc as ipc

ARROW_STREAM = "application/vnd.apache.arrow.stream"
WAREHOUSE_ID = "a" * 32

TYPED_SCHEMA = pa.schema(
    [
        pa.field("id", pa.int64()),
        pa.field("null_text", pa.string()),
        pa.field("amount", pa.decimal128(38, 9)),
        pa.field("ratio", pa.float64()),
        pa.field("active", pa.bool_()),
        pa.field("day", pa.date32()),
        pa.field("moment", pa.time64("us")),
        pa.field("ts_ntz", pa.timestamp("us")),
        pa.field("ts_utc", pa.timestamp("us", tz="UTC")),
        pa.field(
            "payload",
            pa.string(),
            metadata={b"shirokuma.logical_type": b"VARIANT"},
        ),
        pa.field("raw", pa.binary()),
        pa.field("vec", pa.list_(pa.float32())),
    ],
    metadata={b"fixture": b"types"},
)


def typed_table() -> pa.Table:
    row0 = {
        "id": 9007199254740993,
        "null_text": "hello",
        "amount": Decimal("12345678901234567890123456789.123456789"),
        "ratio": 1.5,
        "active": True,
        "day": dt.date(2026, 12, 26),
        "moment": dt.time(12, 34, 56, 789012),
        "ts_ntz": dt.datetime(2026, 12, 26, 1, 2, 3, 456789),
        "ts_utc": dt.datetime(2026, 12, 26, 1, 2, 3, 456789, tzinfo=dt.timezone.utc),
        "payload": '{"x":1}',
        "raw": b"\x00\x01\xff",
        "vec": [1.0, 2.0, 3.0],
    }
    row1 = {
        "id": None,
        "null_text": None,
        "amount": None,
        "ratio": None,
        "active": None,
        "day": None,
        "moment": None,
        "ts_ntz": None,
        "ts_utc": None,
        "payload": None,
        "raw": None,
        "vec": None,
    }
    return pa.Table.from_pylist([row0, row1], schema=TYPED_SCHEMA)


def table_to_ipc(table: pa.Table) -> bytes:
    sink = pa.BufferOutputStream()
    with ipc.new_stream(sink, table.schema) as writer:
        if table.num_rows == 0:
            writer.write_table(table)
        else:
            for batch in table.to_batches(max_chunksize=1000):
                writer.write_batch(batch)
    return sink.getvalue().to_pybytes()


def control_result(columns: list[tuple[str, str]], rows: list[list[Any]]) -> dict[str, Any]:
    return {
        "route": "control",
        "version": 1,
        "columns": [{"name": name, "type": kind} for name, kind in columns],
        "rows": rows,
    }


class FixtureState:
    def __init__(self) -> None:
        self.lock = threading.Lock()
        self.tokens: dict[str, dict[str, Any]] = {}
        self.requests: list[dict[str, Any]] = []
        self.pages: dict[tuple[str, str], list[bytes]] = {}
        self.active: dict[str, dict[str, Any]] = {}
        self.slow_started = threading.Event()
        self.include_client_request_id = True
        self.duplicate_active_responses = False
        self.stall_cancel_at = None
        self.resume_cancel = threading.Event()
        self.truncate_page = None
        self.session_timezone = "UTC"
        self.tables: list[dict[str, Any]] = [
            {
                "database": "ANALYTICS",
                "schema": "PUBLIC",
                "name": "TYPED",
                "type": "TABLE",
                "columns": [
                    ("ID", "BIGINT", False, "identifier"),
                    ("AMOUNT", "NUMBER(38,9)", True, None),
                    ("NAME", "VARCHAR(20)", True, "display name"),
                    ("PAYLOAD", "VARIANT", True, "json payload"),
                    ("TS", "TIMESTAMP_LTZ", True, None),
                    ("TS_UTC", "TIMESTAMP_TZ", True, None),
                    ("ACTIVE", "BOOLEAN", True, None),
                    ("RAW", "BINARY", True, None),
                    ("DAY", "DATE", True, None),
                    ("MOMENT", "TIME", True, None),
                    ("VEC", "VECTOR(FLOAT,3)", True, None),
                    ("RATIO", "DOUBLE", True, None),
                ],
            },
            {
                "database": "ANALYTICS",
                "schema": "PUBLIC",
                "name": "OTHER",
                "type": "TABLE",
                "columns": [
                    ("ID", "BIGINT", False, None),
                    ("NOTE", "TEXT", True, None),
                ],
            },
            {
                "database": "ANALYTICS",
                "schema": "PUBLIC",
                "name": "TYPED_VIEW",
                "type": "VIEW",
                "columns": [
                    ("ID", "BIGINT", True, None),
                    ("PAYLOAD", "VARIANT", True, None),
                ],
            },
            {
                "database": "SANDBOX",
                "schema": "DEV",
                "name": "SCRATCH",
                "type": "TABLE",
                "columns": [
                    ("ID", "BIGINT", True, None),
                ],
            },
        ]

    def create_session_token(self, role: str = "ANALYST") -> str:
        token = "lhsession_" + uuid.uuid4().hex
        with self.lock:
            self.tokens[token] = {
                "kind": "session",
                "role": role.upper(),
                "active": True,
                "expires_at": None,
                "query_tag": "",
            }
        return token

    def check_token(self, token: str | None) -> dict[str, Any] | None:
        if not token:
            return None
        with self.lock:
            info = self.tokens.get(token)
            if not info:
                return None
            if not info.get("active", True) or info.get("revoked", False):
                return None
            expires_at = info.get("expires_at")
            if expires_at is not None and expires_at <= int(time.time() * 1000):
                return None
            return dict(info)

    def record(self, method: str, path: str, body: Any, token: str | None) -> None:
        with self.lock:
            self.requests.append(
                {
                    "method": method,
                    "path": path,
                    "body": body,
                    "token": token,
                }
            )

    def sql_requests(self) -> list[dict[str, Any]]:
        with self.lock:
            return [r for r in self.requests if r["path"] == "/v1/sql"]

    def clear_requests(self) -> None:
        with self.lock:
            self.requests.clear()


class FixtureHandler(BaseHTTPRequestHandler):
    server_version = "ShirokumaLHFixture/1.0"

    @property
    def state(self) -> FixtureState:
        return self.server.state

    def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
        return

    def _headers(self) -> dict[str, str]:
        headers: dict[str, str] = {}
        auth = self.headers.get("Authorization", "")
        m = re.match(r"(?i)^Bearer\s+(\S+)$", auth)
        headers["token"] = m.group(1) if m else None
        return headers

    def _send(
        self,
        status: int,
        body: bytes,
        content_type: str,
        extra: dict[str, str] | None = None,
    ) -> None:
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Cache-Control", "no-store")
        for key, value in (extra or {}).items():
            self.send_header(key, value)
        self.end_headers()
        if self.command != "HEAD":
            try:
                self.wfile.write(body)
            except (BrokenPipeError, ConnectionResetError):
                # A cancelled local wait can close the HTTP connection before
                # the fixture thread finishes waking up.
                pass

    def _send_json(
        self, status: int, value: Any, extra: dict[str, str] | None = None
    ) -> None:
        body = json.dumps(value, separators=(",", ":")).encode("utf-8")
        self._send(status, body, "application/json", extra)

    def _send_arrow(self, table: pa.Table, extra: dict[str, str] | None = None) -> None:
        self._send(200, table_to_ipc(table), ARROW_STREAM, extra)

    def _send_error(
        self,
        status: int,
        code: str,
        sqlstate: str,
        message: str,
        query_id: str | None = None,
        *,
        body_query_id: bool = True,
        header_query_id: bool = True,
    ) -> None:
        body: dict[str, Any] = {
            "code": code,
            "sqlstate": sqlstate,
            "message": message,
        }
        if body_query_id:
            body["query_id"] = query_id
        headers: dict[str, str] = {}
        if header_query_id and query_id:
            headers["x-shirokuma-query-id"] = query_id
        self._send_json(status, body, headers)

    def _require_token(self) -> tuple[str, dict[str, Any]] | None:
        token = self._headers()["token"]
        info = self.state.check_token(token)
        if not token or info is None:
            self._send_json(401, {"error": "invalid_token"})
            return None
        return token, info

    def _read_body(self) -> bytes:
        length = int(self.headers.get("Content-Length", "0"))
        return self.rfile.read(length) if length else b""

    def _sql_body(self, sql: str) -> dict[str, Any] | None:
        sql_s = sql.strip()
        upper = sql_s.upper()
        if upper == "SELECT TYPES":
            return {"result": "types"}
        if upper == "SELECT CONTROL":
            return {"result": "control"}
        if upper == "SELECT CONTROL_SQL_TYPES":
            return {"result": "control_sql_types"}
        if upper.startswith("DESCRIBE TABLE"):
            return {"result": "describe"}
        if upper.startswith("SELECT LONG"):
            parts = sql_s.split()
            n = int(parts[2]) if len(parts) > 2 else 10005
            return {"result": "long", "rows": n}
        if upper == "SELECT SLOW":
            return {"result": "slow"}
        if upper == "SELECT ERROR":
            return {"result": "error"}
        if upper == "SELECT ERROR_HEADER_ONLY":
            return {"result": "error_header_only"}
        if upper == "SELECT ERROR_BODY_ONLY":
            return {"result": "error_body_only"}
        return None

    def _handle_sql(self, token: str, info: dict[str, Any], body: dict[str, Any]) -> None:
        sql = body.get("sql")
        if not isinstance(sql, str):
            self._send_json(
                400,
                {"code": "INVALID_PARAMETER_VALUE", "sqlstate": "22023", "message": "sql must be a string"},
            )
            return
        page_size = body.get("page_size")
        if page_size is not None and (
            not isinstance(page_size, int)
            or isinstance(page_size, bool)
            or page_size < 1
            or page_size > 65536
        ):
            self._send_json(
                400,
                {
                    "code": "INVALID_PARAMETER_VALUE",
                    "sqlstate": "22023",
                    "message": "page_size must be an integer between 1 and 65536",
                },
            )
            return
        upper = sql.strip().upper()
        query_id = str(uuid.uuid4())
        client_request_id = body.get("client_request_id")
        if client_request_id is not None and not isinstance(client_request_id, str):
            self._send_json(
                400,
                {
                    "code": "INVALID_PARAMETER_VALUE",
                    "sqlstate": "22023",
                    "message": "client_request_id must be a string",
                },
            )
            return

        m = re.match(r"^ALTER\s+SESSION\s+SET\s+QUERY_TAG\s*=\s*'((?:[^']|'')*)'\s*$", sql.strip(), re.I | re.S)
        if m:
            tag = m.group(1).replace("''", "'")
            with self.state.lock:
                existing = self.state.tokens.get(token)
                if existing is not None:
                    existing["query_tag"] = tag
            self._send_json(
                200,
                control_result([("status", "text")], [["Statement executed successfully."]]),
                {"x-shirokuma-query-id": query_id},
            )
            return

        cancel_match = re.search(
            r"SYSTEM\$CANCEL_QUERY\s*\(\s*'((?:[^']|'')*)'\s*\)", sql, re.I
        )
        if cancel_match:
            if self.state.stall_cancel_at == "cancel":
                self.state.resume_cancel.wait(timeout=5)
            cancel_id = cancel_match.group(1).replace("''", "'")
            with self.state.lock:
                active = self.state.active.get(cancel_id)
                if active is not None and active["token"] == token:
                    active["cancel"].set()
                else:
                    active = None
            if active is None:
                self._send_error(
                    404,
                    "OBJECT_NOT_FOUND",
                    "42S02",
                    "Active query not found.",
                    query_id,
                )
                return
            self._send_json(
                200,
                control_result(
                    [("SYSTEM$CANCEL_QUERY", "VARCHAR")], [[cancel_id]]
                ),
                {"x-shirokuma-query-id": query_id},
            )
            return

        special = self._sql_body(sql)
        if special:
            result = special["result"]
            if result == "types":
                self._send_arrow(typed_table(), {"x-shirokuma-query-id": query_id})
                return
            if result == "control":
                self._send_json(
                    200,
                    control_result(
                        [
                            ("txt", "text"),
                            ("n", "int"),
                            ("flag", "bool"),
                            ("ts", "timestamp"),
                        ],
                        [
                            ["a", 42, True, 1798243200000000],
                            [None, None, None, None],
                        ],
                    ),
                    {"x-shirokuma-query-id": query_id},
                )
                return
            if result == "control_sql_types":
                self._send_json(
                    200,
                    control_result(
                        [
                            ("txt", "VARCHAR"),
                            ("txt_len", "VARCHAR(20)"),
                            ("n", "INTEGER"),
                            ("big", "BIGINT"),
                            ("flag", "BOOLEAN"),
                            ("ts", "TIMESTAMP_LTZ"),
                            ("ts_ntz", "TIMESTAMP_NTZ"),
                            ("flt", "DOUBLE"),
                            ("fixed", "NUMBER(38,9)"),
                            ("dec", "DECIMAL(10,2)"),
                            ("fixed_int", "NUMBER(38,0)"),
                            ("day", "DATE"),
                            ("moment", "TIME"),
                        ],
                        [
                            [
                                "hello",
                                "world",
                                42,
                                "9007199254740993",
                                True,
                                "1798243200000000",
                                "1798243200000000",
                                1.5,
                                "12345678901234567890123456789.123456789",
                                "123.45",
                                "12345678901234567890123456789012345678",
                                "2026-12-26",
                                "12:34:56.789012",
                            ],
                            [None] * 13,
                        ],
                    ),
                    {"x-shirokuma-query-id": query_id},
                )
                return
            if result == "describe":
                self._send_json(
                    200,
                    control_result(
                        [
                            ("name", "VARCHAR"),
                            ("type", "VARCHAR"),
                            ("kind", "VARCHAR"),
                            ("null?", "VARCHAR"),
                            ("default", "VARCHAR"),
                            ("primary key", "VARCHAR"),
                            ("unique key", "VARCHAR"),
                            ("check", "VARCHAR"),
                            ("expression", "VARCHAR"),
                            ("comment", "VARCHAR"),
                            ("policy name", "VARCHAR"),
                            ("privacy domain", "VARCHAR"),
                            ("row access policy", "VARCHAR"),
                        ],
                        [
                            [
                                "ID",
                                "BIGINT",
                                "COLUMN",
                                "false",
                                None,
                                "Y",
                                "N",
                                None,
                                None,
                                "identifier",
                                None,
                                None,
                                None,
                            ],
                            [
                                "AMOUNT",
                                "NUMBER(38,9)",
                                "COLUMN",
                                "true",
                                None,
                                "N",
                                "N",
                                None,
                                None,
                                None,
                                None,
                                None,
                                None,
                            ],
                        ],
                    ),
                    {"x-shirokuma-query-id": query_id},
                )
                return
            if result == "long":
                rows = int(special["rows"])
                table = pa.table(
                    {
                        "id": pa.array(range(rows), type=pa.int64()),
                        "label": pa.array([f"row-{i}" for i in range(rows)], type=pa.string()),
                    }
                )
                size = page_size if isinstance(page_size, int) else rows
                if size < 1:
                    size = 1
                chunks = (
                    [table]
                    if rows == 0
                    else [
                        table.slice(start, min(size, rows - start))
                        for start in range(0, rows, size)
                    ]
                )
                page_bytes = [table_to_ipc(chunk) for chunk in chunks]
                index = self.state.truncate_page
                if index is not None:
                    page_bytes[index] = page_bytes[index][:-8]
                with self.state.lock:
                    self.state.pages[(WAREHOUSE_ID, query_id)] = page_bytes
                headers = {"x-shirokuma-query-id": query_id}
                if len(page_bytes) > 1:
                    headers["x-shirokuma-next-page"] = (
                        f"/v1/query-results/{WAREHOUSE_ID}/{query_id}/pages/1"
                    )
                self._send(200, page_bytes[0], ARROW_STREAM, headers)
                return
            if result == "slow":
                cancel = threading.Event()
                with self.state.lock:
                    self.state.active[query_id] = {
                        "query_id": query_id,
                        "query_tag": info.get("query_tag", ""),
                        "client_request_id": client_request_id,
                        "warehouse_id": WAREHOUSE_ID,
                        "token": token,
                        "cancel": cancel,
                    }
                self.state.slow_started.set()
                cancelled = cancel.wait(timeout=15)
                with self.state.lock:
                    self.state.active.pop(query_id, None)
                if cancelled:
                    self._send_error(
                        499,
                        "QUERY_CANCELLED",
                        "57014",
                        "The statement was cancelled.",
                        query_id,
                    )
                else:
                    self._send_arrow(
                        pa.table({"done": pa.array([1], type=pa.int64())}),
                        {"x-shirokuma-query-id": query_id},
                    )
                return
            if result == "error":
                fixed = "11111111-1111-4111-8111-111111111111"
                self._send_error(
                    400,
                    "SYNTAX_ERROR",
                    "42000",
                    "syntax error at or near INPUT",
                    fixed,
                )
                return
            if result == "error_header_only":
                fixed = "22222222-2222-4222-8222-222222222222"
                self._send_error(
                    400,
                    "SYNTAX_ERROR",
                    "42000",
                    "header-only query id",
                    fixed,
                    body_query_id=False,
                    header_query_id=True,
                )
                return
            if result == "error_body_only":
                fixed = "33333333-3333-4333-8333-333333333333"
                self._send_error(
                    404,
                    "OBJECT_NOT_FOUND",
                    "42S02",
                    "Object 'X' does not exist or not authorized.",
                    fixed,
                    body_query_id=True,
                    header_query_id=False,
                )
                return

        if upper == "SHOW DATABASES":
            databases = []
            for table in self.state.tables:
                if table["database"] not in databases:
                    databases.append(table["database"])
            rows = [[None, name, "Y", "N", "ACCOUNTADMIN", None, "", 1, "STANDARD"] for name in databases]
            self._send_json(
                200,
                control_result(
                    [
                        ("created_on", "TIMESTAMP_LTZ"),
                        ("name", "VARCHAR"),
                        ("is_default", "VARCHAR"),
                        ("is_current", "VARCHAR"),
                        ("owner", "VARCHAR"),
                        ("comment", "VARCHAR"),
                        ("options", "VARCHAR"),
                        ("retention_time", "INTEGER"),
                        ("kind", "VARCHAR"),
                    ],
                    rows,
                ),
                {"x-shirokuma-query-id": query_id},
            )
            return

        if upper == "SHOW SCHEMAS IN ACCOUNT":
            seen: list[tuple[str, str]] = []
            for table in self.state.tables:
                pair = (table["database"], table["schema"])
                if pair not in seen:
                    seen.append(pair)
            rows = [
                [None, schema, "N", "N", database, "ACCOUNTADMIN", None, "", 1]
                for database, schema in seen
            ]
            self._send_json(
                200,
                control_result(
                    [
                        ("created_on", "TIMESTAMP_LTZ"),
                        ("name", "VARCHAR"),
                        ("is_default", "VARCHAR"),
                        ("is_current", "VARCHAR"),
                        ("database_name", "VARCHAR"),
                        ("owner", "VARCHAR"),
                        ("comment", "VARCHAR"),
                        ("options", "VARCHAR"),
                        ("retention_time", "INTEGER"),
                    ],
                    rows,
                ),
                {"x-shirokuma-query-id": query_id},
            )
            return

        if upper in (
            "SHOW TABLES",
            "SHOW TABLES IN ACCOUNT",
            "SHOW VIEWS",
            "SHOW VIEWS IN ACCOUNT",
        ):
            wanted = "TABLE" if upper.startswith("SHOW TABLES") else "VIEW"
            rows = [
                [
                    None,
                    table["name"],
                    table["database"],
                    table["schema"],
                    "TABLE" if table["type"] == "TABLE" else "VIEW",
                    None,
                    "ACCOUNTADMIN",
                    1,
                ]
                for table in self.state.tables
                if table["type"] == wanted
            ]
            self._send_json(
                200,
                control_result(
                    [
                        ("created_on", "TIMESTAMP_TZ"),
                        ("name", "VARCHAR"),
                        ("database_name", "VARCHAR"),
                        ("schema_name", "VARCHAR"),
                        ("kind", "VARCHAR"),
                        ("comment", "VARCHAR"),
                        ("owner", "VARCHAR"),
                        ("retention_time", "INTEGER"),
                    ],
                    rows,
                ),
                {"x-shirokuma-query-id": query_id},
            )
            return

        if upper == "SHOW COLUMNS IN ACCOUNT":
            rows = []
            for table in self.state.tables:
                for index, (name, data_type, nullable, comment) in enumerate(table["columns"]):
                    rows.append(
                        [
                            table["name"],
                            table["schema"],
                            name,
                            data_type,
                            "true" if nullable else "false",
                            None,
                            "COLUMN",
                            None,
                            comment,
                            table["database"],
                        ]
                    )
            self._send_json(
                200,
                control_result(
                    [
                        ("table_name", "VARCHAR"),
                        ("schema_name", "VARCHAR"),
                        ("column_name", "VARCHAR"),
                        ("data_type", "VARCHAR"),
                        ("null?", "VARCHAR"),
                        ("default", "VARCHAR"),
                        ("kind", "VARCHAR"),
                        ("expression", "VARCHAR"),
                        ("comment", "VARCHAR"),
                        ("database_name", "VARCHAR"),
                    ],
                    rows,
                ),
                {"x-shirokuma-query-id": query_id},
            )
            return

        if upper.startswith("SHOW COLUMNS IN TABLE "):
            raw_name = sql.strip()[len("SHOW COLUMNS IN TABLE ") :].strip()
            parts = parse_qualified_identifier(raw_name)
            table = None
            for candidate in self.state.tables:
                if len(parts) == 3:
                    if (
                        candidate["database"].upper() == parts[0].upper()
                        and candidate["schema"].upper() == parts[1].upper()
                        and candidate["name"].upper() == parts[2].upper()
                    ):
                        table = candidate
                        break
                elif len(parts) == 2:
                    if (
                        candidate["schema"].upper() == parts[0].upper()
                        and candidate["name"].upper() == parts[1].upper()
                    ):
                        table = candidate
                        break
                elif len(parts) == 1 and candidate["name"].upper() == parts[0].upper():
                    table = candidate
                    break
            if table is None:
                self._send_error(
                    404,
                    "OBJECT_NOT_FOUND",
                    "42S02",
                    f"Object '{'.'.join(parts)}' does not exist or not authorized.",
                    query_id,
                )
                return
            rows = [
                [
                    table["name"],
                    table["schema"],
                    name,
                    data_type,
                    "true" if nullable else "false",
                    None,
                    "COLUMN",
                    None,
                    comment,
                    table["database"],
                ]
                for name, data_type, nullable, comment in table["columns"]
            ]
            self._send_json(
                200,
                control_result(
                    [
                        ("table_name", "VARCHAR"),
                        ("schema_name", "VARCHAR"),
                        ("column_name", "VARCHAR"),
                        ("data_type", "VARCHAR"),
                        ("null?", "VARCHAR"),
                        ("default", "VARCHAR"),
                        ("kind", "VARCHAR"),
                        ("expression", "VARCHAR"),
                        ("comment", "VARCHAR"),
                        ("database_name", "VARCHAR"),
                    ],
                    rows,
                ),
                {"x-shirokuma-query-id": query_id},
            )
            return

        if upper.startswith("SHOW PARAMETERS"):
            self._send_json(
                200,
                control_result(
                    [
                        ("key", "VARCHAR"),
                        ("value", "VARCHAR"),
                        ("default", "VARCHAR"),
                        ("level", "VARCHAR"),
                        ("description", "VARCHAR"),
                        ("type", "VARCHAR"),
                    ],
                    [
                        [
                            "TIMEZONE",
                            self.state.session_timezone,
                            "UTC",
                            "",
                            "",
                            "TEXT",
                        ]
                    ],
                ),
                {"x-shirokuma-query-id": query_id},
            )
            return

        self._send_error(
            404,
            "OBJECT_NOT_FOUND",
            "42S02",
            "Object does not exist or not authorized.",
            query_id,
        )

    def do_POST(self) -> None:  # noqa: N802
        path = urlsplit(self.path).path
        raw = self._read_body()
        try:
            body = json.loads(raw.decode("utf-8")) if raw else None
        except Exception:
            body = None
        headers = self._headers()
        self.state.record("POST", path, body, headers["token"])
        if path == "/v1/sql":
            auth = self._require_token()
            if auth is None:
                return
            token, info = auth
            if not isinstance(body, dict):
                self._send_json(400, {"error": "invalid_request"})
                return
            self._handle_sql(token, info, body)
            return
        if path == "/v1/pats":
            auth = self._require_token()
            if auth is None:
                return
            token, info = auth
            if info.get("kind") != "session":
                self._send_json(401, {"error": "invalid_token"})
                return
            if (
                not isinstance(body, dict)
                or not isinstance(body.get("role"), str)
                or not body.get("role")
                or not isinstance(body.get("expires_at"), (int, float))
                or isinstance(body.get("expires_at"), bool)
                or body.get("expires_at") <= int(time.time() * 1000)
                or body.get("purpose") != "read"
            ):
                self._send_json(400, {"error": "invalid_request"})
                return
            pat = "lhpat_" + uuid.uuid4().hex + uuid.uuid4().hex
            pat_id = str(uuid.uuid4())
            with self.state.lock:
                self.state.tokens[pat] = {
                    "kind": "pat",
                    "id": pat_id,
                    "role": body["role"].upper(),
                    "purpose": "read",
                    "expires_at": body["expires_at"],
                    "active": True,
                    "revoked": False,
                    "query_tag": "",
                    "owner": token,
                }
            self._send_json(
                201,
                {
                    "token": pat,
                    "id": pat_id,
                    "role": body["role"].upper(),
                    "expires_at": body["expires_at"],
                    "purpose": "read",
                },
            )
            return
        self._send_json(404, {"error": "not_found"})

    def do_GET(self) -> None:  # noqa: N802
        path = urlsplit(self.path).path
        headers = self._headers()
        self.state.record("GET", path, None, headers["token"])
        if path == "/v1/queries/active":
            if self.state.stall_cancel_at == "discovery":
                self.state.resume_cancel.wait(timeout=5)
            auth = self._require_token()
            if auth is None:
                return
            token, _ = auth
            with self.state.lock:
                queries = []
                for active in self.state.active.values():
                    if active["token"] != token:
                        continue
                    entry: dict[str, Any] = {
                        "query_id": active["query_id"],
                        "query_tag": active["query_tag"],
                        "warehouse_id": active["warehouse_id"],
                    }
                    if self.state.include_client_request_id:
                        entry["client_request_id"] = active.get("client_request_id")
                    queries.append(entry)
                    if self.state.duplicate_active_responses:
                        queries.append(dict(entry))
            self._send_json(200, {"queries": queries})
            return
        m = re.match(
            r"^/v1/query-results/([0-9a-f]{32})/([0-9a-f-]{36})/pages/([0-9]+)$",
            path,
        )
        if m:
            auth = self._require_token()
            if auth is None:
                return
            warehouse, query_id, index_s = m.groups()
            index = int(index_s)
            with self.state.lock:
                pages = self.state.pages.get((warehouse, query_id))
            if not pages or index >= len(pages):
                self._send_error(
                    404,
                    "OBJECT_NOT_FOUND",
                    "42S02",
                    "Query result not found.",
                    query_id,
                )
                return
            extra = {"x-shirokuma-query-id": query_id}
            if index + 1 < len(pages):
                extra["x-shirokuma-next-page"] = (
                    f"/v1/query-results/{warehouse}/{query_id}/pages/{index + 1}"
                )
            self._send(200, pages[index], ARROW_STREAM, extra)
            return
        self._send_json(404, {"error": "not_found"})

    def do_DELETE(self) -> None:  # noqa: N802
        path = urlsplit(self.path).path
        headers = self._headers()
        self.state.record("DELETE", path, None, headers["token"])
        m = re.match(r"^/v1/pats/([0-9a-f-]{36})$", path)
        if not m:
            self._send_json(404, {"error": "not_found"})
            return
        auth = self._require_token()
        if auth is None:
            return
        token, info = auth
        if info.get("kind") != "session":
            self._send_json(401, {"error": "invalid_token"})
            return
        pat_id = m.group(1)
        with self.state.lock:
            found = False
            for pat_info in self.state.tokens.values():
                if (
                    pat_info.get("kind") == "pat"
                    and pat_info.get("id") == pat_id
                    and pat_info.get("owner") == token
                ):
                    pat_info["revoked"] = True
                    pat_info["active"] = False
                    found = True
            if not found:
                self._send_json(404, {"error": "invalid_request"})
                return
        self._send(204, b"", "application/json")


def parse_qualified_identifier(text: str) -> list[str]:
    parts: list[str] = []
    current = []
    quoted = False
    i = 0
    while i < len(text):
        ch = text[i]
        if quoted:
            if ch == '"':
                if i + 1 < len(text) and text[i + 1] == '"':
                    current.append('"')
                    i += 2
                    continue
                quoted = False
                i += 1
                continue
            current.append(ch)
            i += 1
            continue
        if ch == '"':
            quoted = True
            i += 1
            continue
        if ch == ".":
            parts.append("".join(current).strip())
            current = []
            i += 1
            continue
        current.append(ch)
        i += 1
    parts.append("".join(current).strip())
    return parts


class FixtureServer:
    def __init__(self) -> None:
        self.state = FixtureState()
        self.httpd = ThreadingHTTPServer(("127.0.0.1", 0), FixtureHandler)
        self.httpd.daemon_threads = True
        self.httpd.state = self.state  # type: ignore[attr-defined]
        self.thread = threading.Thread(target=self.httpd.serve_forever, daemon=True)

    @property
    def url(self) -> str:
        host, port = self.httpd.server_address[:2]
        return f"http://{host}:{port}"

    def start(self) -> "FixtureServer":
        self.thread.start()
        return self

    def stop(self) -> None:
        with self.state.lock:
            for active in self.state.active.values():
                active["cancel"].set()
        self.httpd.shutdown()
        self.httpd.server_close()
        self.thread.join(timeout=5)
