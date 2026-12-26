#!/usr/bin/env python3
"""3C local acceptance matrix probe (docs/plans/stage-3.md 3C).

Started by scripts/stage3c-matrix.mjs through the documented LH_* child
environment. It verifies the shared HTTPS SQL API as the Web baseline and
compares the Python client, the standard ADBC driver manager with the local
ShirokumaLH ADBC library, and (on the native target only) the native Flight SQL
sidecar through the standard Flight SQL ADBC driver.

Secrets are only read from the environment and never written to files or
printed. Only PATs issued by this probe are revoked, and permission changes
are limited to a fresh probe-owned table in the same schema as LH_TABLE.
"""
from __future__ import annotations

import datetime as dt
import decimal
import http.client
import json
import os
import pathlib
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.parse
import uuid
from dataclasses import dataclass, field
from typing import Any, Callable, Optional

try:
    import pyarrow as pa
    import pyarrow.ipc as pa_ipc
    PA_IMPORT_ERROR: Optional[BaseException] = None
except BaseException as exc:  # pragma: no cover - exercised only without pyarrow
    pa = None  # type: ignore[assignment]
    pa_ipc = None  # type: ignore[assignment]
    PA_IMPORT_ERROR = exc

ROOT = pathlib.Path(__file__).resolve().parent.parent
ADBC_LIBRARY = ROOT / "clients" / "adbc" / "target" / "debug" / "libadbc_driver_shirokumalh.dylib"
FLIGHT_DIR = ROOT / "native" / "flight"
FLIGHT_LISTEN = "127.0.0.1:28815"
FLIGHT_PORT = 28815
FLIGHT_PAGE_SIZE = 256
PAGE_SIZE = 256
ARROW_STREAM = "application/vnd.apache.arrow.stream"
PAGED_ROWS = 10_000
HTTP_TIMEOUT_S = 30.0
HEAVY_TIMEOUT_S = 8
HEAVY_WAIT_S = 14.0
PAT_LONG_TTL_MS = 10 * 60 * 1000
EXPIRY_TTL_MS = 10_000
EXPIRY_SLACK_MS = 500
EXPIRY_MAX_WAIT_MS = 20_000
AUDIT_WAIT_S = 15.0

SQL_IDENT_RE = re.compile(r"^[A-Z][A-Z0-9_]{0,119}$")
TABLE_RE = re.compile(r"^[A-Z][A-Z0-9_]{0,119}\.[A-Z][A-Z0-9_]{0,119}\.[A-Z][A-Z0-9_]{0,119}$")
UUID_ANY_RE = re.compile(r"^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$")
UUID4_LOWER_RE = re.compile(r"^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$")
TOKEN_RE = re.compile(r"^[\x21-\x7e]{1,65536}$")
SAFE_TAG_RE = re.compile(r"^[A-Z0-9_]{1,80}$")

SECRETS: list[str] = []


class MatrixError(RuntimeError):
    """Expected acceptance-check failure."""


def register_secret(value: Any) -> None:
    if isinstance(value, str) and value and value not in SECRETS:
        SECRETS.append(value)


def redact_text(text: Any) -> str:
    out = str(text)
    for secret in sorted(SECRETS, key=len, reverse=True):
        if secret:
            out = out.replace(secret, "[redacted]")
    out = re.sub(r"\b(Bearer\s+)[A-Za-z0-9._~+/=-]+", r"\1[redacted]", out, flags=re.IGNORECASE)
    out = re.sub(r"\blhp\.[A-Za-z0-9._~+/=-]+", "[redacted]", out)
    return out


def validate_token(name: str, value: Any) -> str:
    if not isinstance(value, str) or not TOKEN_RE.fullmatch(value):
        raise MatrixError(f"{name} must be a non-empty printable bearer token")
    register_secret(value)
    return value


def validate_loopback_url(raw: Any) -> str:
    if not isinstance(raw, str) or not raw:
        raise MatrixError("LH_URL is required")
    parsed = urllib.parse.urlsplit(raw)
    if parsed.scheme != "http" or parsed.hostname not in ("localhost", "127.0.0.1", "::1"):
        raise MatrixError("LH_URL must be an http loopback origin (localhost/127.0.0.1/[::1])")
    if parsed.username is not None or parsed.password is not None:
        raise MatrixError("LH_URL must not contain credentials")
    if parsed.path not in ("", "/") or parsed.query or parsed.fragment:
        raise MatrixError("LH_URL must be an origin without path, query or fragment")
    try:
        port = parsed.port
    except ValueError:
        raise MatrixError("LH_URL has an invalid port") from None
    host = parsed.hostname
    if host == "::1":
        host = "[::1]"
    if port is not None:
        if port < 1 or port > 65535:
            raise MatrixError("LH_URL has an invalid port")
        return f"http://{host}:{port}"
    return f"http://{host}"


def parse_qualified_table(raw: Any) -> dict[str, str]:
    if not isinstance(raw, str) or not TABLE_RE.fullmatch(raw):
        raise MatrixError("LH_TABLE must be a fully qualified uppercase SQL identifier (DB.SCHEMA.TABLE)")
    database, schema, obj = raw.split(".")
    return {
        "database": database,
        "schema": schema,
        "object": obj,
        "records": f"{database}.{schema}.RECORDS",
        "types": f"{database}.{schema}.TYPES",
    }


def validate_client_request_id(value: Any) -> str:
    if not isinstance(value, str) or not UUID4_LOWER_RE.fullmatch(value):
        raise MatrixError("client_request_id must be a lowercase UUIDv4")
    return value


def new_client_request_id() -> str:
    return str(uuid.uuid4())


def validate_query_id(value: Any, label: str = "query_id") -> str:
    if not isinstance(value, str) or not UUID_ANY_RE.fullmatch(value):
        raise MatrixError(f"{label} must be a UUID")
    return value


def validate_role_identifier(value: Any, label: str = "role") -> str:
    if not isinstance(value, str) or not SQL_IDENT_RE.fullmatch(value):
        raise MatrixError(f"{label} must be an uppercase SQL identifier")
    return value


def format_decimal(raw: Any, scale: int) -> str:
    text = str(raw)
    if not re.fullmatch(r"-?[0-9]+", text):
        raise MatrixError("invalid raw decimal")
    if scale < 0 or scale > 100:
        raise MatrixError("invalid decimal scale")
    if scale == 0:
        return text
    negative = text.startswith("-")
    digits = text[1:] if negative else text
    digits = digits.rjust(scale + 1, "0")
    out = f"{digits[:-scale]}.{digits[-scale:]}"
    return f"-{out}" if negative else out


def normalize_sql(text: Any) -> str:
    return " ".join(str(text).split())


@dataclass
class Config:
    url: str
    target: str
    pat: str
    pat2: str
    admin: str
    table: str
    database: str
    schema: str
    object: str
    records: str
    types: str
    user_a_token: Optional[str] = None
    role_a: Optional[str] = None

    @property
    def pat_tokens(self) -> dict[str, str]:
        return {"A": self.pat, "B": self.pat2}


def load_config(env: dict[str, str]) -> Config:
    missing = [k for k in ("LH_URL", "LH_TARGET", "LH_PAT", "LH_PAT2", "LH_ADMIN_TOKEN", "LH_TABLE")
               if not env.get(k)]
    if missing:
        raise MatrixError("missing required environment: " + ", ".join(missing))
    url = validate_loopback_url(env["LH_URL"])
    target = env["LH_TARGET"]
    if target not in ("native", "workers"):
        raise MatrixError("LH_TARGET must be native or workers")
    table = env["LH_TABLE"]
    parts = parse_qualified_table(table)
    pat = validate_token("LH_PAT", env["LH_PAT"])
    pat2 = validate_token("LH_PAT2", env["LH_PAT2"])
    admin = validate_token("LH_ADMIN_TOKEN", env["LH_ADMIN_TOKEN"])
    if len({pat, pat2, admin}) != 3:
        raise MatrixError("LH_PAT, LH_PAT2 and LH_ADMIN_TOKEN must be distinct tokens")
    user_a_token = None
    role_a = None
    if "LH_USER_A_TOKEN" in env:
        user_a_token = validate_token("LH_USER_A_TOKEN", env["LH_USER_A_TOKEN"])
    if "LH_ROLE_A" in env:
        role_a = env["LH_ROLE_A"]
        if not isinstance(role_a, str) or not SQL_IDENT_RE.fullmatch(role_a):
            raise MatrixError("LH_ROLE_A must be an uppercase SQL role identifier")
    return Config(
        url=url, target=target, pat=pat, pat2=pat2, admin=admin, table=table,
        database=parts["database"], schema=parts["schema"], object=parts["object"],
        records=parts["records"], types=parts["types"],
        user_a_token=user_a_token, role_a=role_a,
    )


@dataclass
class HttpResponse:
    status: int
    headers: dict[str, str]
    body: bytes
    content_type: str = ""
    table: Any = None
    arrow: bool = False
    json_body: Any = None

    def header(self, name: str) -> Optional[str]:
        return self.headers.get(name.lower())

    @property
    def query_id(self) -> Optional[str]:
        header_id = self.header("x-shirokuma-query-id")
        if isinstance(header_id, str) and header_id:
            return header_id
        if isinstance(self.json_body, dict) and isinstance(self.json_body.get("query_id"), str):
            return self.json_body["query_id"]
        return None

    @property
    def error_code(self) -> Optional[str]:
        if isinstance(self.json_body, dict):
            for key in ("code", "error"):
                value = self.json_body.get(key)
                if isinstance(value, str) and value:
                    return value
        return None


@dataclass
class WebQuery:
    table: Any
    query_id: str
    pages: int
    page_sizes: list[int]
    response: Optional[HttpResponse] = None


def parse_sql_response(resp: HttpResponse) -> HttpResponse:
    ctype = resp.headers.get("content-type", "")
    resp.content_type = ctype.split(";", 1)[0].strip().lower()
    if resp.body and resp.status < 400 and (
        resp.content_type == ARROW_STREAM or "arrow" in resp.content_type
    ):
        if pa is None or pa_ipc is None:
            raise MatrixError("Arrow IPC response received but pyarrow is unavailable")
        try:
            table = pa_ipc.open_stream(pa.py_buffer(resp.body)).read_all()
        except Exception as exc:
            raise MatrixError(f"Arrow IPC response could not be decoded: {redact_text(exc)}") from None
        resp.table = table
        resp.arrow = True
        return resp
    if resp.body:
        try:
            resp.json_body = json.loads(resp.body.decode("utf-8"))
        except Exception:
            resp.json_body = None
    return resp


class WebClient:
    def __init__(self, origin: str) -> None:
        self.origin = origin
        parsed = urllib.parse.urlsplit(origin)
        self.host = parsed.hostname or "127.0.0.1"
        self.port = parsed.port or 80
        if parsed.hostname == "::1":
            self.host = "::1"

    def request(
        self,
        method: str,
        path: str,
        *,
        token: Optional[str] = None,
        body: Any = None,
        headers: Optional[dict[str, str]] = None,
        timeout: float = HTTP_TIMEOUT_S,
    ) -> HttpResponse:
        if not isinstance(path, str) or not path.startswith("/") or path.startswith("//"):
            raise MatrixError("HTTP path must be a relative absolute path")
        conn = http.client.HTTPConnection(self.host, self.port, timeout=timeout)
        hdrs = dict(headers or {})
        data: Optional[bytes] = None
        if token is not None:
            hdrs["Authorization"] = "Bearer " + token
        if body is not None:
            data = json.dumps(body, separators=(",", ":")).encode("utf-8")
            hdrs["Content-Type"] = "application/json"
        try:
            conn.request(method, path, body=data, headers=hdrs)
            raw_resp = conn.getresponse()
            raw = raw_resp.read()
            response_headers = {key.lower(): value for key, value in raw_resp.getheaders()}
            return HttpResponse(raw_resp.status, response_headers, raw)
        except (OSError, http.client.HTTPException) as exc:
            raise MatrixError(f"HTTP {method} {path} failed: {redact_text(exc)}") from None
        finally:
            try:
                conn.close()
            except Exception:
                pass

    def sql(
        self,
        token: str,
        sql: str,
        *,
        page_size: Optional[int] = None,
        client_request_id: Optional[str] = None,
        timeout: float = HTTP_TIMEOUT_S,
    ) -> HttpResponse:
        body: dict[str, Any] = {
            "sql": sql,
            "client_request_id": validate_client_request_id(
                client_request_id if client_request_id is not None else new_client_request_id()
            ),
        }
        if page_size is not None:
            if not isinstance(page_size, int) or isinstance(page_size, bool) or not (1 <= page_size <= 65536):
                raise MatrixError("page_size must be between 1 and 65536")
            body["page_size"] = page_size
        resp = self.request(
            "POST", "/v1/sql", token=token, body=body,
            headers={"Accept": "application/vnd.apache.arrow.stream, application/json"},
            timeout=timeout,
        )
        return parse_sql_response(resp)

    def follow_pages(
        self, token: str, first: HttpResponse, query_id: str, label: str, max_pages: int = 2000
    ) -> tuple[Any, list[int]]:
        table0 = first.table
        if table0 is None:
            raise MatrixError(f"{label}: initial response is not Arrow IPC")
        pages = [table0]
        page_sizes = [table0.num_rows]
        link = first.header("x-shirokuma-next-page")
        seen_links: set[str] = set()
        while link:
            if len(pages) >= max_pages:
                raise MatrixError(f"{label}: too many result pages")
            if not isinstance(link, str) or link in seen_links:
                raise MatrixError(f"{label}: invalid or repeated next-page link")
            seen_links.add(link)
            parts = urllib.parse.urlsplit(link)
            if parts.scheme or parts.netloc or parts.query or parts.fragment:
                raise MatrixError(f"{label}: next-page link must be a relative same-origin path")
            path = parts.path
            if not path.startswith("/v1/query-results/") or path.startswith("//"):
                raise MatrixError(f"{label}: next-page link is outside query results")
            page_resp = parse_sql_response(self.request(
                "GET", path, token=token, headers={"Accept": "application/vnd.apache.arrow.stream"}
            ))
            if page_resp.status != 200:
                raise MatrixError(f"{label}: page GET failed ({page_error_summary(page_resp)})")
            if not page_resp.arrow or page_resp.table is None:
                raise MatrixError(f"{label}: page GET did not return Arrow IPC")
            if not schema_strict_equal(page_resp.table.schema, table0.schema):
                raise MatrixError(f"{label}: page schema changed")
            page_qid = page_resp.header("x-shirokuma-query-id")
            if page_qid and page_qid != query_id:
                raise MatrixError(f"{label}: page query_id changed")
            pages.append(page_resp.table)
            page_sizes.append(page_resp.table.num_rows)
            link = page_resp.header("x-shirokuma-next-page")
        if len(pages) == 1:
            return table0, page_sizes
        try:
            combined = pa.concat_tables(pages)
        except Exception as exc:
            raise MatrixError(f"{label}: Arrow pages could not be combined: {redact_text(exc)}") from None
        return combined, page_sizes

    def query(
        self,
        token: str,
        sql: str,
        *,
        label: str,
        page_size: Optional[int] = None,
        follow: bool = True,
        expect_query_id: bool = True,
    ) -> WebQuery:
        resp = self.sql(token, sql, page_size=page_size)
        if resp.status != 200:
            raise MatrixError(f"{label}: expected HTTP 200, got {resp_summary(resp)}")
        if not resp.arrow or resp.table is None:
            raise MatrixError(f"{label}: expected Arrow IPC response, got content-type {resp.content_type!r}")
        qid = resp.query_id
        if expect_query_id:
            validate_query_id(qid, f"{label} query_id")
        page_sizes = [resp.table.num_rows]
        table = resp.table
        if follow and resp.header("x-shirokuma-next-page"):
            table, page_sizes = self.follow_pages(token, resp, qid or "", label)
        return WebQuery(table=table, query_id=qid or "", pages=len(page_sizes), page_sizes=page_sizes, response=resp)

    def get_active(self, token: str) -> dict[str, Any]:
        resp = parse_sql_response(self.request("GET", "/v1/queries/active", token=token,
                                               headers={"Accept": "application/json"}))
        if resp.status != 200:
            raise MatrixError(f"GET /v1/queries/active failed ({resp_summary(resp)})")
        body = resp.json_body
        if not isinstance(body, dict) or not isinstance(body.get("queries"), list):
            raise MatrixError("active query list is not a JSON object with a queries array")
        return body

    def get_page(self, token: str, link: str) -> HttpResponse:
        parts = urllib.parse.urlsplit(link)
        if parts.scheme or parts.netloc or parts.query or parts.fragment or not parts.path.startswith("/v1/query-results/"):
            raise MatrixError("saved result page link is not a relative query-results path")
        return parse_sql_response(self.request(
            "GET", parts.path, token=token, headers={"Accept": "application/vnd.apache.arrow.stream"}
        ))


