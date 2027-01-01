"""Compare point resolution with the previous dense history walk on identical local data."""

import statistics
import tempfile
import time
from uuid import UUID

from mart_generation import History, Session


def run(n):
    with tempfile.TemporaryDirectory() as root:
        h = History(root)
        with h.write() as db:
            db.executemany(
                "INSERT INTO history(g,op,payload) VALUES(?,?,'test')",
                ((i, str(UUID(int=i))) for i in range(n)),
            )
        with Session(h, None) as reader:
            for mode in ("dense", "latest", "explicit"):
                samples = []
                for _ in range(31):
                    start = time.perf_counter()
                    if mode == "dense":
                        with h.write() as db:
                            rows = db.execute(
                                "SELECT g FROM history ORDER BY g"
                            ).fetchall()
                            if any(i != g for i, (g,) in enumerate(rows)):
                                raise AssertionError("hole")
                            result = len(rows) - 1
                    else:
                        result = reader.execute(
                            "USE GENERATION "
                            + ("LATEST" if mode == "latest" else str(n - 1))
                        )
                    samples.append((time.perf_counter() - start) * 1000)
                    if result != n - 1:
                        raise AssertionError(result)
                print(
                    n,
                    mode,
                    "median/p95 ms",
                    statistics.median(samples),
                    sorted(samples)[29],
                )
            reader.execute("USE GENERATION 0")
            if h.collect(n - 10, lambda _: None) != 9:
                raise AssertionError("active lease")
        if h.collect(n - 10, lambda _: None) != 1:
            raise AssertionError("release")


if __name__ == "__main__":
    for size in (1000, 100000):
        run(size)
