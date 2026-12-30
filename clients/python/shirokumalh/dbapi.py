"""PEP 249 DB-API 2.0 connection and cursor over the ShirokumaLH HTTPS API."""

from __future__ import annotations

import json
import re
import threading
import time
import uuid
import weakref
from collections.abc import Iterable, Iterator, Mapping
from typing import Any, Callable
from urllib.parse import urlsplit

import pyarrow as pa

from . import arrow as _arrow
from . import params as _params
from ._types import description_for_schema
from .auth import create_pat as _create_pat
from .auth import login as _login
from .auth import revoke_pat as _revoke_pat
from .errors import (
    DatabaseError,
    Error,
    InterfaceError,
    NotSupportedError,
    OperationalError,
    ProgrammingError,
    client_error,
    make_error,
)
from .transport import (
    ARROW_STREAM,
    JSON_TYPE,
    Response,
    Transport,
    normalize_origin,
    validate_bearer_token,
)

apilevel = "2.0"
threadsafety = 2
paramstyle = "qmark"

_SAFE_ID_RE = re.compile(r"^[A-Za-z0-9._-]{1,128}$")
_PAGE_INDEX_RE = re.compile(r"^(?:0|[1-9][0-9]{0,9})$")
def _validate_page_size(value: Any) -> int | None:
    if value is None:
        return None
    if isinstance(value, bool) or not isinstance(value, int) or not (1 <= value <= 65536):
        raise client_error(
            ProgrammingError,
            "page_size must be an integer between 1 and 65536.",
            code="INVALID_PARAMETER_VALUE",
        )
    return value


def _validate_timeout(value: Any, name: str, *, cls: type[Error] = ProgrammingError) -> float:
    if isinstance(value, bool) or not isinstance(value, (int, float)) or not (value > 0):
        raise client_error(cls, f"{name} must be a positive number.", code="INVALID_PARAMETER_VALUE")
    return float(value)


def _query_id_from_headers(headers: Mapping[str, str] | None) -> str | None:
    if not headers:
        return None
    raw = headers.get("x-shirokuma-query-id")
    if not isinstance(raw, str):
        return None
    value = raw.strip()
    if not value or len(value) > 512:
        return None
    if any(ord(ch) < 0x21 or ord(ch) > 0x7E for ch in value):
        return None
    return value


def _content_type(headers: Mapping[str, str]) -> str:
    raw = headers.get("content-type", "")
    return raw.split(";", 1)[0].strip().lower()


def _parse_json_bytes(body: bytes, *, query_id: str | None) -> Any:
    try:
        return json.loads(body.decode("utf-8"))
    except (UnicodeDecodeError, ValueError) as exc:
        raise client_error(
            OperationalError,
            "The server returned an invalid JSON response.",
            code="INVALID_RESPONSE",
            query_id=query_id,
        ) from exc


def _validate_page_link(link: Any, query_id: str, expected_index: int) -> str:
    if not isinstance(link, str) or not link or not link.startswith("/") or link.startswith("//"):
        raise client_error(
            OperationalError,
            "Result page link is invalid.",
            code="INVALID_RESPONSE",
            query_id=query_id,
        )
    if any(ord(ch) <= 0x20 or ord(ch) >= 0x7F for ch in link):
        raise client_error(
            OperationalError,
            "Result page link is invalid.",
            code="INVALID_RESPONSE",
            query_id=query_id,
        )
    try:
        parts = urlsplit(link)
    except ValueError as exc:
        raise client_error(
            OperationalError,
            "Result page link is invalid.",
            code="INVALID_RESPONSE",
            query_id=query_id,
        ) from exc
    if parts.scheme or parts.netloc or parts.query or parts.fragment or parts.path != link:
        raise client_error(
            OperationalError,
            "Result page link must be a relative same-origin path.",
            code="INVALID_RESPONSE",
            query_id=query_id,
        )
    if "%" in link or "\\" in link or "/../" in link or "/./" in link:
        raise client_error(
            OperationalError,
            "Result page link is invalid.",
            code="INVALID_RESPONSE",
            query_id=query_id,
        )
    segments = link.split("/")
    if len(segments) != 7 or segments[0] != "" or segments[1] != "v1" or segments[2] != "query-results":
        raise client_error(
            OperationalError,
            "Result page link is invalid.",
            code="INVALID_RESPONSE",
            query_id=query_id,
        )
    warehouse, link_query_id, pages_word, index_text = segments[3], segments[4], segments[5], segments[6]
    if pages_word != "pages":
        raise client_error(
            OperationalError,
            "Result page link is invalid.",
            code="INVALID_RESPONSE",
            query_id=query_id,
        )
    if not _SAFE_ID_RE.fullmatch(warehouse) or not _SAFE_ID_RE.fullmatch(link_query_id):
        raise client_error(
            OperationalError,
            "Result page link is invalid.",
            code="INVALID_RESPONSE",
            query_id=query_id,
        )
    if not _PAGE_INDEX_RE.fullmatch(index_text) or int(index_text) != expected_index:
        raise client_error(
            OperationalError,
            "Result page sequence is invalid.",
            code="INVALID_RESPONSE",
            query_id=query_id,
        )
    if link_query_id != query_id:
        raise client_error(
            OperationalError,
            "Result page query ID does not match.",
            code="INVALID_RESPONSE",
            query_id=query_id,
        )
    return link


