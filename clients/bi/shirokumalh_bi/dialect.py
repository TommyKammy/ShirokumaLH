"""SQLAlchemy 1.4 dialect for the ShirokumaLH SQL API.

URI form (no credentials in the URI)::

    shirokumalh://HOST[:PORT]/CATALOG/SCHEMA
    shirokumalh://HOST[:PORT]/CATALOG?schema=SCHEMA&protocol=https

The PAT is read from ``LH_PAT`` (or ``SHIROKUMA_PAT``, or the query parameter
``token_env`` naming another environment variable) inside the child process.
The URI is safe to store in Superset's metadata database because it carries no
token, password, or other secret.

Reflection uses ShirokumaLH's control-plane statements (``SHOW DATABASES``,
``SHOW SCHEMAS``, ``SHOW TABLES``, ``SHOW VIEWS``, ``DESCRIBE TABLE``), which
do not start a warehouse.
"""

from __future__ import annotations

import re
from typing import Any
from urllib.parse import unquote

from sqlalchemy import types as sqltypes
from sqlalchemy.engine.default import DefaultDialect
from sqlalchemy.exc import ArgumentError, NoSuchTableError
from sqlalchemy.sql import elements as sql_elements

from . import dbapi

_FORBIDDEN_URI_KEYS = {
    "token",
    "pat",
    "password",
    "passwd",
    "access_token",
    "refresh_token",
    "secret",
    "authorization",
    "bearer",
    "api_key",
    "apikey",
}


def _split_database_value(database: str | None, query: dict[str, Any] | None = None) -> tuple[str | None, str | None]:
    """Split ``CATALOG/SCHEMA`` (from URL path or query overrides)."""
    query = query or {}
    raw = unquote(database or "").strip("/")
    parts = raw.split("/") if raw else []
    if len(parts) > 2:
        raise ArgumentError(
            "ShirokumaLH URI database path must be CATALOG or CATALOG/SCHEMA"
        )
    catalog = parts[0] if len(parts) >= 1 and parts[0] else None
    schema = parts[1] if len(parts) >= 2 and parts[1] else None
    q_catalog = query.get("catalog")
    q_schema = query.get("schema")
    if q_catalog:
        catalog = unquote(str(q_catalog))
    if q_schema:
        schema = unquote(str(q_schema))
    return catalog, schema


def _quote_part(preparer: Any, name: str) -> str:
    return preparer.quote(sql_elements.quoted_name(name, True))


def _qualified(preparer: Any, catalog: str | None, schema: str | None, table: str | None = None) -> str:
    parts: list[str] = []
    if catalog:
        parts.append(_quote_part(preparer, catalog))
    if schema:
        parts.append(_quote_part(preparer, schema))
    if table is not None:
        parts.append(_quote_part(preparer, table))
    return ".".join(parts)


def _error_code(exc: BaseException) -> str | None:
    orig = getattr(exc, "orig", None)
    if orig is not None:
        code = getattr(orig, "code", None)
        if isinstance(code, str):
            return code
    code = getattr(exc, "code", None)
    return code if isinstance(code, str) and not code.isdigit() and not code.startswith("f") else None


_NUMBER_RE = re.compile(r"^\s*NUMBER\s*(?:\(\s*(\d+)\s*(?:,\s*(-?\d+)\s*)?\))?", re.I)
_DECIMAL_RE = re.compile(r"^\s*(?:DECIMAL|DEC|NUMERIC)\s*(?:\(\s*(\d+)\s*(?:,\s*(-?\d+)\s*)?\))?", re.I)
_STRING_RE = re.compile(r"^\s*(?:VARCHAR|STRING|TEXT|CHAR|CHARACTER)(?:\((\d+)\))?", re.I)
_INT_RE = re.compile(r"^\s*(BIGINT|INTEGER|INT|SMALLINT|TINYINT|BYTEINT)\b", re.I)
_FLOAT_RE = re.compile(r"^\s*(?:FLOAT\d*|DOUBLE(?:\s+PRECISION)?|REAL)\b", re.I)
_TIMESTAMP_RE = re.compile(r"^\s*TIMESTAMP(?:_(NTZ|LTZ|TZ))?\b", re.I)


