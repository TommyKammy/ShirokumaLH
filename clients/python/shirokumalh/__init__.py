"""ShirokumaLH common Python DB-API 2.0 client.

Usage::

    import shirokumalh as lh

    conn = lh.connect("https://example.invalid", token=pat_or_session_token)
    cursor = conn.cursor()
    cursor.execute("SELECT 1 AS answer")
    table = cursor.fetch_arrow_table()
    cursor.close()
    conn.close()
"""

from __future__ import annotations

from ._types import (
    BINARY,
    BOOLEAN,
    DATETIME,
    NUMBER,
    ROWID,
    STRING,
    DBAPITypeObject,
)
from .auth import (
    create_pat,
    delete_pat,
    device_login,
    issue_pat,
    login,
    logout,
    revoke_pat,
)
from .dbapi import (
    Connection,
    Cursor,
    apilevel,
    connect,
    paramstyle,
    threadsafety,
)
from .errors import (
    DatabaseError,
    DataError,
    Error,
    IntegrityError,
    InterfaceError,
    InternalError,
    NotSupportedError,
    OperationalError,
    ProgrammingError,
    Warning,
)

__version__ = "0.1.0"

connect_pat = connect

__all__ = [
    "apilevel",
    "threadsafety",
    "paramstyle",
    "connect",
    "connect_pat",
    "login",
    "logout",
    "device_login",
    "create_pat",
    "revoke_pat",
    "issue_pat",
    "delete_pat",
    "Connection",
    "Cursor",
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
    "DBAPITypeObject",
    "STRING",
    "BINARY",
    "NUMBER",
    "DATETIME",
    "ROWID",
    "BOOLEAN",
    "__version__",
]
