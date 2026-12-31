"""Run dbt Core against a disposable Quickstart session."""

import json
import os
import runpy
import shutil
import subprocess
import tempfile
import time
from contextlib import contextmanager
from pathlib import Path

from quickstart import check

ROOT = Path(__file__).resolve().parents[1]
MODELS = {"fact", "by_category"}
TESTS = {"fact_keys", "category_counts", "reconcile"}
DETAIL = "SELECT id,category,cents FROM {} ORDER BY id"
GROUPS = "SELECT category,n,priced,total FROM by_category ORDER BY category"
REFERENCE = "SELECT category,count(id),count(cents),sum(cents) FROM sales GROUP BY category ORDER BY category"


def invoke(tmp, env, phase, variables, test=False, timeout=150):
    project = tmp / "project"
    dest = tmp / phase
    cmd = [
        "dbt",
        "test" if test else "run",
        "--exclude",
        "path:models/checks",
        "--project-dir",
        str(project),
        "--profiles-dir",
        str(project),
        "--target-path",
        str(dest),
        "--log-path",
        str(tmp / "logs"),
        "--vars",
        json.dumps(variables),
    ]
    if not test and not variables:
        cmd.append("--full-refresh")
    subprocess.run(cmd, cwd=tmp, env=env, check=True, timeout=timeout)
    events = runpy.run_path(str(ROOT / "clients/dbt/trace_model.py"))["record"](dest)
    expected = TESTS if test else MODELS
    if (
        len(events) != len(expected)
        or {e["node"].split(".")[-1] for e in events} != expected
        or any(e["status"] != ("pass" if test else "success") for e in events)
    ):
        raise ValueError(f"Unexpected dbt results in {phase}")
    print("PASS dbt", phase, sorted(expected), flush=True)
    return events


def snapshot(c, db, phase, verify=None):
    result = []
    for table, sql, oracle in [
        ("fact", DETAIL.format("fact"), DETAIL.format("sales")),
        ("by_category", GROUPS, REFERENCE),
    ]:
        if table == "fact" and verify:
            result.append(verify(phase))
            continue
        rows = c.execute(sql).fetchall()
        check(rows, db.execute(oracle).fetchall(), f"{phase} {table} vs DuckDB")
        result.append(rows)
    return result


def changed_keys(c, batch):
    rows = c.execute(
        f"SELECT id,category FROM mart_inbox WHERE batch_id={batch}"
    ).fetchall()
    if not rows or any(type(x) is not int for row in rows for x in row):
        raise ValueError("Expected non-null integer Stream keys")
    return {
        "ids": sorted({r[0] for r in rows}),
        "categories": sorted({r[1] for r in rows}),
    }


def batch_state(c):
    """One writer, no concurrent sales changes. Never skip an unfinished batch."""
    inbox = [
        row[0]
        for row in c.execute(
            "SELECT DISTINCT batch_id FROM mart_inbox ORDER BY batch_id"
        ).fetchall()
    ]
    done = [
        row[0]
        for row in c.execute(
            "SELECT batch_id FROM mart_done ORDER BY batch_id"
        ).fetchall()
    ]
    if (
        any(type(x) is not int for x in inbox + done)
        or inbox != list(range(1, len(inbox) + 1))
        or done != inbox[: len(done)]
        or len(inbox) - len(done) not in (0, 1)
    ):
        raise RuntimeError("Inconsistent mart batch history")
    return len(done), inbox[-1] if len(inbox) != len(done) else None


def pending_keys(c, pending):
    if c.execute("SELECT COUNT(*) FROM mart_stream").fetchone() != (0,):
        raise RuntimeError("Sales changed before recovery of the pending batch")
    return pending, changed_keys(c, pending)