def _parse_logical_type(type_name: Any) -> sqltypes.TypeEngine:
    text = str(type_name or "").strip()
    if not text:
        return sqltypes.NullType()
    m = _NUMBER_RE.match(text)
    if m:
        precision = int(m.group(1)) if m.group(1) else 38
        scale = int(m.group(2)) if m.group(2) is not None else 0
        return sqltypes.NUMERIC(precision=precision, scale=scale)
    m = _DECIMAL_RE.match(text)
    if m:
        precision = int(m.group(1)) if m.group(1) else 38
        scale = int(m.group(2)) if m.group(2) is not None else 0
        return sqltypes.NUMERIC(precision=precision, scale=scale)
    m = _STRING_RE.match(text)
    if m:
        length = int(m.group(1)) if m.group(1) else None
        return sqltypes.String(length=length)
    m = _INT_RE.match(text)
    if m:
        kind = m.group(1).upper()
        if kind == "BIGINT":
            return sqltypes.BigInteger()
        if kind in ("SMALLINT", "TINYINT", "BYTEINT"):
            return sqltypes.SmallInteger()
        return sqltypes.Integer()
    if _FLOAT_RE.match(text):
        return sqltypes.Float()
    m = _TIMESTAMP_RE.match(text)
    if m:
        zone = (m.group(1) or "").upper()
        return sqltypes.TIMESTAMP(timezone=zone in ("TZ", "LTZ"))
    upper = text.upper()
    if upper.startswith("BOOLEAN"):
        return sqltypes.Boolean()
    if upper.startswith("DATE"):
        return sqltypes.Date()
    if upper.startswith("TIME"):
        return sqltypes.Time()
    if upper.startswith("BINARY") or upper.startswith("VARBINARY"):
        return sqltypes.LargeBinary()
    if upper.startswith(("VARIANT", "OBJECT", "ARRAY", "VECTOR")):
        return sqltypes.String()
    if upper.startswith("VARCHAR"):
        return sqltypes.String()
    return sqltypes.NullType()


def _bool_yes(value: Any) -> bool:
    if isinstance(value, bool):
        return value
    if value is None:
        return True
    return str(value).strip().upper() in {"Y", "YES", "TRUE", "1"}


