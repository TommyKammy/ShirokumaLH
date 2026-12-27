"""Test-only stand-in for the separately owned ``shirokumalh`` Python client.

This module lives under ``clients/bi/tests/stubs`` and is placed first on
``PYTHONPATH`` only by fixture tests.  In the integrated workspace the real
``clients/python/shirokumalh`` package provides the same documented contract:

    conn = shirokumalh.connect(url, token=pat)
    cursor = conn.cursor().execute(sql)  # returns cursor
    table = cursor.fetch_arrow_table()   # pyarrow.Table
    cursor.cancel()
    cursor.query_id
    conn.close()
"""

from __future__ import annotations

import io
import json
import urllib.error
import urllib.request
from typing import Any
from urllib.parse import urljoin

import pyarrow as pa


class ShirokumaClientError(Exception):
    def __init__(
        self,
        message: str,
        *,
        code: str | None = None,
        sqlstate: str | None = None,
        status: int | None = None,
        query_id: str | None = None,
    ) -> None:
        super().__init__(message)
        self.code = code
        self.sqlstate = sqlstate
        self.status = status
        self.query_id = query_id


def _table_from_json(body: dict[str, Any]) -> pa.Table:
    columns = body.get("columns") or []
    rows = body.get("rows") or []
    arrays = []
    names = []
    for index, column in enumerate(columns):
        name = column.get("name") if isinstance(column, dict) else str(column)
        names.append(name)
        values = [row[index] if index < len(row) else None for row in rows]
        non_null = [v for v in values if v is not None]
        if non_null and all(isinstance(v, bool) for v in non_null):
            arrays.append(pa.array(values, type=pa.bool_()))
        elif non_null and all(isinstance(v, int) and not isinstance(v, bool) for v in non_null):
            arrays.append(pa.array(values, type=pa.int64()))
        elif non_null and all(isinstance(v, (int, float)) and not isinstance(v, bool) for v in non_null):
            arrays.append(pa.array(values, type=pa.float64()))
        else:
            try:
                arrays.append(pa.array(values))
            except Exception:
                arrays.append(pa.array([None if v is None else str(v) for v in values]))
    if not arrays:
        return pa.table({})
    return pa.table(arrays, names=names)


def _read_arrow(content: bytes) -> pa.Table:
    # Validate the Arrow stream terminator, matching the service contract.
    if len(content) < 8 or content[-8:] != b"\xff\xff\xff\xff\x00\x00\x00\x00":
        raise ShirokumaClientError("Incomplete Arrow IPC stream", code="INCOMPLETE_RESULT", status=502)
    reader = pa.ipc.open_stream(pa.BufferReader(content))
    return reader.read_all()


def _next_page(current: str, next_value: str) -> str:
    # The header is a relative URL on the same service; keep it simple and safe.
    if not next_value.startswith("/"):
        raise ShirokumaClientError("Invalid next page reference", code="INVALID_PAGE", status=502)
    return next_value


class Connection:
    def __init__(self, url: str, token: str) -> None:
        self._url = url.rstrip("/")
        self._token = token
        self.closed = False

    def __repr__(self) -> str:  # never expose the token
        return f"<fixture shirokumalh connection {self._url}>"

    def cursor(self) -> "Cursor":
        if self.closed:
            raise ShirokumaClientError("connection is closed", code="INTERFACE_ERROR")
        return Cursor(self)

    def close(self) -> None:
        self.closed = True


class Cursor:
    def __init__(self, connection: Connection) -> None:
        self._connection = connection
        self._table: pa.Table | None = None
        self.query_id: str | None = None
        self.cancelled = False

    def __repr__(self) -> str:
        return f"<fixture shirokumalh cursor query_id={self.query_id!r}>"

    def _request(self, path: str, body: dict[str, Any] | None = None) -> tuple[bytes, dict[str, str], str]:
        url = self._connection._url + path
        headers = {
            "Authorization": "Bearer " + self._connection._token,
            "X-Shirokuma-Client": "SQL",
        }
        data = None
        if body is not None:
            headers["Content-Type"] = "application/json"
            data = json.dumps(body).encode("utf-8")
        request = urllib.request.Request(url, data=data, headers=headers, method="POST" if body is not None else "GET")
        try:
            with urllib.request.urlopen(request, timeout=30) as response:
                content_type = response.headers.get("Content-Type", "")
                return response.read(), {k.lower(): v for k, v in response.headers.items()}, content_type
        except urllib.error.HTTPError as exc:
            raw = exc.read()
            try:
                payload = json.loads(raw.decode("utf-8"))
            except Exception:
                payload = {}
            headers = {k.lower(): v for k, v in exc.headers.items()} if exc.headers else {}
            raise ShirokumaClientError(
                str(payload.get("message") or payload.get("error") or f"HTTP {exc.code}"),
                code=payload.get("code"),
                sqlstate=payload.get("sqlstate"),
                status=exc.code,
                query_id=payload.get("query_id") or headers.get("x-shirokuma-query-id"),
            ) from None
        except urllib.error.URLError as exc:
            raise ShirokumaClientError(f"network error: {exc.reason}", code="NETWORK_ERROR") from None

    def execute(self, sql: str) -> "Cursor":
        if self.cancelled:
            raise ShirokumaClientError("cursor was cancelled", code="QUERY_CANCELLED", sqlstate="57014")
        content, headers, content_type = self._request("/v1/sql", {"sql": sql})
        self.query_id = headers.get("x-shirokuma-query-id")
        if content_type.startswith("application/vnd.apache.arrow.stream"):
            table = _read_arrow(content)
            next_page = headers.get("x-shirokuma-next-page")
            current_page = headers.get("x-shirokuma-first-page")
            while next_page:
                next_path = _next_page(current_page or "", next_page)
                page_content, page_headers, page_type = self._request(next_path)
                if not page_type.startswith("application/vnd.apache.arrow.stream"):
                    raise ShirokumaClientError("page was not Arrow IPC", code="INVALID_PAGE", status=502)
                page_table = _read_arrow(page_content)
                table = pa.concat_tables([table, page_table])
                current_page = next_page
                next_page = page_headers.get("x-shirokuma-next-page")
            self._table = table
        else:
            try:
                body = json.loads(content.decode("utf-8"))
            except Exception as exc:
                raise ShirokumaClientError("invalid JSON response", code="INVALID_RESPONSE", status=502) from exc
            self._table = _table_from_json(body)
        return self

    def fetch_arrow_table(self) -> pa.Table:
        if self._table is None:
            raise ShirokumaClientError("no result available", code="INTERFACE_ERROR")
        return self._table

    def cancel(self) -> None:
        self.cancelled = True

    def close(self) -> None:
        self._table = None


def connect(url: str, *, token: str, path_prefix: str = "") -> Connection:
    if not isinstance(url, str) or not url.startswith(("http://", "https://")):
        raise ShirokumaClientError("url must be http(s)", code="INVALID_PARAMETER_VALUE")
    if not isinstance(token, str) or not token:
        raise ShirokumaClientError("token is required", code="INVALID_PARAMETER_VALUE")
    return Connection(url + path_prefix, token)
