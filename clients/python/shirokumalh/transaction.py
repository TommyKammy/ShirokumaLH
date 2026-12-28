"""Opt-in session for a single, unprotected development table with one writer."""

from __future__ import annotations

import re
import sys
import time
import uuid
import warnings
from contextlib import contextmanager

from .errors import Error, OperationalError, ProgrammingError, client_error


def revision(conn, table):
    rows = conn.execute(
        f"SELECT committed_at, query_id FROM TABLE(INFORMATION_SCHEMA.TABLE_SNAPSHOTS('{table}')) "
        "ORDER BY committed_at DESC LIMIT 2"
    ).fetchall()
    if not rows or not rows[0][1] or (len(rows) > 1 and rows[0][0] == rows[1][0]):
        raise client_error(OperationalError, "No unambiguous retained snapshot.")
    return rows[0][1]


class TableSession:
    """Use this handle for every statement in the block. Roll back unless committed."""

    def __init__(self, conn, table, stage, base):
        self._conn, self._table, self._stage, self._base = conn, table, stage, base
        self.state = "active"
        self.operation_id = str(
            uuid.UUID(
                int=(time.time_ns() // 1_000_000 << 80)
                | (7 << 76)
                | (uuid.uuid4().int & ((1 << 76) - 1))
            )
        )

    def _active(self):
        if self.state != "active":
            raise client_error(ProgrammingError, "Transaction is no longer active.")

    def execute(self, sql, parameters=None):
        self._active()
        # Deliberately narrow grammar: only rewrite the single target, never
        # substitute identifiers inside expressions, literals or nested queries.
        try:
            m = re.fullmatch(
                r"\s*(UPDATE|DELETE\s+FROM|SELECT\s+\*\s+FROM|INSERT\s+INTO)\s+"
                + re.escape(self._table)
                + r"(?=\s|$)([^;]*)",
                sql,
                re.IGNORECASE,
            )
            if not m or re.search(
                r"\b(SELECT|FROM|USING|JOIN)\b|--|/\*", m[2], re.IGNORECASE
            ):
                raise client_error(
                    ProgrammingError, "Unsupported transaction statement."
                )
            return self._conn.execute(f"{m[1]} {self._stage}{m[2]}", parameters)
        except Exception:
            self.state = "aborted"
            raise

    def rollback(self):
        self._active()
        self.state = "aborted"

    def commit(self):
        self._active()
        if revision(self._conn, self._table) != self._base:
            self.state = "aborted"
            raise client_error(
                OperationalError, "Base snapshot changed. Rebuild transaction."
            )
        self.state = "pending"
        try:
            self._conn.execute(
                f"INSERT OVERWRITE INTO {self._table} SELECT * FROM {self._stage}",
                operation_id=self.operation_id,
            )
        except Error as exc:
            # Only definite rejections allow discarding the candidate.
            if exc.code in {
                "SYNTAX_ERROR",
                "COMMIT_CONFLICT",
                "CATALOG_VERSION_CHANGED",
                "INSUFFICIENT_PRIVILEGES",
                "INVALID_PARAMETER_VALUE",
                "OBJECT_NOT_FOUND",
            }:
                self.state = "aborted"
            raise
        self.state = "committed"


@contextmanager
def transaction(conn, table):
    """Single writer only. Target and work tables must be in a private schema."""
    if not re.fullmatch(r"[A-Za-z_][A-Za-z_0-9]*", table):
        raise client_error(ProgrammingError, "Expected an unqualified table name.")
    with conn._lock:
        if conn.in_transaction:
            raise client_error(
                ProgrammingError, "Nested transactions are not supported."
            )
        conn.in_transaction = True
    stage = "LH_TX_" + uuid.uuid4().hex
    tx = None
    try:
        base = revision(conn, table)
        conn.execute(f"CREATE TABLE {stage} AS SELECT * FROM {table}")
        tx = TableSession(conn, table, stage, base)
        if revision(conn, table) != base:
            raise client_error(OperationalError, "Base changed while staging.")
        yield tx
    finally:
        try:
            if tx and tx.state != "pending":
                if tx.state == "active":
                    tx.rollback()
                original = sys.exc_info()[1]
                try:
                    conn.execute(f"DROP TABLE {stage}")
                except Error:
                    if original is None:
                        warnings.warn(
                            f"Could not drop transaction table {stage}",
                            RuntimeWarning,
                            stacklevel=2,
                        )
                    elif hasattr(original, "add_note"):
                        original.add_note(f"Could not drop transaction table {stage}")
        finally:
            with conn._lock:
                conn.in_transaction = False
