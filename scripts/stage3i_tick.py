#!/usr/bin/env python3
"""Drive real GC worker ticks on demand, only in a temporary local stack."""

import json
import select
import subprocess
import sys
import time
from pathlib import Path

work = Path(__file__).resolve().parent
while True:
    while not (work / "tick").exists():
        time.sleep(0.05)
        # Detect supervisor shutdown even while idle.

        if select.select([sys.stdin], [], [], 0)[0]:
            sys.exit(0)
    (work / "tick").unlink()
    result = {"busy": True}
    with subprocess.Popen(
        [work / "server", "--gc-worker"],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        text=True,
    ) as child:
        try:
            assert child.stdout.readline().strip() == "tick"
            print("tick", flush=True)
            for line in sys.stdin:
                if line.strip() == "done":
                    break
                child.stdin.write(line)
                child.stdin.flush()
                reply = child.stdout.readline()
                result = json.loads(reply)
                print(reply, end="", flush=True)
            else:
                sys.exit(0)
        finally:
            child.terminate()
    tmp = work / "reply.tmp"
    tmp.write_text(json.dumps(result))
    tmp.replace(work / "reply")
