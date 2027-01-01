"""Single-host GD.S publications. One private directory per Native catalog."""

import fcntl
import json
import logging
import re
import sqlite3
from contextlib import ExitStack, closing, contextmanager
from pathlib import Path
from uuid import UUID, uuid4


class Conflict(RuntimeError):
    """The publication base changed or a receipt was reused."""


def pair(op):
    suffix = UUID(op).hex.upper()
    return (f"PUB_FACT_{suffix}", f"PUB_SUMMARY_{suffix}")


class History:
    def __init__(self, root, models=None):
        self.root = Path(root)
        self.root.mkdir(parents=True, exist_ok=True)
        self.path = self.root / "history.sqlite"
        with closing(sqlite3.connect(self.path, timeout=30)) as db:
            db.executescript("""
            CREATE TABLE IF NOT EXISTS model_set(id INTEGER PRIMARY KEY CHECK(id=1),names TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS requests(request TEXT PRIMARY KEY,g INTEGER NOT NULL,payload TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS candidates(op TEXT PRIMARY KEY);
            CREATE TABLE IF NOT EXISTS abandoned(op TEXT PRIMARY KEY);
            CREATE TABLE IF NOT EXISTS native_pins(session TEXT PRIMARY KEY,g INTEGER NOT NULL);
            CREATE INDEX IF NOT EXISTS pins_g ON native_pins(g);
            CREATE TABLE IF NOT EXISTS history(
              g INTEGER PRIMARY KEY, op TEXT UNIQUE NOT NULL,
              payload TEXT NOT NULL, retired INTEGER NOT NULL DEFAULT 0);
            CREATE INDEX IF NOT EXISTS live ON history(retired,g);
            """)

        with self.write() as db:
            row = db.execute("SELECT names FROM model_set WHERE id=1").fetchone()
            legacy = ("FACT", "SUMMARY")
            if isinstance(models, str):
                raise TypeError("expected model names")
            if row:
                existing = tuple(json.loads(row[0]))
            elif db.execute(
                "SELECT 1 FROM history UNION ALL SELECT 1 FROM candidates LIMIT 1"
            ).fetchone():
                existing = legacy
            else:
                existing = None
            names = (
                tuple(models)
                if models is not None
                else (existing if existing is not None else legacy)
            )
            if not 1 <= len(names) <= 64 or not all(
                isinstance(n, str) and re.fullmatch(r"[a-zA-Z_][a-zA-Z0-9_]{0,62}", n)
                for n in names
            ):
                raise ValueError("invalid model names")
            self.models = tuple(n.upper() for n in names)
            if len(set(self.models)) != len(names) or (
                existing is not None and existing != self.models
            ):
                raise ValueError("duplicate or incompatible model set")
            db.execute(
                "INSERT OR IGNORE INTO model_set VALUES(1,?)",
                (json.dumps(self.models),),
            )

    def targets(self, op):
        suffix = UUID(op).hex.upper()
        return tuple(f"PUB_{name}_{suffix}" for name in self.models)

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

        def check(db):
            if db.execute(
                "SELECT 1 FROM candidates WHERE op=? UNION ALL SELECT 1 FROM abandoned WHERE op=?",
                (op, op),
            ).fetchone():
                raise Conflict("reserved candidate")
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
            return None

        # A verifier may call back into Node, which also needs the catalog.
        with closing(sqlite3.connect(self.path, timeout=30)) as db:
            prior = check(db)
            if prior is not None:
                return prior
        verify(self.targets(op))
        with self.write() as db:
            prior = check(db)
            if prior is not None:
                return prior
            db.execute(
                "INSERT INTO history(g,op,payload) VALUES(?,?,?)",
                (base + 1, op, payload),
            )
            return base + 1

    def publish_retry(self, request, payload, prepare, attempts=8, *, drop=None):
        """With a collector, sweep stale candidates on entry and after completion."""

        def sweep():
            if drop is not None:
                try:
                    self.reap(drop)
                except Exception:
                    # Cleanup must not change the outcome of a durable publication.
                    logging.getLogger(__name__).exception("Candidate cleanup deferred")

        sweep()
        try:
            return self._retry(request, payload, prepare, attempts)
        finally:
            sweep()

    def _retry(self, request, payload, prepare, attempts):
        """Rebuild immutable candidates against the winning publication on conflict.

        prepare(base, sources, targets) must finish and validate all writes before
        returning; it may run multiple times. Use a stable logical request UUID.
        """
        request = str(UUID(request))
        if (
            type(attempts) is not int
            or attempts < 1
            or not isinstance(payload, str)
            or not payload
        ):
            raise ValueError("invalid publication")

        def receipt(db):
            row = db.execute(
                "SELECT g,payload FROM requests WHERE request=?", (request,)
            ).fetchone()
            if row and row[1] != payload:
                raise Conflict("request mismatch")
            return row[0] if row else None

        for _ in range(attempts):
            op = str(uuid4())
            with ExitStack() as pending:
                with self.write() as db:
                    done = receipt(db)
                    if done is not None:
                        return done
                    row = db.execute(
                        "SELECT g,op FROM history ORDER BY g DESC LIMIT 1"
                    ).fetchone()
                    base, sources = (
                        (row[0], self.targets(row[1])) if row else (-1, None)
                    )
                    if row:
                        lease = pending.enter_context(self.lease(base))
                        fcntl.flock(lease, fcntl.LOCK_SH)
                    lock = pending.enter_context((self.root / op).open("x"))
                    fcntl.flock(lock, fcntl.LOCK_EX)
                    db.execute("INSERT INTO candidates VALUES(?)", (op,))
                prepare(base, sources, self.targets(op))
                with self.write() as db:
                    done = receipt(db)
                    if done is not None:
                        return done
                    if (
                        db.execute(
                            "SELECT coalesce(max(g),-1) FROM history"
                        ).fetchone()[0]
                        != base
                    ):
                        continue
                    db.execute(
                        "INSERT INTO history(g,op,payload) VALUES(?,?,?)",
                        (base + 1, op, payload),
                    )
                    db.execute(
                        "INSERT INTO requests VALUES(?,?,?)",
                        (request, base + 1, payload),
                    )
                    db.execute("DELETE FROM candidates WHERE op=?", (op,))
                (self.root / op).unlink(missing_ok=True)
                return base + 1
        raise Conflict("retry limit")

    def reap(self, drop):
        """Drop only registered, abandoned candidates. Use idempotent DROP."""
        count = 0
        with (self.root / "collector.lock").open("a") as collector:
            fcntl.flock(collector, fcntl.LOCK_EX)
            with self.write() as db:
                candidates = db.execute("SELECT op FROM candidates").fetchall()
            for (op,) in candidates:
                try:
                    lock = (self.root / op).open("r+")
                except FileNotFoundError:
                    continue
                with lock:
                    try:
                        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    except BlockingIOError:
                        continue
                    with self.write() as db:
                        if not db.execute(
                            "SELECT 1 FROM candidates WHERE op=?", (op,)
                        ).fetchone():
                            continue
                    for table in self.targets(op):
                        drop(table)
                    with self.write() as db:
                        db.execute("DELETE FROM candidates WHERE op=?", (op,))
                        db.execute("INSERT INTO abandoned VALUES(?)", (op,))
                    count += 1
                (self.root / op).unlink(missing_ok=True)
        return count

    def lease(self, g):
        return (self.root / f"{g}.lock").open("a")

    def collect(self, keep, drop):
        """Skip leased generations. Retry interrupted physical DROP via durable retired state."""
        if type(keep) is not int or keep < 1:
            raise ValueError("keep latest")
        with self.write() as db:
            limit = db.execute("SELECT max(g)-? FROM history", (keep,)).fetchone()[0]
            for (g,) in db.execute(
                "SELECT g FROM history WHERE retired=0 AND g<=? AND NOT EXISTS (SELECT 1 FROM native_pins p WHERE p.g=history.g)",
                (limit,),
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
                for table in self.targets(op):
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
                    tables = self.history.targets(op)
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
        from sqlglot import exp, parse_one
        from sqlglot.optimizer.scope import traverse_scope

        used = {
            source.name if source.this.args.get("quoted") else source.name.upper()
            for scope in traverse_scope(parse_one(sql, read="snowflake"))
            for source in scope.sources.values()
            if isinstance(source, exp.Table)
            and not source.db
            and isinstance(source.this, exp.Identifier)
        }
        aliases = ", ".join(
            f"{name} AS (SELECT * FROM GD.S.{table})"
            for name, table in zip(self.history.models, self.tables, strict=True)
            if name in used
        )
        return self.cursor.execute(
            f"WITH {aliases} {sql}" if aliases else sql
        ).fetchall()


@contextmanager
def protected_charts(history, generation, targets):
    """Hold the dataset's exact generation across all chart requests, including failures."""
    if type(generation) is not int or generation < 0:
        raise ValueError("invalid chart generation")
    with Session(history, None) as reader:
        reader.execute(f"USE GENERATION {generation}")
        if reader.tables != targets:
            raise Conflict("chart publication changed")
        yield
