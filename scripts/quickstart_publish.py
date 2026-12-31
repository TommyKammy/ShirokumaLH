"""Coordinate a disposable BI reader with the real Quickstart dbt adapter."""

import json
import os
import signal
import subprocess
import time
from contextlib import suppress

from quickstart_bi_report import report


def stop_readers(child):
    # Isolated process group includes Superset and browser descendants.
    if child.poll() is None:
        with suppress(ProcessLookupError, subprocess.TimeoutExpired):
            child.send_signal(signal.SIGTERM)
            child.wait(timeout=20)
    with suppress(ProcessLookupError):
        os.killpg(child.pid, signal.SIGKILL)
    with suppress(subprocess.TimeoutExpired):
        child.wait(timeout=10)


def publish(port, tmp, initial, final, build, tlc, scale):
    title = "NYC TLC" if tlc else "合成売上"

    def slim(rows):
        return [[k, n, total] for k, n, _, total in rows]

    expected = [slim(initial), slim(final)]
    (tmp / "expected.json").write_text(json.dumps(expected))
    env = dict(os.environ, PYTHONPATH="clients/python:clients/bi/tests:clients/bi")
    child = subprocess.Popen(
        [
            os.environ["LH_BI_PYTHON"],
            "-B",
            "scripts/quickstart_bi.py",
            str(port),
            str(tmp),
            title,
        ],
        env=env,
        start_new_session=True,
    )
    try:
        deadline = time.monotonic() + 180
        while not (tmp / "ready").exists():
            if child.poll() is not None or time.monotonic() > deadline:
                raise RuntimeError("BI readers failed to start")
            time.sleep(0.1)
        build()
        (tmp / "done").touch()
        if child.wait(timeout=900 if scale else 420):
            raise RuntimeError("BI readers failed")
    except BaseException:
        stop_readers(child)
        raise
    ms, rss, counts, display = json.loads((tmp / "timing.json").read_text())
    print("PASS BI", title, ms, flush=True)
    report(tmp, tlc, scale, ms, rss, counts, display)
