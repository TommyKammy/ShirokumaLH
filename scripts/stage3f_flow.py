"""Disposable dbt + Python + saved Superset chart integration."""

import json
import os
import signal
import subprocess
import sys
import time
from collections import defaultdict
from decimal import Decimal
from pathlib import Path


def dbt_runner(port, token, directory, *, events=False, history_stack=None):
    root = Path(__file__).resolve().parents[1]
    project = root / "clients/dbt"
    dest = Path(directory).resolve()
    dest.mkdir(parents=True, exist_ok=False)
    env = dict(
        os.environ,
        PYTHONDONTWRITEBYTECODE="1",
        LH_PORT=str(port),
        LH_TOKEN=token,
        PYTHONPATH=str(root / "clients/python"),
        DBT_SEND_ANONYMOUS_USAGE_STATS="false",
    )
    timings = {}
    worker = None

    def invoke(name, command, low, high, *, op=None, interrupt=None, stage="monthly", files=False, history_only=False):
        nonlocal worker
        started = time.perf_counter()
        folder = dest / name
        args = [
            os.environ.get("LH_DBT_PYTHON", sys.executable),
            str(project / "run.py"),
            command,
            "--profiles-dir",
            str(project),
            "--target-path",
            str(folder),
            "--log-path",
            str(folder / "logs"),
            "--vars",
            json.dumps({"initial": low == 0, "low": low, "high": high, "events": events, "files": files}),
        ]
        if name in ("preflight", "preflight_retry"):
            args.extend(["--select", "event_inputs"])
        if history_only:
            args.extend(["--select", "customer_history"])
        child = env.copy()
        child.pop("LH_DBT_PAUSE", None)
        child.pop("LH_DBT_OPERATION", None)
        child.pop("LH_READ_BARRIER", None)
        if events and name == "delta":
            child["LH_READ_BARRIER"] = str(dest)
        if op:
            child["LH_DBT_OPERATION"] = op
        if interrupt:
            marker = folder / f"{stage}.accepted"
            child["LH_DBT_STAGE"] = stage
            child["LH_DBT_PAUSE"] = str(marker)
            with subprocess.Popen(args, cwd=project / "mart", env=child) as proc:
                try:
                    while not marker.exists():
                        if (
                            proc.poll() is not None
                            or time.perf_counter() - started > 150
                        ):
                            raise RuntimeError(f"{stage} acknowledgement not reached")
                        time.sleep(0.05)
                    interrupt()
                finally:
                    proc.kill()
                    status = proc.wait(timeout=15)
                assert status == -signal.SIGKILL
            timings[name] = round(time.perf_counter() - started, 3)
            return
        if history_stack is not None and history_only and command == "run" and not op:
            if worker is None:
                worker = history_stack.enter_context(subprocess.Popen(
                    [*args[:2], "--history-worker"], cwd=project / "mart", env=child,
                    stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
                ))
                for line in worker.stdout:
                    if line.strip() == "LH_HISTORY_READY":
                        break
                    print(line, end="")
                else:
                    raise RuntimeError("dbt worker not ready")
                timings["worker_startup"] = round(time.perf_counter() - started, 3)
                started = time.perf_counter()
            print(json.dumps(args[2:]), file=worker.stdin, flush=True)
            for line in worker.stdout:
                if line.strip() == "LH_HISTORY_COMPLETE":
                    break
                print(line, end="")
            else:
                raise RuntimeError("dbt history worker exited before acknowledgement")
        else:
            subprocess.run(args, cwd=project / "mart", env=child, check=True)
        result = json.loads((folder / "run_results.json").read_text())
        timings[name] = round(time.perf_counter() - started, 3)
        if history_only and history_stack is not None:
            timings[name + "_model"] = result["results"][0]["execution_time"]
        expected = {
            "seed": ["category_map"],
            "run": (["customer_history"] if events else []) + ["delta_months", "monthly"],
            "test": (["event_inputs"] if events else []) + ["keys", "reconcile"],
        }[command]
        if name in ("preflight", "preflight_retry"):
            expected = ["event_inputs"]
        if history_only:
            expected = ["customer_history"]
        if sorted(r["unique_id"].split(".")[-1] for r in result["results"]) != expected:
            raise RuntimeError("incomplete dbt invocation")
        if not all(
            r["status"] == ("pass" if command == "test" else "success")
            and r["adapter_response"]["query_id"]
            for r in result["results"]
        ):
            raise RuntimeError("unverified dbt result")
        if command == "run" and not history_only:
            lineage = json.loads((folder / "lineage.json").read_text())["events"]
            model = next(e for e in lineage if e["table"] == "monthly")
            sources = ["mart_sales.net_sales"]
            if events:
                sources.extend(["sale_events.amount", "sale_events.kind"])
            if files:
                sources = ["base_months.net_sales", "event_files.amount", "event_files.kind"]
            if model["origins"]["net_sales"] != sources or model["origins"]["code"] != ["category_map.code"]:
                raise RuntimeError("incomplete lineage")
        return result

    return invoke, timings, dest, env, root