def page_error_summary(resp: HttpResponse) -> str:
    return resp_summary(resp)


def resp_summary(resp: HttpResponse) -> str:
    parts = [f"HTTP {resp.status}"]
    code = resp.error_code
    if code:
        parts.append(code)
    qid = resp.query_id
    if qid:
        parts.append(f"query_id={qid}")
    return " ".join(parts)


def expect_status(resp: HttpResponse, expected: int | tuple[int, ...], label: str) -> HttpResponse:
    allowed = (expected,) if isinstance(expected, int) else expected
    if resp.status not in allowed:
        raise MatrixError(f"{label}: expected HTTP {'/'.join(map(str, allowed))}, got {resp_summary(resp)}")
    return resp


def expect_denied(resp: HttpResponse, label: str, statuses: Optional[tuple[int, ...]] = None,
                  codes: Optional[tuple[str, ...]] = None) -> HttpResponse:
    if resp.status < 400:
        raise MatrixError(f"{label}: expected denial, got HTTP {resp.status}")
    if statuses is not None and resp.status not in statuses:
        raise MatrixError(f"{label}: expected status {'/'.join(map(str, statuses))}, got {resp_summary(resp)}")
    if codes is not None:
        code = resp.error_code
        if code is None or code.upper() not in {c.upper() for c in codes}:
            raise MatrixError(f"{label}: expected error code {'/'.join(codes)}, got {resp_summary(resp)}")
    return resp


def schema_field_signature(field: Any) -> tuple[Any, ...]:
    return (
        field.name,
        str(field.type),
        bool(field.nullable),
        dict(field.metadata or {}),
    )


def schema_strict_equal(actual: Any, expected: Any) -> bool:
    if len(actual) != len(expected):
        return False
    if dict(actual.metadata or {}) != dict(expected.metadata or {}):
        return False
    return all(schema_field_signature(a) == schema_field_signature(b) for a, b in zip(actual, expected))


PARQUET_FIELD_ID_METADATA_KEY = "PARQUET:field_id"
PARQUET_FIELD_ID_KEYS = (
    PARQUET_FIELD_ID_METADATA_KEY.encode("utf-8"), PARQUET_FIELD_ID_METADATA_KEY,
)


def _metadata_without_keys(metadata: Any, ignore_keys: tuple[Any, ...] = ()) -> dict[Any, Any]:
    result = dict(metadata or {})
    for key in ignore_keys:
        result.pop(key, None)
    return result


def schema_types_metadata_equal(
    actual: Any,
    expected: Any,
    *,
    ignore_metadata_keys: tuple[Any, ...] = (),
) -> bool:
    if len(actual) != len(expected):
        return False
    if _metadata_without_keys(actual.metadata, ignore_metadata_keys) != _metadata_without_keys(
        expected.metadata, ignore_metadata_keys
    ):
        return False
    for a, b in zip(actual, expected):
        if a.name != b.name or a.type != b.type:
            return False
        if _metadata_without_keys(a.metadata, ignore_metadata_keys) != _metadata_without_keys(
            b.metadata, ignore_metadata_keys
        ):
            return False
    return True


def assert_schema_strict(actual: Any, expected: Any, label: str) -> None:
    if not schema_strict_equal(actual, expected):
        raise MatrixError(f"{label}: Arrow schema mismatch (actual={actual}, expected={expected})")


def assert_arrow_equal(actual: Any, expected: Any, label: str) -> None:
    if not isinstance(actual, pa.Table) or not isinstance(expected, pa.Table):
        raise MatrixError(f"{label}: expected pyarrow.Table")
    assert_schema_strict(actual.schema, expected.schema, label)
    if actual.num_rows != expected.num_rows:
        raise MatrixError(f"{label}: row count {actual.num_rows} != {expected.num_rows}")
    actual_rows = actual.to_pylist()
    expected_rows = expected.to_pylist()
    if actual_rows != expected_rows:
        for index, (a_row, e_row) in enumerate(zip(actual_rows, expected_rows)):
            if a_row != e_row:
                raise MatrixError(
                    f"{label}: row {index} mismatch actual={str(a_row)[:240]} expected={str(e_row)[:240]}"
                )
        raise MatrixError(f"{label}: row mismatch")


def table_columns_rows(table: Any) -> tuple[list[str], list[list[Any]]]:
    names = [field.name for field in table.schema]
    columns = [table.column(i).to_pylist() for i in range(table.num_columns)]
    rows = [[columns[col][row] for col in range(len(columns))] for row in range(table.num_rows)]
    return names, rows


def control_matrix(resp: HttpResponse, label: str) -> tuple[list[str], list[list[Any]]]:
    if resp.status != 200:
        raise MatrixError(f"{label}: expected HTTP 200, got {resp_summary(resp)}")
    if resp.arrow and resp.table is not None:
        return table_columns_rows(resp.table)
    body = resp.json_body
    if not isinstance(body, dict):
        raise MatrixError(f"{label}: response is not a control JSON result")
    columns = body.get("columns")
    rows = body.get("rows")
    if not isinstance(columns, list) or not isinstance(rows, list):
        raise MatrixError(f"{label}: control result is missing columns/rows")
    names: list[str] = []
    for col in columns:
        if isinstance(col, dict) and isinstance(col.get("name"), str):
            names.append(col["name"])
        elif isinstance(col, str):
            names.append(col)
        else:
            raise MatrixError(f"{label}: control result has an invalid column")
    for row in rows:
        if not isinstance(row, list) or len(row) != len(names):
            raise MatrixError(f"{label}: control result has an invalid row")
    return names, rows


def extract_control(resp: HttpResponse, wanted: list[str], label: str) -> list[tuple[Any, ...]]:
    names, rows = control_matrix(resp, label)
    upper = [name.upper() for name in names]
    indices: list[int] = []
    for want in wanted:
        if want.upper() not in upper:
            raise MatrixError(f"{label}: missing column {want} (got {', '.join(names)})")
        indices.append(upper.index(want.upper()))
    return [tuple(row[i] for i in indices) for row in rows]


def extract_show_columns_table(table: Any, label: str) -> list[tuple[str, str, str]]:
    names, rows = table_columns_rows(table)
    upper = [name.upper() for name in names]
    indices: dict[str, int] = {}
    for wanted in ("COLUMN_NAME", "DATA_TYPE", "NULL?"):
        if wanted not in upper:
            raise MatrixError(f"{label}: missing column {wanted} (got {', '.join(names)})")
        indices[wanted] = upper.index(wanted)
    result = [
        (
            str(row[indices["COLUMN_NAME"]]),
            str(row[indices["DATA_TYPE"]]),
            str(row[indices["NULL?"]]),
        )
        for row in rows
    ]
    if not result:
        raise MatrixError(f"{label}: no columns returned")
    return result


def verify_get_objects_columns(
    cols: Any,
    expected_web_columns: list[tuple[str, str, str]],
    *,
    allow_missing_xdbc: bool,
    flight_show_columns: Optional[list[tuple[str, str, str]]] = None,
    label: str = "metadata",
) -> bool:
    """Verify get_objects columns against Web SHOW COLUMNS.

    Returns True when xdbc_type_name is absent and the Flight SHOW COLUMNS
    fallback was used and matched strictly.
    """
    if not isinstance(cols, list) or not cols:
        raise MatrixError(f"{label}: metadata table has no columns")
    if not all(isinstance(col, dict) for col in cols):
        raise MatrixError(f"{label}: metadata column entry is not an object")
    names = [str(col.get("column_name")) for col in cols]
    expected_names = [name for name, _type, _nullable in expected_web_columns]
    if names != expected_names:
        raise MatrixError(f"{label}: metadata column names differ from Web baseline")
    ordinals = [col.get("ordinal_position") for col in cols]
    if ordinals != list(range(1, len(cols) + 1)):
        raise MatrixError(f"{label}: metadata ordinal positions are invalid")
    raw_types = [col.get("xdbc_type_name") for col in cols]
    type_flags = [isinstance(value, str) and len(value) > 0 for value in raw_types]
    if all(type_flags):
        got = list(zip(names, raw_types))
        expected = [(name, data_type) for name, data_type, _nullable in expected_web_columns]
        if got != expected:
            raise MatrixError(f"{label}: metadata SQL type names differ from Web baseline")
        return False
    if any(type_flags):
        raise MatrixError(f"{label}: xdbc_type_name is only partially present")
    if not allow_missing_xdbc:
        raise MatrixError(f"{label}: xdbc_type_name is missing")
    if flight_show_columns is None:
        raise MatrixError(f"{label}: xdbc_type_name missing without Flight SHOW COLUMNS fallback")
    if flight_show_columns != expected_web_columns:
        raise MatrixError(f"{label}: Flight SHOW COLUMNS differs from Web baseline")
    return True


def text_value(value: Any) -> Optional[str]:
    if value is None:
        return None
    return str(value)


def verify_paged_table(table: Any, label: str) -> None:
    if not isinstance(table, pa.Table) or table.num_rows != PAGED_ROWS:
        raise MatrixError(f"{label}: expected {PAGED_ROWS} rows, got {getattr(table, 'num_rows', None)}")
    names = [field.name.upper() for field in table.schema]
    if names != ["ID", "TOTAL"]:
        raise MatrixError(f"{label}: unexpected paged columns {names}")
    if not pa.types.is_integer(table.schema.field(0).type):
        raise MatrixError(f"{label}: ID is not an integer Arrow column")
    ids = table.column(0).to_pylist()
    totals = table.column(1).to_pylist()
    for index in range(PAGED_ROWS):
        expected_total = sum(int(ch) for ch in f"{index:04d}")
        if ids[index] != index or totals[index] != expected_total:
            raise MatrixError(f"{label}: paged row {index} mismatch (id={ids[index]}, total={totals[index]})")


def verify_lh_table_baseline(table: Any, label: str) -> None:
    if not isinstance(table, pa.Table) or table.num_rows < 1:
        raise MatrixError(f"{label}: synthetic table returned no rows")
    fields = {f.name.upper(): f for f in list(table.schema)}
    if "ID" not in fields or not pa.types.is_integer(fields["ID"].type):
        raise MatrixError(f"{label}: synthetic table has no integer ID column")


def check_types_table(table: Any, label: str) -> None:
    if not isinstance(table, pa.Table):
        raise MatrixError(f"{label}: expected pyarrow.Table")
    expected_cols = ["ID", "DEC_VALUE", "NULL_VALUE", "DATE_VALUE", "TZ_VALUE", "LTZ_VALUE", "VARIANT_VALUE"]
    names = [f.name.upper() for f in list(table.schema)]
    if names != expected_cols:
        raise MatrixError(f"{label}: expected columns {expected_cols}, got {names}")
    if table.num_rows != 2:
        raise MatrixError(f"{label}: expected 2 rows, got {table.num_rows}")
    fields = {f.name.upper(): f for f in list(table.schema)}
    cols = {name: table.column(i).to_pylist() for i, name in enumerate(names)}

    if not pa.types.is_integer(fields["ID"].type):
        raise MatrixError(f"{label}: ID must be an integer Arrow type")
    if cols["ID"] != [1, 2]:
        raise MatrixError(f"{label}: unexpected ID values {cols['ID']}")

    dec_field = fields["DEC_VALUE"]
    dec_type = dec_field.type
    if not (pa.types.is_decimal(dec_type) and dec_type.precision == 38 and dec_type.scale == 10):
        raise MatrixError(f"{label}: DEC_VALUE must be decimal128(38,10), got {dec_type}")
    expected_dec = decimal.Decimal("12345678901234567890.1234567890")
    if cols["DEC_VALUE"][0] != expected_dec or cols["DEC_VALUE"][1] is not None:
        raise MatrixError(f"{label}: DEC_VALUE mismatch")

    if fields["NULL_VALUE"].type != pa.string():
        raise MatrixError(f"{label}: NULL_VALUE must be UTF-8, got {fields['NULL_VALUE'].type}")
    if cols["NULL_VALUE"] != [None, "present"]:
        raise MatrixError(f"{label}: NULL_VALUE mismatch")

    if fields["DATE_VALUE"].type != pa.date32():
        raise MatrixError(f"{label}: DATE_VALUE must be date32, got {fields['DATE_VALUE'].type}")
    if cols["DATE_VALUE"] != [dt.date(2026, 12, 9), None]:
        raise MatrixError(f"{label}: DATE_VALUE mismatch")

    expected_ts = dt.datetime(2026, 12, 8, 18, 4, 5, 123456, tzinfo=dt.timezone.utc)
    for col_name in ("TZ_VALUE", "LTZ_VALUE"):
        ftype = fields[col_name].type
        if not (pa.types.is_timestamp(ftype) and ftype.unit == "us" and ftype.tz == "UTC"):
            raise MatrixError(f"{label}: {col_name} must be timestamp(us, UTC), got {ftype}")
        if cols[col_name] != [expected_ts, None]:
            raise MatrixError(f"{label}: {col_name} mismatch")

    if fields["VARIANT_VALUE"].type != pa.string():
        raise MatrixError(f"{label}: VARIANT_VALUE must be UTF-8, got {fields['VARIANT_VALUE'].type}")
    raw_variant = cols["VARIANT_VALUE"][0]
    if not isinstance(raw_variant, str) or cols["VARIANT_VALUE"][1] is not None:
        raise MatrixError(f"{label}: VARIANT_VALUE rows mismatch")
    try:
        parsed = json.loads(raw_variant)
    except Exception:
        raise MatrixError(f"{label}: VARIANT_VALUE is not valid JSON text") from None
    if parsed != {"big": 9007199254740993, "text": "雪", "nil": None}:
        raise MatrixError(f"{label}: VARIANT_VALUE content mismatch")


def build_paged_sql() -> str:
    ten = "(VALUES (0), (1), (2), (3), (4), (5), (6), (7), (8), (9))"
    expr = "a.x * 1000 + b.x * 100 + c.x * 10 + d.x"
    return (
        f"SELECT {expr} AS ID, a.x + b.x + c.x + d.x AS TOTAL "
        f"FROM {ten} AS a (x), {ten} AS b (x), {ten} AS c (x), {ten} AS d (x) ORDER BY ID"
    )


def build_heavy_sql() -> str:
    values = "(VALUES " + ", ".join(f"({i})" for i in range(100)) + ")"
    sources = ", ".join(f"{values} AS {name} (x)" for name in ("a", "b", "c", "d", "e"))
    return f"SELECT SUM(a.x + b.x + c.x + d.x + e.x) FROM {sources}"


