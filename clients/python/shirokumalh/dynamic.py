"""Single-runner local Dynamic Table subset for one grouped count and sum.

Use a dedicated Native connection and one persistent SQLite file per target.
Only this client accepts the DDL. Output and change tracking live on Native.
"""

import re
import sqlite3
import time
from contextlib import closing

from .errors import Error
from .recovery import _operation

_ID = r"[A-Z_][A-Z_0-9]*"
_TABLE = rf"{_ID}\.{_ID}\.{_ID}"
_CREATE = re.compile(
    rf"CREATE DYNAMIC TABLE (?P<dest>{_TABLE}) TARGET_LAG *= *'(?P<lag>[1-9][0-9]{{0,4}}) SECONDS?' "
    rf"WAREHOUSE *= *(?P<wh>{_ID}) AS SELECT (?P<key>{_ID}) *, *COUNT\(\*\) AS LINES *, *"
    rf"SUM\((?P<amount>{_ID})\) AS NET FROM (?P<src>{_TABLE}) GROUP BY (?P=key)"
)


def _definition(sql):
    if not sql.isascii():
        raise ValueError("ASCII identifiers required")
    match = _CREATE.fullmatch(" ".join(sql.upper().split()))
    if not match:
        raise ValueError("Unsupported Dynamic Table definition")
    d = match.groupdict()
    if d["dest"] == d["src"] or d["key"] in {"LINES", "NET"}:
        raise ValueError("Invalid target or key")
    d["stream"] = d["dest"] + "_LH_CHANGES"
    if d["src"] == d["stream"]:
        raise ValueError("Reserved stream name")
    return d


def _merge(d):
    return """MERGE INTO {dest} t USING (
        SELECT k.{key},o.lines,o.net FROM (SELECT DISTINCT {key} FROM {stream}) k
        LEFT JOIN (SELECT {key},COUNT(*) AS lines,SUM({amount}) AS net
          FROM {src} GROUP BY {key}) o
        ON (k.{key}=o.{key} OR (k.{key} IS NULL AND o.{key} IS NULL))
    ) s ON (t.{key}=s.{key} OR (t.{key} IS NULL AND s.{key} IS NULL))
    WHEN MATCHED AND s.lines IS NULL THEN DELETE
    WHEN MATCHED THEN UPDATE SET lines=s.lines, net=s.net
    WHEN NOT MATCHED AND s.lines IS NOT NULL THEN INSERT ({key},lines,net)
      VALUES (s.{key},s.lines,s.net)""".format(**d)


class DynamicTable:
    """One local scheduler per state file. Do not share targets across runners."""

    def __init__(self, connection, path):
        self.connection = connection
        self.path = str(path)
        if self.path in ("", ":memory:"):
            raise ValueError("A persistent state file is required")
        with closing(sqlite3.connect(self.path)) as db:
            db.execute("""CREATE TABLE IF NOT EXISTS refresh (
              id INTEGER PRIMARY KEY CHECK(id=1), origin TEXT, ddl TEXT,
              last_start REAL, pending TEXT, started REAL)""")

    def execute(self, sql):
        if self.connection.in_transaction:
            raise ValueError("Use a dedicated autocommit connection")
        command = " ".join(sql.upper().split())
        with closing(sqlite3.connect(self.path)) as db, db:
            row = db.execute(
                "SELECT origin,ddl,last_start,pending,started FROM refresh"
            ).fetchone()
            if command.startswith("CREATE "):
                d = _definition(sql)
                if row:
                    raise ValueError("State file already in use")
                with self.connection.cursor() as c:
                    c.execute("USE WAREHOUSE " + d["wh"])
                    c.execute("CREATE STREAM {stream} ON TABLE {src}".format(**d))
                    start = time.time()
                    try:
                        c.execute(
                            "CREATE TABLE {dest} AS SELECT {key},COUNT(*) AS lines,SUM({amount}) AS net FROM {src} GROUP BY {key}".format(
                                **d
                            )
                        )
                    except Error as failure:
                        # Only undo this runner's acknowledged CREATE STREAM.
                        # Preserve the interval on ambiguous transport failures.
                        if failure.code in {
                            "OBJECT_ALREADY_EXISTS",
                            "OBJECT_NOT_FOUND",
                            "INSUFFICIENT_PRIVILEGES",
                            "FEATURE_NOT_SUPPORTED",
                            "SYNTAX_ERROR",
                            "INVALID_PARAMETER_VALUE",
                            "INVALID_VALUE_FOR_TYPE",
                            "NUMERIC_VALUE_OUT_OF_RANGE",
                            "POLICY_VIOLATION",
                            "CATALOG_VERSION_CHANGED",
                            "COMMIT_CONFLICT",
                        }:
                            try:
                                c.execute("DROP STREAM IF EXISTS " + d["stream"])
                            except Error as cleanup:
                                raise failure from cleanup
                        raise
                db.execute(
                    "INSERT INTO refresh VALUES(1,?,?,?,NULL,NULL)",
                    (self.connection.origin, sql, start),
                )
                return
            if not row or row[0] != self.connection.origin:
                raise ValueError("Missing definition or different Native origin")
            _, ddl, last, op, start = row
            d = _definition(ddl)
            age = max(0, time.time() - last)
            if command == "SHOW DYNAMIC TABLES":
                return {
                    "name": d["dest"],
                    "target_lag": int(d["lag"]),
                    "refresh_age": age,
                    "pending": op,
                }
            if command != "ALTER DYNAMIC TABLE " + d["dest"] + " REFRESH":
                raise ValueError("Expected SHOW or ALTER DYNAMIC TABLE ... REFRESH")
            with self.connection.cursor() as c:
                c.execute("USE WAREHOUSE " + d["wh"])
                for attempt in range(2):
                    if not op:
                        op, start = _operation(), time.time()
                        db.execute(
                            "UPDATE refresh SET pending=?,started=?", (op, start)
                        )
                        db.commit()
                    try:
                        c.execute(_merge(d), operation_id=op)
                    except Error as exc:
                        # Native reserves the stream and publishes its offset.
                        # A fresh operation recomputes only remaining keys;
                        # never rotate the ID for an ambiguous outcome.
                        if exc.code not in {"COMMIT_CONFLICT", "OPERATION_ID_EXPIRED"}:
                            raise
                        db.execute("UPDATE refresh SET pending=NULL,started=NULL")
                        db.commit()
                        op = None
                        if attempt:
                            raise
                    else:
                        db.execute(
                            "UPDATE refresh SET last_start=?,pending=NULL,started=NULL",
                            (start,),
                        )
                        return

    def refresh_due(self):
        """One scheduler tick, including recovery regardless of target lag."""
        state = self.execute("SHOW DYNAMIC TABLES")
        if state["pending"] or state["refresh_age"] >= state["target_lag"]:
            self.execute("ALTER DYNAMIC TABLE " + state["name"] + " REFRESH")
            return True
        return False

    def run(self, stop):
        """Run until a threading.Event is set. Restart after transport loss."""
        while not stop.is_set():
            if not self.refresh_due():
                state = self.execute("SHOW DYNAMIC TABLES")
                stop.wait(max(0, state["target_lag"] - state["refresh_age"]))