def next_batch(c):
    """Resume an interrupted batch before taking a fresh Stream window."""
    done, pending = batch_state(c)
    if pending is not None:
        return pending_keys(c, pending)
    c.execute(f"INSERT INTO mart_inbox SELECT {done + 1},id,category FROM mart_stream")
    if c.execute("SELECT COUNT(*) FROM mart_stream").fetchone() != (0,):
        raise RuntimeError("Stream window not consumed")
    pending = batch_state(c)[1]
    return None if pending is None else (pending, changed_keys(c, pending))


def require_batch(c):
    result = next_batch(c)
    if result is None:
        raise RuntimeError("Expected sales changes")
    return result


@contextmanager
def mart_session(port, token):
    import shirokumalh as lh

    with lh.connect(f"http://127.0.0.1:{port}", token=token) as connection:
        cursor = connection.cursor()
        cursor.execute("USE WAREHOUSE WH")
        cursor.execute("USE SCHEMA GD.S")
        cursor.execute("ALTER SESSION SET USE_CACHED_RESULT=FALSE")
        yield cursor


def mark_done(c, batch):
    """Call only after both model tests and the external comparison succeed."""
    done, pending = batch_state(c)
    if type(batch) is not int or batch < 1:
        raise ValueError("Expected a positive integer batch")
    if batch <= done:
        return
    if batch != pending:
        raise RuntimeError("Cannot complete an unknown batch")
    pending_keys(c, pending)
    c.execute(f"INSERT INTO mart_done VALUES ({batch})")
    check(batch_state(c), (batch, None), "durable batch completion")


def interrupt(tmp, env, c, variables, previous):
    # Missing category keys deliberately fail only the downstream materialization.
    try:
        invoke(tmp, env, "interrupted", {"ids": variables["ids"]})
    except subprocess.CalledProcessError as exc:
        report = json.loads((tmp / "interrupted/run_results.json").read_text())
        statuses = {
            r["unique_id"].split(".")[-1]: r["status"] for r in report["results"]
        }
        if (
            exc.returncode != 1
            or statuses != {"fact": "success", "by_category": "error"}
            or "Missing change keys" not in str(report)
        ):
            raise
    else:
        raise RuntimeError("Expected interruption between committed models")
    check(c.execute(GROUPS).fetchall(), previous, "unchanged downstream model")
    check(
        c.execute("SELECT count(*) FROM fact WHERE id=3").fetchone(),
        (0,),
        "upstream cancellation",
    )
    print("PASS interrupted dbt run; restarting from persisted Stream keys", flush=True)


