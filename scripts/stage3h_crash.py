"""Isolated local 3H publisher. Simulate a lost application acknowledgement."""

import json
import os
import signal
import sys
from datetime import date

import shirokumalh as lh
from stage3h_orders import publish

if __name__ == "__main__":
    port, token, orders, refunds, opening = json.load(sys.stdin)
    for line in orders:
        line[3] = date.fromisoformat(line[3])
    with lh.connect(f"http://localhost:{int(port)}", token=token) as conn:
        publish(
            conn.cursor(),
            orders,
            refunds,
            dict(opening),
            2,
            after_commit=lambda: os.kill(os.getpid(), signal.SIGKILL),
        )
