"""Local fixture SQL API server for BI tests (no external network).

Emulates the small, documented surface of ShirokumaLH's SQL API needed by the
SQLAlchemy/Superset/JupySQL tests:

* ``POST /v1/sql`` with ``Authorization: Bearer <PAT>``
* control queries (``SHOW DATABASES``, ``SHOW SCHEMAS``, ``SHOW TABLES``,
  ``SHOW VIEWS``, ``DESCRIBE TABLE``) return the documented JSON result shape
* warehouse ``SELECT``/write queries execute in an in-memory SQLite database and
  return an Arrow IPC stream with Arrow stream terminator
* read-only PATs are rejected for mutating statements
* generated tokens stay in memory; request/access logs never include tokens

This is solely a test fixture, not a production server.
"""

from __future__ import annotations

import io
import json
import re
import secrets
import sqlite3
import threading
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any
from urllib.parse import urlparse

import pyarrow as pa

ARROW_STREAM = "application/vnd.apache.arrow.stream"
CATALOG = "LH_DEMO"
SCHEMA = "PUBLIC"
TABLES = {
    "SALES": [
        ("ID", "BIGINT", "N", "Y"),
        ("REGION", "VARCHAR(16)", "Y", "N"),
        ("AMOUNT", "NUMBER(10,2)", "Y", "N"),
    ],
    "AUDIT": [
        ("ID", "BIGINT", "N", "Y"),
        ("NOTE", "VARCHAR(64)", "Y", "N"),
    ],
    "ONLY_IDS": [
        ("ID", "BIGINT", "N", "Y"),
    ],
}
SEED_SQL = [
    'CREATE TABLE "SALES" ("ID" INTEGER, "REGION" TEXT, "AMOUNT" INTEGER)',
    'INSERT INTO "SALES" ("ID", "REGION", "AMOUNT") VALUES (1, \'EAST\', 10), (2, \'EAST\', 20), (3, \'WEST\', 5)',
    'CREATE TABLE "AUDIT" ("ID" INTEGER, "NOTE" TEXT)',
    'INSERT INTO "AUDIT" ("ID", "NOTE") VALUES (1, \'seed\')',
    'CREATE TABLE "ONLY_IDS" ("ID" INTEGER)',
    'INSERT INTO "ONLY_IDS" ("ID") VALUES (1), (2)',
]


class FixtureError(Exception):
    def __init__(self, code: str, message: str, sqlstate: str = "42000", status: int = 400, query_id: str | None = None):
        super().__init__(message)
        self.code = code
        self.message = message
        self.sqlstate = sqlstate
        self.status = status
        self.query_id = query_id

    def body(self, query_id: str | None = None) -> dict[str, Any]:
        result: dict[str, Any] = {"code": self.code, "sqlstate": self.sqlstate, "message": self.message}
        qid = query_id or self.query_id
        if qid:
            result["query_id"] = qid
        return result


def _now_timestamp() -> int:
    # ShirokumaLH control-result timestamp values are integer Unix microseconds.
    return 1767225600_000_000


def _wire_type(values: list[Any]) -> str:
    for value in values:
        if value is None:
            continue
        if isinstance(value, bool):
            return "bool"
        if isinstance(value, int):
            return "int"
        if isinstance(value, float):
            return "double"
        return "text"
    return "text"


def _table_from_rows(columns: list[tuple[str, Any]], rows: list[list[Any]]) -> pa.Table:
    arrays = []
    for index, (name, type_name) in enumerate(columns):
        values = [row[index] if index < len(row) else None for row in rows]
        if isinstance(type_name, str) and type_name.lower() in {"bigint", "int", "integer"}:
            arrays.append(pa.array(values, type=pa.int64()))
        elif isinstance(type_name, str) and type_name.lower() in {"number", "numeric", "decimal", "double", "float"}:
            arrays.append(pa.array(values, type=pa.float64()))
        else:
            try:
                arrays.append(pa.array(values))
            except Exception:
                arrays.append(pa.array([None if v is None else str(v) for v in values]))
    return pa.table(arrays, names=[name for name, _ in columns])


def _arrow_bytes(table: pa.Table) -> bytes:
    sink = io.BytesIO()
    with pa.ipc.new_stream(sink, table.schema) as writer:
        writer.write_table(table)
    return sink.getvalue()