def run_mart(port, token, c, db, tlc, scale=None, verify=None, bi=False):
    env = {k: v for k, v in os.environ.items() if not k.startswith(("DBT_", "LH_"))}
    env.update(
        PYTHONPATH="",
        LH_PORT=str(port),
        DBT_ENV_SECRET_LH_TOKEN=token,
        DBT_SEND_ANONYMOUS_USAGE_STATS="false",
    )
    with tempfile.TemporaryDirectory() as directory:
        tmp = Path(directory)
        shutil.copytree(ROOT / "samples/quickstart/dbt", tmp / "project")
        project = tmp / "project"
        for args in [["seed"], ["run", "--select", "path:models/checks"]]:
            subprocess.run(
                ["dbt", *args, "--profiles-dir", str(project)],
                cwd=project,
                env=env,
                check=True,
                timeout=150,
            )
        check(
            c.execute("SELECT code,label FROM code_copy ORDER BY code").fetchall(),
            [(10, "standard"), (20, "特別")],
            "seed → view → table",
        )
        history = {}

        def build(phase, variables):
            start = time.perf_counter()
            timeout = 600 if scale else 150
            events = invoke(tmp, env, phase, variables, timeout=timeout)
            print(
                "DBT_SECONDS", phase, round(time.perf_counter() - start, 3), flush=True
            )
            tests = invoke(tmp, env, phase + "_tests", variables, True, timeout=timeout)
            history[phase] = snapshot(c, db, phase, verify), events, tests
            return history[phase]

        initial, _, _ = build("initial", {})
        late = (scale or (10000 if tlc else 1000)) + 1
        c.execute("CREATE STREAM mart_stream ON TABLE sales")
        c.execute("CREATE TABLE mart_inbox(batch_id BIGINT,id BIGINT,category BIGINT)")
        c.execute("CREATE TABLE mart_done(batch_id BIGINT)")
        if os.getenv("LH_MART_RECOVERY"):
            from mart_resume import freeze

            c.execute(
                "CREATE TABLE mart_ops(batch_id BIGINT,detail_op VARCHAR,summary_op VARCHAR)"
            )
            for sql in (
                "CREATE ROLE BI_READ",
                "GRANT ROLE BI_READ TO USER ADMIN",
                "GRANT USAGE ON WAREHOUSE WH TO ROLE BI_READ",
                "ALTER USER ADMIN SET DEFAULT_WAREHOUSE = WH",
                "GRANT USAGE ON DATABASE GD TO ROLE BI_READ",
                "GRANT USAGE ON SCHEMA GD.S TO ROLE BI_READ",
            ):
                c.execute(sql)
            freeze(c, 0)
            c.execute("GRANT SELECT ON TABLE GD.S.MART_DONE TO ROLE BI_READ")
        new_category = max(row[0] for row in initial[1]) + 1
        for sql in [
            f"UPDATE sales SET cents=12345,category={new_category} WHERE id=1",
            "UPDATE sales SET cents=NULL WHERE id=2",
            "DELETE FROM sales WHERE id=3",
            f"INSERT INTO sales VALUES ({late},{new_category},555)",
        ]:
            c.execute(sql)
            db.execute(sql)
        batch, window = require_batch(c)
        if os.getenv("LH_MART_RECOVERY"):
            from mart_fault import exercise
            from mart_resume import operations

            exercise(
                port,
                tmp,
                dict(env, **operations(c, batch)),
                window,
                db,
                initial[1],
                verify,
            )
            return
        if not scale and not bi:
            interrupt(tmp, env, c, window, initial[1])
        # Reopen the SQL session, without supplying a batch ID or change keys.
        with mart_session(port, token) as cursor:
            if batch_state(cursor)[1] is None:
                raise RuntimeError("Expected a pending batch")
            recovered, variables = require_batch(cursor)
        check((recovered, variables), (batch, window), "recovered pending batch")
        if bi:
            from quickstart_publish import publish as publish_bi

            publish_bi(
                port,
                tmp,
                initial[1],
                db.execute(REFERENCE).fetchall(),
                lambda: build("incremental", variables),
                tlc,
                scale,
            )
            with mart_session(port, token) as restarted:
                mark_done(restarted, recovered)
            return
        incremental, _, _ = build("incremental", variables)
        mark_done(c, recovered)
        mark_done(c, recovered)  # Repeat acknowledgement after a lost response.
        replay, _, _ = build("repeat", variables)
        rebuilt, _, _ = build("rebuilt", {})
        for table, expected, repeated, full in zip(
            ("fact", "by_category"), incremental, replay, rebuilt, strict=True
        ):
            if table == "fact" and verify:
                # Each fact was compared to the same unchanged DuckDB relation in full.
                if expected != repeated or expected != full:
                    raise ValueError("Inconsistent Iceberg row counts")
                continue
            check(repeated, expected, f"repeat {table}")
            check(full, expected, f"incremental vs rebuilt {table}")
        sql = f"DELETE FROM sales WHERE category={new_category}"
        c.execute(sql)
        db.execute(sql)
        last, variables = require_batch(c)
        final, _, _ = build("last_category_removed", variables)
        if any(row[0] == new_category for row in final[1]):
            raise RuntimeError("Stale category after last cancellation")
        mark_done(c, last)
        check(batch_state(c), (2, None), "all batches complete")
        publish(tlc, history, scale)


