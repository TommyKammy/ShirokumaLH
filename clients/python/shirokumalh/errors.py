"""DB-API 2.0 exception hierarchy and error response mapping.

Every error raised by the client carries ``query_id`` when the server supplied
one (in the JSON body or in the ``x-shirokuma-query-id`` response header).
"""

from __future__ import annotations

import json
from collections.abc import Mapping
from typing import Any


class Warning(Exception):
    """DB-API warning."""


class Error(Exception):
    """Base class for all client errors."""

    def __init__(
        self,
        message: str = "",
        *,
        code: str | None = None,
        sqlstate: str | None = None,
        query_id: str | None = None,
        status: int | None = None,
    ) -> None:
        self.message = "" if message is None else str(message)
        super().__init__(self.message)
        self.code = code
        self.sqlstate = sqlstate
        self.query_id = query_id
        self.status = status

    @property
    def queryId(self) -> str | None:
        """CamelCase alias for :attr:`query_id`."""
        return self.query_id

    @property
    def status_code(self) -> int | None:
        """Alias for :attr:`status` (the HTTP status code, when known)."""
        return self.status

    @property
    def http_status(self) -> int | None:
        """Alias for :attr:`status` (the HTTP status code, when known)."""
        return self.status


class InterfaceError(Error):
    """Error related to the database interface rather than the database."""


class DatabaseError(Error):
    """Error related to the database."""


class DataError(DatabaseError):
    """Error due to problems with processed data."""


class OperationalError(DatabaseError):
    """Error related to the database's operation or connectivity."""


class IntegrityError(DatabaseError):
    """Error when relational integrity is affected."""


class InternalError(DatabaseError):
    """Error when the database encounters an internal error."""


class ProgrammingError(DatabaseError):
    """Error due to programming errors, SQL errors, or authorization failures."""


class NotSupportedError(DatabaseError):
    """Error when an unsupported method or API is used."""


_BY_CODE: dict[str, type[Error]] = {
    "SYNTAX_ERROR": ProgrammingError,
    "OBJECT_NOT_FOUND": ProgrammingError,
    "OBJECT_ALREADY_EXISTS": IntegrityError,
    "INSUFFICIENT_PRIVILEGES": ProgrammingError,
    "NO_CURRENT_DATABASE": ProgrammingError,
    "NO_CURRENT_SCHEMA": ProgrammingError,
    "NO_CURRENT_WAREHOUSE": ProgrammingError,
    "WAREHOUSE_SUSPENDED": OperationalError,
    "WAREHOUSE_SIZE_NOT_AVAILABLE": NotSupportedError,
    "STATEMENT_TIMEOUT": OperationalError,
    "QUEUE_TIMEOUT": OperationalError,
    "QUERY_CANCELLED": OperationalError,
    "QUERY_CANCELED": OperationalError,
    "TIME_TRAVEL_DATA_NOT_AVAILABLE": OperationalError,
    "NUMERIC_VALUE_OUT_OF_RANGE": DataError,
    "INVALID_VALUE_FOR_TYPE": DataError,
    "POLICY_VIOLATION": DatabaseError,
    "COMMIT_CONFLICT": IntegrityError,
    "OPERATION_ID_CONFLICT": IntegrityError,
    "OPERATION_OUTCOME_UNKNOWN": OperationalError,
    "OPERATION_ID_EXPIRED": ProgrammingError,
    "OPERATION_ID_CLOCK_SKEW": ProgrammingError,
    "FEATURE_NOT_SUPPORTED": NotSupportedError,
    "CATALOG_VERSION_CHANGED": OperationalError,
    "INVALID_PRIVILEGE": ProgrammingError,
    "ROLE_GRANT_CYCLE": ProgrammingError,
    "DEPENDENT_GRANTS_EXIST": IntegrityError,
    "CURRENT_GRANTS_EXIST": IntegrityError,
    "LAST_ACCOUNTADMIN": ProgrammingError,
    "SYSTEM_OBJECT_PROTECTED": ProgrammingError,
    "OBJECT_HAS_DEPENDENTS": IntegrityError,
    "INVALID_STATE": OperationalError,
    "INVALID_PARAMETER_VALUE": ProgrammingError,
    "SEQUENCE_EXHAUSTED": OperationalError,
    "REGISTRATION_LIMIT_REACHED": OperationalError,
    "AUTHORIZATION_UNAVAILABLE": OperationalError,
    "RESOURCE_LIMIT_EXCEEDED": OperationalError,
    "INTERNAL_ERROR": InternalError,
    "AI_UNAVAILABLE": OperationalError,
    "AI_DATA_SCOPE_VIOLATION": ProgrammingError,
    "AI_RESPONSE_INVALID": InternalError,
    "VECTOR_DIMENSION_MISMATCH": DataError,
    "ACCESS_DENIED": OperationalError,
    "INVALID_TOKEN": OperationalError,
    "INVALID_GRANT": OperationalError,
    "EXPIRED_TOKEN": OperationalError,
    "SLOW_DOWN": OperationalError,
    "INVALID_RESPONSE": OperationalError,
    "INCOMPLETE_RESULT": OperationalError,
    "NETWORK_ERROR": OperationalError,
    "TIMEOUT": OperationalError,
    "SESSION_EXPIRED": OperationalError,
    "HTTP_ERROR": OperationalError,
}


