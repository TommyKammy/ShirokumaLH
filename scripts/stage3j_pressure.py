"""Correlate engine load with local meter events on the same clock."""

import http.client
import subprocess
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from pathlib import Path
from threading import Event, Lock

from stage3j_scan import stats


def boundary(port):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=30)
    try:
        conn.request("GET", "/__lh_meter_boundary")
        assert conn.getresponse().status == 204
    finally:
        conn.close()


@contextmanager
def pressure(work, pid, engine):
    root = Path(work)
    port = int((root / "io.port").read_text().split(":")[-1])
    stop = Event()
    lock = Lock()
    phase = "setup"
    partial = b""
    with (root / "io").open("rb") as f, ThreadPoolExecutor(1) as pool:

        def record():
            nonlocal partial
            cpu, rss = subprocess.check_output(
                ["ps", "-o", "%cpu=,rss=", "-p", pid], text=True
            ).split()
            data = (partial + f.read()).split(b"\n")
            partial = data.pop()
            errors = total = slowest = 0
            for line in data:
                kind, size, us = line.split()
                errors += int(kind.endswith((b"_aborted", b"_error")))
                total += int(size)
                slowest = max(slowest, int(us))
            usage = stats(engine)
            print(
                "LOAD",
                time.time_ns() // 1000000,
                phase,
                cpu,
                round(int(rss) / 1024, 1),
                len(data),
                total,
                slowest,
                errors,
                usage["statements_running"],
                usage["memory_reserved"],
                usage["spill_used"],
                flush=True,
            )

        def mark(label):
            nonlocal phase
            with lock:
                # The meter waits for outstanding responses to finish logging.
                boundary(port)
                record()
                assert not partial
                phase = label

        def sample():
            while not stop.wait(1):
                with lock:
                    record()

        result = pool.submit(sample)
        try:
            yield mark
        finally:
            stop.set()
            result.result()
            mark("done")
