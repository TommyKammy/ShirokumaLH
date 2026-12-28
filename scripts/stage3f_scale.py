"""Local-only timing and sampled resident memory for the large mart."""
from collections import defaultdict
from contextlib import contextmanager
from decimal import Decimal
import os
import subprocess
import sys
import threading
import time

from stage3f_million import KEYS


class ResidentMemory:
    """Per-process RSS in KiB from macOS/Linux ps. Excludes child processes."""

    def __init__(self):
        self.lock = threading.Lock()
        self.processes = {int(os.environ["LH_ENGINE_PID"]): "engine",
                          int(os.environ["LH_EDGE_PID"]): "node", os.getpid(): "python"}
        self.phase = "setup"
        self.commands = {}
        self.peaks = defaultdict(dict)
        self.samples = defaultdict(int)
        self.error = None

    def enter(self, phase, server=None):
        # Attribute a sample to each phase even when it takes less than 200 ms.
        # Take it outside the SQL / chart timers.
        with self.lock:
            self.phase = phase
            if server:
                self.processes[server.pid] = "superset"
            if phase == "shutdown":
                self.processes = {pid: n for pid, n in self.processes.items() if n != "superset"}
            self._sample()

    def _sample(self):
        rows = subprocess.check_output(
            ["ps", "-o", "pid=,rss=,comm=", "-p", ",".join(map(str, self.processes))],
            text=True, timeout=5)
        seen = set()
        peak = self.peaks[self.phase]
        for row in rows.splitlines():
            pid, rss, cmd = row.split(maxsplit=2)
            name = self.processes[int(pid)]
            executable = os.path.basename(cmd).lower()
            expected = {"engine": "shirokuma-server", "node": "node"}.get(name)
            # Linux comm can be limited to 15 bytes. Check the full target
            # before accepting the truncated engine name.
            if sys.platform == "linux" and name == "engine" and executable == expected[:15]:
                executable = os.path.basename(os.readlink(f"/proc/{pid}/exe"))
            if expected is not None:
                assert executable == expected, (name, executable)
            else:
                assert executable.startswith("python"), (name, executable)
            self.commands[name] = executable
            peak[name] = max(peak.get(name, 0), int(rss))
            seen.add(name)
        assert seen == set(self.processes.values()), seen
        self.samples[self.phase] += 1

    @contextmanager
    def monitor(self):
        stop = threading.Event()

        def poll():
            try:
                while not stop.wait(0.2):
                    with self.lock:
                        self._sample()
            except Exception as exc:
                self.error = exc

        self.enter("setup")
        thread = threading.Thread(target=poll)
        thread.start()
        try:
            yield self
        finally:
            stop.set()
            thread.join()
        if self.error:
            raise self.error


def measure_writes(cur, memory):
    """Use separate files for each operation. Check exact values after each round."""
    timings = defaultdict(list)
    changes = defaultdict(int)
    for r in range(6):
        i, j = 8_120_000+r, 9_920_000+r
        for label, sql, args in [
            ("update", "UPDATE mart_sales SET net_sales=net_sales+0.01 WHERE id=?", (i,)),
            ("delete", "DELETE FROM mart_sales WHERE id=?", (j,)),
            ("merge", """MERGE INTO mart_sales t USING delta_sales s
                ON t.id=s.id WHEN MATCHED THEN UPDATE SET net_sales=t.net_sales+1""", ()),
        ]:
            memory.enter(label)
            start = time.perf_counter()
            cur.execute(sql, args).fetchall()
            ms = round((time.perf_counter() - start)*1000, 2)
            if r:
                timings[label].append(ms)
            print(f"round={r} {label}={ms}ms", flush=True)
        memory.enter("verify")
        changes[i] += 1
        changes[j] = None
        for key in KEYS:
            changes[key] += 100
        keys = (i, j, *KEYS)
        rows = cur.execute("SELECT id, net_sales FROM mart_sales WHERE id IN (?,?,?,?,?) ORDER BY id",
                           keys).fetchall()
        expected = sorted((k, Decimal(k % 997 + 1 + changes[k])/100) for k in keys if k != j)
        assert rows == expected, (rows, expected)
    return timings, changes


def measure_concurrent(memory, count, analysis, verify_sql, chart, verify_chart):
    """Compare standalone and overlapping client calls on the same corrected data."""
    from concurrent.futures import ThreadPoolExecutor

    def timed(call, barrier=None):
        if barrier:
            barrier.wait(timeout=15)
        start = time.perf_counter()
        rows = call()
        return start, time.perf_counter(), rows

    def ms(seconds):
        return round(seconds * 1000, 2)

    def run_pair(pool, upper):
        barrier = threading.Barrier(2)
        # Superset owns the worker thread. Keep the Python DB-API cursor on its caller.
        future = pool.submit(timed, lambda: chart(upper), barrier)
        a, b, rows = timed(analysis, barrier)
        c, d, data = future.result()
        verify_sql(rows)
        verify_chart(data, upper)
        overlap = min(b, d) - max(a, c)
        assert overlap > 0, "client requests did not overlap"
        return dict(python_ms=ms(b-a), superset_ms=ms(d-c), overlap_ms=ms(overlap),
                    elapsed_ms=ms(max(b, d)-min(a, c)))

    def run_solo(upper):
        a, b, rows = timed(analysis)
        verify_sql(rows)
        c, d, data = timed(lambda: chart(upper))
        verify_chart(data, upper)
        return dict(python_ms=ms(b-a), superset_ms=ms(d-c))

    results = {"solo": [], "concurrent": []}
    with ThreadPoolExecutor(max_workers=1) as pool:
        for i in range(6):
            for mode in (("solo", "concurrent") if i % 2 == 0 else ("concurrent", "solo")):
                memory.enter(mode)
                upper = count + 2*i + 1
                sample = run_solo(upper) if mode == "solo" else run_pair(pool, upper+1)
                print(mode, i, sample, flush=True)
                if i:
                    results[mode].append(sample)
    return results


def measure_mixed(memory, analysis, chart, update, check, rounds=6):
    """Require three overlapping client calls, one valid snapshot per reader,
    and the latest committed values on both subsequent reads.
    """
    from concurrent.futures import ThreadPoolExecutor

    def timed(call, barrier):
        barrier.wait(timeout=30)
        start = time.perf_counter()
        result = call()
        return start, time.perf_counter(), result

    results = []
    with ThreadPoolExecutor(max_workers=2) as pool:
        for i in range(rounds):
            memory.enter("mixed")
            barrier = threading.Barrier(3)
            reader = pool.submit(timed, analysis, barrier)
            superset = pool.submit(timed, lambda: chart(2*i), barrier)
            u, v, affected = timed(update, barrier)
            a, b, rows = reader.result()
            c, d, data = superset.result()
            assert affected == [(2,)], affected
            overlap = min(b, d, v) - max(a, c, u)
            assert overlap > 0, "no three-way overlap"
            memory.enter("post_commit")
            versions = check(i, rows, data, analysis(), chart(2*i+1))
            sample = dict(python_ms=round((b-a)*1000, 2), superset_ms=round((d-c)*1000, 2),
                          update_ms=round((v-u)*1000, 2), overlap_ms=round(overlap*1000, 2),
                          elapsed_ms=round((max(b, d, v)-min(a, c, u))*1000, 2),
                          **versions)
            print("mixed", i, sample, flush=True)
            results.append(sample)
    return dict(warmup=results[0], samples=results[1:])
