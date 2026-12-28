"""Single-writer publication checkpoint. A missing proof never permits a resend."""

import json
import os
import time
import uuid
from contextlib import contextmanager

# SHOW OPERATIONS stores the statement label, not the original SQL text.
PUBLISH_KIND = "INSERT OVERWRITE"
PUBLISH_SQL = PUBLISH_KIND + " INTO released SELECT * FROM monthly"


def save(path, state):
    tmp = path.with_suffix(".tmp")
    with tmp.open("w") as stream:
        json.dump(state, stream, indent=2)
        stream.flush()
        os.fsync(stream.fileno())
    tmp.replace(path)
    directory = os.open(path.parent, os.O_RDONLY)
    try:
        os.fsync(directory)
    finally:
        os.close(directory)


def operation():
    value = (time.time_ns() // 1_000_000) << 80 | (7 << 76)
    return str(uuid.UUID(int=value | (uuid.uuid4().int & ((1 << 76) - 1))))


def publish(cur, path, batch, after_send=None):
    """Only enter with a validated candidate and a private journal per stream."""
    state = json.loads(path.read_text())
    if state.get("pending"):
        if state["pending"] != batch:
            raise RuntimeError("resolve the earlier publication first")
        op = str(uuid.UUID(state["operation"]))
        rows = cur.execute(f"SHOW OPERATIONS ID = '{op}'").fetchall()
        if len(rows) != 1 or tuple(rows[0][:3]) != (op, PUBLISH_KIND, "COMMITTED"):
            raise RuntimeError("no commit proof; publication remains pending")
    elif state.get("published") == batch:
        return state
    else:
        if state["high"] != batch["low"] or batch["high"] <= batch["low"]:
            raise ValueError("overlap or gap in change interval")
        op = operation()
        save(path, {**state, "pending": batch, "operation": op})
        cur.execute(PUBLISH_SQL, operation_id=op)
        if after_send:
            after_send()
    state = {"published": batch, "operation": op, "high": batch["high"]}
    if "source" in batch:
        state["source"] = batch["source"]
    save(path, state)
    return state


@contextmanager
def monthly_transaction(cur, journal):
    """Single writer. Unpublished changes live only in the monthly working table."""
    before = json.loads(journal.read_text())
    if before.get("pending"):
        raise RuntimeError("resolve publication before staging")
    reset = "INSERT OVERWRITE INTO monthly SELECT * FROM released"
    cur.execute(reset)
    try:
        yield
    finally:
        # A durable intent transfers responsibility to recovery, even on error.
        if json.loads(journal.read_text()) == before:
            cur.execute(reset)


def worker(path, interrupt):
    """Fresh client process. Recover solely from the local journal."""
    import signal

    import shirokumalh as lh

    def stop():
        os.kill(os.getpid(), signal.SIGKILL)

    with lh.connect(
        "http://localhost:" + str(int(os.environ["LH_PORT"])),
        token=os.environ["LH_TOKEN"],
    ) as conn:
        state = json.loads(path.read_text())
        batch = json.loads(os.environ["LH_BATCH"]) if interrupt else state["pending"]
        publish(conn.cursor(), path, batch, stop if interrupt else None)


if __name__ == "__main__":
    import argparse
    from pathlib import Path

    parser = argparse.ArgumentParser()
    parser.add_argument("journal", type=Path)
    parser.add_argument("--interrupt-after-commit", action="store_true")
    args = parser.parse_args()
    worker(args.journal, args.interrupt_after_commit)
