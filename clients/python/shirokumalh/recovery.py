"""Explicit groups of independent local session transactions, atomic per table."""

import time
import uuid

from .errors import Error


def _operation():
    return str(
        uuid.UUID(
            int=(time.time_ns() // 1_000_000 << 80)
            | (7 << 76)
            | (uuid.uuid4().int & ((1 << 76) - 1))
        )
    )


def replay_commits(observer, pending, *, _confirmed=None):
    """Replay original (cursor, operation_id) pairs using a separate observer.

    The observer must have visibility of every operation. Never assign new IDs
    or infer success from absence in the ledger. Caller retains the original
    sessions and IDs across a server restart.
    """
    pending = list(pending)
    ids = {op for _, op in pending}
    if len(ids) != len(pending) or any(str(uuid.UUID(op)) != op for op in ids):
        raise ValueError("Expected distinct canonical operation IDs")
    recorded, queued = [], []
    for cursor, op in pending:
        try:
            proof = observer.execute(f"SHOW OPERATIONS ID = '{op}'").fetchall()
        except Error as exc:
            if exc.code != "OBJECT_NOT_FOUND":
                raise
            queued.append((cursor, op))
        else:
            if len(proof) != 1 or proof[0][0] != op or proof[0][2] == "FAILED":
                raise RuntimeError(f"Unreplayable operation {op}")
            recorded.append((cursor, op))
    for cursor, op in recorded + queued:
        cursor.execute("COMMIT", operation_id=op)
        proof = observer.execute(f"SHOW OPERATIONS ID = '{op}'").fetchall()
        if len(proof) != 1 or proof[0][0] != op or proof[0][2] != "COMMITTED":
            raise RuntimeError(f"Unconfirmed commit {op}")
        if _confirmed is not None:
            _confirmed(op)
    return [op for _, op in recorded]


class TableGroup:
    """Coordinate one dedicated session per table. No cross-table atomicity.

    Pass fresh, independently authenticated cursors in the desired commit
    order. Stage DML on those cursors after begin(). Retain this object until
    completion. An interrupted commit may leave earlier tables published.
    """

    def __init__(self, cursors):
        self.cursors = dict(cursors)
        if not self.cursors or len({id(c) for c in self.cursors.values()}) != len(
            self.cursors
        ):
            raise ValueError("Provide a distinct cursor for each table")
        self.operations = {name: _operation() for name in self.cursors}
        self.active = []
        self.committed = []
        self.state = "new"

    def begin(self):
        if self.state != "new":
            raise RuntimeError(self.state)
        self.state = "starting"
        try:
            for name, c in self.cursors.items():
                c.execute("BEGIN")
                self.active.append(name)
        except BaseException as exc:
            try:
                self.rollback()
            except Exception as cleanup:
                raise exc from cleanup
            raise
        self.state = "active"
        return self

    def rollback(self):
        if self.state not in ("active", "starting"):
            raise RuntimeError(self.state)
        self.state = "starting"
        while self.active:
            self.cursors[self.active[-1]].execute("ROLLBACK")
            self.active.pop()
        self.state = "rolled_back"

    def commit(self):
        if self.state not in ("active", "committing"):
            raise RuntimeError(self.state)
        self.state = "committing"
        while self.active:
            name = self.active[0]
            self.cursors[name].execute("COMMIT", operation_id=self.operations[name])
            self.committed.append(self.active.pop(0))
        self.state = "committed"


class CommitJournal:
    """Local single-client recovery record for a single batch of sessions.

    Store the operation IDs before sending COMMIT. The caller keeps the original
    session credentials separately and must restore the same sessions. Never
    reuse a session for another transaction until recovery completes.
    """

    def __init__(self, path, scope):
        import sqlite3

        if not scope:
            raise ValueError("Expected a non-empty account and batch scope")
        self.scope = scope
        self.db = sqlite3.connect(path)
        self.db.execute("PRAGMA synchronous=FULL")
        self.db.execute(
            "CREATE TABLE IF NOT EXISTS commits(scope TEXT NOT NULL, label TEXT PRIMARY KEY, operation TEXT UNIQUE NOT NULL, confirmed INTEGER NOT NULL DEFAULT 0)"
        )

    def close(self):
        self.db.close()

    def prepare(self, labels):
        """Create once. Reopening an existing journal never allocates new IDs."""
        labels = list(labels)
        if (
            not labels
            or any(not isinstance(label, str) or not label for label in labels)
            or len(set(labels)) != len(labels)
        ):
            raise ValueError("Expected distinct non-empty session labels")
        with self.db:
            self.db.execute("BEGIN IMMEDIATE")
            if self.db.execute("SELECT 1 FROM commits LIMIT 1").fetchone():
                raise FileExistsError("Journal already initialized. Resume it.")
            self.db.executemany(
                "INSERT INTO commits(scope,label,operation) VALUES(?,?,?)",
                [(self.scope, label, _operation()) for label in labels],
            )
        return self.pending()

    def pending(self):
        rows = self.db.execute(
            "SELECT scope,label,operation,confirmed FROM commits ORDER BY rowid"
        ).fetchall()
        if not rows or any(scope != self.scope for scope, _, _, _ in rows):
            raise ValueError("Missing or mismatched journal")
        return {label: op for _, label, op, done in rows if not done}

    def resume(self, observer, cursors):
        pending = self.pending()
        if not pending:
            return []
        pairs = [(cursors[label], op) for label, op in pending.items()]
        if any(c is observer for c, _ in pairs):
            raise ValueError("Expected a separate observer cursor")
        if len({id(c) for c, _ in pairs}) != len(pairs):
            raise ValueError("Expected distinct session cursors")

        def confirm(op):
            with self.db:
                self.db.execute(
                    "UPDATE commits SET confirmed=1 WHERE scope=? AND operation=?",
                    (self.scope, op),
                )

        return replay_commits(observer, pairs, _confirmed=confirm)
