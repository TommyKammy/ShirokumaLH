"""PEP 249 DB-API 2.0 adapter over the ``shirokumalh`` Python client contract.

Only the documented Python client surface is used:
``connect(url, token=...)``, ``conn.cursor()``, ``cursor.execute(sql)`` (returns
a cursor), ``cursor.fetch_arrow_table()`` (returns ``pyarrow.Table``),
``cursor.cancel()``, ``cursor.query_id`` and ``conn.close()``.

The adapter does not print or log credentials.  Tokens are resolved from the
process environment by default so SQLAlchemy URIs and Superset metadata remain
free of secrets.
"""

from __future__ import annotations

import datetime as _datetime
import decimal as _decimal
import importlib
import math
import os
import re
from typing import Any, Iterable, Iterator, Sequence
from urllib.parse import urlparse

import pyarrow as _pa

apilevel = "2.0"
threadsafety = 1
paramstyle = "qmark"

DEFAULT_TOKEN_ENV = "LH_PAT"
DEFAULT_TOKEN_ENV_FALLBACKS = (DEFAULT_TOKEN_ENV, "SHIROKUMA_PAT")


# ---------------------------------------------------------------------------
# PEP 249 exception hierarchy
# ---------------------------------------------------------------------------
class Warning(Exception):  # noqa: A001 - PEP 249 name
    pass


class Error(Exception):
    pass


class InterfaceError(Error):
    pass


class DatabaseError(Error):
    pass


class DataError(DatabaseError):
    pass


class OperationalError(DatabaseError):
    pass


class IntegrityError(DatabaseError):
    pass


class InternalError(DatabaseError):
    pass


class ProgrammingError(DatabaseError):
    pass


class NotSupportedError(DatabaseError):
    pass


def _redact(text: str, secrets: Iterable[str | None]) -> str:
    redacted = str(text)
    for secret in secrets:
        if secret:
            redacted = redacted.replace(secret, "[REDACTED]")
    return redacted


def _error_attr(exc: BaseException, name: str) -> Any:
    return getattr(exc, name, None)


def _as_dbapi_error(exc: BaseException, secrets: Iterable[str | None]) -> DatabaseError:
    if isinstance(exc, Error):
        return exc
    message = _redact(str(exc) or exc.__class__.__name__, secrets)
    code = _error_attr(exc, "code")
    sqlstate = _error_attr(exc, "sqlstate")
    status = _error_attr(exc, "status")
    query_id = _error_attr(exc, "query_id")
    text = message
    details: list[str] = []
    if isinstance(code, str) and code:
        details.append(f"code={code}")
    if isinstance(sqlstate, str) and sqlstate:
        details.append(f"sqlstate={sqlstate}")
    if isinstance(status, int):
        details.append(f"http_status={status}")
    if isinstance(query_id, str) and query_id:
        details.append(f"query_id={query_id}")
    if details:
        text = f"{message} ({', '.join(details)})"
    if status == 401 or code in {"INSUFFICIENT_PRIVILEGES", "AUTHORIZATION_UNAVAILABLE"}:
        err: DatabaseError = OperationalError(text)
    elif code in {"OBJECT_NOT_FOUND", "SYNTAX_ERROR", "INVALID_PARAMETER_VALUE", "FEATURE_NOT_SUPPORTED"}:
        err = ProgrammingError(text)
    elif code in {"WAREHOUSE_SUSPENDED", "STATEMENT_TIMEOUT", "QUEUE_TIMEOUT", "QUERY_CANCELLED"}:
        err = OperationalError(text)
    elif code in {"RESOURCE_LIMIT_EXCEEDED", "INTERNAL_ERROR"} or (isinstance(status, int) and status >= 500):
        err = OperationalError(text)
    elif code and isinstance(code, str):
        err = DatabaseError(text)
    else:
        err = DatabaseError(text)
    # Preserve machine-readable fields for dialect/application handling.
    for attr, value in (
        ("code", code),
        ("sqlstate", sqlstate),
        ("status", status),
        ("query_id", query_id),
    ):
        if value is not None:
            try:
                setattr(err, attr, value)
            except Exception:  # pragma: no cover - defensive for exotic exceptions
                pass
    return err