class Connection:
    """A SQL connection authenticated with a session token or PAT Bearer token."""

    def __init__(
        self,
        origin: str,
        token: str,
        *,
        timeout: float = 300.0,
        page_size: int | None = None,
        warehouse_id: str | None = None,
        cancel_timeout: float = 10.0,
        path_prefix: str = "",
    ) -> None:
        self._origin = normalize_origin(origin)
        self._token = validate_bearer_token(token)
        self.timeout = _validate_timeout(timeout, "timeout", cls=InterfaceError)
        self._page_size = _validate_page_size(page_size)
        if warehouse_id is not None and (not isinstance(warehouse_id, str) or not warehouse_id):
            raise client_error(InterfaceError, "warehouse_id must be a non-empty string.")
        self.warehouse_id = warehouse_id
        self.cancel_timeout = _validate_timeout(cancel_timeout, "cancel_timeout", cls=InterfaceError)
        self._transport = Transport(self._origin, self._token, timeout=self.timeout, path_prefix=path_prefix)
        self._closed = False
        self._lock = threading.RLock()
        self._cursors: weakref.WeakSet[Cursor] = weakref.WeakSet()
        self.autocommit = True
        self.in_transaction = False
        self.transaction_id: str | None = None

    @property
    def origin(self) -> str:
        return self._origin

    @property
    def closed(self) -> bool:
        with self._lock:
            return self._closed

    @property
    def page_size(self) -> int | None:
        return self._page_size

    @page_size.setter
    def page_size(self, value: int | None) -> None:
        self._page_size = _validate_page_size(value)

    def __repr__(self) -> str:
        return f"<shirokumalh.Connection origin={self._origin!r} closed={self.closed}>"

    def _ensure_open(self) -> None:
        with self._lock:
            if self._closed:
                raise client_error(InterfaceError, "Connection is closed.")

    def cursor(self) -> "Cursor":
        self._ensure_open()
        cursor = Cursor(self)
        with self._lock:
            if self._closed:
                raise client_error(InterfaceError, "Connection is closed.")
            self._cursors.add(cursor)
        return cursor

    def close(self) -> None:
        with self._lock:
            self._closed = True

    def execute(
        self,
        operation: str,
        parameters: Any = None,
        *,
        page_size: int | None = None,
        operation_id: str | None = None,
        expected_version: int | None = None,
        warehouse_id: str | None = None,
    ) -> "Cursor":
        """Convenience method equivalent to ``self.cursor().execute(...)``."""
        cursor = self.cursor()
        return cursor.execute(
            operation,
            parameters,
            page_size=page_size,
            operation_id=operation_id,
            expected_version=expected_version,
            warehouse_id=warehouse_id,
        )

    def transaction(self, table: str):
        """Explicit single-writer table session. Use the yielded handle for all SQL."""
        from .transaction import transaction

        self._ensure_open()
        return transaction(self, table)

    def begin(self) -> None:
        """Start a local session transaction on an enabled Node Edge."""
        self.execute("BEGIN").close()

    def commit(self) -> None:
        """Retry an unresolved session with the same operation ID."""
        self._ensure_open()
        if self.in_transaction:
            self.execute("COMMIT", operation_id=self.transaction_id).close()

    def rollback(self) -> None:
        self._ensure_open()
        if self.in_transaction:
            self.execute("ROLLBACK").close()

    def __enter__(self) -> "Connection":
        self._ensure_open()
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        self.close()

    def create_pat(
        self,
        role: str | None = None,
        expires_at: Any = None,
        purpose: str = "read",
    ) -> dict[str, Any]:
        self._ensure_open()
        return _create_pat(
            self._origin,
            self._token,
            role,
            expires_at,
            purpose,
            timeout=min(self.timeout, 60.0),
            path_prefix=self._transport.path_prefix,
        )

    def revoke_pat(self, pat_id: str | None = None, *, id: str | None = None) -> None:
        self._ensure_open()
        _revoke_pat(
            self._origin,
            self._token,
            pat_id,
            id=id,
            timeout=min(self.timeout, 60.0),
            path_prefix=self._transport.path_prefix,
        )

    def _request(
        self,
        method: str,
        path: str,
        *,
        json_body: Any = None,
        has_json_body: bool = False,
        headers: Mapping[str, str] | None = None,
        timeout: float | None = None,
        on_headers: Callable[[int, dict[str, str]], None] | None = None,
    ) -> Response:
        kwargs: dict[str, Any] = {
            "headers": headers,
            "timeout": self.timeout if timeout is None else timeout,
            "on_headers": on_headers,
        }
        if has_json_body:
            kwargs["json_body"] = json_body
        return self._transport.request(method, path, **kwargs)

    def _decode_sql_payload(
        self,
        response: Response,
        query_id: str | None,
    ) -> pa.Table:
        content_type = _content_type(response.headers)
        body = response.body
        if content_type == ARROW_STREAM or content_type.startswith("application/vnd.apache.arrow.stream"):
            return _arrow.decode_arrow(body, query_id=query_id)
        if content_type in ("application/json", "text/json") or content_type.endswith("+json"):
            payload = _parse_json_bytes(body, query_id=query_id)
        elif content_type == "":
            stripped = body.lstrip()
            if stripped.startswith(b"{"):
                payload = _parse_json_bytes(body, query_id=query_id)
            else:
                return _arrow.decode_arrow(body, query_id=query_id)
        else:
            raise client_error(
                OperationalError,
                "The SQL API returned an unexpected content type.",
                code="INVALID_RESPONSE",
                query_id=query_id,
            )
        if not isinstance(payload, dict):
            raise client_error(
                OperationalError,
                "The SQL API returned an invalid JSON result.",
                code="INVALID_RESPONSE",
                query_id=query_id,
            )
        if "columns" in payload and "rows" in payload:
            return _arrow.decode_json_result(payload, query_id=query_id)
        if "transfer" in payload:
            raise client_error(
                NotSupportedError,
                "Transfer responses are not supported by the DB-API client.",
                code="FEATURE_NOT_SUPPORTED",
                query_id=query_id,
            )
        if "code" in payload or "error" in payload:
            raise make_error(response.status, response.headers, payload, fallback_query_id=query_id)
        raise client_error(
            OperationalError,
            "The SQL API returned an unrecognized JSON response.",
            code="INVALID_RESPONSE",
            query_id=query_id,
        )

    def _follow_pages(self, initial_link: Any, query_id: str, schema: pa.Schema) -> Iterator[pa.Table]:
        link = initial_link
        expected_index = 1
        while True:
            path = _validate_page_link(link, query_id, expected_index)
            # The validated index increases strictly; no retained link set.
            if expected_index > 1_000_000:
                raise client_error(
                    OperationalError,
                    "Result page count exceeds the limit.",
                    code="INVALID_RESPONSE",
                    query_id=query_id,
                )
            response = self._request(
                "GET",
                path,
                headers={"Accept": ARROW_STREAM},
            )
            page_query_id = _query_id_from_headers(response.headers)
            if page_query_id is not None and page_query_id != query_id:
                raise client_error(
                    OperationalError,
                    "Result page query ID does not match.",
                    code="INVALID_RESPONSE",
                    query_id=query_id,
                )
            if not (200 <= response.status < 300):
                raise make_error(
                    response.status,
                    response.headers,
                    response.body,
                    fallback_query_id=query_id,
                )
            content_type = _content_type(response.headers)
            if not (content_type == "" or content_type == ARROW_STREAM or content_type.startswith("application/vnd.apache.arrow.stream")):
                raise client_error(
                    OperationalError,
                    "A result page was not an Arrow stream.",
                    code="INVALID_RESPONSE",
                    query_id=query_id,
                )
            page = _arrow.decode_arrow(response.body, query_id=query_id)
            if not schema.equals(page.schema, check_metadata=False):
                raise client_error(OperationalError, "Result pages have inconsistent schemas.",
                                   code="INVALID_RESPONSE", query_id=query_id)
            headers = response.headers
            del response
            yield page
            del page
            if "x-shirokuma-next-page" not in headers:
                break
            next_link = headers.get("x-shirokuma-next-page")
            if not isinstance(next_link, str) or not next_link:
                raise client_error(
                    OperationalError,
                    "Result page link is invalid.",
                    code="INVALID_RESPONSE",
                    query_id=query_id,
                )
            expected_index += 1
            link = next_link

    def _run_sql(
        self,
        sql: str,
        *,
        page_size: int | None = None,
        operation_id: str | None = None,
        expected_version: int | None = None,
        warehouse_id: str | None = None,
        on_query_id: Callable[[str], None] | None = None,
        client_request_id: str | None = None,
        deferred: list[Iterator[pa.Table]] | None = None,
    ) -> tuple[pa.Table, str | None]:
        request_id = client_request_id if client_request_id is not None else str(uuid.uuid4())
        body: dict[str, Any] = {"sql": sql, "client_request_id": request_id}
        if page_size is not None:
            body["page_size"] = _validate_page_size(page_size)
        if operation_id is not None:
            if not isinstance(operation_id, str) or not operation_id or any(ord(ch) < 0x20 for ch in operation_id):
                raise client_error(
                    ProgrammingError,
                    "operation_id must be a non-empty string.",
                    code="INVALID_PARAMETER_VALUE",
                )
            body["operation_id"] = operation_id
        if expected_version is not None:
            if isinstance(expected_version, bool) or not isinstance(expected_version, int) or expected_version < 0:
                raise client_error(
                    ProgrammingError,
                    "expected_version must be a non-negative integer.",
                    code="INVALID_PARAMETER_VALUE",
                )
            body["expected_version"] = expected_version
        effective_warehouse = self.warehouse_id if warehouse_id is None else warehouse_id
        if effective_warehouse is not None:
            if not isinstance(effective_warehouse, str) or not effective_warehouse:
                raise client_error(
                    ProgrammingError,
                    "warehouse_id must be a non-empty string.",
                    code="INVALID_PARAMETER_VALUE",
                )
            body["warehouse_id"] = effective_warehouse

        first_query_id: str | None = None

        def on_headers(status: int, headers: dict[str, str]) -> None:
            nonlocal first_query_id
            header_id = _query_id_from_headers(headers)
            if header_id is not None:
                if first_query_id is None:
                    first_query_id = header_id
                if on_query_id is not None:
                    on_query_id(header_id)

        response = self._request(
            "POST",
            "/v1/sql",
            json_body=body,
            has_json_body=True,
            headers={"Accept": ARROW_STREAM + ", " + JSON_TYPE},
            on_headers=on_headers,
        )
        if not (200 <= response.status < 300):
            raise make_error(
                response.status,
                response.headers,
                response.body,
                fallback_query_id=first_query_id,
            )
        query_id = _query_id_from_headers(response.headers) or first_query_id
        table = self._decode_sql_payload(response, query_id)
        if "x-shirokuma-next-page" in response.headers:
            next_link = response.headers.get("x-shirokuma-next-page")
            if not isinstance(next_link, str) or not next_link:
                raise client_error(
                    OperationalError,
                    "Result page link is invalid.",
                    code="INVALID_RESPONSE",
                    query_id=query_id,
                )
            if not query_id:
                raise client_error(
                    OperationalError,
                    "A paged result did not include a query ID.",
                    code="INVALID_RESPONSE",
                )
            pages = self._follow_pages(next_link, query_id, table.schema)
            if deferred is None:
                table = _arrow.combine_tables([table, *pages], query_id=query_id)
            else:
                deferred.append(pages)
        return table, query_id

    def _active_queries(self) -> list[dict[str, Any]]:
        response = self._request("GET", "/v1/queries/active", headers={"Accept": JSON_TYPE})
        if not (200 <= response.status < 300):
            raise make_error(response.status, response.headers, response.body)
        payload = _parse_json_bytes(response.body, query_id=None)
        if not isinstance(payload, dict) or not isinstance(payload.get("queries"), list):
            raise client_error(
                OperationalError,
                "The active query list is invalid.",
                code="INVALID_RESPONSE",
            )
        result: list[dict[str, Any]] = []
        for item in payload["queries"]:
            if not isinstance(item, dict):
                raise client_error(
                    OperationalError,
                    "The active query list is invalid.",
                    code="INVALID_RESPONSE",
                )
            query_id = item.get("query_id")
            if not isinstance(query_id, str) or not query_id:
                raise client_error(
                    OperationalError,
                    "The active query list is invalid.",
                    code="INVALID_RESPONSE",
                )
            query_tag = item.get("query_tag")
            warehouse_id = item.get("warehouse_id")
            has_request_id = "client_request_id" in item
            request_id = item.get("client_request_id")
            result.append(
                {
                    "query_id": query_id,
                    "query_tag": query_tag if isinstance(query_tag, str) else "",
                    "warehouse_id": warehouse_id if isinstance(warehouse_id, str) else "",
                    "has_client_request_id": has_request_id,
                    "client_request_id": request_id if isinstance(request_id, str) else None,
                }
            )
        return result

    def _discover_active_query(self, cursor: "Cursor", client_request_id: str) -> str | None:
        deadline = time.monotonic() + self.cancel_timeout
        while True:
            is_open, executing, direct_query_id, current_request_id = cursor._snapshot_execution_state()
            if not is_open:
                raise client_error(
                    InterfaceError,
                    "Cursor or connection was closed while waiting to cancel.",
                )
            if current_request_id != client_request_id:
                raise client_error(
                    OperationalError,
                    "The statement changed while waiting to cancel.",
                    code="CANCEL_TARGET_CHANGED",
                )
            if direct_query_id is not None:
                return direct_query_id
            if not executing:
                return None
            queries = self._active_queries()
            if queries:
                matches = [
                    item
                    for item in queries
                    if item.get("has_client_request_id")
                    and isinstance(item.get("client_request_id"), str)
                    and item["client_request_id"] == client_request_id
                ]
                if len(matches) > 1:
                    raise client_error(
                        OperationalError,
                        "Multiple active queries matched the same client_request_id; refusing to cancel.",
                        code="AMBIGUOUS_CLIENT_REQUEST_ID",
                    )
                if len(matches) == 1:
                    target = matches[0]["query_id"]
                    if not isinstance(target, str) or not target:
                        raise client_error(
                            OperationalError,
                            "The active query target is invalid.",
                            code="INVALID_RESPONSE",
                        )
                    return target
                # A server that does not expose per-statement client_request_id
                # cannot safely identify which active query belongs to us.
                if not any(
                    item.get("has_client_request_id")
                    and isinstance(item.get("client_request_id"), str)
                    and item["client_request_id"]
                    for item in queries
                ):
                    raise client_error(
                        OperationalError,
                        "The active query list does not include client_request_id; "
                        "cancellation requires a server with per-statement client_request_id.",
                        code="CLIENT_REQUEST_ID_UNSUPPORTED",
                    )
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise client_error(
                    OperationalError,
                    "The statement did not appear in the active query list with its client_request_id.",
                    code="CANCEL_TARGET_NOT_FOUND",
                )
            time.sleep(min(0.05, remaining))

    def _cancel_query_id(self, query_id: str) -> bool:
        if not isinstance(query_id, str) or not _SAFE_ID_RE.fullmatch(query_id):
            raise client_error(
                InterfaceError,
                "Query ID is invalid for cancellation.",
                code="INVALID_PARAMETER_VALUE",
            )
        escaped = query_id.replace("'", "''")
        sql = f"SELECT SYSTEM$CANCEL_QUERY('{escaped}')"
        try:
            self._run_sql(sql, page_size=None)
        except Error as exc:
            if exc.code == "OBJECT_NOT_FOUND" or exc.status == 404:
                return False
            raise
        return True


