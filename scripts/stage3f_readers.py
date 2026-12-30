"""Observe published versions from three independent readers during dbt and recovery."""

import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from threading import Event

import bi_e2e as bi
import shirokumalh as lh


@contextmanager
def readers(origin, pat, parts, users, cid, profile, versions, timings, *, barrier=None):
    stop = Event()
    resume = Event()
    labels = ("python", "admin", "analyst2")
    seen = {label: Event() for label in labels}
    samples = {label: [] for label in labels}

    intervals = {label: [] for label in labels}

    def observe(name, query, index):
        current = 0
        while not stop.is_set():
            pending = barrier is not None and (barrier / "ready").exists()
            restarting = resume.is_set()
            start = time.perf_counter()
            begin = time.monotonic_ns()
            result = query()
            intervals[name].append((begin,time.monotonic_ns()))
            duration = time.perf_counter() - start
            if result == versions[1][index]:
                current = 1
            elif current or result != versions[0][index]:
                raise RuntimeError(f"{name}: partial version or regression")
            if pending and not current:
                (barrier / name).touch()
            samples[name].append((current, duration))
            if restarting and current:
                seen[name].set()
            if not pending or current:
                stop.wait(0.08)

    def python():
        with lh.connect(origin, token=pat) as conn:

            def fetch():
                rows = (
                    conn.cursor()
                    .execute(
                        "SELECT sold_month, category, lines, net_sales FROM "
                        + bi.qualified_sql(parts)
                    )
                    .fetchall()
                )
                values = {(m, c): (n, v) for m, c, n, v in rows}
                if len(values) != len(rows):
                    raise RuntimeError("duplicate monthly key")
                return values

            observe("python", fetch, 0)

    def chart(name, user):
        observe(
            name,
            lambda: bi.chart_aggregate(user.chart_data(cid, force=True), profile),
            1,
        )

    def verify_pending():
        resume.set()
        for name, event in seen.items():
            if not event.wait(10):
                raise RuntimeError(f"{name} did not see committed data during recovery")

    with ThreadPoolExecutor(max_workers=3) as pool:
        futures = [pool.submit(python)] + [
            pool.submit(chart, name, user)
            for name, user in zip(labels[1:], users, strict=True)
        ]
        try:
            yield verify_pending
        finally:
            stop.set()
            for f in futures:
                f.result()
    if barrier is not None:
        start, end = map(int, (barrier / "merge").read_text().split())
        timings["merge_ms"] = (end-start)/1e6
        overlap = {label: sum(a < end and b > start for a,b in spans)
                   for label, spans in intervals.items()}
        if not all(overlap.values()):
            raise RuntimeError(f"Reader missed MERGE call: {overlap}")
        timings["overlap"] = overlap
        if (barrier / "swap").exists():
            start, end = [int((barrier / x).read_text()) for x in ("swap","after")]
            timings["swap_ms"] = (end-start)/1e6
            for label, spans in intervals.items():
                if any(v and b < start for (_, b), (v, _) in zip(spans, samples[label], strict=True)):
                    raise RuntimeError(f"{label}: premature publication")
                count = sum(a < end and b > start for a,b in spans)
                if not count:
                    raise RuntimeError(f"{label}: missed publication")
                timings.setdefault("swap_overlap", {})[label] = count
    for label, values in samples.items():
        old = sum(v == 0 for v, _ in values)
        if not old or old == len(values):
            raise RuntimeError("reader missed version")
        timings[label] = {
            "old": old,
            "new": len(values) - old,
            "max_s": max(t for _, t in values),
        }
