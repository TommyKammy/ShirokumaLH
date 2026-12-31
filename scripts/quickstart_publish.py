"""Coordinate a disposable BI reader with the real Quickstart dbt adapter."""

import json
import os
import subprocess
import time
from pathlib import Path


def publish(port, tmp, initial, final, build, tlc, scale):
    title = "NYC TLC" if tlc else "合成売上"

    def slim(rows):
        return [[k, n, total] for k, n, _, total in rows]

    expected = [slim(initial), slim(final)]
    (tmp / "expected.json").write_text(json.dumps(expected))
    env = dict(os.environ, PYTHONPATH="clients/python:clients/bi/tests:clients/bi")
    with subprocess.Popen(
        [
            os.environ["LH_BI_PYTHON"],
            "-B",
            "scripts/quickstart_bi.py",
            str(port),
            str(tmp),
            title,
        ],
        env=env,
    ) as child:
        deadline = time.monotonic() + 180
        try:
            while not (tmp / "ready").exists():
                if child.poll() is not None or time.monotonic() > deadline:
                    raise RuntimeError("BI readers failed to start")
                time.sleep(0.1)
            build()
        finally:
            (tmp / "done").touch()
            child.wait(timeout=180)
        if child.returncode:
            raise RuntimeError("BI readers failed")
    ms, rss, counts = json.loads((tmp / "timing.json").read_text())
    print("PASS BI", title, ms, flush=True)
    Path(os.environ["LH_BI_STATE"]).write_text(
        json.dumps([final, ms, title, scale, rss, counts])
    )