def error_class(status: int | None, code: str | None) -> type[Error]:
    """Choose a DB-API exception class for an HTTP status and error code."""
    if status == 401:
        return OperationalError
    if code is not None:
        explicit = _BY_CODE.get(code.upper())
        if explicit is not None:
            return explicit
    if status == 403:
        return ProgrammingError
    if status in (400, 404, 405, 409, 412, 422):
        return ProgrammingError
    if status == 429:
        return OperationalError
    if status == 501:
        return NotSupportedError
    if status is not None and 500 <= status < 600:
        return InternalError if status == 500 else OperationalError
    return DatabaseError


def _decode_body(body: Any) -> dict[str, Any] | str | None:
    if isinstance(body, Mapping):
        return dict(body)
    if isinstance(body, (bytes, bytearray)):
        raw = bytes(body)
        if not raw:
            return None
        try:
            parsed = json.loads(raw.decode("utf-8"))
            if isinstance(parsed, dict):
                return parsed
        except (UnicodeDecodeError, ValueError):
            pass
        try:
            text = raw.decode("utf-8", errors="replace").strip()
        except Exception:
            return None
        return text[:1024] if text else None
    if isinstance(body, str):
        text = body.strip()
        if not text:
            return None
        try:
            parsed = json.loads(text)
            if isinstance(parsed, dict):
                return parsed
        except ValueError:
            pass
        return text[:1024]
    return None


def _query_id_from_headers(headers: Mapping[str, str] | None) -> str | None:
    if not headers:
        return None
    value = headers.get("x-shirokuma-query-id")
    if isinstance(value, str) and value:
        return value
    return None


def make_error(
    status: int | None,
    headers: Mapping[str, str] | None,
    body: Any,
    *,
    fallback_query_id: str | None = None,
    default_code: str | None = None,
) -> Error:
    """Build an Error from an HTTP error response without leaking secrets."""
    decoded = _decode_body(body)
    payload: dict[str, Any] = decoded if isinstance(decoded, dict) else {}
    text = decoded if isinstance(decoded, str) else None

    raw_code = payload.get("code")
    if not isinstance(raw_code, str) or not raw_code:
        raw_code = payload.get("error")
    if not isinstance(raw_code, str) or not raw_code:
        raw_code = default_code
    if not isinstance(raw_code, str) or not raw_code:
        raw_code = f"HTTP_{status}" if status is not None else "HTTP_ERROR"
    code = raw_code[:128]

    message: str | None = None
    for key in ("message", "error_description", "error"):
        value = payload.get(key)
        if isinstance(value, str) and value:
            message = value
            break
    if message is None and text:
        message = text
    if message is None:
        message = f"HTTP {status}" if status is not None else "Request failed."
    message = message[:2048]

    sqlstate = payload.get("sqlstate")
    if not isinstance(sqlstate, str) or not sqlstate:
        sqlstate = None

    query_id: str | None = None
    body_qid = payload.get("query_id")
    if isinstance(body_qid, str) and body_qid:
        query_id = body_qid
    if query_id is None:
        query_id = _query_id_from_headers(headers)
    if query_id is None:
        query_id = fallback_query_id

    cls = error_class(status, code)
    return cls(
        message,
        code=code,
        sqlstate=sqlstate,
        query_id=query_id,
        status=status,
    )


def client_error(
    cls: type[Error],
    message: str,
    *,
    code: str | None = None,
    query_id: str | None = None,
    sqlstate: str | None = None,
    status: int | None = None,
) -> Error:
    """Construct a local client-side error."""
    return cls(
        message,
        code=code,
        sqlstate=sqlstate,
        query_id=query_id,
        status=status,
    )