def _base_url(host: str, port: int | None, protocol: str, path: str) -> str:
    if protocol not in ("http", "https"):
        raise InterfaceError("protocol must be http or https")
    if not host or any(ch in host for ch in "/@?#"):
        raise InterfaceError("host must be a plain host name or IP address")
    netloc = host
    if ":" in host and not host.startswith("["):
        netloc = f"[{host}]"
    if port is not None:
        if not isinstance(port, int) or not (0 < port < 65536):
            raise InterfaceError("port is out of range")
        netloc = f"{netloc}:{port}"
    prefix = path or ""
    if prefix:
        if not prefix.startswith("/"):
            prefix = "/" + prefix
        prefix = prefix.rstrip("/")
        # A prefix is configuration, not a secret; keep it URL-safe and simple.
        parsed = urlparse(prefix)
        if parsed.scheme or parsed.netloc or parsed.query or parsed.fragment or parsed.params:
            raise InterfaceError("path must be a plain URL path prefix")
    return f"{protocol}://{netloc}{prefix}"


def _resolve_token(token: str | None, token_env: str | None, base_url: str) -> str:
    if token is not None:
        if not isinstance(token, str) or not token:
            raise InterfaceError("token must be a non-empty string")
        return token
    candidates: list[str] = []
    if token_env:
        candidates.append(token_env)
    else:
        candidates.extend(DEFAULT_TOKEN_ENV_FALLBACKS)
    for name in candidates:
        value = os.environ.get(name)
        if value:
            return value
    # Error text deliberately names only the env var, never any secret value.
    env_name = candidates[0] if candidates else DEFAULT_TOKEN_ENV
    raise OperationalError(
        f"No ShirokumaLH PAT is available in environment variable {env_name}. "
        "Set it in the child process environment; do not put it in a URI."
    )


def connect(
    *,
    host: str,
    port: int | None = None,
    catalog: str | None = None,
    schema: str | None = None,
    protocol: str = "http",
    path: str = "",
    token: str | None = None,
    token_env: str | None = DEFAULT_TOKEN_ENV,
    client_module: str = "shirokumalh",
) -> "Connection":
    """Connect through the ``shirokumalh`` Python client contract."""
    base_url = _base_url(host, port, protocol, path)
    pat = _resolve_token(token, token_env, base_url)
    try:
        module = importlib.import_module(client_module)
    except Exception as exc:
        raise OperationalError(
            f"Python client module {client_module!r} is not importable: {_redact(str(exc), [pat])}"
        ) from exc
    connect_fn = getattr(module, "connect", None)
    if not callable(connect_fn):
        raise InterfaceError(f"{client_module}.connect is not callable")
    try:
        prefix = urlparse(base_url).path
        if prefix:
            client_conn = connect_fn(base_url.removesuffix(prefix), token=pat, path_prefix=prefix)
        else:
            client_conn = connect_fn(base_url, token=pat)
    except BaseException as exc:
        raise _as_dbapi_error(exc, [pat]) from None
    return Connection(
        client_conn,
        base_url=base_url,
        catalog=catalog or None,
        schema=schema or None,
        secrets=(pat,),
    )


class Connection:
    """DB-API connection wrapping one ``shirokumalh`` connection."""

    def __init__(
        self,
        client_connection: Any,
        *,
        base_url: str,
        catalog: str | None,
        schema: str | None,
        secrets: Sequence[str],
    ) -> None:
        self._client = client_connection
        self._base_url = base_url
        self.catalog = catalog
        self.schema = schema
        self._secrets = tuple(s for s in secrets if s)
        self.closed = False
        self._last_cursor: Cursor | None = None

    def __repr__(self) -> str:  # Never include tokens or URL credentials.
        return (
            f"<shirokumalh_bi.Connection catalog={self.catalog!r} "
            f"schema={self.schema!r} closed={self.closed}>"
        )

    def cursor(self) -> "Cursor":
        if self.closed:
            raise InterfaceError("connection is closed")
        cursor = Cursor(self)
        self._last_cursor = cursor
        return cursor

    def close(self) -> None:
        if self.closed:
            return
        self.closed = True
        try:
            close = getattr(self._client, "close", None)
            if callable(close):
                close()
        except BaseException as exc:
            raise _as_dbapi_error(exc, self._secrets) from None

    def commit(self) -> None:
        # ShirokumaLH statements autocommit; multi-statement transactions are
        # not supported by the service.
        if self.closed:
            raise InterfaceError("connection is closed")

    def rollback(self) -> None:
        if self.closed:
            raise InterfaceError("connection is closed")

    def cancel(self) -> None:
        if self._last_cursor is not None:
            self._last_cursor.cancel()