class ShirokumaDialect(DefaultDialect):
    name = "shirokumalh"
    driver = "pat"
    default_paramstyle = "qmark"
    supports_statement_cache = False
    supports_alter = False
    supports_sequences = False
    supports_native_boolean = True
    supports_sane_rowcount = False
    supports_sane_multi_rowcount = False
    supports_default_values = False
    supports_empty_insert = False
    supports_comments = False
    supports_schemas = True
    postfetch_lastrowid = False
    returns_unicode_strings = True
    description_encoding = None
    max_identifier_length = 256

    @classmethod
    def dbapi(cls):  # type: ignore[override]
        return dbapi

    def create_connect_args(self, url: Any) -> tuple[list[Any], dict[str, Any]]:
        if url.username is not None or url.password is not None:
            raise ArgumentError(
                "ShirokumaLH URI must not contain a username or password; "
                "supply the PAT through the child environment (LH_PAT)."
            )
        query = {str(k): v for k, v in dict(url.query).items()}
        for key in query:
            if key.lower() in _FORBIDDEN_URI_KEYS:
                raise ArgumentError(
                    "ShirokumaLH URI must not contain credentials or token parameters; "
                    "supply the PAT through the child environment (LH_PAT)."
                )
        if not url.host:
            raise ArgumentError("ShirokumaLH URI requires a host")
        catalog, schema = _split_database_value(url.database, query)
        protocol = str(query.get("protocol") or query.get("scheme") or "").lower()
        if not protocol:
            protocol = "https" if url.port == 443 else "http"
        if protocol not in ("http", "https"):
            raise ArgumentError("ShirokumaLH URI protocol must be http or https")
        path = str(query.get("path") or "")
        token_env = str(query.get("token_env") or dbapi.DEFAULT_TOKEN_ENV)
        opts: dict[str, Any] = {
            "host": url.host,
            "port": url.port,
            "catalog": catalog,
            "schema": schema,
            "protocol": protocol,
            "path": path,
            "token_env": token_env,
        }
        return [], opts

    def initialize(self, connection: Any) -> None:
        url = connection.engine.url
        query = {str(k): v for k, v in dict(url.query).items()}
        catalog, schema = _split_database_value(url.database, query)
        self.default_schema_name = schema
        self.server_version_info = None
        self.default_isolation_level = None
        self._catalog = catalog

    def _catalog_schema(self, connection: Any, schema: str | None = None) -> tuple[str | None, str | None]:
        url = connection.engine.url
        query = {str(k): v for k, v in dict(url.query).items()}
        catalog, default_schema = _split_database_value(url.database, query)
        actual_schema = schema or default_schema
        if actual_schema and "." in actual_schema:
            parts = actual_schema.split(".", 1)
            if parts[0]:
                catalog = parts[0]
            actual_schema = parts[1] or None
        return catalog, actual_schema

    def _control_rows(self, connection: Any, sql: str) -> list[dict[str, Any]]:
        result = connection.exec_driver_sql(sql)
        try:
            keys = [str(k).lower() for k in result.keys()]
            rows = result.fetchall()
            return [dict(zip(keys, tuple(row))) for row in rows]
        finally:
            result.close()

    def _show(self, connection: Any, sql: str) -> list[dict[str, Any]]:
        try:
            return self._control_rows(connection, sql)
        except Exception as exc:
            code = _error_code(exc)
            if code == "OBJECT_NOT_FOUND":
                raise NoSuchTableError(sql) from exc
            raise

    def do_ping(self, dbapi_connection: Any) -> bool:
        cursor = dbapi_connection.cursor()
        try:
            cursor.execute("SELECT 1")
            cursor.fetchall()
            return True
        finally:
            cursor.close()

    def do_rollback(self, dbapi_connection: Any) -> None:
        return None

    def do_commit(self, dbapi_connection: Any) -> None:
        return None

    def has_table(self, connection: Any, table_name: str, schema: str | None = None, **kw: Any) -> bool:
        catalog, actual_schema = self._catalog_schema(connection, schema)
        if not actual_schema:
            return False
        try:
            self._describe(connection, table_name, schema)
            return True
        except NoSuchTableError:
            return False

    def get_schema_names(self, connection: Any, **kw: Any) -> list[str]:
        catalog, _ = self._catalog_schema(connection)
        if catalog:
            rows = self._show(
                connection,
                f"SHOW SCHEMAS IN DATABASE {_qualified(self.identifier_preparer, None, catalog)}",
            )
        else:
            rows = self._show(connection, "SHOW SCHEMAS IN ACCOUNT")
        return [str(row["name"]) for row in rows if row.get("name") is not None]

    def get_table_names(self, connection: Any, schema: str | None = None, **kw: Any) -> list[str]:
        catalog, actual_schema = self._catalog_schema(connection, schema)
        ip = self.identifier_preparer
        if actual_schema:
            target = _qualified(ip, catalog, actual_schema)
            rows = self._show(connection, f"SHOW TABLES IN SCHEMA {target}")
        else:
            rows = self._show(connection, "SHOW TABLES IN ACCOUNT")
        names: list[str] = []
        for row in rows:
            name = row.get("name")
            if name is None:
                continue
            if not actual_schema and row.get("schema_name") and catalog:
                # Keep only rows whose database matches when we had to scan account-wide.
                row_db = row.get("database_name")
                if row_db and str(row_db).upper() != catalog.upper():
                    continue
            names.append(str(name))
        return names

    def get_view_names(self, connection: Any, schema: str | None = None, **kw: Any) -> list[str]:
        catalog, actual_schema = self._catalog_schema(connection, schema)
        ip = self.identifier_preparer
        if actual_schema:
            target = _qualified(ip, catalog, actual_schema)
            rows = self._show(connection, f"SHOW VIEWS IN SCHEMA {target}")
        else:
            rows = self._show(connection, "SHOW VIEWS IN ACCOUNT")
        return [str(row["name"]) for row in rows if row.get("name") is not None]

    def _describe(self, connection: Any, table_name: str, schema: str | None) -> list[dict[str, Any]]:
        catalog, actual_schema = self._catalog_schema(connection, schema)
        qualified = _qualified(self.identifier_preparer, catalog, actual_schema, table_name)
        for kind in ("TABLE", "VIEW"):
            try:
                return self._control_rows(connection, f"DESCRIBE {kind} {qualified}")
            except Exception as exc:
                if _error_code(exc) != "OBJECT_NOT_FOUND":
                    raise
                if kind == "VIEW":
                    raise NoSuchTableError(qualified) from exc
        raise NoSuchTableError(qualified)

    def get_columns(self, connection: Any, table_name: str, schema: str | None = None, **kw: Any) -> list[dict[str, Any]]:
        rows = self._describe(connection, table_name, schema)
        columns: list[dict[str, Any]] = []
        for row in rows:
            name = row.get("name")
            if name is None:
                continue
            type_name = row.get("type")
            column: dict[str, Any] = {
                "name": str(name),
                "type": _parse_logical_type(type_name),
                "nullable": _bool_yes(row.get("null?")),
                "default": row.get("default"),
                "autoincrement": False,
            }
            if type_name:
                column["info"] = {"shirokumalh_type": str(type_name)}
            comment = row.get("comment")
            if comment is not None:
                column["comment"] = comment
            columns.append(column)
        return columns

    def get_pk_constraint(self, connection: Any, table_name: str, schema: str | None = None, **kw: Any) -> dict[str, Any]:
        rows = self._describe(connection, table_name, schema)
        cols = [
            str(row["name"])
            for row in rows
            if row.get("name") is not None and str(row.get("primary key") or "").upper() == "Y"
        ]
        return {"constrained_columns": cols, "name": None}

    def get_unique_constraints(self, connection: Any, table_name: str, schema: str | None = None, **kw: Any) -> list[dict[str, Any]]:
        return []

    def get_foreign_keys(self, connection: Any, table_name: str, schema: str | None = None, **kw: Any) -> list[dict[str, Any]]:
        return []

    def get_indexes(self, connection: Any, table_name: str, schema: str | None = None, **kw: Any) -> list[dict[str, Any]]:
        return []

    def get_check_constraints(self, connection: Any, table_name: str, schema: str | None = None, **kw: Any) -> list[dict[str, Any]]:
        return []

    def get_table_comment(self, connection: Any, table_name: str, schema: str | None = None, **kw: Any) -> dict[str, Any]:
        return {"text": None}

    def get_temp_table_names(self, connection: Any, **kw: Any) -> list[str]:
        return []

    def get_temp_view_names(self, connection: Any, **kw: Any) -> list[str]:
        return []

    def _get_server_version_info(self, connection: Any) -> Any:
        return None

    def _get_default_schema_name(self, connection: Any) -> str | None:
        url = connection.engine.url
        query = {str(k): v for k, v in dict(url.query).items()}
        _, schema = _split_database_value(url.database, query)
        return schema


dialect = ShirokumaDialect