class Cursor:
    """PEP 249 cursor returned by Connection.cursor()."""

    def __init__(self, connection: Connection) -> None:
        self._connection = connection
        self._lock = threading.RLock()
        self._closed = False
        self._executing = False
        self._query_id: str | None = None
        self._client_request_id: str | None = None
        self._table: pa.Table | None = None
        self._pages: Iterator[pa.Table] | None = None
        self._mode: str | None = None
        self._description: tuple[tuple[Any, ...], ...] | None = None
        self._rowcount = -1
        self._row_iter: Any = None
        self._page_size: int | None = None
        self.arraysize = 1
        self.messages: list[Any] = []
        self.lastrowid = None

    @property
    def connection(self) -> Connection:
        return self._connection

    @property
    def closed(self) -> bool:
        with self._lock:
            return self._closed

    @property
    def description(self) -> tuple[tuple[Any, ...], ...] | None:
        with self._lock:
            return self._description

    @property
    def rowcount(self) -> int:
        with self._lock:
            return self._rowcount

    @property
    def query_id(self) -> str | None:
        with self._lock:
            return self._query_id

    @property
    def client_request_id(self) -> str | None:
        with self._lock:
            return self._client_request_id

    @property
    def page_size(self) -> int | None:
        with self._lock:
            return self._page_size

    @page_size.setter
    def page_size(self, value: int | None) -> None:
        with self._lock:
            self._page_size = _validate_page_size(value)

    @property
    def arrow_table(self) -> pa.Table | None:
        with self._lock:
            return None if self._pages is not None else self._table

    def __repr__(self) -> str:
        return (
            f"<shirokumalh.Cursor closed={self.closed} "
            f"query_id={self.query_id!r} rowcount={self.rowcount}>"
        )

    def _ensure_open_locked(self) -> None:
        if self._closed:
            raise client_error(InterfaceError, "Cursor is closed.")
        if self._connection.closed:
            raise client_error(InterfaceError, "Connection is closed.")

    def _ensure_open(self) -> None:
        with self._lock:
            self._ensure_open_locked()

    def _note_header_query_id(self, query_id: str) -> None:
        with self._lock:
            if self._closed:
                return
            if self._query_id is None:
                self._query_id = query_id

    def _snapshot_execution_state(self) -> tuple[bool, bool, str | None, str | None]:
        with self._lock:
            is_open = not self._closed and not self._connection.closed
            return is_open, self._executing, self._query_id, self._client_request_id

    def _reset_result_locked(self) -> None:
        self._query_id = None
        self._client_request_id = None
        self._table = None
        self._pages = None
        self._mode = None
        self._description = None
        self._rowcount = -1
        self._row_iter = None

    def _set_result_locked(self, table: pa.Table, query_id: str | None) -> None:
        self._table = table
        self._description = description_for_schema(table.schema)
        self._rowcount = _arrow.compute_rowcount(table)
        self._row_iter = None
        if query_id is not None:
            self._query_id = query_id

    def execute_batches(
        self, operation: str, parameters: Any = None, *, page_size: int = 65536
    ) -> Cursor:
        """Request paged output and defer subsequent GETs until consumption."""
        if _validate_page_size(page_size) is None:
            raise client_error(ProgrammingError, "A batch page size is required.")
        return self.execute(operation, parameters, page_size=page_size, _stream=True)

    def execute(
        self,
        operation: str,
        parameters: Any = None,
        *,
        page_size: int | None = None,
        _stream: bool = False,
        operation_id: str | None = None,
        expected_version: int | None = None,
        warehouse_id: str | None = None,
    ) -> "Cursor":
        with self._lock:
            self._ensure_open_locked()
            if not isinstance(operation, str):
                raise client_error(
                    ProgrammingError,
                    "The SQL operation must be a string.",
                    code="INVALID_PARAMETER_VALUE",
                )
            bound_sql = _params.bind_parameters(operation, parameters)
            chosen_page_size = (
                _validate_page_size(page_size)
                if page_size is not None
                else (self._page_size if self._page_size is not None else self._connection.page_size)
            )
            if chosen_page_size is not None:
                chosen_page_size = _validate_page_size(chosen_page_size)
            client_request_id = str(uuid.uuid4())
            self._reset_result_locked()
            self._client_request_id = client_request_id
            self._executing = True
        try:
            command = bound_sql.strip().removesuffix(";").strip().upper()
            if command == "COMMIT" and self._connection.in_transaction:
                if operation_id is None:
                    operation_id = self._connection.transaction_id
                else:
                    self._connection.transaction_id = operation_id
            deferred: list[Iterator[pa.Table]] = []
            table, query_id = self._connection._run_sql(
                bound_sql,
                deferred=deferred if _stream else None,
                page_size=chosen_page_size,
                operation_id=operation_id,
                expected_version=expected_version,
                warehouse_id=warehouse_id,
                on_query_id=self._note_header_query_id,
                client_request_id=client_request_id,
            )
            if command in ("BEGIN", "BEGIN TRANSACTION", "START TRANSACTION"):
                from .recovery import _operation

                self._connection.transaction_id = _operation()
                self._connection.in_transaction = True
            elif command in ("COMMIT", "ROLLBACK"):
                self._connection.in_transaction = False
                self._connection.transaction_id = None
            with self._lock:
                self._ensure_open_locked()
                self._set_result_locked(table, query_id)
                if _stream:
                    self._pages = deferred[0] if deferred else iter(())
                    self._rowcount = -1
                self._executing = False
            return self
        except Error as exc:
            with self._lock:
                if exc.query_id is not None:
                    self._query_id = exc.query_id
                self._executing = False
            raise
        except Exception as exc:
            with self._lock:
                self._executing = False
            error = client_error(
                OperationalError,
                "The SQL request could not be completed.",
                code="NETWORK_ERROR",
            )
            raise error from exc

    def executemany(self, operation: str, seq_of_parameters: Iterable[Any]) -> "Cursor":
        with self._lock:
            self._ensure_open_locked()
        if not isinstance(operation, str):
            raise client_error(
                ProgrammingError,
                "The SQL operation must be a string.",
                code="INVALID_PARAMETER_VALUE",
            )
        if isinstance(seq_of_parameters, (str, bytes, bytearray, memoryview, Mapping)):
            raise client_error(ProgrammingError, "seq_of_parameters must be a sequence of parameter sets.")
        try:
            iterator = iter(seq_of_parameters)
        except TypeError as exc:
            raise client_error(ProgrammingError, "seq_of_parameters must be iterable.") from exc
        total = 0
        executed = 0
        try:
            for parameters in iterator:
                self.execute(operation, parameters)
                executed += 1
                current = self.rowcount
                if current >= 0:
                    total += current
        except Error:
            raise
        if executed == 0:
            with self._lock:
                self._ensure_open_locked()
                self._reset_result_locked()
                self._executing = False
            return self
        with self._lock:
            if self._closed or self._connection.closed:
                return self
            self._rowcount = total
        return self

    def _ensure_result_locked(self) -> pa.Table:
        self._ensure_open_locked()
        if self._table is None:
            raise client_error(
                ProgrammingError,
                "No result set is available. Execute a query first.",
            )
        return self._table

    def _next_page_locked(self) -> pa.Table | None:
        table = self._ensure_result_locked()
        if self._pages is None:
            raise client_error(ProgrammingError, "Use execute_batches first.")
        self._table = pa.Table.from_batches([], schema=table.schema)
        if table.num_rows:
            return table
        try:
            return next(self._pages, None)
        except Exception:
            self._table = None
            self._pages = None
            raise

    def _stream_rows(self) -> Iterator[tuple[Any, ...]]:
        while (page := self._next_page_locked()) is not None:
            yield from _arrow.iter_table_rows(page)
            del page

    def _rows_locked(self) -> Any:
        table = self._ensure_result_locked()
        if self._mode == "batches":
            raise client_error(ProgrammingError, "Cannot mix batch and row fetches.")
        if self._row_iter is None:
            self._mode = "rows"
            self._row_iter = self._stream_rows() if self._pages is not None else _arrow.iter_table_rows(table)
        return self._row_iter

    def fetch_arrow_batches(self) -> Iterator[pa.RecordBatch]:
        """Consume a paged result once. Closing or reusing the cursor invalidates it."""
        with self._lock:
            self._ensure_result_locked()
            if self._pages is None or self._mode is not None:
                raise client_error(ProgrammingError, "Expected a fresh execute_batches result.")
            self._mode = "batches"
            return self._batches(self._client_request_id)

    def fetch_pandas_batches(self) -> Iterator[Any]:
        """Yield Arrow-backed pandas frames without converting decimals to float."""
        import pandas as pd

        return map(lambda batch: batch.to_pandas(types_mapper=pd.ArrowDtype), self.fetch_arrow_batches())

    def fetch_polars_batches(self) -> Iterator[Any]:
        """Yield Polars frames and retain the UTC/offset pair for zoned values."""
        import polars as pl

        return map(lambda batch: pl.from_arrow(_arrow.polars_batch(batch), rechunk=False), self.fetch_arrow_batches())

    def _batches(self, request: str | None) -> Iterator[pa.RecordBatch]:
        while True:
            with self._lock:
                self._ensure_open_locked()
                if self._client_request_id != request:
                    raise client_error(ProgrammingError, "Result was replaced.")
                page = self._next_page_locked()
            if page is None:
                return
            for batch in page.to_batches():
                with self._lock:
                    self._ensure_open_locked()
                    if self._client_request_id != request:
                        raise client_error(ProgrammingError, "Result was replaced.")
                yield batch
                del batch
            del page

    def fetchone(self) -> tuple[Any, ...] | None:
        with self._lock:
            rows = self._rows_locked()
            try:
                return next(rows)
            except StopIteration:
                return None

    def fetchmany(self, size: int | None = None) -> list[tuple[Any, ...]]:
        with self._lock:
            if size is None:
                size = self.arraysize
            if isinstance(size, bool) or not isinstance(size, int):
                raise client_error(ProgrammingError, "fetchmany size must be an integer.")
            if size < 0:
                raise client_error(ProgrammingError, "fetchmany size must be non-negative.")
            if size == 0:
                self._ensure_result_locked()
                return []
            rows = self._rows_locked()
            result: list[tuple[Any, ...]] = []
            for _ in range(size):
                try:
                    result.append(next(rows))
                except StopIteration:
                    break
            return result

    def fetchall(self) -> list[tuple[Any, ...]]:
        with self._lock:
            rows = self._rows_locked()
            return list(rows)

    def fetch_arrow_table(self) -> pa.Table:
        with self._lock:
            table = self._ensure_result_locked()
            if self._pages is not None:
                raise client_error(ProgrammingError, "Use fetch_arrow_batches for paged results.")
            return table

    def fetch_arrow_all(self) -> pa.Table:
        """Alias for :meth:`fetch_arrow_table`."""
        return self.fetch_arrow_table()

    def cancel(self) -> bool:
        with self._lock:
            self._ensure_open_locked()
            known = self._query_id
            executing = self._executing
            client_request_id = self._client_request_id
        if known is not None:
            target: str | None = known
        elif executing and client_request_id is not None:
            target = self._connection._discover_active_query(self, client_request_id)
        else:
            return False
        if target is None:
            return False
        with self._lock:
            self._ensure_open_locked()
            if client_request_id is not None and self._client_request_id != client_request_id:
                raise client_error(
                    OperationalError,
                    "The statement changed while waiting to cancel.",
                    code="CANCEL_TARGET_CHANGED",
                )
            if self._query_id is None:
                self._query_id = target
        return self._connection._cancel_query_id(target)

    def close(self) -> None:
        with self._lock:
            if self._closed:
                return
            self._closed = True
            self._table = None
            self._pages = None
            self._description = None
            self._row_iter = None
            self._rowcount = -1

    def __enter__(self) -> "Cursor":
        self._ensure_open()
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        self.close()

    def __iter__(self) -> "Cursor":
        self._ensure_open()
        return self

    def __next__(self) -> tuple[Any, ...]:
        row = self.fetchone()
        if row is None:
            raise StopIteration
        return row

    def setinputsizes(self, sizes: Any) -> None:
        return None

    def setoutputsizes(self, size: Any, column: Any = None) -> None:
        return None


def connect(
    url: str,
    token: str | None = None,
    *,
    pat: str | None = None,
    scope: str | Iterable[str] | None = "sql:read",
    show: Callable[[str], Any] | None = None,
    sleep: Callable[[float], Any] | None = None,
    timeout: float = 300.0,
    page_size: int | None = None,
    warehouse_id: str | None = None,
    cancel_timeout: float = 10.0,
    login_timeout: float = 30.0,
    path_prefix: str = "",
) -> Connection:
    """Connect to a ShirokumaLH origin using a PAT/session bearer token.

    If ``token`` (and ``pat``) is omitted, the RFC 8628 device login flow runs
    interactively and its issued token is used for this connection.
    """
    origin = normalize_origin(url)
    if pat is not None:
        if token is not None:
            raise client_error(InterfaceError, "Specify either token or pat, not both.")
        token = pat
    if token is None:
        token = _login(origin, scope=scope, show=show, sleep=sleep, timeout=login_timeout, path_prefix=path_prefix)
    return Connection(
        origin,
        token,
        timeout=timeout,
        page_size=page_size,
        warehouse_id=warehouse_id,
        cancel_timeout=cancel_timeout,
        path_prefix=path_prefix,
    )
