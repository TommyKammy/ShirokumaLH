"""Replay an increment while its first catalog acknowledgement is withheld."""

import http.client
import json
import os
import select
import time
import uuid
from contextlib import ExitStack, closing
from pathlib import Path

import shirokumalh as lh
from stage3f_publish import operation


def verify_replay(port, token, c):
    arm = Path(os.environ["LH_ARM"])
    sql = "UPDATE sales SET cents=cents+7 WHERE id=1"
    op = operation()
    original = c.execute("SELECT cents FROM sales WHERE id=1").fetchone()[0]

    def send(stack):
        conn = stack.enter_context(
            closing(http.client.HTTPConnection("127.0.0.1", port, timeout=30))
        )
        conn.request(
            "POST",
            "/v1/sql",
            json.dumps(
                {"sql": sql, "operation_id": op, "client_request_id": str(uuid.uuid4())}
            ),
            {
                "Authorization": f"Bearer {token}",
                "Content-Type": "application/json",
                "Accept": "application/vnd.apache.arrow.stream, application/json",
            },
        )
        return conn

    with ExitStack() as stack:
        arm.touch()
        first = send(stack)
        try:
            deadline = time.monotonic() + 20
            while not arm.with_suffix(".lost").exists():
                if time.monotonic() > deadline:
                    raise RuntimeError("Catalog hold not reached")
                time.sleep(0.02)
            first.close()
            retry = send(stack)
            # Give Edge time to process the second request before unblocking
            # the first. A serialized server may defer its reply until release.
            ready, _, _ = select.select([retry.sock], [], [], 2)
            print("Reply available while first acknowledgement held:", bool(ready))
        finally:
            first.close()
            arm.with_suffix(".release").touch()
        response = retry.getresponse()
        body = response.read()
        status = response.status
        if not 200 <= status < 300:
            try:
                payload = json.loads(body)
            except (ValueError, UnicodeError) as error:
                raise RuntimeError(
                    f"Replay HTTP {status}: non-JSON response ({len(body)} bytes)"
                ) from error
            code = payload.get("code") if isinstance(payload, dict) else None
            print("Overlapping replay", status, code, flush=True)
            if code != "OPERATION_OUTCOME_UNKNOWN":
                raise RuntimeError(f"Unexpected replay status {status}: {code}")
    deadline = time.monotonic() + 20
    while True:
        try:
            c.execute(sql, operation_id=op)
            break
        except lh.Error as e:
            if e.code != "OPERATION_OUTCOME_UNKNOWN" or time.monotonic() >= deadline:
                raise
            time.sleep(0.2)
    c.execute(sql, operation_id=op)
    rows = c.execute(f"SHOW OPERATIONS ID = '{op}'").fetchall()
    if len(rows) != 1 or rows[0][2] != "COMMITTED":
        raise RuntimeError("Operation was not confirmed exactly once")
    if c.execute("SELECT cents FROM sales WHERE id=1").fetchall() != [(original + 7,)]:
        raise RuntimeError("Expected exactly one increment")
    print("PASS replay: one committed increment, first retry HTTP", status)
