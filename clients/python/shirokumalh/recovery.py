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


def replay_commits(observer, pending):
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