# ---------------------------------------------------------------------------
# Arrow -> DB-API description / rows
# ---------------------------------------------------------------------------
def _offset_pair(dtype: Any) -> bool:
    return (
        _pa.types.is_struct(dtype)
        and dtype.num_fields == 2
        and dtype[0].name == "__lh_utc_us"
        and dtype[0].type in (_pa.timestamp("us", tz="UTC"), _pa.timestamp("us", tz="+00:00"))
        and dtype[1].name == "__lh_offset_minutes"
        and dtype[1].type in (_pa.int16(), _pa.int32())
    )


def _arrow_type_name(dtype: Any) -> str:
    if _pa.types.is_dictionary(dtype):
        return _arrow_type_name(dtype.value_type)
    if _pa.types.is_boolean(dtype):
        return "BOOLEAN"
    if _pa.types.is_int8(dtype) or _pa.types.is_int16(dtype) or _pa.types.is_int32(dtype):
        return "INT"
    if _pa.types.is_int64(dtype) or _pa.types.is_uint64(dtype):
        return "BIGINT"
    if (
        _pa.types.is_uint8(dtype)
        or _pa.types.is_uint16(dtype)
        or _pa.types.is_uint32(dtype)
    ):
        return "INT"
    if _pa.types.is_floating(dtype):
        return "DOUBLE"
    if _pa.types.is_decimal(dtype):
        return f"NUMERIC({dtype.precision}, {dtype.scale})"
    if _pa.types.is_string(dtype) or _pa.types.is_large_string(dtype) or _pa.types.is_string_view(dtype):
        return "VARCHAR"
    if (
        _pa.types.is_binary(dtype)
        or _pa.types.is_large_binary(dtype)
        or _pa.types.is_fixed_size_binary(dtype)
        or _pa.types.is_binary_view(dtype)
    ):
        return "BINARY"
    if _pa.types.is_date(dtype):
        return "DATE"
    if _pa.types.is_time(dtype):
        return "TIME"
    if _offset_pair(dtype):
        return "TIMESTAMP_TZ"
    if _pa.types.is_timestamp(dtype):
        return "TIMESTAMP_TZ" if dtype.tz else "TIMESTAMP_NTZ"
    if _pa.types.is_null(dtype):
        return "NULL"
    if (
        _pa.types.is_list(dtype)
        or _pa.types.is_large_list(dtype)
        or _pa.types.is_fixed_size_list(dtype)
        or _pa.types.is_struct(dtype)
        or _pa.types.is_map(dtype)
    ):
        return "VARIANT"
    return "VARCHAR"


def _description_from_table(table: _pa.Table) -> tuple[tuple[Any, ...], ...] | None:
    if table is None:
        return None
    fields = table.schema
    if len(fields) == 0:
        return None
    return tuple(
        (
            field.name, _arrow_type_name(field.type), None, None,
            field.type.precision if _pa.types.is_decimal(field.type) else None,
            field.type.scale if _pa.types.is_decimal(field.type) else None,
            field.nullable,
        )
        for field in fields
    )


def _offset_decoder(dtype: _pa.DataType):
    """Build a converter only for branches containing offset timestamp pairs."""
    if _offset_pair(dtype):
        return lambda v: None if v is None else v["__lh_utc_us"].astimezone(
            _datetime.timezone(_datetime.timedelta(minutes=v["__lh_offset_minutes"]))
        )
    if _pa.types.is_dictionary(dtype):
        return _offset_decoder(dtype.value_type)
    if _pa.types.is_list(dtype) or _pa.types.is_large_list(dtype) or _pa.types.is_fixed_size_list(dtype):
        child = _offset_decoder(dtype.value_type)
        if child:
            return lambda v: None if v is None else [child(item) for item in v]
    if _pa.types.is_struct(dtype):
        fields = {f.name: decode for f in dtype if (decode := _offset_decoder(f.type))}
        if fields:
            return lambda v: None if v is None else {**v, **{k: fn(v[k]) for k, fn in fields.items()}}
    if _pa.types.is_map(dtype):
        key = _offset_decoder(dtype.key_type)
        item = _offset_decoder(dtype.item_type)
        if key or item:
            return lambda v: None if v is None else [
                (key(k) if key else k, item(x) if item else x) for k, x in v
            ]
    return None


def _rows_from_table(table: _pa.Table) -> list[tuple[Any, ...]]:
    if table is None or table.num_columns == 0:
        return []
    columns = []
    for column in table.columns:
        values = column.to_pylist()
        decode = _offset_decoder(column.type)
        if decode:
            values = [decode(v) for v in values]
        columns.append(values)
    return [tuple(row) for row in zip(*columns)]