def _strip_sql_comments(sql: str) -> str:
    sql = re.sub(r"/\*.*?\*/", " ", sql, flags=re.S)
    sql = re.sub(r"--[^\n]*", " ", sql)
    return sql.strip()


_FIRST_WORD_RE = re.compile(r"^\s*([A-Za-z]+)")
_READ_FIRST = {"SELECT", "SHOW", "DESCRIBE", "WITH"}


def _first_keyword(sql: str) -> str:
    match = _FIRST_WORD_RE.match(_strip_sql_comments(sql))
    return match.group(1).upper() if match else ""


_IDENT = r'(?:"(?:[^"]|"")*"|[A-Za-z_][A-Za-z0-9_$]*)'


def _unquote_ident(text: str) -> str:
    text = text.strip()
    if text.startswith('"') and text.endswith('"'):
        return text[1:-1].replace('""', '"')
    return text


def _split_qualified(text: str) -> list[str]:
    parts: list[str] = []
    current: list[str] = []
    in_quote = False
    i = 0
    while i < len(text):
        ch = text[i]
        if ch == '"':
            current.append(ch)
            if in_quote and i + 1 < len(text) and text[i + 1] == '"':
                current.append('"')
                i += 2
                continue
            in_quote = not in_quote
        elif ch == "." and not in_quote:
            parts.append(_unquote_ident("".join(current)))
            current = []
        else:
            current.append(ch)
        i += 1
    if current:
        parts.append(_unquote_ident("".join(current)))
    return parts


def _rewrite_tables(sql: str) -> str:
    """Rewrite fully-qualified ShirokumaLH table names to local SQLite names."""
    quoted_three = re.compile(
        r'"([^"]+)"\s*\.\s*"([^"]+)"\s*\.\s*"([^"]+)"'
    )
    sql = quoted_three.sub(lambda m: '"' + m.group(3).replace('"', '""') + '"', sql)
    bare_three = re.compile(
        r'(?<![\w"])([A-Za-z_][A-Za-z0-9_$]*)\s*\.\s*([A-Za-z_][A-Za-z0-9_$]*)\s*\.\s*([A-Za-z_][A-Za-z0-9_$]*)'
    )
    sql = bare_three.sub(lambda m: m.group(3), sql)
    return sql


