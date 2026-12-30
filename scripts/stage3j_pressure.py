"""Correlate engine load with local meter events on the same clock."""

import subprocess
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from pathlib import Path
from threading import Event

from stage3j_scan import stats


@contextmanager
def pressure(work, pid, engine):
    stop = Event()
    phase = ["load"]

    def sample():
        with (Path(work) / "io").open("rb") as f:
            partial = b""
            while True:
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
                    phase[0],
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
                if stop.is_set():
                    assert not partial
                    break
                stop.wait(1)

    with ThreadPoolExecutor(1) as pool:
        result = pool.submit(sample)
        try:
            yield phase
        finally:
            stop.set()
            result.result()
