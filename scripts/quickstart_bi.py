"""Disposable Superset dashboard with two independent chart clients."""

import json
import os
import secrets
import signal
import sys
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from statistics import median
from threading import Event

import bi_e2e as bi
import shirokumalh as lh
from stage3f_mart import read_token, reader_pat
from stage3f_restart import admin_token
from stage3f_scale import ResidentMemory
from stage3i_publication import local_api


def save(api, origin, title, pair=("SALES", "BY_CATEGORY")):
    dbid = int(
        api.create_database(title, bi.build_live_uri(origin, ("GD", "S", "SALES")))[
            "id"
        ]
    )
    did = api.request(
        "POST", "/api/v1/dashboard/", expected=201, json={"dashboard_title": title}
    )["id"]
    layout = {
        "DASHBOARD_VERSION_KEY": "v2",
        "HEADER_ID": {"type": "HEADER", "id": "HEADER_ID", "meta": {"text": title}},
        "ROOT_ID": {"type": "ROOT", "id": "ROOT_ID", "children": ["GRID_ID"]},
        "GRID_ID": {
            "type": "GRID",
            "id": "GRID_ID",
            "parents": ["ROOT_ID"],
            "children": ["ROW-bi"],
        },
        "ROW-bi": {
            "type": "ROW",
            "id": "ROW-bi",
            "parents": ["ROOT_ID", "GRID_ID"],
            "children": [],
            "meta": {"background": "BACKGROUND_TRANSPARENT"},
        },
    }
    charts = []
    for table, metric, label in [
        (pair[0], "CENTS", "原表"),
        (pair[1], "TOTAL", "事前集計"),
    ]:
        dataset = api.create_dataset(dbid, "GD", "S", table)
        ds = int(dataset["id"])
        types = {x["column_name"]: x["type"] for x in dataset["data"]["columns"]}
        profile = {
            "group_col": {"name": "CATEGORY"},
            "metric_col": {"name": metric, "type": types[metric]},
            "metric_label": "cents",
            "metric_option": "metric_cents",
        }
        params, ctx = bi.build_chart_payload(ds, profile)
        params["column_config"] = {
            key: {"d3NumberFormat": ",.0f"} for key in ("count", "cents")
        }
        q = ctx["queries"][0]
        if table == pair[1]:
            params["metrics"][0] = dict(
                params["metrics"][1],
                column={"column_name": "N", "type": types["N"]},
                label="count",
                optionName="metric_lines",
            )
        q["orderby"] = [[params["metrics"][1], False]]
        name = label + " ／ 区分別件数・金額（セント）"
        cid = api.create_chart(ds, name, params, ctx)
        api.request("PUT", f"/api/v1/chart/{cid}", json={"dashboards": [did]})
        key = f"CHART-{cid}"
        layout["ROW-bi"]["children"].append(key)
        layout[key] = {
            "type": "CHART",
            "id": key,
            "children": [],
            "parents": ["ROOT_ID", "GRID_ID", "ROW-bi"],
            "meta": {
                "chartId": cid,
                "sliceName": name,
                "height": 44,
                "width": 6,
                "uuid": api.get_chart(cid)["uuid"],
            },
        }
        charts.append(cid)
    api.request(
        "PUT",
        f"/api/v1/dashboard/{did}",
        json={"position_json": json.dumps(layout), "published": True},
    )
    return did, charts


def fetch(api, cid, upper=None):
    ctx = api.get_chart(cid)["query_context"]
    start = time.perf_counter()
    result = api.post_chart_data(
        ctx, force=True, where=f"CATEGORY < {upper}" if upper else None
    )
    if result.get("is_cached") or (upper and str(upper) not in result["query"]):
        raise ValueError("Unexpected chart cache or filter")
    data = result["data"]
    return sorted([[r["CATEGORY"], r["count"], r["cents"]] for r in data]), (
        time.perf_counter() - start
    ) * 1000


def measure(api, other, charts, c, tmp):
    old, new = json.loads((tmp / "expected.json").read_text())
    stop = Event()
    ready = [Event() for _ in range(3)]

    def watch(idx, client):
        seen = [0, 0]
        while not stop.is_set():
            if client:
                rows, _ = fetch(client, charts[1])
            else:
                rows = [
                    list(r)
                    for r in c.execute(
                        "SELECT category,n,total FROM by_category ORDER BY category"
                    ).fetchall()
                ]
            if rows not in (old, new):
                raise ValueError("Partial publication")
            if seen[1] and rows == old:
                raise ValueError("Publication went backwards")
            seen[int(rows == new)] += 1
            ready[idx].set()
            stop.wait(0.05)
        return seen

    start = time.monotonic()
    with ThreadPoolExecutor(max_workers=3) as pool:
        jobs = [
            pool.submit(watch, i, client) for i, client in enumerate((api, other, None))
        ]
        try:
            while not (tmp / "done").exists():
                for job in jobs:
                    if job.done():
                        job.result()
                if all(e.is_set() for e in ready) and not (tmp / "ready").exists():
                    (tmp / "ready").touch()
                if time.monotonic() - start > 1800:
                    raise TimeoutError("waiting for dbt")
                time.sleep(0.05)
        finally:
            stop.set()
    counts = [job.result() for job in jobs]
    if not all(before and after for before, after in counts):
        raise RuntimeError(f"Missing reader overlap: {counts}")
    print("BI_READS before/after", counts, flush=True)
    samples = [[], []]
    for i in range(6):
        for idx in (i % 2, 1 - i % 2):
            rows, ms = fetch((api, other)[i % 2], charts[idx])
            if rows != new:
                raise ValueError((idx, rows, new))
            samples[idx].append(round(ms, 2))
    print("BI_MS raw/aggregate", samples, flush=True)
    varied = [[], []]
    for i in range(6):
        upper = max(r[0] for r in new) + 1000 + i
        for idx in (i % 2, 1 - i % 2):
            rows, ms = fetch((api, other)[i % 2], charts[idx], upper)
            if rows != new:
                raise ValueError("Filtered chart changed totals")
            varied[idx].append(round(ms, 2))
    print("BI_VARIED_MS", varied, flush=True)
    return [median(s[1:]) for s in samples + varied], counts


