"""Single-schema, autocommit ShirokumaLH adapter for local dbt Core."""

import os
import re

from contextlib import contextmanager
from dataclasses import dataclass, field
from pathlib import Path

from dbt.adapters.base import AdapterPlugin
from dbt.adapters.contracts.connection import (
    AdapterResponse,
    ConnectionState,
    Credentials,
)
from dbt.adapters.sql import SQLAdapter, SQLConnectionManager
from dbt.include import shirokumalh as include
from dbt_common.clients.agate_helper import empty_table, table_from_data_flat
from dbt_common.exceptions import DbtRuntimeError

import shirokumalh


@dataclass
class Profile(Credentials):
    port: int
    warehouse: str
    token: str = field(repr=False)

    @property
    def type(self):
        return "shirokumalh"

    @property
    def unique_field(self):
        return f"localhost:{self.port}"

    def _connection_keys(self):
        return ("port", "database", "schema", "warehouse")


def quote(name):
    return '"' + name.replace('"', '""') + '"'


class Connections(SQLConnectionManager):
    TYPE = "shirokumalh"

    @classmethod
    def open(cls, connection):
        if connection.state == ConnectionState.OPEN:
            return connection
        p = connection.credentials
        handle = shirokumalh.connect(f"http://127.0.0.1:{p.port}", token=p.token)
        try:
            with handle.cursor() as c:
                c.execute(f"USE WAREHOUSE {quote(p.warehouse)}")
                c.execute(f"USE SCHEMA {quote(p.database)}.{quote(p.schema)}")
        except Exception:
            handle.close()
            connection.state = ConnectionState.FAIL
            raise
        connection.handle = handle
        connection.state = ConnectionState.OPEN
        return connection

    @contextmanager
    def exception_handler(self, sql):
        try:
            yield
        except shirokumalh.Error as exc:
            raise DbtRuntimeError(str(exc)) from exc

    def clear_transaction(self):
        # Native DB-API executes each statement in autocommit mode.
        return None

    def cancel(self, connection):
        raise NotImplementedError("No asynchronous cancellation")

    @classmethod
    def get_response(cls, cursor):
        return AdapterResponse(
            _message="LH OK", query_id=cursor.query_id, rows_affected=cursor.rowcount
        )

    def execute(self, sql, auto_begin=False, fetch=False, limit=None):
        with (
            self.exception_handler(sql),
            self.get_thread_connection().handle.cursor() as c,
        ):
            # The dedicated recovery mart executes one MERGE per model and batch.
            match = re.match(
                r"(?is)^(?:\s|/\*.*?\*/)*merge\s+into\s+(fact|by_category)\s+", sql
            )
            op = os.getenv("LH_MART_OP_" + match[1].upper()) if match else None
            if op:
                c.execute(sql, operation_id=op)
            else:
                c.execute(sql)
            data = empty_table()
            if fetch:
                names = [col[0].lower() for col in c.description]
                if len(set(names)) != len(names):
                    raise DbtRuntimeError("Use distinct column aliases")
                rows = c.fetchall() if limit is None else c.fetchmany(limit)
                data = table_from_data_flat(
                    [dict(zip(names, r, strict=True)) for r in rows], names
                )
            return self.get_response(c), data


class ShirokumaLHAdapter(SQLAdapter):
    ConnectionManager = Connections

    @classmethod
    def date_function(cls):
        return "CURRENT_TIMESTAMP()"

    @classmethod
    def is_cancelable(cls):
        return False

    def list_schemas(self, database):
        database = database.strip(chr(34))
        return [
            r["name"]
            for r in self.execute(
                f"SHOW SCHEMAS IN DATABASE {quote(database)}", fetch=True
            )[1]
        ]

    def list_relations_without_caching(self, schema_relation):
        p = self.config.credentials
        if (
            schema_relation.database.strip(chr(34)).upper(),
            schema_relation.schema.strip(chr(34)).upper(),
        ) != (p.database.upper(), p.schema.upper()):
            raise DbtRuntimeError("Only the configured schema is supported")
        rels = []
        for kind in ("table", "view"):
            for row in self.execute(
                f"SHOW {kind.upper()}S IN SCHEMA {quote(p.database)}.{quote(p.schema)}",
                fetch=True,
            )[1]:
                rels.append(
                    self.Relation.create(
                        database=p.database.lower(),
                        schema=p.schema.lower(),
                        identifier=row["name"].lower(),
                        type=kind,
                    )
                )
        return rels


Plugin = AdapterPlugin(
    adapter=ShirokumaLHAdapter,
    credentials=Profile,
    include_path=str(Path(include.__file__).parent),
)