# ---------------------------------------------------------------------------
# Minimal literal interpolation for qmark parameters.
# SQLAlchemy compiles Superset queries with literal_binds, but supporting
# simple positional parameters makes ordinary SQLAlchemy Core use safe.
# ---------------------------------------------------------------------------
def _sql_string(value: str) -> str:
    return "'" + value.replace("\\", "\\\\").replace("'", "''") + "'"


def _sql_literal(value: Any) -> str:
    if value is None:
        return "NULL"
    if isinstance(value, bool):
        return "TRUE" if value else "FALSE"
    if isinstance(value, int):
        return str(value)
    if isinstance(value, _decimal.Decimal):
        return format(value, "f")
    if isinstance(value, float):
        if math.isnan(value) or math.isinf(value):
            raise DataError("non-finite float cannot be bound")
        return repr(value)
    if isinstance(value, str):
        return _sql_string(value)
    if isinstance(value, (bytes, bytearray, memoryview)):
        return "TO_BINARY(" + _sql_string(bytes(value).hex()) + ", 'HEX')"
    if isinstance(value, _datetime.datetime):
        return _sql_string(value.isoformat(sep=" "))
    if isinstance(value, _datetime.date):
        return _sql_string(value.isoformat())
    if isinstance(value, _datetime.time):
        return _sql_string(value.isoformat())
    raise DataError(f"unsupported bind parameter type: {type(value).__name__}")


def _bind_qmark(sql: str, parameters: Sequence[Any] | dict[str, Any]) -> str:
    values: Sequence[Any]
    if isinstance(parameters, dict):
        # Named placeholders (:name) are not the dialect's paramstyle; fail
        # clearly instead of silently sending positional values.
        if parameters:
            raise NotSupportedError("named bind parameters are not supported; use positional parameters")
        return sql
    values = list(parameters)
    out: list[str] = []
    value_index = 0
    i = 0
    length = len(sql)
    while i < length:
        ch = sql[i]
        if ch == "'":
            end = i + 1
            while end < length:
                if sql[end] == "'":
                    if end + 1 < length and sql[end + 1] == "'":
                        end += 2
                        continue
                    end += 1
                    break
                end += 1
            out.append(sql[i:end])
            i = end
            continue
        if ch == '"':
            end = i + 1
            while end < length:
                if sql[end] == '"':
                    if end + 1 < length and sql[end + 1] == '"':
                        end += 2
                        continue
                    end += 1
                    break
                end += 1
            out.append(sql[i:end])
            i = end
            continue
        if ch == "-" and i + 1 < length and sql[i + 1] == "-":
            end = sql.find("\n", i + 2)
            end = length if end < 0 else end + 1
            out.append(sql[i:end])
            i = end
            continue
        if ch == "/" and i + 1 < length and sql[i + 1] == "*":
            end = sql.find("*/", i + 2)
            end = length if end < 0 else end + 2
            out.append(sql[i:end])
            i = end
            continue
        if sql.startswith("$$", i):
            end = sql.find("$$", i + 2)
            if end < 0:
                raise ProgrammingError("unterminated $$ string")
            out.append(sql[i:end + 2])
            i = end + 2
            continue
        if ch == "?":
            if value_index >= len(values):
                raise ProgrammingError("not enough bind parameters for ? placeholders")
            out.append(_sql_literal(values[value_index]))
            value_index += 1
            i += 1
            continue
        out.append(ch)
        i += 1
    if value_index != len(values):
        raise ProgrammingError(
            f"too many bind parameters: {len(values)} supplied, {value_index} placeholders"
        )
    return "".join(out)