def run(port, tmp, title):
    token = admin_token(port)
    origin = f"http://localhost:{port}"
    with lh.connect(origin, token=token) as conn:
        c = conn.cursor()
        for sql in [
            "USE WAREHOUSE WH",
            "USE SCHEMA GD.S",
            "ALTER SESSION SET USE_CACHED_RESULT=FALSE",
        ]:
            c.execute(sql)
        recovering = os.getenv("LH_MART_RECOVERY")
        reader = (
            reader_pat(port, local_api, token)
            if recovering
            else read_token(port, c, "GD", "WH", local_api, token, sales=True)
        )
        with reader as pat:
            if not recovering:
                c.execute("GRANT SELECT ON TABLE GD.S.BY_CATEGORY TO ROLE BI_READ")
            server = bi.SupersetFixtureServer(
                bi_python=sys.executable,
                pat=pat,
                shirokumalh_pythonpaths=[
                    Path(p).resolve() for p in ("clients/python", "clients/bi")
                ],
            )
            server.second_password = secrets.token_urlsafe(24)
            try:
                server.start()
                api = bi.SupersetApi(
                    server.base_url, server.admin_user, server.admin_password
                )
                other = bi.SupersetApi(
                    server.base_url, "analyst2", server.second_password
                )
                api.login()
                other.login()
                if title == "Models" and os.getenv("LH_MULTI"):
                    from stage7_models import exercise

                    exercise(
                        c,
                        tmp,
                        origin,
                        api,
                        other,
                        save,
                        fetch,
                        int(os.environ["LH_GENERATION_SIZE"]),
                    )
                    return
                if title == "Generations" and os.getenv("LH_GENERATION_SIZE"):
                    from stage7_charts import exercise

                    exercise(
                        c,
                        tmp,
                        origin,
                        api,
                        other,
                        save,
                        fetch,
                        int(os.environ["LH_GENERATION_SIZE"]),
                    )
                    return
                if os.getenv("LH_MART_RECOVERY"):
                    from mart_observe import observe

                    with lh.connect(origin, token=pat) as reader_conn:
                        observe(
                            api, other, reader_conn.cursor(), origin, tmp, save, fetch
                        )
                    return
                did, charts = save(api, origin, title)
                with ResidentMemory().monitor() as memory:
                    memory.enter("refresh", server.process)
                    ms, counts = measure(api, other, charts, c, tmp)
                rss = memory.peaks["refresh"]
                print("RSS_KIB", rss, flush=True)
                work = Path(os.environ["LH_BI_WORK"])
                (work / "restart").touch()
                deadline = time.monotonic() + 150
                while not (work / "resumed").exists():
                    if time.monotonic() > deadline:
                        raise TimeoutError("engine restart")
                    time.sleep(0.1)
                expected = json.loads((tmp / "expected.json").read_text())[1]
                for client in (api, other):
                    for cid in charts:
                        if fetch(client, cid)[0] != expected:
                            raise ValueError("BI mismatch after engine restart")
                if c.execute("SELECT COUNT(*) FROM mart_stream").fetchone() != (0,):
                    raise ValueError("Unexpected Stream backlog")
                actual = c.execute(
                    "SELECT category,n,total FROM by_category ORDER BY category"
                ).fetchall()
                if [list(row) for row in actual] != expected:
                    raise ValueError("Python mismatch after engine restart")
                print("PASS BI restart", flush=True)
                view = bi.run_browser_evidence(
                    base_url=server.base_url,
                    user=server.admin_user,
                    password=server.admin_password,
                    chart_id=charts[0],
                    dashboard_id=did,
                    phase="dashboard",
                    evidence_dir=tmp,
                    expected=["原表", "事前集計"],
                    dashboard_rows=[f"{k} {n:,} {total:,}" for k, n, total in expected],
                    secrets_list=[
                        pat,
                        token,
                        server.admin_password,
                        server.second_password,
                        server.secret_key,
                    ],
                )
                print("DISPLAY_MS", view["display_ms"], flush=True)
                (tmp / "timing.json").write_text(
                    json.dumps([ms, rss, counts, view["display_ms"]])
                )
            finally:
                server.stop()


def install_termination_handler():
    # Background jobs may inherit SIG_IGN for SIGINT from the shell.
    def terminate(signum, frame):
        raise SystemExit(128 + signum)

    signal.signal(signal.SIGTERM, terminate)


if __name__ == "__main__":
    install_termination_handler()
    run(int(sys.argv[1]), Path(sys.argv[2]), sys.argv[3])