def match_active_queries(
    queries: Any, client_request_id: str, *, label: str = "active queries"
) -> Optional[dict[str, Any]]:
    """Return the unique exact client_request_id match, None if not yet present.

    Never falls back to query_tag, singleton heuristics, or partial matches.
    An active list without valid per-statement client_request_id raises
    CLIENT_REQUEST_ID_UNSUPPORTED before any cancellation could be sent.
    """
    validate_client_request_id(client_request_id)
    if not isinstance(queries, list):
        raise MatrixError(f"{label}: queries is not an array")
    matches: list[dict[str, Any]] = []
    unsupported = False
    for item in queries:
        if not isinstance(item, dict):
            raise MatrixError(f"{label}: query entry is not an object")
        qid = item.get("query_id")
        if not isinstance(qid, str) or not UUID_ANY_RE.fullmatch(qid):
            raise MatrixError(f"{label}: query entry has missing or malformed query_id")
        if "client_request_id" not in item:
            unsupported = True
            continue
        value = item.get("client_request_id")
        if not isinstance(value, str) or not UUID4_LOWER_RE.fullmatch(value):
            unsupported = True
            continue
        if value == client_request_id:
            matches.append(item)
    if len(matches) > 1:
        raise MatrixError(
            "AMBIGUOUS_CLIENT_REQUEST_ID: multiple active queries matched; refusing to cancel"
        )
    if len(matches) == 1:
        return matches[0]
    if unsupported:
        raise MatrixError(
            "CLIENT_REQUEST_ID_UNSUPPORTED: active queries lack a valid per-statement client_request_id; refusing to cancel"
        )
    return None


def validate_active_entry(entry: Any, label: str = "active query") -> dict[str, Any]:
    if not isinstance(entry, dict):
        raise MatrixError(f"{label}: entry is not an object")
    validate_query_id(entry.get("query_id"), f"{label} query_id")
    validate_client_request_id(entry.get("client_request_id"))
    tag = entry.get("query_tag")
    if tag is not None and not isinstance(tag, str):
        raise MatrixError(f"{label}: query_tag must be a string")
    return entry


def select_cancel_target(
    *,
    direct_query_id: Optional[str] = None,
    queries: Optional[list[Any]] = None,
    client_request_id: Optional[str] = None,
) -> Optional[str]:
    """Choose a cancel target using only a direct query id or a unique client_request_id match."""
    if direct_query_id is not None:
        validate_query_id(direct_query_id, "direct query_id")
        return direct_query_id
    if client_request_id is None:
        raise MatrixError("client_request_id is required when no direct query_id is available")
    entry = match_active_queries(queries if queries is not None else [], client_request_id)
    return entry["query_id"] if entry is not None else None


def assert_all_active_have_client_request_id(queries: Any, label: str = "active queries") -> None:
    if not isinstance(queries, list):
        raise MatrixError(f"{label}: queries is not an array")
    for item in queries:
        try:
            validate_active_entry(item, label)
        except MatrixError as exc:
            raise MatrixError(
                f"{label}: CLIENT_REQUEST_ID_UNSUPPORTED: {exc}; refusing to cancel"
            ) from None


def wait_active_match(
    web: WebClient, token: str, client_request_id: str, *, timeout_s: float, label: str
) -> dict[str, Any]:
    deadline = time.monotonic() + timeout_s
    while True:
        payload = web.get_active(token)
        entry = match_active_queries(payload["queries"], client_request_id, label=label)
        if entry is not None:
            return validate_active_entry(entry, label)
        if time.monotonic() >= deadline:
            raise MatrixError(
                f"{label}: statement did not appear with its client_request_id; refusing to cancel"
            )
        time.sleep(0.05)


def wait_two_active_matches(
    web: WebClient, token: str, cid1: str, cid2: str, *, timeout_s: float, label: str
) -> tuple[dict[str, Any], dict[str, Any]]:
    deadline = time.monotonic() + timeout_s
    while True:
        payload = web.get_active(token)
        entry1 = match_active_queries(payload["queries"], cid1, label=label)
        entry2 = match_active_queries(payload["queries"], cid2, label=label)
        if entry1 is not None and entry2 is not None:
            validate_active_entry(entry1, label)
            validate_active_entry(entry2, label)
            return entry1, entry2
        if time.monotonic() >= deadline:
            raise MatrixError(
                f"{label}: statements did not both appear with their client_request_id; refusing to cancel"
            )
        time.sleep(0.05)


def wait_single_stable_active(
    web: WebClient, token: str, *, user_tag: str, timeout_s: float, label: str
) -> dict[str, Any]:
    """Wait for exactly one stable active query whose tag was not overwritten.

    A short transient statement (for example an ALTER SESSION emitted by a
    client) is ignored by requiring the same query id after a stability delay.
    Any missing client_request_id or changed query tag fails without cancelling.
    """
    deadline = time.monotonic() + timeout_s
    candidate: Optional[dict[str, Any]] = None
    stable_checks = 0
    while True:
        payload = web.get_active(token)
        queries = payload["queries"]
        if not queries:
            candidate = None
        else:
            assert_all_active_have_client_request_id(queries, label)
            if len(queries) != 1:
                raise MatrixError(
                    f"{label}: AMBIGUOUS_ACTIVE_QUERY ({len(queries)} active queries); refusing to cancel"
                )
            entry = validate_active_entry(queries[0], label)
            tag = entry.get("query_tag", "")
            if tag != user_tag:
                raise MatrixError(
                    f"{label}: QUERY_TAG_MUTATED (user query_tag was overwritten); refusing to cancel"
                )
            if candidate is not None and candidate["query_id"] == entry["query_id"]:
                stable_checks += 1
                if stable_checks >= 2:
                    return entry
            else:
                candidate = entry
                stable_checks = 0
        if time.monotonic() >= deadline:
            raise MatrixError(f"{label}: no stable active query appeared; refusing to cancel")
        time.sleep(0.15)
    # unreachable
    raise MatrixError(f"{label}: no active query found")


def find_active_by_query_id(
    web: WebClient, token: str, query_id: str, *, user_tag: str,
    timeout_s: float, label: str,
) -> dict[str, Any]:
    """Recheck that the already-identified slow query is still active.

    Other active statements from the same session (for example the normal SQL
    issued in a separate thread) are allowed; every active entry must still
    carry a valid client_request_id and the target's query_tag must match.
    """
    validate_query_id(query_id, f"{label} query_id")
    deadline = time.monotonic() + timeout_s
    while True:
        payload = web.get_active(token)
        queries = payload["queries"]
        assert_all_active_have_client_request_id(queries, label)
        matches = [
            item for item in queries
            if isinstance(item, dict) and str(item.get("query_id")) == query_id
        ]
        if len(matches) > 1:
            raise MatrixError(f"{label}: AMBIGUOUS_ACTIVE_QUERY; refusing to cancel")
        if matches:
            entry = validate_active_entry(matches[0], label)
            if entry.get("query_tag", "") != user_tag:
                raise MatrixError(
                    f"{label}: QUERY_TAG_MUTATED (user query_tag was overwritten); refusing to cancel"
                )
            return entry
        if time.monotonic() >= deadline:
            raise MatrixError(
                f"{label}: target query is no longer active; refusing to cancel"
            )
        time.sleep(0.05)


# Python and ADBC thread helpers -------------------------------------------------

def join_thread(thread: threading.Thread, timeout: float, label: str) -> None:
    thread.join(timeout=timeout)
    if thread.is_alive():
        raise MatrixError(f"{label}: bounded wait exceeded ({timeout:.1f}s)")


def join_threads_quiet(threads: list[threading.Thread], timeout: float) -> None:
    deadline = time.monotonic() + timeout
    for thread in threads:
        remaining = max(0.0, deadline - time.monotonic())
        thread.join(timeout=remaining)


def join_normal_sql_and_verify(
    normal_thread: threading.Thread,
    normal_holder: dict[str, Any],
    slow_query_id: str,
    label: str,
) -> WebQuery:
    join_thread(normal_thread, HEAVY_WAIT_S, f"{label} normal SQL thread")
    if "error" in normal_holder:
        raise MatrixError(f"{label}: normal SQL thread raised: {redact_text(normal_holder['error'])}")
    normal = normal_holder.get("value")
    if not isinstance(normal, WebQuery) or normal.table.to_pylist() != [{"N": 1}]:
        raise MatrixError(f"{label}: normal SQL while active failed")
    if normal.query_id == slow_query_id:
        raise MatrixError(f"{label}: normal SQL reused the slow query id")
    return normal


def start_worker(target: Callable[..., Any], *args: Any) -> tuple[threading.Thread, dict[str, Any]]:
    holder: dict[str, Any] = {}

    def run() -> None:
        try:
            holder["value"] = target(*args)
        except BaseException as exc:
            holder["error"] = exc

    thread = threading.Thread(target=run, daemon=True)
    thread.start()
    return thread, holder


def error_matches_text(exc: BaseException, patterns: tuple[str, ...], label: str) -> str:
    message = str(exc)
    lower = message.lower()
    if not any(pattern.lower() in lower for pattern in patterns):
        raise MatrixError(f"{label}: unexpected error ({redact_text(message)[:300]})")
    for secret in SECRETS:
        if secret and secret in message:
            raise MatrixError(f"{label}: credential leaked in error message")
    return message


def safe_close(obj: Any) -> None:
    try:
        obj.close()
    except Exception:
        pass


# Python DB-API client wrappers ------------------------------------------------
def import_python_client() -> Any:
    try:
        import shirokumalh as lh  # type: ignore[import-not-found]
    except BaseException as exc:
        raise MatrixError(f"Python client import failed: {redact_text(exc)}") from None
    for attr in ("connect", "Error"):
        if not hasattr(lh, attr):
            raise MatrixError(f"Python client is missing {attr}")
    return lh


def py_connection(lh: Any, cfg: Config, token: str, **kwargs: Any) -> Any:
    try:
        return lh.connect(cfg.url, token=token, timeout=HTTP_TIMEOUT_S, **kwargs)
    except BaseException as exc:
        raise MatrixError(f"Python connect failed: {redact_text(exc)}") from None


def py_execute(conn: Any, sql: str, page_size: Optional[int] = None) -> tuple[Any, str]:
    cur = conn.cursor()
    try:
        if page_size is None:
            returned = cur.execute(sql)
        else:
            returned = cur.execute(sql, page_size=page_size)
        if returned is not cur:
            raise MatrixError("cursor.execute did not return the cursor")
        table = cur.fetch_arrow_table()
        if not isinstance(table, pa.Table):
            raise MatrixError("fetch_arrow_table did not return pyarrow.Table")
        qid = cur.query_id
        validate_query_id(qid, "Python cursor.query_id")
        return table, qid
    finally:
        safe_close(cur)


def py_expect_error(conn: Any, sql: str, lh: Any, label: str,
                    statuses: Optional[tuple[int, ...]] = None,
                    codes: Optional[tuple[str, ...]] = None,
                    page_size: Optional[int] = None) -> BaseException:
    cur = conn.cursor()
    try:
        try:
            if page_size is None:
                cur.execute(sql)
            else:
                cur.execute(sql, page_size=page_size)
            if cur.fetch_arrow_table() is not None:
                raise MatrixError(f"{label}: expected an error but query succeeded")
        except lh.Error as exc:
            if statuses is not None and getattr(exc, "status", None) not in statuses:
                raise MatrixError(
                    f"{label}: expected HTTP {'/'.join(map(str, statuses))}, got status {getattr(exc, 'status', None)}"
                ) from None
            if codes is not None and (not getattr(exc, "code", None) or
                                      exc.code.upper() not in {c.upper() for c in codes}):
                raise MatrixError(
                    f"{label}: expected code {'/'.join(codes)}, got {getattr(exc, 'code', None)}"
                ) from None
            message = str(exc)
            for secret in SECRETS:
                if secret and secret in message:
                    raise MatrixError(f"{label}: credential leaked in Python error")
            return exc
        raise MatrixError(f"{label}: expected lh.Error")
    finally:
        safe_close(cur)


# ADBC wrappers ---------------------------------------------------------------
def adbc_connect(cfg: Config, token: str, *, page_size: int | str = PAGE_SIZE) -> Any:
    if not ADBC_LIBRARY.is_file() or ADBC_LIBRARY.stat().st_size == 0:
        raise MatrixError(f"ADBC library is missing: {ADBC_LIBRARY.relative_to(ROOT)}")
    try:
        from adbc_driver_manager import dbapi as adbc_dbapi  # type: ignore[import-not-found]
    except BaseException as exc:
        raise MatrixError(f"adbc_driver_manager import failed: {redact_text(exc)}") from None
    try:
        return adbc_dbapi.connect(
            driver=str(ADBC_LIBRARY), uri=cfg.url,
            db_kwargs={"token": token, "page_size": str(page_size)},
        )
    except BaseException as exc:
        raise MatrixError(f"ADBC connect failed: {redact_text(exc)}") from None


def adbc_execute(conn: Any, sql: str) -> Any:
    cur = conn.cursor()
    try:
        returned = cur.execute(sql)
        if returned is not cur:
            raise MatrixError("ADBC cursor.execute did not return the cursor")
        table = cur.fetch_arrow_table()
        if not isinstance(table, pa.Table):
            raise MatrixError("ADBC fetch_arrow_table did not return pyarrow.Table")
        return table
    finally:
        safe_close(cur)


def adbc_expect_error(conn: Any, sql: str, label: str, patterns: tuple[str, ...],
                      *, fetch_saved_cursor: Any = None) -> BaseException:
    cur = fetch_saved_cursor
    created = False
    if cur is None:
        cur = conn.cursor()
        created = True
    try:
        try:
            if created:
                cur.execute(sql)
                cur.fetch_arrow_table()
            else:
                cur.fetch_arrow_table()
            raise MatrixError(f"{label}: expected an error but operation succeeded")
        except MatrixError:
            raise
        except BaseException as exc:
            error_matches_text(exc, patterns, label)
            return exc
    finally:
        if created:
            safe_close(cur)


def adbc_last_query_id(conn: Any, label: str) -> str:
    table = adbc_execute(conn, "SELECT LAST_QUERY_ID() AS QID")
    names = [field.name.upper() for field in table.schema]
    if names != ["QID"] or table.num_rows != 1:
        raise MatrixError(f"{label}: LAST_QUERY_ID result is malformed")
    value = table.column(0).to_pylist()[0]
    validate_query_id(value, f"{label} LAST_QUERY_ID")
    return value