class FixtureSqlApi:
    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._db = sqlite3.connect(":memory:", check_same_thread=False)
        self._db.executescript(";".join(SEED_SQL) + ";")
        self._db.commit()
        self._read_tokens: set[str] = set()
        self._admin_tokens: set[str] = set()
        self.path_prefix = ""
        self.requests: list[dict[str, Any]] = []
        self._server: ThreadingHTTPServer | None = None
        self._thread: threading.Thread | None = None

    # -- token management (test driver only; tokens are never written to logs) --
    def issue_pat(self) -> str:
        token = "lhpat_" + secrets.token_urlsafe(32)
        self._read_tokens.add(token)
        return token

    def issue_admin_token(self) -> str:
        token = "lhadmin_" + secrets.token_urlsafe(32)
        self._admin_tokens.add(token)
        return token

    def revoke_token(self, token: str) -> None:
        self._read_tokens.discard(token)
        self._admin_tokens.discard(token)

    @property
    def url(self) -> str:
        assert self._server is not None
        host, port = self._server.server_address[:2]
        return f"http://{host}:{port}"

    def start(self) -> "FixtureSqlApi":
        fixture = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, fmt: str, *args: Any) -> None:  # noqa: A003
                # Never log request headers or SQL text.
                return

            def _send(self, status: int, content_type: str, body: bytes, headers: dict[str, str] | None = None) -> None:
                self.send_response(status)
                self.send_header("Content-Type", content_type)
                self.send_header("Content-Length", str(len(body)))
                self.send_header("Cache-Control", "no-store")
                for key, value in (headers or {}).items():
                    self.send_header(key, value)
                self.end_headers()
                self.wfile.write(body)

            def _json(self, status: int, payload: dict[str, Any], headers: dict[str, str] | None = None) -> None:
                body = json.dumps(payload, ensure_ascii=False).encode("utf-8")
                self._send(status, "application/json", body, headers)

            def do_POST(self) -> None:  # noqa: N802
                parsed = urlparse(self.path)
                if parsed.path != fixture.path_prefix + "/v1/sql":
                    self._json(404, {"code": "OBJECT_NOT_FOUND", "sqlstate": "42S02", "message": "Not found."})
                    return
                auth = self.headers.get("Authorization", "")
                match = re.match(r"^Bearer\s+(\S+)$", auth)
                token = match.group(1) if match else ""
                if token in fixture._admin_tokens:
                    auth_kind = "admin"
                elif token in fixture._read_tokens:
                    auth_kind = "read"
                else:
                    fixture._record("POST", parsed.path, 401, "invalid", None)
                    self._json(401, {"code": "OBJECT_NOT_FOUND", "sqlstate": "42S02", "message": "Session does not exist."})
                    return
                try:
                    length = int(self.headers.get("Content-Length", "0"))
                    payload = json.loads(self.rfile.read(length) or b"{}")
                    sql = payload.get("sql")
                    if not isinstance(sql, str) or not sql.strip():
                        raise FixtureError("INVALID_PARAMETER_VALUE", "sql must be a string", "22023", 400)
                    query_id = str(uuid.uuid4())
                    keyword = _first_keyword(sql)
                    if auth_kind == "read" and keyword not in _READ_FIRST:
                        raise FixtureError(
                            "INSUFFICIENT_PRIVILEGES",
                            "The personal access token only permits read statements.",
                            "42501",
                            403,
                            query_id,
                        )
                    result = fixture._execute(sql, query_id)
                    fixture._record("POST", parsed.path, 200, auth_kind, keyword)
                    if result["kind"] == "json":
                        self._json(
                            200,
                            {"columns": result["columns"], "rows": result["rows"], "route": "control"},
                            {"x-shirokuma-query-id": query_id, "x-shirokuma-route": "control"},
                        )
                    else:
                        self._send(
                            200,
                            ARROW_STREAM,
                            result["body"],
                            {
                                "x-shirokuma-query-id": query_id,
                                "x-shirokuma-route": "warehouse",
                                "x-shirokuma-authz-version": "1",
                            },
                        )
                except FixtureError as exc:
                    query_id = exc.query_id or str(uuid.uuid4())
                    fixture._record("POST", parsed.path, exc.status, auth_kind, _first_keyword(sql) if "sql" in locals() and isinstance(sql, str) else None)
                    self._json(exc.status, exc.body(query_id), {"x-shirokuma-query-id": query_id})
                except Exception as exc:  # pragma: no cover - fixture safety
                    query_id = str(uuid.uuid4())
                    fixture._record("POST", parsed.path, 500, auth_kind, None)
                    self._json(
                        500,
                        {"code": "INTERNAL_ERROR", "sqlstate": "XX000", "message": str(exc), "query_id": query_id},
                        {"x-shirokuma-query-id": query_id},
                    )

            def do_GET(self) -> None:  # noqa: N802
                # Pagination endpoints are not needed by these fixture tests.
                self._json(404, {"code": "OBJECT_NOT_FOUND", "sqlstate": "42S02", "message": "Not found."})

        self._server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self._server.daemon_threads = True
        self._thread = threading.Thread(target=self._server.serve_forever, name="lh-bi-fixture", daemon=True)
        self._thread.start()
        return self

    def close(self) -> None:
        if self._server is not None:
            self._server.shutdown()
            self._server.server_close()
            self._server = None
        if self._thread is not None:
            self._thread.join(timeout=5)
            self._thread = None
        with self._lock:
            self._db.close()

    def _record(self, method: str, path: str, status: int, auth_kind: str, keyword: str | None) -> None:
        # Store no headers, tokens, SQL text, or data values.
        with self._lock:
            self.requests.append({"method": method, "path": path, "status": status, "auth": auth_kind, "keyword": keyword})

    def _execute(self, sql: str, query_id: str) -> dict[str, Any]:
        stripped = _strip_sql_comments(sql)
        keyword = _first_keyword(stripped)
        upper = stripped.upper()
        if keyword == "SHOW":
            return self._show(stripped, query_id)
        if keyword == "DESCRIBE":
            return self._describe(stripped, query_id)
        with self._lock:
            try:
                local_sql = _rewrite_tables(sql)
                cursor = self._db.execute(local_sql)
                if keyword in {"SELECT", "WITH"} or cursor.description is not None:
                    rows = cursor.fetchall()
                    names = [d[0] for d in (cursor.description or [])]
                    table = self._arrow_from_cursor(cursor.description or [], rows)
                    return {"kind": "arrow", "body": _arrow_bytes(table)}
                # Write statement; sqlite may have executed and has no description.
                self._db.commit()
                if keyword == "INSERT":
                    column = "number of rows inserted"
                elif keyword == "UPDATE":
                    column = "number of rows updated"
                elif keyword == "DELETE":
                    column = "number of rows deleted"
                else:
                    column = "status"
                table = pa.table({column: pa.array([cursor.rowcount if cursor.rowcount >= 0 else 1], type=pa.int64())})
                return {"kind": "arrow", "body": _arrow_bytes(table)}
            except sqlite3.OperationalError as exc:
                self._db.rollback()
                message = str(exc)
                if "no such table" in message.lower():
                    raise FixtureError("OBJECT_NOT_FOUND", message, "42S02", 404, query_id) from None
                raise FixtureError("SYNTAX_ERROR", message, "42000", 400, query_id) from None
            except sqlite3.Error as exc:
                self._db.rollback()
                raise FixtureError("SYNTAX_ERROR", str(exc), "42000", 400, query_id) from None

    def _arrow_from_cursor(self, description: Any, rows: list[tuple[Any, ...]]) -> pa.Table:
        names = [str(d[0]) for d in description]
        columns = []
        for index, name in enumerate(names):
            values = [row[index] for row in rows]
            # Infer a stable Arrow type from values.
            non_null = [v for v in values if v is not None]
            if not non_null:
                arrays = pa.array(values, type=pa.null())
            elif all(isinstance(v, bool) for v in non_null):
                arrays = pa.array(values, type=pa.bool_())
            elif all(isinstance(v, int) and not isinstance(v, bool) for v in non_null):
                arrays = pa.array(values, type=pa.int64())
            elif all(isinstance(v, (int, float)) and not isinstance(v, bool) for v in non_null):
                arrays = pa.array(values, type=pa.float64())
            else:
                arrays = pa.array([None if v is None else str(v) for v in values])
            columns.append(arrays)
        return pa.table(columns, names=names)

    def _show(self, sql: str, query_id: str) -> dict[str, Any]:
        upper = " ".join(sql.upper().split())
        if upper.startswith("SHOW DATABASES"):
            columns = [
                ("created_on", "timestamp"),
                ("name", "text"),
                ("is_default", "text"),
                ("is_current", "text"),
                ("owner", "text"),
                ("comment", "text"),
                ("options", "text"),
                ("retention_time", "int"),
                ("kind", "text"),
            ]
            rows = [[_now_timestamp(), CATALOG, "Y", "Y", "ACCOUNTADMIN", "", "", 1, "STANDARD"]]
            return self._json_result(columns, rows)
        if upper.startswith("SHOW SCHEMAS"):
            match = re.search(r"\bIN\s+DATABASE\s+(.+?)\s*$", sql, re.I)
            target_db = None
            if match:
                target_db = _split_qualified(match.group(1))[-1]
            if target_db and target_db.upper() != CATALOG:
                return self._json_result(
                    [
                        ("created_on", "timestamp"),
                        ("name", "text"),
                        ("is_default", "text"),
                        ("is_current", "text"),
                        ("database_name", "text"),
                        ("owner", "text"),
                        ("comment", "text"),
                        ("options", "text"),
                        ("retention_time", "int"),
                    ],
                    [],
                )
            columns = [
                ("created_on", "timestamp"),
                ("name", "text"),
                ("is_default", "text"),
                ("is_current", "text"),
                ("database_name", "text"),
                ("owner", "text"),
                ("comment", "text"),
                ("options", "text"),
                ("retention_time", "int"),
            ]
            rows = [
                [_now_timestamp(), SCHEMA, "Y", "Y", CATALOG, "ACCOUNTADMIN", "", "", 1],
                [_now_timestamp(), "ANALYTICS", "N", "N", CATALOG, "ACCOUNTADMIN", "", "", 1],
            ]
            return self._json_result(columns, rows)
        if upper.startswith("SHOW TABLES"):
            match = re.search(r"\bIN\s+SCHEMA\s+(.+?)\s*$", sql, re.I)
            if match:
                parts = _split_qualified(match.group(1))
                if len(parts) == 2 and (parts[0].upper() != CATALOG or parts[1].upper() != SCHEMA):
                    rows: list[list[Any]] = []
                else:
                    schema = parts[-1].upper()
                    rows = [
                        [
                            _now_timestamp(),
                            name,
                            CATALOG,
                            SCHEMA,
                            "TABLE",
                            "",
                            "ACCOUNTADMIN",
                            1,
                        ]
                        for name in sorted(TABLES)
                        if schema == SCHEMA
                    ]
            else:
                rows = [
                    [_now_timestamp(), name, CATALOG, SCHEMA, "TABLE", "", "ACCOUNTADMIN", 1]
                    for name in sorted(TABLES)
                ]
            columns = [
                ("created_on", "timestamp"),
                ("name", "text"),
                ("database_name", "text"),
                ("schema_name", "text"),
                ("kind", "text"),
                ("comment", "text"),
                ("owner", "text"),
                ("retention_time", "int"),
            ]
            return self._json_result(columns, rows)
        if upper.startswith("SHOW VIEWS"):
            columns = [
                ("created_on", "timestamp"),
                ("name", "text"),
                ("kind", "text"),
                ("database_name", "text"),
                ("schema_name", "text"),
                ("owner", "text"),
                ("comment", "text"),
                ("text", "text"),
                ("is_secure", "bool"),
                ("is_materialized", "bool"),
            ]
            return self._json_result(columns, [])
        raise FixtureError("SYNTAX_ERROR", "unsupported SHOW statement", "42000", 400, query_id)

    def _describe(self, sql: str, query_id: str) -> dict[str, Any]:
        match = re.match(r"^\s*DESCRIBE\s+(TABLE|VIEW)\s+(.+?)\s*$", sql, re.I)
        if not match:
            raise FixtureError("SYNTAX_ERROR", "unsupported DESCRIBE statement", "42000", 400, query_id)
        parts = _split_qualified(match.group(2))
        if len(parts) == 3:
            catalog, schema, table = parts
        elif len(parts) == 2:
            catalog, schema, table = CATALOG, parts[0], parts[1]
        elif len(parts) == 1:
            catalog, schema, table = CATALOG, SCHEMA, parts[0]
        else:
            raise FixtureError("SYNTAX_ERROR", "invalid table name", "42000", 400, query_id)
        table = table.upper()
        if match.group(1).upper() == "VIEW":
            table = "SALES" if table == "SALES_VIEW" else ""
        if catalog.upper() != CATALOG or schema.upper() != SCHEMA or table not in TABLES:
            raise FixtureError(
                "OBJECT_NOT_FOUND",
                f"Object '{catalog}.{schema}.{table}' does not exist or not authorized.",
                "42S02",
                404,
                query_id,
            )
        columns = [
            ("name", "text"),
            ("type", "text"),
            ("kind", "text"),
            ("null?", "text"),
            ("default", "text"),
            ("primary key", "text"),
            ("unique key", "text"),
            ("check", "text"),
            ("expression", "text"),
            ("comment", "text"),
            ("policy name", "text"),
            ("privacy domain", "text"),
            ("row access policy", "text"),
        ]
        rows = []
        for name, data_type, null_flag, pk in TABLES[table]:
            rows.append(
                [
                    name,
                    data_type,
                    "COLUMN",
                    null_flag,
                    None,
                    pk,
                    "N",
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                ]
            )
        return self._json_result(columns, rows)

    def _json_result(self, columns: list[tuple[str, str]], rows: list[list[Any]]) -> dict[str, Any]:
        return {
            "kind": "json",
            "columns": [{"name": name, "type": type_name} for name, type_name in columns],
            "rows": rows,
        }


__all__ = ["FixtureSqlApi", "CATALOG", "SCHEMA", "TABLES"]
