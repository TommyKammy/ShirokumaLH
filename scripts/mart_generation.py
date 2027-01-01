"""Single-host GD.S publications. One private directory per Native catalog."""

import fcntl
import re
import sqlite3
from contextlib import ExitStack, closing, contextmanager
from pathlib import Path
from uuid import UUID


class Conflict(RuntimeError):
    """The publication base changed or a receipt was reused."""


def pair(op):
    suffix = UUID(op).hex.upper()
    return (f"PUB_FACT_{suffix}", f"PUB_SUMMARY_{suffix}")


class History:
    def __init__(self, root):
        self.root = Path(root)
        self.root.mkdir(parents=True, exist_ok=True)
        self.path = self.root / "history.sqlite"
        with closing(sqlite3.connect(self.path, timeout=30)) as db:
            db.executescript("""
            CREATE TABLE IF NOT EXISTS history(
              g INTEGER PRIMARY KEY, op TEXT UNIQUE NOT NULL,
              payload TEXT NOT NULL, retired INTEGER NOT NULL DEFAULT 0);
            CREATE INDEX IF NOT EXISTS live ON history(retired,g);
            """)

    @contextmanager
    def write(self):
        with closing(sqlite3.connect(self.path, timeout=30)) as db, db:
            db.execute("BEGIN IMMEDIATE")
            yield db

    def publish(self, base, op, payload, verify):
        """Call with unique, immutable candidate tables. Receipt retries skip verification."""
        op = str(UUID(op))
        if (
            type(base) is not int
            or base < -1
            or not isinstance(payload, str)
            or not payload
        ):
            raise ValueError("invalid publication")
        with self.write() as db:
            prior = db.execute(
                "SELECT g,payload FROM history WHERE op=?", (op,)
            ).fetchone()
            if prior:
                if prior != (base + 1, payload):
                    raise Conflict("operation mismatch")
                return prior[0]
            if (
                db.execute("SELECT coalesce(max(g),-1) FROM history").fetchone()[0]
                != base
            ):
                raise Conflict("stale base")
            verify(pair(op))
            db.execute(
                "INSERT INTO history(g,op,payload) VALUES(?,?,?)",
                (base + 1, op, payload),
            )
            return base + 1

    def lease(self, g):
        return (self.root / f"{g}.lock").open("a")

    def collect(self, keep, drop):
        """Skip leased generations. Retry interrupted physical DROP via durable retired state."""
        if type(keep) is not int or keep < 1:
            raise ValueError("keep latest")
        with self.write() as db:
            limit = db.execute("SELECT max(g)-? FROM history", (keep,)).fetchone()[0]
            for (g,) in db.execute(
                "SELECT g FROM history WHERE retired=0 AND g<=?", (limit,)
            ).fetchall():
                # No reader can acquire a new lease while this write lock is held.
                try:
                    lock = (self.root / f"{g}.lock").open("r+")
                except FileNotFoundError:
                    pass
                else:
                    with lock:
                        try:
                            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                        except BlockingIOError:
                            continue
                db.execute("UPDATE history SET retired=1 WHERE g=?", (g,))
        count = 0
        # Serialize collectors only. Never hold the publication lock over Native I/O.
        with (self.root / "collector.lock").open("a") as collector:
            fcntl.flock(collector, fcntl.LOCK_EX)
            while True:
                with closing(sqlite3.connect(self.path, timeout=30)) as db:
                    item = db.execute(
                        "SELECT g,op FROM history WHERE retired=1 ORDER BY g LIMIT 1"
                    ).fetchone()
                if not item:
                    break
                g, op = item
                for table in pair(op):
                    drop(table)  # Must be idempotent (DROP TABLE IF EXISTS).
                with self.write() as db:
                    db.execute(
                        "UPDATE history SET retired=2 WHERE g=? AND retired=1", (g,)
                    )
                (self.root / f"{g}.lock").unlink(missing_ok=True)
                count += 1
        return count


class Session:
    """Local SQL facade. One context per reader, eager SELECTs on FACT and SUMMARY."""

    def __init__(self, history, cursor):
        self.history = history
        self.cursor = cursor
        self.lock = None
        self.tables = None

    def __enter__(self):
        return self

    def __exit__(self, *args):
        self.release()

    def release(self):
        if self.lock:
            self.lock.close()
        self.lock = self.tables = None

    def execute(self, sql):
        sql = sql.strip().removesuffix(";").strip()
        if sql.upper() == "UNSET GENERATION":
            self.release()
            return None
        match = re.fullmatch(r"USE GENERATION (LATEST|[0-9]{1,18})", sql, re.IGNORECASE)
        if match:
            with ExitStack() as pending:
                with self.history.write() as db:
                    key = match[1].upper()
                    row = (
                        db.execute(
                            "SELECT g,op FROM history WHERE retired=0 ORDER BY g DESC LIMIT 1"
                        )
                        if key == "LATEST"
                        else db.execute(
                            "SELECT g,op FROM history WHERE g=? AND retired=0",
                            (int(key),),
                        )
                    ).fetchone()
                    if not row:
                        raise ValueError("unavailable generation")
                    g, op = row
                    tables = pair(op)
                    lock = pending.enter_context(self.history.lease(g))
                    fcntl.flock(lock, fcntl.LOCK_SH)
                self.release()
                self.lock, self.tables = lock, tables
                pending.pop_all()
                return g
        if (
            not self.tables
            or not re.match(r"SELECT\b", sql, re.IGNORECASE)
            or ";" in sql
        ):
            raise ValueError("expected USE GENERATION or one pinned SELECT")
        fact, summary = self.tables
        return self.cursor.execute(
            f"WITH FACT AS (SELECT * FROM GD.S.{fact}), SUMMARY AS (SELECT * FROM GD.S.{summary}) {sql}"
        ).fetchall()