def run_flow(port, token, cur, db, wh, local_api, directory):
    from stage3f_history import extract, latest
    from stage3f_mart import check_chart, read_token, saved_chart
    from stage3f_million import CATEGORIES, load_sales

    invoke, timings, dest, env, root = dbt_runner(port, token, directory)
    invoke("seed", "seed", 0, 1)
    assert cur.execute(
        "SELECT category FROM category_map ORDER BY code"
    ).fetchall() == [(x,) for x in CATEGORIES]
    count = int(os.environ.get("LH_FLOW_ROWS", "10000000"))
    timings["rows"] = count
    timings["load"] = load_sales(cur, 24, count)
    cur.execute("UPDATE mart_sales SET sold_month=DATE '2026-01-01' WHERE id=0")
    cur.execute(
        "CREATE TABLE changed_groups AS SELECT DISTINCT 1 AS seq,sold_month,category FROM mart_sales"
    )
    # An already deleted group can still appear in the initial change log.
    cur.execute("INSERT INTO changed_groups VALUES (1, DATE '2026-02-01', 'Tools')")
    from stage3f_publish import monthly_transaction, publish, save

    journal = dest / "checkpoint.json"
    invoke("initial", "run", 0, 1)
    invoke("quality", "test", 0, 1)
    cur.execute("CREATE TABLE released AS SELECT * FROM monthly")

    cur.execute("CREATE STREAM sales_delta ON TABLE mart_sales")
    save(journal, {"high": 1, "source": latest(cur)})
    from datetime import date

    from stage3f_dashboard import reference

    origin = f"http://localhost:{port}"
    parts = db, "S", "RELEASED"
    fields = {"SOLD_MONTH", "CATEGORY", "CODE", "LINES", "NET_SALES"}

    def oracle(changed):
        ref = reference(
            0, count, {0: None, 23: 100 * int(changed)} if changed else {0: None}
        )[0]
        expected = {k: (v[1], v[2]) for k, v in ref.items()}
        if not changed:
            expected[date(2026, 1, 1), "Books"] = (1, Decimal("0.01"))
        totals = defaultdict(lambda: (0, Decimal(0)))
        for (_, category), (_, amount) in expected.items():
            n, v = totals[category]
            totals[category] = n + 1, v + amount
        return expected, totals

    versions = (oracle(False), oracle(True), oracle(2))
    from stage3f_readers import readers

    def check(label, changed):
        expected, totals = versions[int(changed)]
        started = time.perf_counter()
        rows = cur.execute(
            "SELECT sold_month,category,lines,net_sales FROM released"
        ).fetchall()
        timings[label + "_python"] = time.perf_counter() - started
        assert (
            len(rows) == len(expected)
            and {(m, c): (n, v) for m, c, n, v in rows} == expected
        )
        if label in ("unpublished", "second_before"):
            return
        started = time.perf_counter()
        check_chart(api, cid, profile, parts, totals)
        timings[label + "_bi"] = time.perf_counter() - started

    with (
        read_token(port, cur, db, wh, local_api, token, released=True) as pat,
        saved_chart(origin, pat, parts, fields, "LINES", second_user=True) as (
            api,
            cid,
            profile,
            other,
        ),
    ):
        check("before", False)
        cur.execute("DELETE FROM mart_sales WHERE id=0")
        cur.execute("UPDATE mart_sales SET net_sales=net_sales+1 WHERE id=23")
        started = time.perf_counter()
        source, groups = extract(
            cur,
            json.loads(journal.read_text())["source"],
            2,
            stream=True,
            journal=dest / "extract2.json",
        )
        timings["history"] = time.perf_counter() - started
        assert groups == 2
        with monthly_transaction(cur, journal):
            cur.execute("DELETE FROM monthly WHERE category='Books'")
            cur.execute("UPDATE monthly SET lines=0 WHERE category='Home'")
            assert cur.execute("SELECT COUNT(*) FROM monthly").fetchone() == (96,)
        assert (
            cur.execute(
                "SELECT * FROM monthly ORDER BY sold_month, category"
            ).fetchall()
            == cur.execute(
                "SELECT * FROM released ORDER BY sold_month, category"
            ).fetchall()
        )
        with (
            readers(
                origin, pat, parts, (api, other), cid, profile, versions, timings
            ) as verify_pending,
            monthly_transaction(cur, journal),
        ):
            for label, affected in (("delta", 2), ("retry", 0)):
                report = invoke(label, "run", 1, 2)
                assert cur.execute("SELECT COUNT(*) FROM delta_months").fetchone() == (
                    2,
                )
                assert (
                    report["results"][-1]["adapter_response"]["rows_affected"]
                    == affected
                )
            checks = invoke("final_test", "test", 1, 2)
            batch = {
                "low": 1,
                "high": 2,
                "source": source,
                "model": report["metadata"]["invocation_id"],
                "tests": checks["metadata"]["invocation_id"],
            }
            check("unpublished", False)

            if latest(cur) != source:
                raise RuntimeError("source advanced during build")
            worker = [
                sys.executable,
                str(root / "scripts/stage3f_publish.py"),
                str(journal),
            ]
            stopped = subprocess.run(
                worker + ["--interrupt-after-commit"],
                env=dict(env, LH_BATCH=json.dumps(batch)),
                check=False,
                timeout=90,
            )
            pending = json.loads(journal.read_text())
            if stopped.returncode != -signal.SIGKILL or pending["pending"] != batch:
                raise RuntimeError("publication worker did not stop with pending batch")
            verify_pending()
            started = time.perf_counter()
            subprocess.run(worker, env=env, check=True, timeout=90)
            recovered = json.loads(journal.read_text())
            if (
                recovered["operation"] != pending["operation"]
                or recovered["published"] != batch
            ):
                raise RuntimeError("unexpected recovery")
            timings["restart_reconciliation"] = time.perf_counter() - started
            if publish(cur, journal, batch) != recovered or recovered["high"] != 2:
                raise RuntimeError("checkpoint mismatch")
        check("after", True)
        timings["second_readers"] = {}
        with (
            readers(
                origin,
                pat,
                parts,
                (api, other),
                cid,
                profile,
                versions[1:],
                timings["second_readers"],
            ) as verify_second,
            monthly_transaction(cur, journal),
        ):
            if os.getenv("SHIROKUMA_SESSION_TX") == "1" and count >= 200000:
                from concurrent.futures import ThreadPoolExecutor
                from threading import Barrier

                import shirokumalh as lh
                from stage3f_restart import admin_token

                staged, release = Barrier(3, timeout=120), Barrier(3, timeout=120)

                def writer(changes):
                    with lh.connect(origin, token=admin_token(port)) as conn:
                        c = conn.cursor()
                        c.execute(f"USE WAREHOUSE {wh}")
                        c.execute(f"USE SCHEMA {db}.S")
                        c.execute("BEGIN")
                        for key, d in changes:
                            c.execute(
                                f"UPDATE mart_sales SET net_sales=net_sales{d:+d} WHERE id={key}"
                            )
                        staged.wait()
                        release.wait()
                        start = time.perf_counter()
                        c.execute("COMMIT")
                        return time.perf_counter() - start

                def abort_on_failure(job):
                    if job.exception():
                        staged.abort()
                        release.abort()

                with ThreadPoolExecutor(2) as pool:
                    jobs = [
                        pool.submit(writer, x)
                        for x in ([(23, 1), (60023, 1)], [(120023, -1)])
                    ]
                    for job in jobs:
                        job.add_done_callback(abort_on_failure)
                    staged.wait()
                    try:
                        invoke("staged", "test", 1, 2)
                    finally:
                        release.wait()
                    timings["commit_seconds"] = [job.result() for job in jobs]
                # Key 23 already gained one in the first increment.
                for key, d in [(23, 2), (60023, 1), (120023, -1)]:
                    assert cur.execute(
                        f"SELECT net_sales FROM mart_sales WHERE id={key}"
                    ).fetchone() == (Decimal(key % 997 + 1) / 100 + d,)
            else:
                cur.execute("UPDATE mart_sales SET net_sales=net_sales+1 WHERE id=23")
            started = time.perf_counter()
            checkpoint = dest / "extract3.json"
            cmd = [
                sys.executable,
                str(root / "scripts/stage3f_history.py"),
                str(checkpoint),
                recovered["source"],
                "3",
            ]
            if "LH_ARM" in env:
                stopped = subprocess.run(cmd, env=env, timeout=90, check=False)
                pending = json.loads(checkpoint.read_text())
                assert stopped.returncode == -signal.SIGKILL and "groups" not in pending
                subprocess.run(cmd, env=env, timeout=90, check=True)
                assert (
                    json.loads(checkpoint.read_text())["operation"]
                    == pending["operation"]
                )
            source, groups = extract(
                cur, recovered["source"], 3, stream=True, journal=checkpoint
            )
            timings["next_history"] = time.perf_counter() - started
            assert groups == 1
            run = invoke("second", "run", 2, 3)
            assert run["results"][-1]["adapter_response"]["rows_affected"] == 1
            checks = invoke("second_test", "test", 2, 3)
            if latest(cur) != source:
                raise RuntimeError("source advanced")
            check("second_before", True)
            batch = {
                "low": 2,
                "high": 3,
                "source": source,
                "model": run["metadata"]["invocation_id"],
                "tests": checks["metadata"]["invocation_id"],
            }
            state = publish(cur, journal, batch)
            assert state["high"] == 3
            verify_second()
        check("second_after", 2)
    (dest / "timings.json").write_text(json.dumps(timings, indent=2))
    print("OK integrated", timings)