class Cursor:
    """PEP 249 cursor backed by one Arrow table per executed statement."""

    def __init__(self, connection: Connection) -> None:
        self._connection = connection
        self._wrapped: Any = None
        self._table: _pa.Table | None = None
        self._rows: list[tuple[Any, ...]] = []
        self._position = 0
        self.description: tuple[tuple[Any, ...], ...] | None = None
        self.rowcount = -1
        self.arraysize = 1
        self.query_id: str | None = None
        self.closed = False
        self.sql: str | None = None

    def __repr__(self) -> str:
        return (
            f"<shirokumalh_bi.Cursor query_id={self.query_id!r} "
            f"closed={self.closed} rows={len(self._rows)}>"
        )

    def _check_open(self) -> None:
        if self.closed:
            raise InterfaceError("cursor is closed")
        if self._connection.closed:
            raise InterfaceError("connection is closed")

    def _reset_result(self, sql: str | None) -> None:
        self._close_wrapped()
        self.sql = sql
        self._table = None
        self._rows = []
        self._position = 0
        self.description = None
        self.rowcount = -1
        self.query_id = None

    def execute(
        self,
        operation: str,
        parameters: Sequence[Any] | dict[str, Any] | None = None,
    ) -> "Cursor":
        self._check_open()
        if not isinstance(operation, str) or not operation.strip():
            raise ProgrammingError("SQL statement must be a non-empty string")
        sql = _bind_qmark(operation, parameters) if parameters is not None else operation
        self._reset_result(sql)
        secrets = self._connection._secrets
        try:
            cursor = getattr(self._connection._client, "cursor", None)
            if not callable(cursor):
                raise InterfaceError("Python client connection has no cursor() method")
            self._wrapped = cursor()
            execute = getattr(self._wrapped, "execute", None)
            if not callable(execute):
                raise InterfaceError("Python client cursor has no execute() method")
            returned = execute(sql)
            if returned is not None:
                self._wrapped = returned
            self.query_id = getattr(self._wrapped, "query_id", None)
            fetch_arrow_table = getattr(self._wrapped, "fetch_arrow_table", None)
            if not callable(fetch_arrow_table):
                raise InterfaceError("Python client cursor has no fetch_arrow_table() method")
            table = fetch_arrow_table()
            if table is not None and not isinstance(table, _pa.Table):
                raise InterfaceError(
                    "Python client fetch_arrow_table() must return pyarrow.Table"
                )
            self._table = table
            self.description = _description_from_table(table)
            self._rows = _rows_from_table(table) if table is not None else []
            self.rowcount = len(self._rows) if self.description is not None else 0
        except BaseException as exc:
            raise _as_dbapi_error(exc, secrets) from None
        return self

    def executemany(self, operation: str, seq_of_parameters: Iterable[Any]) -> "Cursor":
        self._check_open()
        self._reset_result(None)
        total = 0
        for parameters in seq_of_parameters:
            self.execute(operation, parameters)
            total += max(self.rowcount, 0)
        self.rowcount = total
        return self

    def fetchone(self) -> tuple[Any, ...] | None:
        self._check_open()
        if self._position >= len(self._rows):
            return None
        row = self._rows[self._position]
        self._position += 1
        return row

    def fetchmany(self, size: int | None = None) -> list[tuple[Any, ...]]:
        self._check_open()
        count = self.arraysize if size is None else size
        if count < 0:
            count = 0
        start = self._position
        end = min(start + count, len(self._rows))
        rows = self._rows[start:end]
        self._position = end
        return rows

    def fetchall(self) -> list[tuple[Any, ...]]:
        self._check_open()
        rows = self._rows[self._position :]
        self._position = len(self._rows)
        return rows

    def __iter__(self) -> Iterator[tuple[Any, ...]]:
        return self

    def __next__(self) -> tuple[Any, ...]:
        row = self.fetchone()
        if row is None:
            raise StopIteration
        return row

    def cancel(self) -> None:
        self._check_open()
        if self._wrapped is None:
            return
        try:
            cancel = getattr(self._wrapped, "cancel", None)
            if callable(cancel):
                cancel()
        except BaseException as exc:
            raise _as_dbapi_error(exc, self._connection._secrets) from None

    def close(self) -> None:
        if self.closed:
            return
        self.closed = True
        self._close_wrapped()

    def _close_wrapped(self) -> None:
        wrapped = self._wrapped
        self._wrapped = None
        if wrapped is None:
            return
        try:
            close = getattr(wrapped, "close", None)
            if callable(close):
                close()
        except BaseException as exc:
            raise _as_dbapi_error(exc, self._connection._secrets) from None

    def setinputsizes(self, sizes: Any) -> None:
        return None

    def setoutputsize(self, size: Any, column: Any = None) -> None:
        return None


__all__ = [
    "apilevel",
    "threadsafety",
    "paramstyle",
    "Warning",
    "Error",
    "InterfaceError",
    "DatabaseError",
    "DataError",
    "OperationalError",
    "IntegrityError",
    "InternalError",
    "ProgrammingError",
    "NotSupportedError",
    "connect",
    "Connection",
    "Cursor",
]
