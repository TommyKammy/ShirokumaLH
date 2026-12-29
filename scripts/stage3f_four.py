"""Four or eight native transactions and three readers of a disposable local mart."""

import json
import os
import runpy
import signal
import subprocess
import sys
import threading
import time
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
from pathlib import Path

import bi_e2e as bi
import shirokumalh as lh
from shirokumalh.recovery import replay_commits
from stage3f_contention import ANALYSIS, category_totals, check_keys, validate_read
from stage3f_dashboard import reference, setup_dimension, verify
from stage3f_mart import read_token, saved_chart
from stage3f_million import load_sales
from stage3f_restart import admin_token, operation


def run(port, output, width=4, live=False):
    local_api = runpy.run_path(str(Path(__file__).with_name("stage3f-native.py")))[
        "local_api"
    ]
    origin = f"http://localhost:{port}"
    count = 10_000_000
    db, wh = "FOUR_DB", "FOUR_WH"
    changes = Counter()
    results = []
    token = admin_token(port)
    with ExitStack() as stack:

        def cursor(auth):
            return stack.enter_context(lh.connect(origin, token=auth)).cursor()

        cur = cursor(token)
        for sql in (
            "CREATE WAREHOUSE FOUR_WH",
            "CREATE DATABASE FOUR_DB",
            "CREATE SCHEMA FOUR_DB.S",
            "USE WAREHOUSE FOUR_WH",
            "USE SCHEMA FOUR_DB.S",
        ):
            cur.execute(sql)
        seconds = load_sales(cur, 24, count)
        dbt = {}
        if live and os.environ.get("LH_COMBINED"):
            from stage3f_flow import dbt_runner
            from stage3f_history import extract, latest

            invoke, dbt, dest, child, root = dbt_runner(
                port, token, os.environ["LH_COMBINED"]
            )
            invoke("seed", "seed", 0, 1)
            cur.execute(
                "CREATE TABLE changed_groups AS SELECT DISTINCT 1 AS seq,sold_month,category FROM mart_sales"
            )
            invoke("initial", "run", 0, 1)
            cur.execute("CREATE STREAM sales_delta ON TABLE mart_sales")
            baseline = latest(cur)
        setup_dimension(cur)
        initial = reference(0, count)[1]
        pat = stack.enter_context(read_token(port, cur, db, wh, local_api, token))
        parts = db, "S", "MART_SALES"
        fields = {"ID", "SOLD_MONTH", "CATEGORY", "UNITS", "NET_SALES"}
        api, cid, profile, other = stack.enter_context(
            saved_chart(origin, pat, parts, fields, "ID", second_user=True)
        )
        context = api.get_chart(cid)["query_context"]

        def chart(client, index):
            answer = client.post_chart_data(
                context, force=True, where=f"ID < {count + index + 1}"
            )
            assert (
                not answer.get("is_cached")
                and bi.qualified_sql(parts) in answer["query"]
            )
            return bi.chart_aggregate(answer, profile)

        tokens = [admin_token(port) for _ in range(width)]
        writers = [cursor(t) for t in tokens]
        analyst = cursor(admin_token(port))
        for c in [*writers, analyst]:
            c.execute("USE WAREHOUSE FOUR_WH")
            c.execute("USE SCHEMA FOUR_DB.S")
            c.execute("ALTER SESSION SET USE_CACHED_RESULT = FALSE")
        assert chart(api, 0) == chart(other, 1) == initial
        pool = stack.enter_context(ThreadPoolExecutor(width + 3))
        for turn in range(1 if live else 4):
            # Same physical file in odd rounds, distinct files in even rounds.
            keys = [i + 1 + (0 if turn % 2 else 50000 * i) for i in range(width)]
            deltas = {str(i): Counter({k: 100 * (2**i)}) for i, k in enumerate(keys)}
            for i, c in enumerate(writers):
                c.execute("BEGIN")
                c.execute(
                    f"UPDATE mart_sales SET net_sales=net_sales+{2**i} WHERE id={keys[i]}"
                )
            barrier = threading.Barrier(width + 3, timeout=30)

            def timed(fn, *args, barrier=barrier):
                barrier.wait()
                start = time.perf_counter()
                value = fn(*args)
                return start, time.perf_counter(), value

            def commit(c, op):
                try:
                    c.execute("COMMIT", operation_id=op)
                except lh.Error as exc:
                    if not live:
                        raise
                    return str(exc.code)

                return "ok"

            def analyze(analyst=analyst):
                return analyst.execute(ANALYSIS).fetchall()

            idx = turn * 4 + 2
            ops = [operation() if live else None for _ in writers]
            if live:
                Path(os.environ["LH_ARM"]).touch()
            jobs = [
                pool.submit(timed, commit, c, op)
                for c, op in zip(writers, ops, strict=True)
            ]
            jobs.extend(
                [
                    pool.submit(timed, chart, api, idx),
                    pool.submit(timed, chart, other, idx + 1),
                    pool.submit(timed, analyze),
                ]
            )
            if live:
                marker = Path(os.environ["LH_LIVE"])
                for j in jobs[width:]:
                    j.result(timeout=45)
                assert not any(j.done() for j in jobs[:width])
                marker.touch()
            calls = [j.result() for j in jobs]
            overlap = min(t[1] for t in calls) - max(t[0] for t in calls)
            assert overlap > 0
            sample = {str(i): calls[i][2] for i in range(width)}
            sample.update(
                layout="same" if turn % 2 else "separate",
                overlap_ms=round(overlap * 1000, 2),
                ms=[round((end - start) * 1000, 2) for start, end, _ in calls],
            )
            if live:
                sample["interrupted"] = [v[2] for v in calls[:width]]
                assert "ok" not in sample["interrupted"]
                for _ in range(600):
                    if marker.with_suffix(".ready").exists():
                        break
                    time.sleep(0.1)
                else:
                    raise TimeoutError("local restart")
                cur = cursor(admin_token(port))
                analyst = cur
                for sql in (
                    "USE WAREHOUSE FOUR_WH",
                    "USE SCHEMA FOUR_DB.S",
                    "ALTER SESSION SET USE_CACHED_RESULT = FALSE",
                ):
                    cur.execute(sql)
                # The proxy holds the first acknowledgement, so exactly one publication is visible.
                partial = cur.execute(
                    "SELECT id,net_sales FROM mart_sales WHERE id IN ("
                    + ",".join(map(str, keys))
                    + ") ORDER BY id"
                ).fetchall()
                assert len(partial) == width
                changed = [k for k, v in partial if v * 100 != k % 997 + 1]
                assert len(changed) == 1, partial
                winner = keys.index(changed[0])
                sample["published_first"] = winner
                check_keys(cur, keys, deltas[str(winner)])
                # Reconcile the operation already in the catalog ledger before
                # releasing queued writes which have no ledger entry yet.
                retries = [
                    (cursor(auth), op) for auth, op in zip(tokens, ops, strict=True)
                ]
                recorded = replay_commits(cur, retries)
                assert ops[winner] in recorded
                sample["ledger_before"] = len(recorded)
                assert len(replay_commits(cur, retries)) == width
                for i in range(width):
                    sample[str(i)] = "ok"
                cur.execute("BEGIN")
                cur.execute(
                    "UPDATE mart_sales SET net_sales=net_sales+1 WHERE id IN ("
                    + ",".join(map(str, keys))
                    + ")"
                )
                cur.execute("ROLLBACK")
            validate_read(
                initial,
                changes,
                deltas,
                sample,
                *[v for _, _, v in calls[width:]],
                count,
            )
            if live:
                for field in ("seen", "second_seen", "python_seen"):
                    assert sample[field] in ("before", f"before+{winner}")
            for delta in deltas.values():
                changes.update(delta)
            check_keys(cur, tuple(sorted(changes)), changes)
            assert (
                chart(api, idx + 2)
                == chart(other, idx + 3)
                == category_totals(initial, changes)
            )
            verify(analyze(analyst), reference(0, count, changes)[0])
            results.append(sample)
            print(sample, flush=True)
        assert cur.execute(
            "SELECT COUNT(*), COUNT(DISTINCT id) FROM mart_sales"
        ).fetchone() == (count, count)
        if dbt:
            journal = dest / "stream.json"
            for phase in ("prepared", "consumed"):
                failed = subprocess.run(
                    [
                        sys.executable,
                        str(root / "scripts/stage3f_history.py"),
                        str(journal),
                        str(baseline),
                        "2",
                        phase,
                    ],
                    env=child,
                    timeout=90,
                    check=False,
                )
                assert failed.returncode == -signal.SIGKILL
                saved = json.loads(journal.read_text())
                assert "groups" not in saved
                pending = cur.execute("SELECT COUNT(*) FROM sales_delta").fetchone()[0]
                assert (pending > 0) if phase == "prepared" else (pending == 0)
                dbt[phase + "_remaining"] = pending
            checkpoint, groups = extract(
                cur, baseline, 2, stream=True, journal=dest / "stream.json"
            )
            assert 0 < groups <= width
            dbt["groups"] = groups
            before = latest(cur, "monthly")
            invoke("delta_stop", "run", 1, 2, stage="delta", interrupt=lambda: None)
            assert latest(cur, "monthly") == before
            op = operation()
            cur.execute("CREATE TABLE pair_counts (id BIGINT, n BIGINT)")
            cur.execute("INSERT INTO pair_counts VALUES (2,0),(50002,0)")
            extra = [cursor(t) for t in tokens[:2]]
            for c in extra:
                c.execute("USE WAREHOUSE FOUR_WH")
                c.execute("USE SCHEMA FOUR_DB.S")

            def concurrent_writes():
                barrier = threading.Barrier(2, timeout=20)

                def write(c, key):
                    c.execute("BEGIN")
                    c.execute(
                        f"UPDATE mart_sales SET net_sales=net_sales+1 WHERE id={key}"
                    )
                    c.execute(f"UPDATE pair_counts SET n=n+1 WHERE id={key}")
                    barrier.wait()
                    c.connection.commit()

                with ThreadPoolExecutor(2) as pool:
                    list(pool.map(write, extra, [2, 50002]))
                pairs = cur.execute("SELECT id,n FROM pair_counts ORDER BY id").fetchall()
                assert pairs == [(2,1),(50002,1)],pairs
                dbt["atomic_pairs"] = len(pairs)
                changes.update({2: 100, 50002: 100})

            invoke("interrupted", "run", 1, 2, op=op, interrupt=concurrent_writes)
            proof = cur.execute(f"SHOW OPERATIONS ID = '{op}'").fetchall()
            assert len(proof) == 1 and proof[0][2] == "COMMITTED"
            published = latest(cur, "monthly")
            invoke("incremental", "run", 1, 2, op=op)
            assert latest(cur, "monthly") == published
            _, catchup = extract(
                cur, checkpoint, 4, stream=True, journal=dest / "stream4.json"
            )
            assert 0 < catchup <= 2
            dbt["catchup_groups"] = catchup
            invoke("catchup", "run", 2, 4)
            invoke("quality", "test", 2, 4)
            check_keys(cur, tuple(sorted(changes)), changes)
            assert cur.execute("SELECT SUM(lines) FROM monthly").fetchone() == (count,)
            assert (
                chart(api, 20) == chart(other, 21) == category_totals(initial, changes)
            )
        with output.open("x") as f:
            json.dump(
                {
                    "rows": count,
                    "load": seconds,
                    "samples": results,
                    "dbt": dbt,
                    "final_cents": dict(changes),
                },
                f,
                indent=2,
            )


if __name__ == "__main__":
    run(
        int(sys.argv[1]),
        Path(sys.argv[2]),
        8 if sys.argv[3:] in (["eight"], ["live"]) else 4,
        sys.argv[3:] == ["live"],
    )
