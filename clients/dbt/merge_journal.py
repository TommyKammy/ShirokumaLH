"""One local journal per model and execution context. No credentials stored."""

import sqlite3
from contextlib import closing

from shirokumalh.errors import Error
from shirokumalh.recovery import _operation


def apply_merge(cursor, sql, path, job, scope):
    """Return False for an already acknowledged run, otherwise leave counts on cursor."""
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
            db.execute(
                "INSERT INTO runs(job,origin,scope,statement,op) VALUES(?,?,?,?,?) ON CONFLICT(job) DO NOTHING",
                (job, *identity, _operation()),
            )
        for attempt in range(2):
            with db:
                db.execute("BEGIN IMMEDIATE")
                stored, op, done = db.execute(
                    "SELECT statement,op,done FROM runs WHERE job=?", (job,)
                ).fetchone()
                if stored != sql:
                    raise ValueError("Compiled statement changed for the same job")
                if done:
                    return False
                try:
                    cursor.execute(sql, operation_id=op)
                except Error as exc:
                    if attempt or exc.code != "COMMIT_CONFLICT":
                        raise
                    db.execute("UPDATE runs SET op=? WHERE job=?", (_operation(), job))
                else:
                    db.execute("UPDATE runs SET done=1 WHERE job=?", (job,))
                    return True