# Native Flight SQL sidecar ---------------------------------------------------
class FlightSidecar:
    def __init__(self, edge_url: str, workdir: pathlib.Path) -> None:
        self.edge_url = edge_url
        self.workdir = workdir
        self.binary = workdir / "shirokuma-flight"
        self.log_path = workdir / "shirokuma-flight.log"
        self.proc: Optional[subprocess.Popen[bytes]] = None
        self.log_file: Optional[Any] = None

    def start(self) -> None:
        if not FLIGHT_DIR.is_dir():
            raise MatrixError("native/flight directory is missing")
        if shutil.which("go") is None:
            raise MatrixError("go toolchain is not available for native/flight")
        safe_env = {
            key: value for key, value in os.environ.items()
            if not key.startswith("LH_") and key not in ("SETUP_TOKEN", "BETTER_AUTH_SECRET")
        }
        env = dict(safe_env)
        env["GOPROXY"] = "off"
        env["GOSUMDB"] = "off"
        env["GOTOOLCHAIN"] = "local"
        try:
            built = subprocess.run(
                ["go", "build", "-o", str(self.binary), "."],
                cwd=str(FLIGHT_DIR), env=env, capture_output=True, text=True, timeout=120,
            )
        except (OSError, subprocess.TimeoutExpired) as exc:
            raise MatrixError(f"native/flight go build failed: {redact_text(exc)}") from None
        if built.returncode != 0:
            detail = redact_text((built.stderr or built.stdout or "").strip()[-600:])
            raise MatrixError(f"native/flight go build failed (exit {built.returncode}): {detail}")
        if not self.binary.is_file() or not os.access(self.binary, os.X_OK):
            raise MatrixError("native/flight build did not produce an executable")
        probe_sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        try:
            probe_sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            probe_sock.bind(("127.0.0.1", FLIGHT_PORT))
        except OSError:
            raise MatrixError(f"native/flight dedicated port {FLIGHT_PORT} is already in use") from None
        finally:
            probe_sock.close()
        self.log_file = open(self.log_path, "wb")
        self.proc = subprocess.Popen(
            [
                str(self.binary), "-listen", FLIGHT_LISTEN, "-edge", self.edge_url,
                "-page-size", str(FLIGHT_PAGE_SIZE),
            ],
            stdout=self.log_file, stderr=self.log_file, env=safe_env,
        )
        deadline = time.monotonic() + 15.0
        while time.monotonic() < deadline:
            if self.proc.poll() is not None:
                self._read_log_failure("native/flight exited before listening")
            try:
                with socket.create_connection(("127.0.0.1", FLIGHT_PORT), timeout=0.2):
                    return
            except OSError:
                time.sleep(0.05)
        self._read_log_failure("native/flight did not start listening in time")

    def _read_log_failure(self, message: str) -> None:
        self.stop()
        detail = ""
        try:
            text = self.log_path.read_text("utf-8", errors="replace").strip()
            detail = redact_text(text[-600:])
        except Exception:
            pass
        raise MatrixError(message + (f": {detail}" if detail else ""))

    def stop(self) -> None:
        proc = self.proc
        self.proc = None
        if proc is not None:
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=5.0)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    try:
                        proc.wait(timeout=5.0)
                    except subprocess.TimeoutExpired:
                        pass
        if self.log_file is not None:
            try:
                self.log_file.close()
            except Exception:
                pass
            self.log_file = None


def flight_connect(cfg: Config, token: str) -> Any:
    try:
        from adbc_driver_flightsql import DatabaseOptions  # type: ignore[import-not-found]
        import adbc_driver_flightsql.dbapi as flightsql  # type: ignore[import-not-found]
    except BaseException as exc:
        raise MatrixError(f"adbc_driver_flightsql import failed: {redact_text(exc)}") from None
    try:
        db_kwargs = {DatabaseOptions.AUTHORIZATION_HEADER.value: f"Bearer {token}"}
        return flightsql.connect(
            f"grpc://{FLIGHT_LISTEN}", db_kwargs=db_kwargs, autocommit=True
        )
    except BaseException as exc:
        raise MatrixError(f"Flight SQL connect failed: {redact_text(exc)}") from None


def flight_execute(conn: Any, sql: str) -> Any:
    return adbc_execute(conn, sql)


# Context / reporter ----------------------------------------------------------
@dataclass
class CreatedPat:
    label: str
    token: str
    id: str
    owner_token: str
    role: str
    expires_at: int
    user: Optional[str] = None
    revoked: bool = False


@dataclass
class Context:
    cfg: Config
    web: WebClient
    workdir: pathlib.Path
    baselines: dict[str, dict[str, Any]] = field(default_factory=dict)
    roles: dict[str, str] = field(default_factory=dict)
    users: dict[str, str] = field(default_factory=dict)
    warehouses: dict[str, str] = field(default_factory=dict)
    issuer: dict[str, str] = field(default_factory=dict)
    details: dict[str, str] = field(default_factory=dict)
    audit_targets: list[dict[str, Any]] = field(default_factory=list)
    created_pats: list[CreatedPat] = field(default_factory=list)
    cancel_pat: Optional[CreatedPat] = None
    dedicated: Optional[str] = None
    dedicated_created: bool = False
    sidecar: Optional[FlightSidecar] = None

    def role(self, key: str) -> str:
        return self.roles[key]

    def user(self, key: str) -> str:
        return self.users[key]

    def token(self, key: str) -> str:
        return self.cfg.pat_tokens[key]


class Reporter:
    def __init__(self, target: str, required: list[str], out_of_scope: str = "") -> None:
        self.target = target
        self.required = required
        self.out_of_scope = out_of_scope
        self.statuses: dict[str, str] = {name: "NOT-RUN" for name in required}
        self.details: dict[str, str] = {}
        self.failures: list[str] = []
        self.issuer_note = ""
        self.cleanup_ok: Optional[bool] = None

    def begin(self, step: str) -> None:
        print(f"[matrix {self.target}] {step}")

    def pass_step(self, step: str, detail: str = "") -> None:
        self.statuses[step] = "PASS"
        if detail:
            self.details[step] = detail
        print(f"[matrix {self.target}] PASS {step}" + (f": {detail}" if detail else ""))

    def fail(self, step: str, message: Any) -> None:
        self.statuses[step] = "FAIL"
        text = redact_text(message)
        self.failures.append(f"{step}: {text}")
        print(f"[matrix {self.target}] FAIL {step}: {text}")

    def summary(self, exit_code: int, *, error_note: Optional[str] = None) -> None:
        established = [s for s in self.required if self.statuses[s] == "PASS"]
        failed = [s for s in self.required if self.statuses[s] == "FAIL"]
        not_established = [s for s in self.required if self.statuses[s] == "NOT-RUN"]
        if self.cleanup_ok is False and "cleanup" not in failed:
            failed.append("cleanup")
        if self.issuer_note:
            print(f"[matrix {self.target}] issuer: {self.issuer_note}")
        print("verdict: " + ("PASS" if exit_code == 0 else "FAIL"))
        print(f"target: {self.target}")
        print("established: " + (", ".join(established) if established else "none"))
        if failed:
            print("failed: " + ", ".join(failed))
        print("not-established: " + (", ".join(not_established) if not_established else "none"))
        print("未実施: " + (", ".join(not_established) if not_established else "なし"))
        if self.out_of_scope:
            print("out-of-scope: " + self.out_of_scope)
        if self.cleanup_ok is not None:
            print("cleanup: " + ("OK" if self.cleanup_ok else "FAIL"))
        if error_note or self.failures:
            note = error_note or "; ".join(self.failures)
            print("failure: " + redact_text(note))
        print(f"exit: {exit_code}")


def required_steps(target: str) -> tuple[list[str], str]:
    common = [
        "web-baseline", "python-client", "adbc-driver",
        "metadata", "audit-id", "pat-issue",
        "cancel-web-parallel", "cancel-python", "cancel-adbc",
        "permission-change", "pat-revocation", "pat-expiry",
    ]
    if target == "native":
        steps = common[:3] + ["native-flight-sql"] + common[3:]
        steps += ["cancel-flight"]
        return steps, ""
    return common, "native-flight-sql (native target only)"


# Step implementations --------------------------------------------------------
def step_web_baseline(ctx: Context) -> None:
    cfg, web = ctx.cfg, ctx.web
    for key in ("A", "B"):
        token = ctx.token(key)
        resp = web.sql(token, "SELECT CURRENT_ROLE() AS ROLE_NAME, CURRENT_USER() AS USER_NAME, CURRENT_WAREHOUSE() AS WH_NAME")
        if resp.status != 200:
            raise MatrixError(f"identity query for PAT {key} failed ({resp_summary(resp)})")
        names, rows = control_matrix(resp, f"PAT {key} identity")
        upper = {name.upper(): idx for idx, name in enumerate(names)}
        for wanted in ("ROLE_NAME", "USER_NAME", "WH_NAME"):
            if wanted not in upper:
                raise MatrixError(f"identity query for PAT {key} missing {wanted}")
        if len(rows) != 1:
            raise MatrixError(f"identity query for PAT {key} returned {len(rows)} rows")
        role = text_value(rows[0][upper["ROLE_NAME"]])
        user = text_value(rows[0][upper["USER_NAME"]])
        wh = text_value(rows[0][upper["WH_NAME"]])
        ctx.roles[key] = validate_role_identifier(role, f"PAT {key} current role")
        if not isinstance(user, str) or not user:
            raise MatrixError(f"PAT {key} current user is empty")
        ctx.users[key] = user
        ctx.warehouses[key] = validate_role_identifier(wh, f"PAT {key} current warehouse")
    if ctx.roles["A"] == ctx.roles["B"]:
        raise MatrixError("PAT A and PAT B must represent two distinct fixed roles")
    if cfg.role_a is not None and cfg.role_a != ctx.roles["A"]:
        raise MatrixError("LH_ROLE_A does not match PAT A CURRENT_ROLE()")

    if cfg.user_a_token is not None:
        resp = web.sql(cfg.user_a_token,
                       "SELECT CURRENT_ROLE() AS ROLE_NAME, CURRENT_USER() AS USER_NAME")
        if resp.status != 200:
            raise MatrixError(f"LH_USER_A_TOKEN identity failed ({resp_summary(resp)})")
        names, rows = control_matrix(resp, "LH_USER_A_TOKEN identity")
        upper = {name.upper(): idx for idx, name in enumerate(names)}
        if len(rows) != 1 or "ROLE_NAME" not in upper or "USER_NAME" not in upper:
            raise MatrixError("LH_USER_A_TOKEN identity result is malformed")
        role = text_value(rows[0][upper["ROLE_NAME"]])
        user = text_value(rows[0][upper["USER_NAME"]])
        if role != ctx.roles["A"] or user != ctx.users["A"]:
            raise MatrixError("LH_USER_A_TOKEN does not match PAT A user/role")
        ctx.issuer = {
            "token": cfg.user_a_token, "role": ctx.roles["A"], "user": ctx.users["A"],
            "label": "user-a (LH_USER_A_TOKEN/LH_ROLE_A)", "warehouse": ctx.warehouses["A"],
        }
    else:
        resp = web.sql(cfg.admin, "SELECT CURRENT_ROLE() AS ROLE_NAME, CURRENT_USER() AS USER_NAME, CURRENT_WAREHOUSE() AS WH_NAME")
        if resp.status != 200:
            raise MatrixError(f"admin session identity failed ({resp_summary(resp)})")
        names, rows = control_matrix(resp, "admin identity")
        upper = {name.upper(): idx for idx, name in enumerate(names)}
        if len(rows) != 1 or any(k not in upper for k in ("ROLE_NAME", "USER_NAME", "WH_NAME")):
            raise MatrixError("admin session identity result is malformed")
        admin_role = validate_role_identifier(text_value(rows[0][upper["ROLE_NAME"]]), "admin current role")
        admin_user = text_value(rows[0][upper["USER_NAME"]])
        admin_wh = text_value(rows[0][upper["WH_NAME"]])
        if not isinstance(admin_user, str) or not admin_user:
            raise MatrixError("admin current user is empty")
        warehouse = admin_wh if isinstance(admin_wh, str) and admin_wh else ctx.warehouses["A"]
        ctx.issuer = {
            "token": cfg.admin, "role": admin_role, "user": admin_user,
            "label": "admin-fallback (LH_USER_A_TOKEN not provided)",
            "warehouse": validate_role_identifier(warehouse, "issuer warehouse"),
        }

    # Fixed-role PAT cannot switch roles.
    switch = web.sql(ctx.token("A"), f"USE ROLE {ctx.roles['B']}")
    expect_denied(switch, "PAT A fixed-role USE ROLE", (403, 404),
                  ("INSUFFICIENT_PRIVILEGES", "OBJECT_NOT_FOUND"))

    types_sql = (
        "SELECT ID, DEC_VALUE, NULL_VALUE, DATE_VALUE, TZ_VALUE, LTZ_VALUE, VARIANT_VALUE "
        f"FROM {cfg.types} ORDER BY ID"
    )
    records_sql = f"SELECT ID, REGION, SECRET FROM {cfg.records} ORDER BY ID"
    table_sql = f"SELECT * FROM {cfg.table} ORDER BY ID"
    paged_sql = build_paged_sql()
    page_counts: dict[str, int] = {}
    for key in ("A", "B"):
        token = ctx.token(key)
        queries = {
            "LH_TABLE": (table_sql, None),
            "RECORDS": (records_sql, None),
            "TYPES": (types_sql, None),
            "PAGED": (paged_sql, PAGE_SIZE),
        }
        ctx.baselines[key] = {}
        for name, (sql, page_size) in queries.items():
            wq = web.query(token, sql, label=f"{key} {name}", page_size=page_size)
            ctx.baselines[key][name] = wq.table
            if name == "LH_TABLE":
                verify_lh_table_baseline(wq.table, f"{key} LH_TABLE")
                ctx.audit_targets.append({
                    "label": f"web-{key}-LH_TABLE", "query_id": wq.query_id,
                    "user": ctx.user(key), "role": ctx.role(key), "sql": sql,
                    "expected_status": "SUCCESS",
                })
            elif name == "TYPES":
                check_types_table(wq.table, f"{key} TYPES")
            elif name == "RECORDS":
                cols = [f.name.upper() for f in list(wq.table.schema)]
                if cols != ["ID", "REGION", "SECRET"]:
                    raise MatrixError(f"{key} RECORDS: unexpected columns {cols}")
            elif name == "PAGED":
                verify_paged_table(wq.table, f"{key} PAGED")
                if wq.pages < 2:
                    raise MatrixError(f"{key} PAGED: expected multiple pages for 10000 rows")
                if any(size > PAGE_SIZE for size in wq.page_sizes):
                    raise MatrixError(f"{key} PAGED: a page exceeded page_size {PAGE_SIZE}")
                page_counts[key] = wq.pages
    if ctx.baselines["A"]["RECORDS"].to_pylist() == ctx.baselines["B"]["RECORDS"].to_pylist():
        raise MatrixError("RECORDS baseline does not differ between the two roles")
    ctx.details["web-baseline"] = (
        f"roles={ctx.roles['A']}/{ctx.roles['B']} paging=10000 pages={page_counts['A']}/{page_counts['B']} "
        "types=ok"
    )


def step_python_client(ctx: Context) -> None:
    cfg = ctx.cfg
    lh = import_python_client()
    types_sql = (
        "SELECT ID, DEC_VALUE, NULL_VALUE, DATE_VALUE, TZ_VALUE, LTZ_VALUE, VARIANT_VALUE "
        f"FROM {cfg.types} ORDER BY ID"
    )
    records_sql = f"SELECT ID, REGION, SECRET FROM {cfg.records} ORDER BY ID"
    table_sql = f"SELECT * FROM {cfg.table} ORDER BY ID"
    paged_sql = build_paged_sql()
    parity = 0
    for key in ("A", "B"):
        conn = py_connection(lh, cfg, ctx.token(key))
        try:
            for name, sql, page_size in (
                ("LH_TABLE", table_sql, None),
                ("RECORDS", records_sql, None),
                ("TYPES", types_sql, None),
                ("PAGED", paged_sql, PAGE_SIZE),
            ):
                table, qid = py_execute(conn, sql, page_size=page_size)
                assert_arrow_equal(table, ctx.baselines[key][name], f"Python {key} {name}")
                parity += 1
                if name == "LH_TABLE":
                    ctx.audit_targets.append({
                        "label": f"python-{key}-LH_TABLE", "query_id": qid,
                        "user": ctx.user(key), "role": ctx.role(key), "sql": sql,
                        "expected_status": "SUCCESS",
                    })
                elif name == "PAGED":
                    verify_paged_table(table, f"Python {key} PAGED")
                elif name == "TYPES":
                    check_types_table(table, f"Python {key} TYPES")
            if key == "A":
                missing_sql = f"SELECT * FROM {cfg.database}.{cfg.schema}.LH3C_MX_MISSING_{uuid.uuid4().hex[:8].upper()}"
                exc = py_expect_error(conn, missing_sql, lh, "Python missing table",
                                      statuses=(404,), codes=("OBJECT_NOT_FOUND",))
                validate_query_id(getattr(exc, "query_id", None), "Python error query_id")
        finally:
            safe_close(conn)
    ctx.details["python-client"] = f"roles=2 parity={parity}/8 arrow=strict query_id=ok error=OBJECT_NOT_FOUND"


