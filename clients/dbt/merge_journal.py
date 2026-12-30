"""One local journal per model and execution context. No credentials stored."""

import sqlite3
from contextlib import closing
from pathlib import Path

from shirokumalh.errors import Error
from shirokumalh.recovery import _operation


def apply_merge(cursor, sql, path, job, scope, *, replace_rejected=None):
    """Return False for an already acknowledged run, otherwise leave counts on cursor."""
    fresh = _operation()
    if not job or not scope or not path or str(path) == ":memory:":
        raise ValueError("Missing durable job identity")
    with closing(sqlite3.connect(path)) as db:
        with db:
            db.execute("BEGIN IMMEDIATE")
            db.execute(
                "CREATE TABLE IF NOT EXISTS runs(job TEXT PRIMARY KEY, origin TEXT, scope TEXT, statement TEXT, op TEXT, done INTEGER DEFAULT 0)"
            )
            identity = (cursor.connection.origin, scope, sql)
            if db.execute(
                "SELECT 1 FROM runs WHERE origin!=? OR scope!=? LIMIT 1", identity[:2]
            ).fetchone():
                raise ValueError("Wrong model context")
            if db.execute(
                "SELECT 1 FROM runs WHERE done=0 AND job!=?", (job,)
            ).fetchone():
                raise ValueError("Resume the pending job first")
            db.execute("CREATE TABLE IF NOT EXISTS rejected(job TEXT PRIMARY KEY)")
            db.execute("CREATE TABLE IF NOT EXISTS replayed(op TEXT PRIMARY KEY)")
            row = db.execute(
                "SELECT statement,op,done FROM runs WHERE job=?", (job,)
            ).fetchone()
            rejected = db.execute(
                "SELECT 1 FROM rejected WHERE job=?", (job,)
            ).fetchone()
            if replace_rejected is not None:
                if not rejected or not row or row[2] or row[0] != replace_rejected:
                    raise ValueError("Expected the exact rejected statement")
                db.execute(
                    "UPDATE runs SET statement=?,op=? WHERE job=?", (sql, fresh, job)
                )
                db.execute("DELETE FROM rejected WHERE job=?", (job,))
            elif rejected:
                raise ValueError("Correct the rejected statement with replace_rejected")
            elif not row:
                db.execute(
                    "INSERT INTO runs(job,origin,scope,statement,op) VALUES(?,?,?,?,?)",
                    (job, *identity, fresh),
                )
            elif row[0] != sql:
                raise ValueError("Compiled statement changed for the same job")
            elif not row[2]:
                # A concurrent caller can take the execution lock before the creator.
                db.execute("INSERT OR IGNORE INTO replayed VALUES(?)", (row[1],))
        for attempt in range(2):
            failure = None
            with db:
                db.execute("BEGIN IMMEDIATE")
                stored, op, done = db.execute(
                    "SELECT statement,op,done FROM runs WHERE job=?", (job,)
                ).fetchone()
                if stored != sql:
                    raise ValueError("Compiled statement changed for the same job")
                if db.execute("SELECT 1 FROM rejected WHERE job=?", (job,)).fetchone():
                    raise ValueError("Rejected job")
                if done:
                    return False
                try:
                    cursor.execute(sql, operation_id=op)
                except Error as exc:
                    first = (
                        op == fresh
                        and not db.execute(
                            "SELECT 1 FROM replayed WHERE op=?", (op,)
                        ).fetchone()
                    )
                    if first and exc.code in {
                        "OBJECT_NOT_FOUND",
                        "INVALID_PARAMETER_VALUE",
                        "SYNTAX_ERROR",
                    }:
                        db.execute("INSERT INTO rejected VALUES(?)", (job,))
                        failure = exc
                    elif not attempt and exc.code == "COMMIT_CONFLICT":
                        fresh = _operation()
                        db.execute("UPDATE runs SET op=? WHERE job=?", (fresh, job))
                    else:
                        raise
                else:
                    db.execute("UPDATE runs SET done=1 WHERE job=?", (job,))
                    return True
            if failure is not None:
                raise failure


def discard_rejected(cursor, path, job, scope, statement):
    """Explicitly abandon only a rejected MERGE with the exact caller identity."""
    if (
        not job
        or not scope
        or not path
        or str(path) == ":memory:"
        or not Path(path).is_file()
    ):
        raise ValueError("Expected the exact rejected job")
    uri = Path(path).absolute().as_uri() + "?mode=rw"
    with closing(sqlite3.connect(uri, uri=True)) as db, db:
        db.execute("BEGIN IMMEDIATE")
        if (
            db.execute(
                "SELECT count(*) FROM sqlite_master WHERE type='table' AND name IN ('runs','rejected')"
            ).fetchone()[0]
            != 2
        ):
            raise ValueError("Expected the exact rejected job")
        if not db.execute(
            "DELETE FROM runs WHERE job=? AND origin=? AND scope=? AND statement=? "
            "AND done=0 AND job IN (SELECT job FROM rejected)",
            (job, cursor.connection.origin, scope, statement),
        ).rowcount:
            raise ValueError("Expected the exact rejected job")
        db.execute("DELETE FROM rejected WHERE job=?", (job,))
