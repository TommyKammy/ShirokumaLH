import json
import os
import sys
from pathlib import Path

import shirokumalh as lh
from stage3f_restart import admin_token


def build(port, work):
    from run import DuckDBAdapter, Plugin, dbtRunner

    token = admin_token(port)
    os.environ.update(LH_PORT=str(port), LH_TOKEN=token, LH_DBT_WAREHOUSE="WH")
    Plugin.adapter = DuckDBAdapter
    project = work / "final"
    for folder in ("models", "macros"):
        (project / folder).mkdir(parents=True)
    (project / "dbt_project.yml").write_text(
        "name: finalcheck\nversion: '1.0'\nprofile: lh_sales\n"
    )
    (
        project / "macros/check.sql"
    ).write_text("""{% materialization rebuilt, adapter='duckdb' %}
{% call statement('main') %}/*lh*/
CREATE TABLE GD.S.MART_SALES AS {{ sql }}
{% endcall %}
{{ return({'relations':[this]}) }}
{% endmaterialization %}""")
    (project / "models/rebuilt.sql").write_text("""{{ config(materialized='rebuilt') }}
SELECT CAST(payment_type AS VARCHAR) AS category,COUNT(*) AS lines,
CAST(SUM(CAST(ROUND(total_amount*100) AS BIGINT)) AS BIGINT) AS net
FROM GD.S.trips GROUP BY payment_type""")
    result = dbtRunner().invoke(
        [
            "run",
            "--project-dir",
            str(project),
            "--profiles-dir",
            str(Path("clients/dbt").resolve()),
        ]
    )
    assert result.success and len(result.result) == 1, result.exception


def check(mode, port, work):
    expected = json.loads((work / "expected.json").read_text())
    if mode == "dbt":
        build(port, work)
    token = admin_token(port)
    origin = f"http://localhost:{port}"
    with lh.connect(origin, token=token) as conn:
        c = conn.cursor()
        c.execute("USE WAREHOUSE WH")
        c.execute("USE SCHEMA GD.S")
        assert sorted(
            c.execute("SELECT category,lines,net FROM mart_sales").fetchall()
        ) == sorted(map(tuple, expected))
        if mode == "bi":
            import time

            import bi_e2e as bi
            from stage3f_mart import read_token, saved_chart
            from stage3i_publication import local_api

            with (
                read_token(port, c, "GD", "WH", local_api, token) as pat,
                saved_chart(
                    origin,
                    pat,
                    ("GD", "S", "MART_SALES"),
                    {"CATEGORY", "LINES", "NET"},
                    "LINES",
                    metric="NET",
                ) as (api, cid, profile),
            ):
                ctx = api.get_chart(cid)["query_context"]
                t = time.monotonic()
                result = api.post_chart_data(ctx, force=True)
                print("CHART", time.monotonic() - t, flush=True)
                actual = bi.chart_aggregate(result, profile)
                assert not result.get("is_cached") and actual == {
                    k: (1, v) for k, _, v in expected
                }, actual
        print("CLIENT MATCH", mode, len(expected), flush=True)


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("assertions required")
    check(sys.argv[1], int(sys.argv[2]), Path(sys.argv[3]))
