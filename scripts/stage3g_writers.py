"""Eight guarded writers on a disposable ten-million-row native sales mart."""
import json
import os
import sys
import threading
import time
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
from decimal import Decimal
from pathlib import Path

import psutil
import shirokumalh as lh
from stage3f_million import load_sales
from stage3f_restart import admin_token


def main(port, pid, output, logs):
    n = 10_000_000
    results = []
    process = psutil.Process(pid)
    with ExitStack() as stack:
        def connect():
            return stack.enter_context(lh.connect(f"http://localhost:{port}", token=admin_token(port)))

        reader = connect()
        for sql in ("CREATE WAREHOUSE SW", "CREATE DATABASE SD", "CREATE SCHEMA SD.S"):
            reader.execute(sql)
        writers = [connect() for _ in range(8)]
        for session in [reader, *writers]:
            session.execute("USE WAREHOUSE SW")
            session.execute("USE SCHEMA SD.S")
            session.execute("ALTER SESSION SET USE_CACHED_RESULT = FALSE")
        verify = os.getenv("LH_VERIFY_LAYOUT") == "1"
        if verify:
            from pyiceberg.expressions import EqualTo
            from stage3i_external import clients, pin, tables

            catalog, db = clients()
            db.close()
            old = tables(catalog)
        load = load_sales(reader.cursor(), 24, n)
        if verify:
            identifier, = (
                name for name in tables(catalog) - old
                if "NET_SALES" in {field.name for field in catalog.load_table(name).schema().fields}
            )
        q, r = divmod(n, 997)
        cents = q * 997 * 998 // 2 + r * (r + 1) // 2
        changes = Counter()
        pool = stack.enter_context(ThreadPoolExecutor(8))
        for turn in range(6):
            spread = turn % 2 == 0
            keys = [1+i+(50000*i if spread else 0) for i in range(8)]
            file_count = None
            if verify:
                # Across a file boundary, adjacent IDs can be disjoint.
                # Within one file, distant IDs can collide.
                keys = [49999, 50000, 100000, 150000, 200000, 250000, 300000, 350000] if spread else [1+i*5000 for i in range(8)]
                table = pin(catalog, identifier)
                paths = set()
                for key in keys:
                    task, = table.scan(row_filter=EqualTo("ID", key)).plan_files()
                    paths.add(task.file.file_path)
                file_count = len(paths)
                assert file_count == (8 if spread else 1), file_count
            for i, (conn, key) in enumerate(zip(writers, keys)):
                conn.begin()
                conn.execute(f"UPDATE mart_sales SET net_sales=net_sales+{i+1} WHERE id={key} AND units={key%7+1}")
                changes[key] += i+1
            gate = threading.Barrier(8, timeout=30)

            def commit(conn, barrier=gate):
                barrier.wait()
                start = time.perf_counter()
                conn.commit()
                return start, time.perf_counter()

            futures = [pool.submit(commit, conn) for conn in writers]
            peak = process.memory_info().rss
            while not all(f.done() for f in futures):
                peak = max(peak, process.memory_info().rss)
                time.sleep(0.02)
            times = [f.result() for f in futures]
            start, end = zip(*times)
            assert min(end) > max(start)
            ids = ",".join(map(str, changes))
            actual = reader.execute(f"SELECT id,net_sales FROM mart_sales WHERE id IN ({ids})").fetchall()
            expected = {k: Decimal(k%997+1)/100+delta for k, delta in changes.items()}
            assert len(actual) == len(expected) and dict(actual) == expected, actual
            totals = reader.execute("SELECT COUNT(*), SUM(net_sales) FROM mart_sales").fetchone()
            assert totals == (n, Decimal(cents)/100+sum(changes.values())), totals
            samples = [tuple(map(float,line.split()[1:])) for line in (logs/"edge.log").read_text().splitlines()
                       if line.startswith("LH_TX_QUEUE ")]
            assert len(samples) == (turn+1)*8, samples
            waits, spans = zip(*[(q,(a,b)) for q,a,b in samples[-8:]])
            concurrent = max(sum(a <= t < b for a,b in spans[-8:]) for t,_ in spans[-8:])
            # Independent per-round distributions, not joined by writer.
            # A serialized dispatch phase is a measured outcome, not a failure.
            results.append({"files": file_count,"queue_ms": sorted(waits[-8:]), "dispatch_ms": sorted(spans),
                                "max_dispatching": concurrent, "spread": spread, "wall": max(end)-min(start), "overlap": min(end)-max(start),
                                "seconds": sorted(b-a for a,b in times), "peak_mib": peak/2**20})
            print("verified", results[-1], flush=True)
    Path(output).write_text(json.dumps({"load": load, "rounds": results}, indent=2))


if __name__ == "__main__":
    main(int(sys.argv[1]), int(sys.argv[2]), sys.argv[3], Path(sys.argv[4]))