def step_adbc_driver(ctx: Context) -> None:
    cfg = ctx.cfg
    types_sql = (
        "SELECT ID, DEC_VALUE, NULL_VALUE, DATE_VALUE, TZ_VALUE, LTZ_VALUE, VARIANT_VALUE "
        f"FROM {cfg.types} ORDER BY ID"
    )
    records_sql = f"SELECT ID, REGION, SECRET FROM {cfg.records} ORDER BY ID"
    table_sql = f"SELECT * FROM {cfg.table} ORDER BY ID"
    paged_sql = build_paged_sql()
    parity = 0
    for key in ("A", "B"):
        conn = adbc_connect(cfg, ctx.token(key), page_size=PAGE_SIZE)
        try:
            for name, sql in (
                ("LH_TABLE", table_sql),
                ("RECORDS", records_sql),
                ("TYPES", types_sql),
                ("PAGED", paged_sql),
            ):
                table = adbc_execute(conn, sql)
                assert_arrow_equal(table, ctx.baselines[key][name], f"ADBC {key} {name}")
                parity += 1
                if name == "LH_TABLE":
                    qid = adbc_last_query_id(conn, f"ADBC {key} LAST_QUERY_ID")
                    ctx.audit_targets.append({
                        "label": f"adbc-{key}-LH_TABLE", "query_id": qid,
                        "user": ctx.user(key), "role": ctx.role(key), "sql": sql,
                        "expected_status": "SUCCESS",
                    })
                elif name == "PAGED":
                    verify_paged_table(table, f"ADBC {key} PAGED")
                elif name == "TYPES":
                    check_types_table(table, f"ADBC {key} TYPES")
            if key == "A":
                missing_sql = f"SELECT * FROM {cfg.database}.{cfg.schema}.LH3C_MX_MISSING_{uuid.uuid4().hex[:8].upper()}"
                adbc_expect_error(conn, missing_sql, "ADBC missing table",
                                  ("OBJECT_NOT_FOUND", "OBJECT DOES NOT EXIST", "NOT AUTHORIZED",
                                   "HTTP 404", "404"))
                normal = adbc_execute(conn, "SELECT 1 AS N")
                if normal.to_pylist() != [{"N": 1}]:
                    raise MatrixError("ADBC connection was not reusable after an error")
        finally:
            safe_close(conn)
    ctx.details["adbc-driver"] = f"roles=2 parity={parity}/8 arrow=strict query_id=ok error=OBJECT_NOT_FOUND"


def step_native_flight_sql(ctx: Context) -> None:
    if ctx.sidecar is None:
        ctx.sidecar = FlightSidecar(ctx.cfg.url, ctx.workdir)
        ctx.sidecar.start()
    cfg = ctx.cfg
    types_sql = (
        "SELECT ID, DEC_VALUE, NULL_VALUE, DATE_VALUE, TZ_VALUE, LTZ_VALUE, VARIANT_VALUE "
        f"FROM {cfg.types} ORDER BY ID"
    )
    records_sql = f"SELECT ID, REGION, SECRET FROM {cfg.records} ORDER BY ID"
    table_sql = f"SELECT * FROM {cfg.table} ORDER BY ID"
    paged_sql = build_paged_sql()
    parity = 0
    for key in ("A", "B"):
        conn = flight_connect(cfg, ctx.token(key))
        try:
            for name, sql in (
                ("LH_TABLE", table_sql),
                ("RECORDS", records_sql),
                ("TYPES", types_sql),
                ("PAGED", paged_sql),
            ):
                table = flight_execute(conn, sql)
                assert_arrow_equal(table, ctx.baselines[key][name], f"Flight {key} {name}")
                parity += 1
                if name == "LH_TABLE":
                    qid = adbc_last_query_id(conn, f"Flight {key} LAST_QUERY_ID")
                    ctx.audit_targets.append({
                        "label": f"flight-{key}-LH_TABLE", "query_id": qid,
                        "user": ctx.user(key), "role": ctx.role(key), "sql": sql,
                        "expected_status": "SUCCESS",
                    })
                elif name == "PAGED":
                    verify_paged_table(table, f"Flight {key} PAGED")
                elif name == "TYPES":
                    check_types_table(table, f"Flight {key} TYPES")
            if key == "A":
                missing_sql = f"SELECT * FROM {cfg.database}.{cfg.schema}.LH3C_MX_MISSING_{uuid.uuid4().hex[:8].upper()}"
                adbc_expect_error(conn, missing_sql, "Flight missing table",
                                  ("OBJECT_NOT_FOUND", "OBJECT DOES NOT EXIST", "NOT AUTHORIZED",
                                   "NOT FOUND", "404"))
                normal = flight_execute(conn, "SELECT 1 AS N")
                if normal.to_pylist() != [{"N": 1}]:
                    raise MatrixError("Flight SQL connection was not reusable after an error")
        finally:
            safe_close(conn)
    ctx.details["native-flight-sql"] = (
        f"listen={FLIGHT_LISTEN} page-size={FLIGHT_PAGE_SIZE} roles=2 parity={parity}/8 arrow=strict query_id=ok"
    )


def extract_adbc_tables(rows: Any) -> list[dict[str, Any]]:
    out: list[dict[str, Any]] = []
    for catalog in rows or []:
        cat_name = catalog.get("catalog_name")
        for schema in catalog.get("catalog_db_schemas") or []:
            schema_name = schema.get("db_schema_name")
            for table in schema.get("db_schema_tables") or []:
                out.append({
                    "catalog": cat_name, "schema": schema_name,
                    "name": table.get("table_name"), "type": table.get("table_type"),
                    "columns": table.get("table_columns") or [],
                })
    return out


def extract_adbc_table_names(rows: Any, cfg: Config) -> set[str]:
    names = set()
    for table in extract_adbc_tables(rows):
        if (str(table["catalog"]).upper() == cfg.database
                and str(table["schema"]).upper() == cfg.schema
                and table["name"]):
            names.add(str(table["name"]).upper())
    return names


def web_table_names(web: WebClient, token: str, cfg: Config, wanted: set[str], label: str) -> set[str]:
    resp = web.sql(token, "SHOW TABLES IN ACCOUNT")
    rows = extract_control(resp, ["NAME", "DATABASE_NAME", "SCHEMA_NAME", "KIND"], label)
    found = set()
    for name, db, schema, kind in rows:
        if (str(db).upper() == cfg.database and str(schema).upper() == cfg.schema
                and str(name).upper() in wanted):
            if str(kind).upper() != "TABLE":
                raise MatrixError(f"{label}: {name} kind is {kind}, expected TABLE")
            found.add(str(name).upper())
    if found != wanted:
        raise MatrixError(f"{label}: missing synthetic tables {sorted(wanted - found)}")
    return found


def web_columns(web: WebClient, token: str, table: str, label: str) -> list[tuple[str, str, str]]:
    resp = web.sql(token, f"SHOW COLUMNS IN TABLE {table}")
    rows = extract_control(resp, ["COLUMN_NAME", "DATA_TYPE", "NULL?"], label)
    out = []
    for name, dtype, nullable in rows:
        out.append((str(name), str(dtype), str(nullable)))
    if not out:
        raise MatrixError(f"{label}: no columns returned")
    return out


def step_metadata(ctx: Context) -> None:
    cfg, web = ctx.cfg, ctx.web
    wanted = {cfg.object.upper(), "RECORDS", "TYPES"}
    web_tables: dict[str, set[str]] = {}
    web_cols: dict[str, dict[str, list[tuple[str, str, str]]]] = {}
    for key in ("A", "B"):
        token = ctx.token(key)
        web_tables[key] = web_table_names(web, token, cfg, wanted, f"Web {key} SHOW TABLES")
        web_cols[key] = {
            "LH_TABLE": web_columns(web, token, cfg.table, f"Web {key} SHOW COLUMNS LH_TABLE"),
            "TYPES": web_columns(web, token, cfg.types, f"Web {key} SHOW COLUMNS TYPES"),
        }
    if web_tables["A"] != web_tables["B"]:
        raise MatrixError("SHOW TABLES visibility differs between roles")

    lh = import_python_client()
    for key in ("A", "B"):
        token = ctx.token(key)
        conn = py_connection(lh, cfg, token)
        try:
            table, _ = py_execute(conn, "SHOW TABLES IN ACCOUNT")
            names, rows = table_columns_rows(table)
            upper = [n.upper() for n in names]
            idx = {w: upper.index(w) for w in ("NAME", "DATABASE_NAME", "SCHEMA_NAME", "KIND")}
            found = set()
            for row in rows:
                if (str(row[idx["DATABASE_NAME"]]).upper() == cfg.database
                        and str(row[idx["SCHEMA_NAME"]]).upper() == cfg.schema
                        and str(row[idx["NAME"]]).upper() in wanted):
                    found.add(str(row[idx["NAME"]]).upper())
            if found != web_tables[key]:
                raise MatrixError(f"Python {key} SHOW TABLES differs from Web baseline")
            for label, table_name in (("LH_TABLE", cfg.table), ("TYPES", cfg.types)):
                col_table, _ = py_execute(conn, f"SHOW COLUMNS IN TABLE {table_name}")
                col_names, col_rows = table_columns_rows(col_table)
                cupper = [n.upper() for n in col_names]
                ci = {w: cupper.index(w) for w in ("COLUMN_NAME", "DATA_TYPE", "NULL?")}
                got = [(str(r[ci["COLUMN_NAME"]]), str(r[ci["DATA_TYPE"]]), str(r[ci["NULL?"]]))
                       for r in col_rows]
                if got != web_cols[key][label]:
                    raise MatrixError(f"Python {key} SHOW COLUMNS {label} differs from Web baseline")
        finally:
            safe_close(conn)

    missing_xdbc_notes: list[str] = []

    def check_adbc_metadata(conn: Any, key: str, token: str, label: str, *, is_flight: bool) -> None:
        types = conn.adbc_get_table_types()
        if sorted(str(t) for t in types) != ["TABLE", "VIEW"]:
            raise MatrixError(f"{label}: unexpected table types {types}")
        rows = conn.adbc_get_objects(
            depth="tables", catalog_filter=cfg.database, db_schema_filter=cfg.schema
        ).read_all().to_pylist()
        found = extract_adbc_table_names(rows, cfg)
        if not wanted.issubset(found):
            raise MatrixError(f"{label}: metadata missing tables {sorted(wanted - found)}")
        for obj, qname in ((cfg.object, "LH_TABLE"), ("TYPES", "TYPES")):
            table_name = cfg.types.split(".")[-1] if qname == "TYPES" else obj
            qualified = cfg.types if qname == "TYPES" else cfg.table
            all_rows = conn.adbc_get_objects(
                depth="all", catalog_filter=cfg.database,
                db_schema_filter=cfg.schema, table_name_filter=table_name,
            ).read_all().to_pylist()
            tables = [t for t in extract_adbc_tables(all_rows)
                      if str(t["name"]).upper() == table_name.upper()]
            if len(tables) != 1:
                raise MatrixError(f"{label}: expected one metadata table for {table_name}")
            cols = tables[0]["columns"]
            schema = conn.adbc_get_table_schema(
                table_name, catalog_filter=cfg.database, db_schema_filter=cfg.schema
            )
            baseline_schema = ctx.baselines[key][qname].schema
            # GetTableSchema is DESCRIBE-derived and does not expose only the
            # storage-internal PARQUET:field_id key. All other metadata,
            # logical_type VARIANT, column names and Arrow types stay strict.
            if not schema_types_metadata_equal(
                schema, baseline_schema, ignore_metadata_keys=PARQUET_FIELD_ID_KEYS
            ):
                raise MatrixError(f"{label}: table schema for {table_name} differs from Web Arrow schema")
            need_fallback = not (
                isinstance(cols, list) and cols and
                all(isinstance(c, dict) and isinstance(c.get("xdbc_type_name"), str) and
                    c.get("xdbc_type_name") for c in cols)
            )
            flight_show_columns = None
            if is_flight and need_fallback and isinstance(cols, list) and all(
                isinstance(c, dict) for c in cols
            ):
                show_table = flight_execute(conn, f"SHOW COLUMNS IN TABLE {qualified}")
                flight_show_columns = extract_show_columns_table(
                    show_table, f"{label} SHOW COLUMNS {table_name}"
                )
            used_fallback = verify_get_objects_columns(
                cols, web_cols[key][qname], allow_missing_xdbc=is_flight,
                flight_show_columns=flight_show_columns,
                label=f"{label} metadata {table_name}",
            )
            if used_fallback:
                missing_xdbc_notes.append(f"{label}:{table_name}")

    for key in ("A", "B"):
        conn = adbc_connect(cfg, ctx.token(key), page_size=PAGE_SIZE)
        try:
            check_adbc_metadata(conn, key, ctx.token(key), f"ADBC {key}", is_flight=False)
        finally:
            safe_close(conn)

    if cfg.target == "native":
        for key in ("A", "B"):
            conn = flight_connect(cfg, ctx.token(key))
            try:
                check_adbc_metadata(conn, key, ctx.token(key), f"Flight {key}", is_flight=True)
                if key == "A":
                    info = conn.adbc_get_info()
                    if not isinstance(info.get("vendor_name"), str) or "Shirokuma" not in info["vendor_name"]:
                        raise MatrixError("Flight metadata vendor_name is missing")
            finally:
                safe_close(conn)
    detail = "tables/columns/schema parity web+python+adbc" + (
        "+flight" if cfg.target == "native" else ""
    )
    detail += " get-table-schema=ignore-PARQUET:field_id-only"
    if missing_xdbc_notes:
        detail += (
            f" flight-get_objects-xdbc_type_name=missing({len(missing_xdbc_notes)}) "
            "flight-show-columns=strict"
        )
    ctx.details["metadata"] = detail


def wait_for_audit(ctx: Context, target: dict[str, Any]) -> str:
    cfg, web = ctx.cfg, ctx.web
    qid = validate_query_id(target["query_id"], f"{target['label']} audit query_id")
    expected_status = target.get("expected_status", "SUCCESS")
    expected_sql = target.get("sql")
    deadline = time.monotonic() + AUDIT_WAIT_S
    sql = (
        "SELECT QUERY_ID, EVENT_ID, USER_NAME, ROLE_NAME, EXECUTION_STATUS, QUERY_TEXT "
        f"FROM SHIROKUMA.ACCOUNT_USAGE.QUERY_HISTORY WHERE QUERY_ID = '{qid}'"
    )
    while True:
        resp = web.sql(cfg.admin, sql)
        if resp.status != 200:
            raise MatrixError(f"{target['label']}: query history failed ({resp_summary(resp)})")
        names, rows = control_matrix(resp, f"{target['label']} history")
        upper = [n.upper() for n in names]
        idx = {w: upper.index(w) for w in ("QUERY_ID", "EVENT_ID", "USER_NAME", "ROLE_NAME",
                                           "EXECUTION_STATUS", "QUERY_TEXT")}
        matching = [row for row in rows if str(row[idx["QUERY_ID"]]) == qid]
        if len(matching) > 1:
            raise MatrixError(f"{target['label']}: duplicate query history rows ({len(matching)})")
        if matching:
            row = matching[0]
            event_id = row[idx["EVENT_ID"]]
            validate_query_id(event_id, f"{target['label']} EVENT_ID")
            if str(row[idx["USER_NAME"]]) != target["user"]:
                raise MatrixError(f"{target['label']}: query history USER_NAME mismatch")
            if str(row[idx["ROLE_NAME"]]) != target["role"]:
                raise MatrixError(f"{target['label']}: query history ROLE_NAME mismatch")
            status = str(row[idx["EXECUTION_STATUS"]])
            if status == expected_status:
                if expected_sql is not None:
                    actual_text = row[idx["QUERY_TEXT"]]
                    if not isinstance(actual_text, str) or normalize_sql(actual_text) != normalize_sql(expected_sql):
                        raise MatrixError(f"{target['label']}: query history SQL text mismatch")
                return str(event_id)
            if status not in ("UNKNOWN", "AUDIT_RESULT_PENDING"):
                raise MatrixError(f"{target['label']}: query history status {status} != {expected_status}")
        if time.monotonic() >= deadline:
            raise MatrixError(f"{target['label']}: query history row did not appear in time")
        time.sleep(0.25)