def report_html(tlc, history, scale=None):
    name = "NYC TLC · 2019-01" if tlc else "合成売上"
    if scale == 10000000:
        name = "NYC TLC · 2019-01 / 02"
    stages = []
    for phase, (data, events, tests) in history.items():
        models = {e["table"]: e for e in events}
        for table, parent, origins in [
            (
                "fact",
                "source.quick_mart.raw.sales",
                {
                    "id": ["sales.id"],
                    "category": ["sales.category"],
                    "cents": ["sales.cents"],
                },
            ),
            (
                "by_category",
                "model.quick_mart.fact",
                {
                    "category": ["sales.category"],
                    "n": ["sales.id"],
                    "priced": ["sales.cents"],
                    "total": ["sales.cents"],
                },
            ),
        ]:
            if (
                models[table]["parents"] != [parent]
                or models[table]["origins"] != origins
            ):
                raise ValueError(f"Unexpected lineage: {models[table]}")
        passed = {t["node"].split(".")[-1] for t in tests if t["status"] == "pass"}
        if passed != TESTS:
            raise ValueError("Incomplete quality checks")
        stages.append(
            f"<tr><th>{phase}</th><td>{data[0] if scale else len(data[0]):,}</td><td>{len(data[1])}</td>"
            + "".join("<td>✓ 合格</td>" for _ in sorted(passed))
            + "</tr>"
        )
    data, events, _ = history["rebuilt"]
    models = {e["table"]: e for e in events}
    note = "追加区分は実在の支払方法を表しません。" if tlc else ""
    lines = "".join(
        f"<li>{origin[0]} → {table}.{key}</li>"
        for table in ("fact", "by_category")
        for key, origin in models[table]["origins"].items()
    )
    totals = "".join(
        f"<tr><th>{key}</th><td>{n:,}</td><td>{priced:,}</td><td>{format(total, ',') if total is not None else 'NULL'}</td></tr>"
        for key, n, priced, total in data[1]
    )
    return f"""<!doctype html><html lang="ja"><meta charset="utf-8">
<title>{name} | dbt</title>
<style>body{{font:16px/1.7 system-ui;color:#143445;max-width:900px;margin:4% auto;padding:1rem}}
h2{{margin-top:2rem}}table{{border-collapse:collapse;width:100%}}th,td{{padding:.55rem;border-bottom:1px solid #bed1db;text-align:right}}
th:first-child{{text-align:left}}p,thead{{background:#e7f6f3;color:#095b52;padding:1em}}li{{font-family:monospace}}</style>
<main><small>SHIROKUMALH / DBT QUICKSTART</small><h1>{name}</h1>
<p>✓ 増分更新・再適用・全再構築の明細と集計が一致。各段階で DuckDB と照合済み。</p>
<h2>品質検査</h2><table><thead><tr><th>工程</th><th>明細</th><th>区分</th><th>集計の妥当性</th><th>明細キー</th><th>件数・金額照合</th></tr></thead>
{"".join(stages)}</table>
<h2>リネージュ</h2><p>sales（入力） → fact（明細） → by_category（集計）</p>
全再構築時の値の由来。絞り込み・グループ化条件を除く。<ul>{lines}</ul>
<h2>全再構築時の集計（最終取消前）</h2>訂正・取消・遅着は模擬データです。{note}
<table><thead><tr><th>区分</th><th>件数</th><th>金額あり</th><th>合計（セント）</th></tr></thead>{totals}</table></main></html>"""


def publish(tlc, history, scale):
    out = ROOT / "target/demo-dbt"
    if out.is_symlink() or out.parent.is_symlink():
        raise ValueError("Unexpected report directory symlink")
    out.mkdir(parents=True, exist_ok=True)
    report = out / (
        f"tlc-{scale}.html" if scale else "tlc.html" if tlc else "sales.html"
    )
    with tempfile.TemporaryDirectory(dir=out) as tmp:
        path = Path(tmp) / report.name
        path.write_text(report_html(tlc, history, scale), encoding="utf-8")
        path.replace(report)
    print(f"PASS dbt lineage and quality: {report}", flush=True)
