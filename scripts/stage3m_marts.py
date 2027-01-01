"""Three dbt marts, DB-API and real Superset chart queries in a temporary stack."""

import json
import os
import subprocess
import sys
from pathlib import Path

import shirokumalh as lh
from stage3f_restart import admin_token

MARTS = {"SALES": ("cents", 90), "CUSTOMERS": ("visits", 7), "INVENTORY": ("units", -2)}
WINDOW = "event_at >= TIMESTAMP '2024-02-29 00:00:00' AND event_at < TIMESTAMP '2024-03-01 00:00:00'"
MACRO = (
    """{% materialization local_mart, adapter='duckdb' %}
{% call statement('main') %}/*lh*/
CREATE TABLE GD.S.{{ adapter.quote(model.name) }} AS {{ sql }}
{% endcall %}
{% call statement('duplicate',fetch_result=True) %}/*lh*/
SELECT a.id, b.id FROM GD.S.dim a CROSS JOIN GD.S.dim b WHERE a.id=1 AND b.id=2
{% endcall %}
{% set pair = load_result('duplicate')['table'] %}
{% if pair.rows[0][0] != 1 or pair.rows[0][1] != 2 %}
{{ exceptions.raise_compiler_error('duplicate ID overwritten') }}
{% endif %}
{% call statement('verify',fetch_result=True) %}/*lh*/
SELECT SUM(net) AS "Net Sales", COUNT(*) AS "Rows"
FROM GD.S.{{ adapter.quote(model.name) }} WHERE """
    + WINDOW
    + """
{% endcall %}
{% set t = load_result('verify')['table'] %}
{% if t.rows[0]['Net Sales'] != config.get('expected') or t.rows[0]['Rows'] != 2 %}
{{ exceptions.raise_compiler_error('unexpected mart result') }}
{% endif %}
{{ return({'relations':[this]}) }}
{% endmaterialization %}"""
)


def build(port, work):
    from run import DuckDBAdapter, Plugin, dbtRunner

    token = admin_token(port)
    os.environ.update(LH_PORT=str(port), LH_TOKEN=token)
    Plugin.adapter = DuckDBAdapter
    project = work / "marts"
    for folder in ("models", "macros"):
        (project / folder).mkdir(parents=True)
    (project / "dbt_project.yml").write_text(
        "name: marts\nversion: '1.0'\nprofile: lh_sales\n"
    )
    (project / "macros/build.sql").write_text(MACRO)
    with lh.connect(f"http://localhost:{port}", token=token) as conn:
        c = conn.cursor()
        for sql in [
            "CREATE WAREHOUSE WH",
            "USE WAREHOUSE WH",
            "CREATE DATABASE GD",
            "CREATE SCHEMA GD.S",
            "USE SCHEMA GD.S",
            "CREATE TABLE facts(id BIGINT,event_at TIMESTAMP,cents BIGINT,visits BIGINT,units BIGINT)",
            "CREATE TABLE dim(id BIGINT,category VARCHAR)",
            "INSERT INTO dim VALUES(1,'雪'),(2,'氷')",
            """INSERT INTO facts VALUES (2,'2024-02-28 23:59:59',999,999,999),
        (1,'2024-02-29 00:00:00',100,3,-3),(1,'2024-02-29 23:59:59',-10,4,1),
        (2,'2024-03-01 00:00:00',999,999,999)""",
        ]:
            c.execute(sql)
        for name, (metric, total) in MARTS.items():
            (project / f"models/MART_{name}.sql").write_text(
                "{{ config(materialized='local_mart', expected="
                + str(total)
                + ") }}\n"
                + """WITH j AS (SELECT f.id AS "Fact Key", d.id AS "Dim Key", f.event_at, d.category, f."""
                + metric
                + """ AS net
                FROM GD.S.facts f JOIN GD.S.dim d ON f.id=d.id)
                SELECT "Fact Key" AS lines, event_at,category,net FROM j WHERE "Fact Key"="Dim Key" """
            )
        res = dbtRunner().invoke(
            [
                "run",
                "--project-dir",
                str(project),
                "--profiles-dir",
                str(Path("clients/dbt").resolve()),
            ]
        )
        assert res.success and len(res.result) == 3, res.exception
        for name, (_, total) in MARTS.items():
            assert c.execute(
                f"SELECT category,COUNT(*),SUM(net) FROM MART_{name} WHERE {WINDOW} GROUP BY category"
            ).fetchall() == [("雪", 2, total)]
    env = dict(os.environ, PYTHONPATH="clients/python:clients/bi/tests:clients/bi")
    env.pop("LH_TOKEN")
    subprocess.run(
        [os.environ["LH_BI_PYTHON"], "-B", __file__, str(port), "bi"],
        env=env,
        check=True,
    )


def charts(port, *, trace_ids=False):
    import bi_e2e as bi

    chart_ids = []
    from stage3f_mart import read_token, saved_chart
    from stage3i_publication import local_api

    origin = f"http://localhost:{port}"
    token = admin_token(port)
    with (
        lh.connect(origin, token=token) as admin,
        read_token(port, admin.cursor(), "GD", "WH", local_api, token) as pat,
    ):
        for name, (_, total) in MARTS.items():
            if name != "SALES":
                admin.execute(f"GRANT SELECT ON TABLE GD.S.MART_{name} TO ROLE BI_READ")
            with saved_chart(
                origin,
                pat,
                ("GD", "S", "MART_" + name),
                {"CATEGORY", "EVENT_AT", "NET", "LINES"},
                "LINES",
                metric="NET",
            ) as (api, cid, profile):
                ctx = json.loads(api.get_chart(cid)["query_context"])
                q = ctx["queries"][0]
                q.update(granularity="EVENT_AT", time_range="2024-02-29 : 2024-03-01")
                result = api.post_chart_data(json.dumps(ctx), force=True)
                if trace_ids:
                    (qid,) = api.chart_ids
                    chart_ids.append(qid)
                print(name, result["query"], flush=True)
                assert bi.chart_aggregate(result, profile) == {"雪": (2, total)}, (
                    result["data"]
                )
                q.update(is_timeseries=True)
                for grain, stamp in [
                    ("P1D", 1709164800000),
                    ("P1M", 1706745600000),
                    ("P1Y", 1704067200000),
                    ("PT1H", None),
                ]:
                    q["extras"]["time_grain_sqla"] = grain
                    result = api.post_chart_data(json.dumps(ctx), force=True)
                    if trace_ids:
                        (qid,) = api.chart_ids
                        chart_ids.append(qid)
                    assert "DATE_TRUNC" in result["query"].upper()
                    values = sorted(
                        (r["__timestamp"], r["CATEGORY"], r["count"], r["SUM(NET)"])
                        for r in result["data"]
                    )
                    print(name, grain, values, flush=True)
                    if stamp is not None:
                        assert values == [(stamp, "雪", 2, total)]
                    else:
                        a, b = {
                            "SALES": (100, -10),
                            "CUSTOMERS": (3, 4),
                            "INVENTORY": (-3, 1),
                        }[name]
                        assert values == [
                            (1709164800000, "雪", 1, a),
                            (1709247600000, "雪", 1, b),
                        ]
        if trace_ids:
            from stage6_ids import verify_ids

            assert len(chart_ids) == 5 * len(MARTS)
            verify_ids(admin.cursor(), "Superset", chart_ids)


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("assertions required")
    port = int(sys.argv[1])
    if sys.argv[2] == "bi":
        charts(port)
    else:
        build(port, Path(sys.argv[2]))