def step_audit_id(ctx: Context) -> None:
    if not ctx.audit_targets:
        raise MatrixError("no audit targets were collected")
    ids: list[str] = []
    query_ids: set[str] = set()
    for target in ctx.audit_targets:
        if target["query_id"] in query_ids:
            raise MatrixError(f"{target['label']}: duplicate query id across clients")
        query_ids.add(target["query_id"])
        event_id = wait_for_audit(ctx, target)
        ids.append(event_id)
    if len(set(ids)) != len(ids):
        raise MatrixError("query history EVENT_ID values are not distinct")
    ctx.details["audit-id"] = f"targets={len(ids)} event_ids=uuid status=SUCCESS text=ok"


def issue_pat(ctx: Context, label: str, ttl_ms: int) -> CreatedPat:
    cfg, web = ctx.cfg, ctx.web
    expires_at = int(time.time() * 1000) + ttl_ms
    issuer = ctx.issuer
    resp = parse_sql_response(web.request(
        "POST", "/v1/pats", token=issuer["token"],
        body={"role": issuer["role"], "expires_at": expires_at, "purpose": "read"},
    ))
    if resp.status != 201:
        raise MatrixError(f"{label}: PAT issue expected HTTP 201, got {resp_summary(resp)}")
    body = resp.json_body
    if not isinstance(body, dict):
        raise MatrixError(f"{label}: PAT issue response is not JSON")
    token = body.get("token")
    pat_id = body.get("id")
    if not isinstance(token, str) or not token or token == issuer["token"]:
        raise MatrixError(f"{label}: PAT issue response has no distinct token")
    register_secret(token)
    if not isinstance(pat_id, str) or not pat_id:
        raise MatrixError(f"{label}: PAT issue response has no id")
    if str(body.get("role", "")).upper() != issuer["role"].upper():
        raise MatrixError(f"{label}: PAT issue role mismatch")
    if body.get("purpose") != "read":
        raise MatrixError(f"{label}: PAT issue purpose is not read")
    if body.get("expires_at") != expires_at:
        raise MatrixError(f"{label}: PAT issue expires_at mismatch")
    rec = CreatedPat(
        label=label, token=token, id=pat_id, owner_token=issuer["token"],
        role=issuer["role"], expires_at=expires_at,
        user=body.get("user") if isinstance(body.get("user"), str) else issuer["user"],
    )
    ctx.created_pats.append(rec)
    return rec


def prepare_pat_direct(ctx: Context, rec: CreatedPat, label: str) -> None:
    cfg, web = ctx.cfg, ctx.web
    resp = web.sql(rec.token, f"USE WAREHOUSE {ctx.issuer['warehouse']}")
    expect_status(resp, 200, f"{label}: USE WAREHOUSE with own PAT")
    if not rec.user:
        names, rows = control_matrix(web.sql(rec.token, "SELECT CURRENT_USER() AS U"), f"{label} current user")
        upper = {n.upper(): i for i, n in enumerate(names)}
        rec.user = str(rows[0][upper["U"]]) if rows and "U" in upper else ctx.issuer["user"]
    table = web.query(rec.token, f"SELECT * FROM {cfg.table} ORDER BY ID", label=f"{label} direct Bearer").table
    verify_lh_table_baseline(table, f"{label} direct Bearer")


def step_pat_issue(ctx: Context) -> None:
    cfg, web = ctx.cfg, ctx.web
    rec = issue_pat(ctx, "cancel-pat", PAT_LONG_TTL_MS)
    ctx.cancel_pat = rec
    prepare_pat_direct(ctx, rec, "PAT issue")
    # A read-purpose PAT cannot mint another PAT.
    attempt = parse_sql_response(web.request(
        "POST", "/v1/pats", token=rec.token,
        body={"role": rec.role, "expires_at": int(time.time() * 1000) + 60_000, "purpose": "read"},
    ))
    expect_denied(attempt, "PAT cannot issue another PAT", (401, 403, 404))
    ctx.details["pat-issue"] = (
        f"own-pat=1 direct-bearer=ok read-only-purpose=read pat-cannot-issue=denied issuer={ctx.issuer['label']}"
    )


def set_session_cancel_context(ctx: Context, token: str, tag: str, label: str) -> None:
    if not SAFE_TAG_RE.fullmatch(tag):
        raise MatrixError("internal test query tag is invalid")
    web = ctx.web
    resp = web.sql(token, f"ALTER SESSION SET STATEMENT_TIMEOUT_IN_SECONDS = {HEAVY_TIMEOUT_S}")
    expect_status(resp, 200, f"{label}: set statement timeout")
    resp = web.sql(token, f"ALTER SESSION SET QUERY_TAG = '{tag}'")
    expect_status(resp, 200, f"{label}: set user query tag")


def response_cancel_check(resp: Any, qid: str, label: str) -> None:
    if isinstance(resp, HttpResponse):
        status = resp.status
        code = resp.error_code
        got_qid = resp.query_id
    else:
        status = 499
        body = resp if isinstance(resp, dict) else {}
        code = body.get("code")
        got_qid = body.get("query_id")
    if status < 400 or code != "QUERY_CANCELLED":
        raise MatrixError(f"{label}: expected QUERY_CANCELLED, got status={status} code={code}")
    if got_qid != qid:
        raise MatrixError(f"{label}: cancellation query_id mismatch")


def step_cancel_web_parallel(ctx: Context) -> None:
    if ctx.cancel_pat is None:
        raise MatrixError("cancel PAT is missing")
    rec = ctx.cancel_pat
    tag = f"LH3C_MX_WEB_{uuid.uuid4().hex[:8].upper()}"
    set_session_cancel_context(ctx, rec.token, tag, "cancel-web")
    heavy = build_heavy_sql()
    cid1, cid2 = new_client_request_id(), new_client_request_id()
    web = ctx.web
    thread1, holder1 = start_worker(
        lambda: web.sql(rec.token, heavy, client_request_id=cid1, timeout=HTTP_TIMEOUT_S)
    )
    thread2, holder2 = start_worker(
        lambda: web.sql(rec.token, heavy, client_request_id=cid2, timeout=HTTP_TIMEOUT_S)
    )
    normal_thread: Optional[threading.Thread] = None
    normal_holder: dict[str, Any] = {}
    try:
        try:
            entry1, entry2 = wait_two_active_matches(
                web, rec.token, cid1, cid2, timeout_s=5.0, label="cancel-web"
            )
        except MatrixError as exc:
            join_threads_quiet([thread1, thread2], HEAVY_WAIT_S)
            raise MatrixError(f"cancel-web aborted without cancel: {exc}") from None
        if entry1.get("query_tag") != tag or entry2.get("query_tag") != tag:
            join_threads_quiet([thread1, thread2], HEAVY_WAIT_S)
            raise MatrixError("cancel-web: user QUERY_TAG was overwritten; no cancel was issued")
        qid1, qid2 = entry1["query_id"], entry2["query_id"]
        if qid1 == qid2:
            join_threads_quiet([thread1, thread2], HEAVY_WAIT_S)
            raise MatrixError("cancel-web: active query ids are not distinct")
        # Issue the normal SQL concurrently in its own thread and wait only for
        # the thread to start, never for SQL completion, before cancelling.
        normal_started = threading.Event()
        def normal_worker() -> WebQuery:
            normal_started.set()
            return web.query(
                rec.token, f"SELECT COUNT(*) AS N FROM {ctx.cfg.table}",
                label="cancel-web normal SQL while active",
            )
        normal_thread, normal_holder = start_worker(normal_worker)
        if not normal_started.wait(1.0):
            raise MatrixError("cancel-web: normal SQL thread did not start")
        time.sleep(0.02)
        cancel1 = web.sql(
            rec.token, f"SELECT SYSTEM$CANCEL_QUERY('{qid1}')",
            client_request_id=new_client_request_id(),
        )
        expect_status(cancel1, 200, "cancel-web first targeted cancel")
        # The second slow query must remain active after cancelling the first.
        deadline = time.monotonic() + 3.0
        while True:
            queries = web.get_active(rec.token)["queries"]
            ids_now = {str(q.get("query_id")) for q in queries}
            if qid2 not in ids_now:
                join_threads_quiet([thread1, thread2], HEAVY_WAIT_S)
                raise MatrixError("cancel-web: unrelated concurrent query was cancelled")
            if qid1 not in ids_now:
                break
            if time.monotonic() >= deadline:
                break
            time.sleep(0.05)
        join_thread(thread1, 5.0, "cancel-web target thread")
        if "error" in holder1:
            raise MatrixError(f"cancel-web first target raised: {redact_text(holder1['error'])}")
        response_cancel_check(holder1.get("value"), qid1, "cancel-web first target")
        cancel2 = web.sql(
            rec.token, f"SELECT SYSTEM$CANCEL_QUERY('{qid2}')",
            client_request_id=new_client_request_id(),
        )
        expect_status(cancel2, 200, "cancel-web second targeted cancel")
        join_thread(thread2, 5.0, "cancel-web second thread")
        if "error" in holder2:
            raise MatrixError(f"cancel-web second target raised: {redact_text(holder2['error'])}")
        response_cancel_check(holder2.get("value"), qid2, "cancel-web second target")
        # Verify the concurrently issued normal SQL completed successfully.
        join_thread(normal_thread, HEAVY_WAIT_S, "cancel-web normal SQL thread")
        if "error" in normal_holder:
            raise MatrixError(
                f"cancel-web normal SQL thread raised: {redact_text(normal_holder['error'])}"
            )
        normal = normal_holder.get("value")
        if not isinstance(normal, WebQuery) or normal.table.num_rows != 1:
            raise MatrixError("cancel-web: normal SQL did not return one row")
        normal_qid = normal.query_id
        if normal_qid in (qid1, qid2):
            raise MatrixError("cancel-web: normal SQL reused a slow query id")
        after = web.query(rec.token, f"SELECT COUNT(*) AS N FROM {ctx.cfg.table}",
                          label="cancel-web normal SQL after cancel")
        if after.query_id == normal_qid:
            raise MatrixError("cancel-web: normal SQL after cancel did not create a new query")
        if after.table.to_pylist() != normal.table.to_pylist():
            raise MatrixError("cancel-web: normal SQL result changed after cancellation")
        wait_for_audit(ctx, {
            "label": "cancel-web cancelled audit", "query_id": qid1,
            "user": rec.user or ctx.issuer["user"], "role": rec.role,
            "expected_status": "CANCELLED",
        })
        ctx.details["cancel-web-parallel"] = (
            "parallel=2 targeted-cancel=2/2 normal-sql-thread=ok verified-after-cancel=ok "
            "tag-preserved=ok audit=CANCELLED"
        )
    except BaseException:
        # Bounded workloads end by STATEMENT_TIMEOUT if cancellation was not issued.
        join_threads_quiet([thread1, thread2], 0.1)
        if normal_thread is not None:
            join_threads_quiet([normal_thread], 0.1)
        raise


def abort_python_threads(threads: list[threading.Thread]) -> None:
    join_threads_quiet(threads, HEAVY_WAIT_S)


def step_cancel_python(ctx: Context) -> None:
    if ctx.cancel_pat is None:
        raise MatrixError("cancel PAT is missing")
    rec = ctx.cancel_pat
    tag = f"LH3C_MX_PY_{uuid.uuid4().hex[:8].upper()}"
    set_session_cancel_context(ctx, rec.token, tag, "cancel-python")
    lh = import_python_client()
    conn1 = py_connection(lh, cfg := ctx.cfg, rec.token, cancel_timeout=5.0)
    conn2 = py_connection(lh, cfg, rec.token, cancel_timeout=5.0)
    heavy = build_heavy_sql()
    cur1, cur2 = conn1.cursor(), conn2.cursor()
    thread1, holder1 = start_worker(cur1.execute, heavy)
    thread2, holder2 = start_worker(cur2.execute, heavy)
    try:
        deadline = time.monotonic() + 5.0
        while True:
            cid1, cid2 = cur1.client_request_id, cur2.client_request_id
            if isinstance(cid1, str) and cid1 and isinstance(cid2, str) and cid2:
                validate_client_request_id(cid1)
                validate_client_request_id(cid2)
                if cid1 != cid2:
                    break
            if time.monotonic() >= deadline:
                abort_python_threads([thread1, thread2])
                raise MatrixError("cancel-python: cursors did not expose distinct client_request_id values")
            time.sleep(0.02)
        try:
            entry1, entry2 = wait_two_active_matches(
                ctx.web, rec.token, cid1, cid2, timeout_s=5.0, label="cancel-python"
            )
        except MatrixError as exc:
            abort_python_threads([thread1, thread2])
            raise MatrixError(f"cancel-python aborted without cancel: {exc}") from None
        if entry1.get("query_tag") != tag or entry2.get("query_tag") != tag:
            abort_python_threads([thread1, thread2])
            raise MatrixError("cancel-python: user QUERY_TAG was overwritten; no cancel was issued")
        qid1, qid2 = entry1["query_id"], entry2["query_id"]
        if qid1 == qid2:
            abort_python_threads([thread1, thread2])
            raise MatrixError("cancel-python: active query ids are not distinct")
        if cur1.cancel() is not True:
            abort_python_threads([thread1, thread2])
            raise MatrixError("cancel-python: cursor.cancel() did not return True")
        join_thread(thread1, 8.0, "cancel-python first thread")
        exc1 = holder1.get("error")
        if not isinstance(exc1, lh.Error):
            raise MatrixError(f"cancel-python first target did not fail with lh.Error: {redact_text(exc1)}")
        if getattr(exc1, "code", None) != "QUERY_CANCELLED" or getattr(exc1, "status", None) != 499:
            raise MatrixError(f"cancel-python first target error mismatch ({resp_summary_like(exc1)})")
        if getattr(exc1, "query_id", None) != qid1 or cur1.query_id != qid1:
            raise MatrixError("cancel-python first target query_id mismatch")
        # Second query must still be active, and idle cursor cancel must not touch it.
        deadline = time.monotonic() + 3.0
        while True:
            entry2_now = match_active_queries(ctx.web.get_active(rec.token)["queries"], cid2,
                                              label="cancel-python second")
            if entry2_now is None:
                abort_python_threads([thread2])
                raise MatrixError("cancel-python: unrelated concurrent query was cancelled")
            if entry2_now["query_id"] == qid2:
                break
            time.sleep(0.05)
        idle = conn1.cursor()
        if idle.cancel() is not False:
            raise MatrixError("cancel-python: idle cursor.cancel() did not return False")
        still = match_active_queries(ctx.web.get_active(rec.token)["queries"], cid2,
                                     label="cancel-python second after idle cancel")
        if still is None or still["query_id"] != qid2:
            raise MatrixError("cancel-python: idle cancel affected another query")
        if cur2.cancel() is not True:
            abort_python_threads([thread2])
            raise MatrixError("cancel-python: second cursor.cancel() did not return True")
        join_thread(thread2, 8.0, "cancel-python second thread")
        exc2 = holder2.get("error")
        if not isinstance(exc2, lh.Error) or getattr(exc2, "code", None) != "QUERY_CANCELLED":
            raise MatrixError("cancel-python second target error mismatch")
        if getattr(exc2, "query_id", None) != qid2:
            raise MatrixError("cancel-python second target query_id mismatch")
        table, _ = py_execute(conn1, "SELECT 42 AS N")
        if table.to_pylist() != [{"N": 42}]:
            raise MatrixError("cancel-python: connection was not usable after cancellation")
        for exc in (exc1, exc2):
            for secret in SECRETS:
                if secret and secret in str(exc):
                    raise MatrixError("cancel-python: credential leaked in error")
        ctx.details["cancel-python"] = (
            "parallel=2 client_request_id=matched targeted-cancel=2/2 tag-preserved=ok "
            "idle-cancel=false unrelated-normal-sql=ok"
        )
    except BaseException:
        join_threads_quiet([thread1, thread2], 0.1)
        raise
    finally:
        for cur in (cur1, cur2):
            safe_close(cur)
        safe_close(conn1)
        safe_close(conn2)


