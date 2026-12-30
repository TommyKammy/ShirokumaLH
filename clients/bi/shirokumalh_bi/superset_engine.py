"""Apache Superset 6.x database engine spec for ShirokumaLH.

Loaded via the ``superset.db_engine_specs`` entry point generated from
``pyproject.toml`` when the local package is installed (for example with
``uv pip install --no-deps --no-build-isolation --offline clients/bi``).
It intentionally has no dependency on Superset at import time of
``shirokumalh_bi`` itself.
"""

from __future__ import annotations

import re
from datetime import datetime, timezone
from typing import Any
from urllib.parse import unquote

from sqlalchemy import types as sqltypes
from sqlalchemy.engine.url import URL

from superset.db_engine_specs.base import BaseEngineSpec
from superset.utils.core import GenericDataType


def _split_database(database: str | None) -> tuple[str | None, str | None]:
    raw = unquote(database or "").strip("/")
    if not raw:
        return None, None
    parts = raw.split("/", 1)
    catalog = parts[0] or None
    schema = parts[1] if len(parts) > 1 and parts[1] else None
    return catalog, schema


class ShirokumaLHDBEngineSpec(BaseEngineSpec):
    engine = "shirokumalh"
    engine_name = "ShirokumaLH"
    default_driver = "pat"
    sqlalchemy_uri_placeholder = "shirokumalh://host:port/CATALOG/SCHEMA"

    # ShirokumaLH catalogs are databases and schemas are database.schema.
    supports_catalog = True
    supports_dynamic_catalog = True
    supports_cross_catalog_queries = True
    supports_dynamic_schema = True
    supports_file_upload = False
    force_column_alias_quotes = True
    max_column_name_length = 256

    # The service uses double quotes for identifiers and standard equality for
    # booleans; result column aliases are quoted to preserve mixed case.
    allows_alias_in_select = True
    allows_alias_in_orderby = True
    allows_alias_to_source_column = True
    allows_hidden_orderby_agg = True
    use_equality_for_boolean_filters = True

    column_type_mappings = (
        (re.compile(r"^number\b", re.IGNORECASE), sqltypes.Numeric(), GenericDataType.NUMERIC),
        (re.compile(r"^variant\b|^object\b|^array\b|^vector\b", re.IGNORECASE), sqltypes.String(), GenericDataType.STRING),
        (re.compile(r"^binary\b|^varbinary\b", re.IGNORECASE), sqltypes.LargeBinary(), GenericDataType.STRING),
    )

    @classmethod
    def adjust_engine_params(
        cls,
        uri: URL,
        connect_args: dict[str, Any],
        catalog: str | None = None,
        schema: str | None = None,
    ) -> tuple[URL, dict[str, Any]]:
        current_catalog, current_schema = _split_database(uri.database)
        query = dict(uri.query)
        if query.get("catalog"):
            current_catalog = str(query["catalog"])
        if query.get("schema"):
            current_schema = str(query["schema"])
        selected_catalog = catalog or current_catalog
        selected_schema = schema or current_schema
        pieces = [p for p in (selected_catalog, selected_schema) if p]
        database = "/".join(pieces) if pieces else None
        new_query = {k: v for k, v in query.items() if k not in ("catalog", "schema")}
        return uri.set(database=database, query=new_query), connect_args

    @classmethod
    def get_schema_from_engine_params(
        cls,
        sqlalchemy_uri: URL,
        connect_args: dict[str, Any],
    ) -> str | None:
        query = dict(sqlalchemy_uri.query)
        if query.get("schema"):
            return str(query["schema"])
        _, schema = _split_database(sqlalchemy_uri.database)
        return schema

    @classmethod
    def get_default_catalog(cls, database: Any) -> str | None:
        catalog, _ = _split_database(database.url_object.database)
        return catalog

    @classmethod
    def get_default_schema(cls, database: Any, catalog: str | None) -> str | None:
        _, schema = _split_database(database.url_object.database)
        if schema:
            return schema
        with database.get_inspector(catalog=catalog) as inspector:
            return inspector.default_schema_name

    @classmethod
    def get_catalog_names(cls, database: Any, inspector: Any) -> set[str]:
        engine = inspector.bind
        with engine.connect() as connection:
            result = connection.exec_driver_sql("SHOW DATABASES")
            try:
                keys = [str(k).lower() for k in result.keys()]
                name_index = keys.index("name")
                return {str(row[name_index]) for row in result.fetchall() if row[name_index] is not None}
            finally:
                result.close()

    _time_grain_expressions = {
        None: "{col}",
        "PT1H": "DATE_TRUNC('hour', {col})",
        "P1D": "DATE_TRUNC('day', {col})",
        "P1M": "DATE_TRUNC('month', {col})",
        "P1Y": "DATE_TRUNC('year', {col})",
    }

    @classmethod
    def convert_dttm(cls, target_type: str, dttm: datetime,
                     db_extra: dict[str, Any] | None = None) -> str | None:
        kind = target_type.upper().split("(")[0].strip()
        if kind == "DATE" and dttm.time() == datetime.min.time() and dttm.tzinfo is None:
            return f"DATE '{dttm.date().isoformat()}'"
        if kind in {"DATE", "TIMESTAMP", "TIMESTAMP_NTZ", "DATETIME"}:
            if dttm.tzinfo is not None:
                dttm = dttm.astimezone(timezone.utc).replace(tzinfo=None)
            return f"TIMESTAMP '{dttm.isoformat(sep=' ')}'"
        return None
