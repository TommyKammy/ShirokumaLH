"""Local single-consumer outbox for bounded, independently committed INSERTs."""

import hashlib
import queue
import re
import sqlite3
import time

from .errors import Error
from .params import bind_parameters
from .recovery import _operation


class InsertQueue:
    """Use a private file per source and a dedicated autocommit cursor.

    Event keys must be stable across retries. Call poll on a timer when idle,
    flush at end of input. Acknowledged keys remain in the local file.
    """

    def __init__(self, path, cursor, table, *, scope, size=32, wait_ms=100):
        if not scope or not str(path) or str(path) == ":memory:":
            raise ValueError("Expected persistent path and source scope")
        if not re.fullmatch(
            r"[A-Za-z_][A-Za-z0-9_]*(?:\.[A-Za-z_][A-Za-z0-9_]*){2}", table
        ):
            raise ValueError("Expected database.schema.table")
        if (
            type(size) is not int
            or not 1 <= size <= 1000
            or type(wait_ms) is not int
            or wait_ms < 0
        ):
            raise ValueError("Invalid batch bounds")
        self.cursor = cursor
        self.size = size
        self.wait = wait_ms
        self.db = sqlite3.connect(path)
        self.prefix = f"INSERT INTO {table} VALUES "
        try:
            with self.db as d:
                d.execute("BEGIN IMMEDIATE")
                d.execute(
                    "CREATE TABLE IF NOT EXISTS destination(origin TEXT, scope TEXT, target TEXT)"
                )
                d.execute(
                    "CREATE TABLE IF NOT EXISTS events(seq INTEGER PRIMARY KEY,k TEXT UNIQUE, body TEXT, created INTEGER, op TEXT, done INTEGER DEFAULT 0)"
                )
                d.execute("CREATE INDEX IF NOT EXISTS waiting ON events(done,seq)")
                d.execute("CREATE TABLE IF NOT EXISTS rejected(op TEXT PRIMARY KEY)")
                identity = (cursor.connection.origin, scope, table)
                old = d.execute("SELECT * FROM destination").fetchall()
                if not old:
                    d.execute("INSERT INTO destination VALUES(?,?,?)", identity)
                elif old != [identity]:
                    raise ValueError("Different destination or scope")
        except BaseException:
            self.close()
            raise

    def close(self):
        self.db.close()

    def _check_session(self):
        if (
            self.cursor.connection.in_transaction
            or not self.cursor.connection.autocommit
        ):
            raise ValueError("Dedicated autocommit cursor required")

    def add(self, key, row):
        self._check_session()
        if (
            not isinstance(key, str)
            or not key
            or not isinstance(row, (list, tuple))
            or not row
        ):
            raise ValueError("Expected event key and nonempty row")
        body = bind_parameters("(" + ",".join("?" for _ in row) + ")", row)
        with self.db as d:
            d.execute("BEGIN IMMEDIATE")
            if d.execute("SELECT 1 FROM rejected LIMIT 1").fetchone():
                raise ValueError("Correct the rejected batch first")
            d.execute(
                "INSERT INTO events(k,body,created) VALUES(?,?,?) ON CONFLICT(k) DO NOTHING",
                (key, body, time.time_ns() // 1000000),
            )
            stored, done = d.execute(
                "SELECT body,done FROM events WHERE k=?", (key,)
            ).fetchone()
            if done and isinstance(stored, bytes):
                body = hashlib.sha256(body.encode()).digest()
            if stored != body:
                raise ValueError("Event key reused with different values")
        return self.poll()

    def correct_rejected(self, key, row):
        """Replace one event in a definitively rejected batch. Call flush to retry."""
        self._check_session()
        if not isinstance(row, (list, tuple)) or not row:
            raise ValueError("Expected nonempty row")
        body = bind_parameters("(" + ",".join("?" for _ in row) + ")", row)
        self._repair(key, body)

    def discard_rejected(self, key):
        """Explicitly drop just this event from a rejected batch."""
        self._check_session()
        self._repair(key, None)

    def _repair(self, key, body):
        with self.db as d:
            d.execute("BEGIN IMMEDIATE")
            rejected = d.execute(
                "SELECT op FROM events JOIN rejected USING(op) WHERE k=? AND done=0",
                (key,),
            ).fetchone()
            if not rejected:
                raise ValueError("Expected a rejected event")
            if body is None:
                d.execute("DELETE FROM events WHERE k=?", (key,))
            else:
                d.execute("UPDATE events SET body=? WHERE k=?", (body, key))
            d.execute("UPDATE events SET op=NULL WHERE op=? AND done=0", rejected)
            d.execute("DELETE FROM rejected WHERE op=?", rejected)

    def poll(self, *, force=False):
        """Drain complete, expired or interrupted batches in FIFO order."""
        self._check_session()
        sent = 0
        conflicts = 0
        fresh = None
        while True:
            failure = None
            with self.db as d:
                d.execute("BEGIN IMMEDIATE")
                rows = d.execute(
                    "SELECT seq,created,op FROM events WHERE done=0 ORDER BY seq LIMIT ?",
                    (self.size,),
                ).fetchall()
                if not rows:
                    return sent
                _, start, op = rows[0]
                if d.execute("SELECT 1 FROM rejected WHERE op=?", (op,)).fetchone():
                    raise ValueError("Correct the rejected batch first")
                if op is None:
                    age = time.time_ns() // 1000000 - start
                    if not force and len(rows) < self.size and 0 <= age < self.wait:
                        return sent
                    op = fresh = _operation()
                    d.execute(
                        "UPDATE events SET op=? WHERE done=0 AND seq<=?",
                        (op, rows[-1][0]),
                    )
            # The ID and exact membership are durable before any network I/O.
            with self.db as d:
                d.execute("BEGIN IMMEDIATE")
                values = d.execute(
                    "SELECT body FROM events WHERE done=0 AND op=? ORDER BY seq",
                    (op,),
                ).fetchall()
                if not values:
                    continue
                try:
                    self.cursor.execute(
                        self.prefix + ",".join(v[0] for v in values), operation_id=op
                    )
                except Error as exc:
                    if op == fresh and exc.code in {
                        "OBJECT_NOT_FOUND",
                        "INVALID_PARAMETER_VALUE",
                        "SYNTAX_ERROR",
                    }:
                        d.execute("INSERT INTO rejected VALUES(?)", (op,))
                        failure = exc
                    elif exc.code == "COMMIT_CONFLICT" and not conflicts:
                        conflicts += 1
                        fresh = _operation()
                        d.execute(
                            "UPDATE events SET op=? WHERE done=0 AND op=?", (fresh, op)
                        )
                    else:
                        raise
                else:
                    d.execute("UPDATE events SET done=1 WHERE done=0 AND op=?", (op,))
                    sent += len(values)
                    conflicts = 0

            if failure is not None:
                raise failure

    def flush(self):
        return self.poll(force=True)

    def consume(self, source):
        """Drain queue.Queue of (key, row) until None, including idle deadlines.

        Run on the cursor's owning thread. Input must be replayable until add
        has persisted it. Exceptions leave the durable batch for the next call.
        """
        total = self.poll()
        while True:
            oldest = self.db.execute(
                "SELECT created FROM events WHERE done=0 ORDER BY seq LIMIT 1"
            ).fetchone()
            timeout = None
            if oldest:
                age = time.time_ns() // 1_000_000 - oldest[0]
                timeout = max(0, self.wait - age) / 1000 if age >= 0 else 0
            try:
                item = source.get(timeout=timeout)
            except queue.Empty:
                total += self.poll()
                continue
            if item is None:
                return total + self.flush()
            total += self.add(*item)

    def compact(self):
        """Compact confirmed rows only. Retain key and payload equality checks."""

        def shrink(body):
            raw = body.encode()
            return hashlib.sha256(raw).digest() if len(raw) > 32 else body

        self.db.create_function("shrink_ack", 1, shrink)
        with self.db as d:
            count = d.execute(
                "UPDATE events SET body=shrink_ack(body),created=NULL,op=NULL "
                "WHERE done=1 AND op IS NOT NULL"
            ).rowcount
        self.db.execute("VACUUM")
        return count