def resp_summary_like(exc: BaseException) -> str:
    return f"code={getattr(exc, 'code', None)} status={getattr(exc, 'status', None)}"


def step_cancel_adbc(ctx: Context) -> None:
    if ctx.cancel_pat is None:
        raise MatrixError("cancel PAT is missing")
    rec = ctx.cancel_pat
    tag = f"LH3C_MX_ADBC_{uuid.uuid4().hex[:8].upper()}"
    set_session_cancel_context(ctx, rec.token, tag, "cancel-adbc")
    conn = adbc_connect(ctx.cfg, rec.token, page_size=PAGE_SIZE)
    cur = conn.cursor()
    heavy = build_heavy_sql()
    thread, holder = start_worker(cur.execute, heavy)
    normal_thread: Optional[threading.Thread] = None
    normal_holder: dict[str, Any] = {}
    try:
        try:
            entry = wait_single_stable_active(
                ctx.web, rec.token, user_tag=tag, timeout_s=5.0, label="cancel-adbc"
            )
        except MatrixError as exc:
            join_threads_quiet([thread], HEAVY_WAIT_S)
            raise MatrixError(f"cancel-adbc aborted without cancel: {exc}") from None
        qid = entry["query_id"]
        # Issue the normal SQL concurrently; wait only for the thread to
        # start, never for SQL completion, before cancelling.
        normal_started = threading.Event()
        def normal_worker() -> WebQuery:
            normal_started.set()
            return ctx.web.query(
                rec.token, "SELECT 1 AS N", label="cancel-adbc normal SQL while active"
            )
        normal_thread, normal_holder = start_worker(normal_worker)
        if not normal_started.wait(1.0):
            raise MatrixError("cancel-adbc: normal SQL thread did not start")
        time.sleep(0.02)
        current = find_active_by_query_id(
            ctx.web, rec.token, qid, user_tag=tag, timeout_s=2.0, label="cancel-adbc recheck"
        )
        if current["query_id"] != qid:
            raise MatrixError("cancel-adbc: target changed before cancel; no cancel issued")
        cur.adbc_cancel()
        join_thread(thread, 10.0, "cancel-adbc thread")
        exc = holder.get("error")
        if not isinstance(exc, BaseException):
            raise MatrixError("cancel-adbc: expected cancellation error from execute")
        error_matches_text(exc, ("QUERY_CANCELLED", "CANCELLED", "CANCELED"), "cancel-adbc")
        deadline = time.monotonic() + 3.0
        while True:
            active = ctx.web.get_active(rec.token)["queries"]
            if not any(str(q.get("query_id")) == qid for q in active):
                break
            if time.monotonic() >= deadline:
                raise MatrixError("cancel-adbc: cancelled query remained active")
            time.sleep(0.05)
        join_normal_sql_and_verify(normal_thread, normal_holder, qid, "cancel-adbc")
        after = adbc_execute(conn, "SELECT 1 AS N")
        if after.to_pylist() != [{"N": 1}]:
            raise MatrixError("cancel-adbc: connection was not usable after cancellation")
        ctx.details["cancel-adbc"] = (
            "client_request_id=present tag-preserved=ok targeted-cancel=ok "
            "normal-sql-thread=ok verified-after-cancel=ok"
        )
    except BaseException:
        join_threads_quiet([thread], 0.1)
        if normal_thread is not None:
            join_threads_quiet([normal_thread], 0.1)
        raise
    finally:
        safe_close(cur)
        safe_close(conn)


def step_cancel_flight(ctx: Context) -> None:
    if ctx.cancel_pat is None:
        raise MatrixError("cancel PAT is missing")
    rec = ctx.cancel_pat
    tag = f"LH3C_MX_FLT_{uuid.uuid4().hex[:8].upper()}"
    set_session_cancel_context(ctx, rec.token, tag, "cancel-flight")
    conn = flight_connect(ctx.cfg, rec.token)
    cur = conn.cursor()
    heavy = build_heavy_sql()
    thread, holder = start_worker(cur.execute, heavy)
    normal_thread: Optional[threading.Thread] = None
    normal_holder: dict[str, Any] = {}
    try:
        try:
            entry = wait_single_stable_active(
                ctx.web, rec.token, user_tag=tag, timeout_s=5.0, label="cancel-flight"
            )
        except MatrixError as exc:
            join_threads_quiet([thread], HEAVY_WAIT_S)
            raise MatrixError(f"cancel-flight aborted without cancel: {exc}") from None
        qid = entry["query_id"]
        # Issue the normal SQL concurrently; wait only for the thread to
        # start, never for SQL completion, before cancelling.
        normal_started = threading.Event()
        def normal_worker() -> WebQuery:
            normal_started.set()
            return ctx.web.query(
                rec.token, "SELECT 1 AS N", label="cancel-flight normal SQL while active"
            )
        normal_thread, normal_holder = start_worker(normal_worker)
        if not normal_started.wait(1.0):
            raise MatrixError("cancel-flight: normal SQL thread did not start")
        time.sleep(0.02)
        current = find_active_by_query_id(
            ctx.web, rec.token, qid, user_tag=tag, timeout_s=2.0, label="cancel-flight recheck"
        )
        if current["query_id"] != qid:
            raise MatrixError("cancel-flight: target changed before cancel; no cancel issued")
        cur.adbc_cancel()
        join_thread(thread, 10.0, "cancel-flight thread")
        exc = holder.get("error")
        if not isinstance(exc, BaseException):
            raise MatrixError("cancel-flight: expected cancellation error from execute")
        error_matches_text(exc, ("QUERY_CANCELLED", "CANCELLED", "CANCELED"), "cancel-flight")
        deadline = time.monotonic() + 3.0
        while True:
            active = ctx.web.get_active(rec.token)["queries"]
            if not any(str(q.get("query_id")) == qid for q in active):
                break
            if time.monotonic() >= deadline:
                raise MatrixError("cancel-flight: cancelled query remained active")
            time.sleep(0.05)
        join_normal_sql_and_verify(normal_thread, normal_holder, qid, "cancel-flight")
        after = flight_execute(conn, "SELECT 1 AS N")
        if after.to_pylist() != [{"N": 1}]:
            raise MatrixError("cancel-flight: connection was not usable after cancellation")
        ctx.details["cancel-flight"] = (
            "client_request_id=present tag-preserved=ok targeted-cancel=ok "
            "normal-sql-thread=ok verified-after-cancel=ok"
        )
    except BaseException:
        join_threads_quiet([thread], 0.1)
        if normal_thread is not None:
            join_threads_quiet([normal_thread], 0.1)
        raise
    finally:
        safe_close(cur)
        safe_close(conn)


def admin_sql(ctx: Context, sql: str, label: str) -> HttpResponse:
    resp = ctx.web.sql(ctx.cfg.admin, sql)
    return expect_status(resp, 200, label)


def drop_dedicated_table(ctx: Context) -> None:
    if not ctx.dedicated_created or not ctx.dedicated:
        return
    resp = ctx.web.sql(ctx.cfg.admin, f"DROP TABLE IF EXISTS {ctx.dedicated}")
    expect_status(resp, 200, "drop probe-owned dedicated table")
    ctx.dedicated_created = False


def step_permission_change(ctx: Context) -> None:
    cfg, web = ctx.cfg, ctx.web
    dedicated = f"LH3C_MX_{uuid.uuid4().hex[:8].upper()}"
    ctx.dedicated = f"{cfg.database}.{cfg.schema}.{dedicated}"
    admin_sql(ctx, f"CREATE TABLE {ctx.dedicated} (ID BIGINT, NOTE VARCHAR)", "create dedicated table")
    ctx.dedicated_created = True
    try:
        admin_sql(ctx, f"INSERT INTO {ctx.dedicated} VALUES (1, 'alpha'), (2, 'beta'), (3, 'gamma')",
                  "seed dedicated table")
        for key in ("A", "B"):
            admin_sql(ctx, f"GRANT SELECT ON TABLE {ctx.dedicated} TO ROLE {ctx.role(key)}",
                      f"grant dedicated table to role {key}")
        select_sql = f"SELECT ID, NOTE FROM {ctx.dedicated} ORDER BY ID"
        baseline = {
            key: web.query(ctx.token(key), select_sql, label=f"Web {key} dedicated pre-grant").table
            for key in ("A", "B")
        }
        if baseline["A"].to_pylist() != baseline["B"].to_pylist():
            raise MatrixError("dedicated table baseline differs between roles")
        if baseline["A"].to_pylist() != [{"ID": 1, "NOTE": "alpha"},
                                         {"ID": 2, "NOTE": "beta"},
                                         {"ID": 3, "NOTE": "gamma"}]:
            raise MatrixError("dedicated table seed rows mismatch")

        # Saved result page and RESULT_SCAN for PAT A.
        first = web.sql(ctx.token("A"), select_sql, page_size=1)
        expect_status(first, 200, "dedicated saved page first page")
        if not first.arrow or first.table is None or first.table.num_rows != 1:
            raise MatrixError("dedicated saved page did not return a first Arrow row")
        next_link = first.header("x-shirokuma-next-page")
        if not next_link:
            raise MatrixError("dedicated saved page did not return x-shirokuma-next-page")
        qid_scan = validate_query_id(first.query_id, "dedicated RESULT_SCAN query_id")
        scan_sql = f"SELECT * FROM TABLE(RESULT_SCAN('{qid_scan}'))"
        scan_before = web.query(ctx.token("A"), scan_sql, label="Web dedicated RESULT_SCAN before revoke")
        if scan_before.table.to_pylist() != baseline["A"].to_pylist():
            raise MatrixError("dedicated RESULT_SCAN before revoke mismatch")

        lh = import_python_client()
        py_conn = py_connection(lh, cfg, ctx.token("A"))
        py_b = py_connection(lh, cfg, ctx.token("B"))
        adbc_conn = adbc_connect(cfg, ctx.token("A"), page_size=1)
        adbc_b = adbc_connect(cfg, ctx.token("B"), page_size=PAGE_SIZE)
        flight_conn = flight_connect(cfg, ctx.token("A")) if cfg.target == "native" else None
        flight_b = flight_connect(cfg, ctx.token("B")) if cfg.target == "native" else None
        adbc_saved = adbc_conn.cursor()
        try:
            for key, conn in (("A", py_conn), ("B", py_b)):
                table, _ = py_execute(conn, select_sql)
                assert_arrow_equal(table, baseline[key], f"Python {key} dedicated")
            for name, conn, expected in (("ADBC B", adbc_b, baseline["B"]),
                                         ("Flight B", flight_b, baseline["B"])):
                if conn is not None:
                    table = adbc_execute(conn, select_sql)
                    assert_arrow_equal(table, expected, f"{name} dedicated")
            py_scan_before_table, _ = py_execute(py_conn, scan_sql)
            assert_arrow_equal(py_scan_before_table, baseline["A"], "Python dedicated RESULT_SCAN before revoke")
            adbc_pre = adbc_execute(adbc_conn, select_sql)
            assert_arrow_equal(adbc_pre, baseline["A"], "ADBC dedicated")
            adbc_saved.execute(select_sql)
            if flight_conn is not None:
                table = flight_execute(flight_conn, select_sql)
                assert_arrow_equal(table, baseline["A"], "Flight dedicated")

            # Read-purpose PAT rejects writes on the probe-owned table through every client.
            write_sql = f"INSERT INTO {ctx.dedicated} VALUES (99, 'forbidden')"
            web_write = web.sql(ctx.token("A"), write_sql)
            expect_denied(web_write, "Web PAT read-only write", (403,),
                          ("INSUFFICIENT_PRIVILEGES",))
            py_expect_error(py_conn, write_sql, lh, "Python PAT read-only write",
                            (400, 403), ("INSUFFICIENT_PRIVILEGES",))
            adbc_expect_error(adbc_conn, write_sql, "ADBC PAT read-only write",
                              ("INSUFFICIENT_PRIVILEGES", "READ-ONLY", "403"))
            if flight_conn is not None:
                adbc_expect_error(flight_conn, write_sql, "Flight PAT read-only write",
                                  ("INSUFFICIENT_PRIVILEGES", "READ-ONLY", "403"))
            count_resp = admin_sql(ctx, f"SELECT COUNT(*) AS N FROM {ctx.dedicated}", "dedicated count")
            count_rows = control_matrix(count_resp, "dedicated count")[1]
            if str(count_rows[0][0]) != "3":
                raise MatrixError("read-only PAT write changed the dedicated table")

            admin_sql(ctx, f"REVOKE SELECT ON TABLE {ctx.dedicated} FROM ROLE {ctx.role('A')}",
                      "revoke dedicated table from role A")

            denied_sql = (
                web.sql(ctx.token("A"), select_sql), "Web PAT A dedicated after REVOKE")
            expect_denied(denied_sql[0], denied_sql[1], (404,), ("OBJECT_NOT_FOUND",))
            expect_denied(web.get_page(ctx.token("A"), next_link),
                          "Web PAT A saved page after REVOKE", (404,), ("OBJECT_NOT_FOUND",))
            expect_denied(web.sql(ctx.token("A"), scan_sql),
                          "Web PAT A RESULT_SCAN after REVOKE", (404,), ("OBJECT_NOT_FOUND",))
            py_expect_error(py_conn, select_sql, lh, "Python PAT A dedicated after REVOKE",
                            (404,), ("OBJECT_NOT_FOUND",))
            py_expect_error(py_conn, scan_sql, lh, "Python PAT A RESULT_SCAN after REVOKE",
                            (404,), ("OBJECT_NOT_FOUND",))
            adbc_expect_error(adbc_conn, select_sql, "ADBC PAT A dedicated after REVOKE",
                              ("OBJECT_NOT_FOUND",))
            adbc_expect_error(adbc_conn, select_sql, "ADBC PAT A saved page after REVOKE",
                              ("OBJECT_NOT_FOUND",), fetch_saved_cursor=adbc_saved)
            if flight_conn is not None:
                adbc_expect_error(flight_conn, select_sql, "Flight PAT A dedicated after REVOKE",
                                  ("OBJECT_NOT_FOUND",))
            # Unrelated table for PAT A and role B on the same table still work.
            assert_arrow_equal(web.query(ctx.token("A"), f"SELECT * FROM {cfg.table} ORDER BY ID",
                                         label="Web PAT A unrelated after REVOKE").table,
                               ctx.baselines["A"]["LH_TABLE"], "Web PAT A unrelated")
            assert_arrow_equal(web.query(ctx.token("B"), select_sql,
                                         label="Web PAT B dedicated after A REVOKE").table,
                               baseline["B"], "Web PAT B dedicated")
            b_again = adbc_execute(adbc_b, select_sql)
            assert_arrow_equal(b_again, baseline["B"], "ADBC PAT B dedicated")
            py_b_again, _ = py_execute(py_b, select_sql)
            assert_arrow_equal(py_b_again, baseline["B"], "Python PAT B dedicated")
            if flight_b is not None:
                assert_arrow_equal(flight_execute(flight_b, select_sql), baseline["B"],
                                   "Flight PAT B dedicated")
            py_a_ok, _ = py_execute(py_conn, f"SELECT * FROM {cfg.table} ORDER BY ID")
            assert_arrow_equal(py_a_ok, ctx.baselines["A"]["LH_TABLE"], "Python PAT A unrelated after REVOKE")
            adbc_a_ok = adbc_execute(adbc_conn, f"SELECT * FROM {cfg.table} ORDER BY ID")
            assert_arrow_equal(adbc_a_ok, ctx.baselines["A"]["LH_TABLE"], "ADBC PAT A unrelated after REVOKE")
            if flight_conn is not None:
                assert_arrow_equal(flight_execute(flight_conn, f"SELECT * FROM {cfg.table} ORDER BY ID"),
                                   ctx.baselines["A"]["LH_TABLE"], "Flight PAT A unrelated after REVOKE")
        finally:
            for obj in (adbc_saved, py_conn, py_b, adbc_conn, adbc_b, flight_conn, flight_b):
                if obj is not None:
                    safe_close(obj)
    finally:
        if ctx.dedicated_created:
            try:
                drop_dedicated_table(ctx)
            except Exception:
                pass
    drop_dedicated_table(ctx)
    ctx.details["permission-change"] = (
        "probe-table-only roleA-revoked next-stmt/saved-page/result-scan=denied roleB+unrelated=ok read-only=403"
    )


