"""Single-client, isolated Native diagnostic. Never share the meter or reset with other sessions."""

import http.client
import json
import os
import re
import statistics
import sys
import time
from pathlib import Path

from stage6_ids import checked_id, verify_ids


def scan_directory(lines, parts):
    # Audit flushes can write Parquet on the same server. Only the unpartitioned
    # sales table has exactly the requested number of distinct scan keys.
    by_dir = {}
    for line in lines:
        kind, method, key, _, _ = line.split()
        if kind == "data" and method == "GET":
            directory, name = key.split(":")
            by_dir.setdefault(directory, set()).add(name)
    matches = [d for d, keys in by_dir.items() if len(keys) == parts]
    if len(matches) != 1:
        raise ValueError("ambiguous sales data directory")
    return matches[0]


def summarize(lines, trace, directory):
    out = {}
    files = {}
    for line in lines:
        kind, method, key, size, status = line.split()
        if (
            kind not in ("data", "metadata")
            or method not in ("GET", "PUT")
            or not 200 <= int(status) < 300
        ):
            raise ValueError("incomplete object transfer")
        if kind == "data" and key.partition(":")[0] != directory:
            kind = "other_data"
        label = kind + "_" + method
        files.setdefault(label, set()).add(key)
        group = out.setdefault(label, {"requests": 0, "bytes": 0})
        group["requests"] += 1
        group["bytes"] += int(size)
    for label, keys in files.items():
        out[label]["files"] = len(keys)
    spans = re.findall(r"^stream span groups=(\d+)/(\d+)", trace, re.MULTILINE)
    if spans:
        out["span_groups"] = [sum(map(int, col)) for col in zip(*spans)]
    routes = []
    for line in trace.splitlines():
        if line.startswith(("stream indexed ", "stream rows=indexed ")):
            routes.append("indexed:verified_positions")
        if line.startswith("stream full "):
            reason = (
                "range_budget"
                if "paired=true" in line
                else "depth_limit"
                if "depth_exceeded=true" in line
                else "no_usable_index"
            )
            routes.append("full:" + reason)
    if routes:
        out["routes"] = routes
    return out


def boundary(work):
    port = int((work / "io.port").read_text().split(":")[-1])
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=30)
    try:
        conn.request("GET", "/__lh_meter_boundary")
        if conn.getresponse().status != 204:
            raise RuntimeError("meter unavailable")
        return (work / "io").stat().st_size
    finally:
        conn.close()


def run(port, pid, work, engine):
    import shirokumalh as lh
    from stage3f_restart import admin_token
    from stage3i import load
    from stage3j_scan import monitor, spill_sql, stats

    n = int(os.getenv("LH_FLOW_ROWS", "10000000"))
    parts = int(os.getenv("LH_PARTS", "100"))
    assert 1000 <= n <= 100000000 and 2 <= parts <= n // 100
    with lh.connect(f"http://localhost:{port}", token=admin_token(port)) as db:
        c = db.cursor()
        for sql in [
            "CREATE WAREHOUSE WH",
            "USE WAREHOUSE WH",
            "CREATE DATABASE GD",
            "CREATE SCHEMA GD.S",
            "USE SCHEMA GD.S",
            "ALTER SESSION SET USE_CACHED_RESULT=FALSE",
        ]:
            c.execute(sql)
        load(c, n, parts)

        directory = None
        ids = []

        def query(label, sql, detail=True):
            nonlocal directory
            begin = time.perf_counter()
            if detail:
                initial = stats(engine, True)
                assert initial["spill_used"] == initial["spill_files"] == 0
                offset = boundary(work)
                start = (work / "engine.log").stat().st_size

            def execute():
                t = time.perf_counter()
                rows = c.execute(sql).fetchall()
                return rows, time.perf_counter() - t

            if detail:
                with monitor(pid) as rss:
                    rows, elapsed = execute()
                end = boundary(work)
                st = stats(engine)
                with (work / "io").open("rb") as log:
                    log.seek(offset)
                    lines = log.read(end - offset).decode().splitlines()
                with (work / "engine.log").open("rb") as log:
                    log.seek(start)
                    trace = log.read().decode()
                if directory is None:
                    directory = scan_directory(lines, parts)
                info = summarize(lines, trace, directory)
                info.update(
                    rss_peak_kib=max(rss),
                    reserved_peak=st["memory_peak"],
                    spill_peak=st["spill_peak"],
                    spill_remaining=st["spill_used"],
                    spill_files=st["spill_files"],
                )
            else:
                rows, elapsed = execute()
                info = {}
            ids.append(c.query_id)
            duration = time.perf_counter() - begin
            print(
                label,
                c.query_id,
                round(elapsed, 5),
                round(duration, 5),
                json.dumps(info),
                flush=True,
            )
            return rows, info, duration

        sql = "SELECT COUNT(*),SUM(id) FROM mart_sales"
        expected = [(n, n * (n - 1) // 2)]
        timings = {True: [], False: []}
        for i, detail in enumerate([True, False, True, True, False, False, True]):
            rows, info, duration = query("scan", sql, detail)
            assert rows == expected, rows
            if detail:
                assert info["data_GET"]["files"] == parts, info
            if i:
                timings[detail].append(duration)
        print(
            "MEDIAN off/on",
            *[statistics.median(timings[k]) for k in (False, True)],
            flush=True,
        )
        if os.getenv("LH_SPILL_CHECK") == "1":
            rows, info, _ = query("sort", spill_sql(n))
            assert rows == [(n, n)] and info["data_GET"]["files"] == parts
            assert info["spill_peak"] > 0 and info["spill_remaining"] == 0
            assert info["spill_files"] == 0
            qid = checked_id(ids[-1])
            ops = c.execute(
                f"SELECT operator_type,spill_bytes FROM TABLE(GET_QUERY_OPERATOR_STATS('{qid}'))"
            ).fetchall()
            written = sum(b or 0 for op, b in ops if op == "SortExec")
            assert written > 0
            print("SORT_SPILL_BYTES", qid, written, flush=True)
        c.execute("CREATE STREAM hist ON TABLE mart_sales")
        _, info, _ = query("rewrite", "UPDATE mart_sales SET units=units+1 WHERE id=1")
        assert info["data_PUT"]["files"] == 1 and info["data_PUT"]["bytes"] > 0
        assert info["data_GET"]["files"] == 1
        delta = "SELECT id,units,METADATA$ACTION FROM hist ORDER BY id,METADATA$ACTION"
        rows, info, _ = query("delta", delta)
        assert rows == [(1, 2, "DELETE"), (1, 3, "INSERT")], rows
        assert info["routes"] == ["indexed:verified_positions"]
        assert info["data_GET"]["files"] == 2
        used, total = info["span_groups"]
        assert used == 2 and total >= used
        if n // parts >= 500000:
            assert used < total
        query("delete", "DELETE FROM mart_sales WHERE id=2")
        rows, info, _ = query("mixed", delta)
        assert rows == [(1, 2, "DELETE"), (1, 3, "INSERT"), (2, 3, "DELETE")], rows
        assert info["routes"] == ["full:no_usable_index"]
        verify_ids(c, "Python", ids)
        print("PASS", n, flush=True)


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("requires assertions")
    run(int(sys.argv[1]), int(sys.argv[2]), Path(sys.argv[3]), int(sys.argv[4]))