def step_pat_revocation(ctx: Context) -> None:
    cfg, web = ctx.cfg, ctx.web
    rec = issue_pat(ctx, "revoke-pat", PAT_LONG_TTL_MS)
    prepare_pat_direct(ctx, rec, "revocation")
    full_sql = f"SELECT ID FROM {cfg.types} ORDER BY ID"
    pre = web.query(rec.token, full_sql, label="revocation pre full")
    if pre.table.num_rows < 2:
        raise MatrixError("revocation pre query did not return multiple rows")
    first = web.sql(rec.token, full_sql, page_size=1)
    expect_status(first, 200, "revocation saved page first page")
    if not first.arrow or first.table is None:
        raise MatrixError("revocation saved page is not Arrow")
    next_link = first.header("x-shirokuma-next-page")
    if not next_link:
        raise MatrixError("revocation saved page has no next-page link")
    qid_scan = validate_query_id(first.query_id, "revocation RESULT_SCAN query_id")
    scan_sql = f"SELECT * FROM TABLE(RESULT_SCAN('{qid_scan}'))"
    scan_before = web.query(rec.token, scan_sql, label="revocation RESULT_SCAN before")
    if scan_before.table.to_pylist() != pre.table.to_pylist():
        raise MatrixError("revocation RESULT_SCAN before revoke mismatch")

    lh = import_python_client()
    py_conn = py_connection(lh, cfg, rec.token)
    adbc_conn = adbc_connect(cfg, rec.token, page_size=1)
    flight_conn = flight_connect(cfg, rec.token) if cfg.target == "native" else None
    adbc_saved = adbc_conn.cursor()
    try:
        py_pre, _ = py_execute(py_conn, full_sql)
        assert_arrow_equal(py_pre, pre.table, "Python revocation pre")
        adbc_pre = adbc_execute(adbc_conn, full_sql)
        assert_arrow_equal(adbc_pre, pre.table, "ADBC revocation pre")
        adbc_saved.execute(full_sql)
        if flight_conn is not None:
            assert_arrow_equal(flight_execute(flight_conn, full_sql), pre.table, "Flight revocation pre")

        delete_resp = parse_sql_response(web.request(
            "DELETE", f"/v1/pats/{urllib.parse.quote(rec.id, safe='')}",
            token=rec.owner_token,
        ))
        expect_status(delete_resp, (200, 204), "delete probe-owned revoke PAT")
        rec.revoked = True

        expect_denied(web.sql(rec.token, full_sql), "Web revoked PAT next statement",
                      (401, 403, 404))
        expect_denied(web.get_page(rec.token, next_link), "Web revoked PAT saved page",
                      (401, 403, 404))
        expect_denied(web.sql(rec.token, scan_sql), "Web revoked PAT RESULT_SCAN",
                      (401, 403, 404))
        py_expect_error(py_conn, full_sql, lh, "Python revoked PAT next statement",
                        (401, 403, 404))
        py_expect_error(py_conn, scan_sql, lh, "Python revoked PAT RESULT_SCAN",
                        (401, 403, 404))
        adbc_expect_error(adbc_conn, full_sql, "ADBC revoked PAT next statement",
                          ("INVALID_TOKEN", "INVALID_TOKEN", "UNAUTHENTICATED", "PAT_REVOKED",
                           "PAT_EXPIRED", "401", "SESSION_EXPIRED"))
        adbc_expect_error(adbc_conn, full_sql, "ADBC revoked PAT saved page",
                          ("INVALID_TOKEN", "UNAUTHENTICATED", "PAT_REVOKED", "PAT_EXPIRED",
                           "401", "SESSION_EXPIRED"), fetch_saved_cursor=adbc_saved)
        if flight_conn is not None:
            adbc_expect_error(flight_conn, full_sql, "Flight revoked PAT next statement",
                              ("INVALID_TOKEN", "UNAUTHENTICATED", "PAT_REVOKED",
                               "PAT_EXPIRED", "401", "SESSION_EXPIRED", "UNAUTHENTICATED"))
        # Another PAT's SQL stays healthy.
        assert_arrow_equal(web.query(ctx.token("A"), f"SELECT * FROM {cfg.table} ORDER BY ID",
                                     label="other PAT after revocation").table,
                           ctx.baselines["A"]["LH_TABLE"], "other PAT after revocation")
    finally:
        for obj in (adbc_saved, py_conn, adbc_conn, flight_conn):
            if obj is not None:
                safe_close(obj)
    ctx.details["pat-revocation"] = (
        "own-pat-only next-stmt=denied(all-clients) saved-page=denied(web+adbc) "
        "result-scan=denied(web+python) other-pat=ok"
    )


def step_pat_expiry(ctx: Context) -> None:
    cfg, web = ctx.cfg, ctx.web
    still = web.query(ctx.token("A"), f"SELECT * FROM {cfg.table} ORDER BY ID", label="expiry unrelated baseline")
    rec = issue_pat(ctx, "expire-pat", EXPIRY_TTL_MS)
    prepare_pat_direct(ctx, rec, "expiry")
    full_sql = f"SELECT ID FROM {cfg.types} ORDER BY ID"
    pre = web.query(rec.token, full_sql, label="expiry pre full")
    if pre.table.num_rows < 2:
        raise MatrixError("expiry pre query did not return multiple rows")
    first = web.sql(rec.token, full_sql, page_size=1)
    expect_status(first, 200, "expiry saved page first page")
    if not first.arrow or first.table is None:
        raise MatrixError("expiry saved page is not Arrow")
    next_link = first.header("x-shirokuma-next-page")
    if not next_link:
        raise MatrixError("expiry saved page has no next-page link")
    qid_scan = validate_query_id(first.query_id, "expiry RESULT_SCAN query_id")
    scan_sql = f"SELECT * FROM TABLE(RESULT_SCAN('{qid_scan}'))"
    scan_before = web.query(rec.token, scan_sql, label="expiry RESULT_SCAN before")
    if scan_before.table.to_pylist() != pre.table.to_pylist():
        raise MatrixError("expiry RESULT_SCAN before expiry mismatch")

    lh = import_python_client()
    py_conn = py_connection(lh, cfg, rec.token)
    adbc_conn = adbc_connect(cfg, rec.token, page_size=1)
    flight_conn = flight_connect(cfg, rec.token) if cfg.target == "native" else None
    adbc_saved = adbc_conn.cursor()
    try:
        py_pre, _ = py_execute(py_conn, full_sql)
        assert_arrow_equal(py_pre, pre.table, "Python expiry pre")
        adbc_pre = adbc_execute(adbc_conn, full_sql)
        assert_arrow_equal(adbc_pre, pre.table, "ADBC expiry pre")
        adbc_saved.execute(full_sql)
        if flight_conn is not None:
            assert_arrow_equal(flight_execute(flight_conn, full_sql), pre.table, "Flight expiry pre")

        now_ms = int(time.time() * 1000)
        wait_ms = rec.expires_at + EXPIRY_SLACK_MS - now_ms
        if wait_ms > EXPIRY_MAX_WAIT_MS:
            raise MatrixError("expiry wait would exceed the bounded timeout")
        waited = 0.0
        if wait_ms > 0:
            started = time.monotonic()
            time.sleep(wait_ms / 1000.0)
            waited = time.monotonic() - started
        if int(time.time() * 1000) <= rec.expires_at:
            raise MatrixError("PAT had not reached expires_at after bounded wait")

        expect_denied(web.sql(rec.token, full_sql), "Web expired PAT next statement",
                      (401, 403, 404))
        expect_denied(web.get_page(rec.token, next_link), "Web expired PAT saved page",
                      (401, 403, 404))
        expect_denied(web.sql(rec.token, scan_sql), "Web expired PAT RESULT_SCAN",
                      (401, 403, 404))
        py_expect_error(py_conn, full_sql, lh, "Python expired PAT next statement",
                        (401, 403, 404))
        py_expect_error(py_conn, scan_sql, lh, "Python expired PAT RESULT_SCAN",
                        (401, 403, 404))
        adbc_expect_error(adbc_conn, full_sql, "ADBC expired PAT next statement",
                          ("INVALID_TOKEN", "UNAUTHENTICATED", "PAT_EXPIRED", "401",
                           "SESSION_EXPIRED", "PAT_REVOKED"))
        adbc_expect_error(adbc_conn, full_sql, "ADBC expired PAT saved page",
                          ("INVALID_TOKEN", "UNAUTHENTICATED", "PAT_EXPIRED", "401",
                           "SESSION_EXPIRED", "PAT_REVOKED"), fetch_saved_cursor=adbc_saved)
        if flight_conn is not None:
            adbc_expect_error(flight_conn, full_sql, "Flight expired PAT next statement",
                              ("INVALID_TOKEN", "UNAUTHENTICATED", "PAT_EXPIRED",
                               "401", "SESSION_EXPIRED", "PAT_REVOKED"))
        assert_arrow_equal(web.query(ctx.token("A"), f"SELECT * FROM {cfg.table} ORDER BY ID",
                                     label="other PAT after expiry").table,
                           ctx.baselines["A"]["LH_TABLE"], "other PAT after expiry")
        ctx.details["pat-expiry"] = (
            f"ttl={EXPIRY_TTL_MS // 1000}s waited={waited:.2f}s next-stmt=denied(all-clients) "
            "saved-page=denied(web+adbc) result-scan=denied(web+python) other-pat=ok"
        )
    finally:
        for obj in (adbc_saved, py_conn, adbc_conn, flight_conn):
            if obj is not None:
                safe_close(obj)


STEPS: dict[str, Callable[[Context], None]] = {
    "web-baseline": step_web_baseline,
    "python-client": step_python_client,
    "adbc-driver": step_adbc_driver,
    "native-flight-sql": step_native_flight_sql,
    "metadata": step_metadata,
    "audit-id": step_audit_id,
    "pat-issue": step_pat_issue,
    "cancel-web-parallel": step_cancel_web_parallel,
    "cancel-python": step_cancel_python,
    "cancel-adbc": step_cancel_adbc,
    "cancel-flight": step_cancel_flight,
    "permission-change": step_permission_change,
    "pat-revocation": step_pat_revocation,
    "pat-expiry": step_pat_expiry,
}


def cleanup(ctx: Context) -> list[str]:
    notes: list[str] = []
    web = ctx.web
    for rec in ctx.created_pats:
        if rec.revoked:
            continue
        try:
            resp = parse_sql_response(web.request(
                "DELETE", f"/v1/pats/{urllib.parse.quote(rec.id, safe='')}",
                token=rec.owner_token,
            ))
            if resp.status in (200, 204):
                rec.revoked = True
            else:
                notes.append(f"revoke own {rec.label} failed ({resp_summary(resp)})")
        except BaseException as exc:
            notes.append(f"revoke own {rec.label} failed: {redact_text(exc)}")
    if ctx.dedicated_created and ctx.dedicated:
        try:
            drop_dedicated_table(ctx)
        except BaseException as exc:
            notes.append(f"drop dedicated table failed: {redact_text(exc)}")
    if ctx.sidecar is not None:
        try:
            ctx.sidecar.stop()
        except BaseException as exc:
            notes.append(f"stop native flight failed: {redact_text(exc)}")
    return notes


def print_config_failure(message: Any, target: str) -> None:
    text = redact_text(message)
    print(f"[matrix {target}] NG: {text}")
    print("verdict: FAIL (preflight)")
    print(f"target: {target}")
    print("established: none")
    print("failed: preflight")
    print("not-established: all phases")
    print("未実施: すべての検査（preflight失敗）")
    print("exit: 2")


def main() -> int:
    env = dict(os.environ)
    raw_target = env.get("LH_TARGET", "unknown")
    target = raw_target if raw_target in ("native", "workers") else "unknown"
    if PA_IMPORT_ERROR is not None:
        print_config_failure(f"pyarrow import failed: {PA_IMPORT_ERROR}", target)
        return 2
    try:
        cfg = load_config(env)
    except BaseException as exc:
        print_config_failure(exc, target)
        return 2

    steps, out_of_scope = required_steps(cfg.target)
    reporter = Reporter(cfg.target, steps, out_of_scope)
    workdir: Optional[pathlib.Path] = None
    ctx: Optional[Context] = None
    exit_code = 0
    error_note: Optional[str] = None
    try:
        workdir = pathlib.Path(tempfile.mkdtemp(prefix="lh3c-matrix-"))
        try:
            os.chmod(workdir, 0o700)
        except OSError:
            pass
        ctx = Context(cfg=cfg, web=WebClient(cfg.url), workdir=workdir)
        for step in steps:
            reporter.begin(step)
            try:
                STEPS[step](ctx)
            except BaseException as exc:
                reporter.fail(step, exc)
                error_note = f"{step}: {getattr(exc, 'message', None) or str(exc)}"
                exit_code = 1
                break
            else:
                reporter.pass_step(step, ctx.details.get(step, ""))
        if exit_code == 0:
            exit_code = 0
    except BaseException as exc:
        error_note = str(exc)
        exit_code = 1
    finally:
        cleanup_notes: list[str] = []
        if ctx is not None:
            try:
                cleanup_notes = cleanup(ctx)
            except BaseException as exc:
                cleanup_notes = [f"cleanup failed: {redact_text(exc)}"]
            reporter.issuer_note = ctx.issuer.get("label", "") if ctx.issuer else ""
        else:
            reporter.issuer_note = ""
        reporter.cleanup_ok = len(cleanup_notes) == 0
        if cleanup_notes:
            exit_code = 1
            error_note = (error_note + "; " if error_note else "") + "; ".join(cleanup_notes)
        if workdir is not None:
            try:
                shutil.rmtree(workdir)
            except BaseException as exc:
                reporter.cleanup_ok = False
                exit_code = 1
                error_note = (error_note + "; " if error_note else "") + f"remove workdir failed: {redact_text(exc)}"
    reporter.summary(exit_code, error_note=error_note)
    return exit_code


if __name__ == "__main__":
    sys.exit(main())
