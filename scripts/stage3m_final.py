"""Rebuild the recovered mart through dbt and verify its dynamic lineage."""

import json
import os
import sys
from pathlib import Path

import shirokumalh as lh
from shirokumalh.quality import origins, validate
from stage3f_restart import admin_token


def verify(port, work, n):
    from run import DuckDBAdapter, Plugin, dbtRunner

    token = admin_token(port)
    os.environ.update(LH_PORT=str(port), LH_TOKEN=token)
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
CREATE TABLE GD.S.REBUILT AS {{ sql }}
{% endcall %}
{{ return({'relations':[this]}) }}
{% endmaterialization %}""")
    (project / "models/rebuilt.sql").write_text("""{{ config(materialized='rebuilt') }}
WITH totals AS (SELECT category,SUM(cents) AS total FROM GD.S.orders GROUP BY category)
SELECT a.category AS category,a.total-b.cents AS net FROM totals a JOIN GD.S.refunds b ON a.category=b.category""")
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
    with lh.connect(f"http://localhost:{port}", token=token) as conn:
        c = conn.cursor()
        c.execute("USE WAREHOUSE WH")
        c.execute("USE SCHEMA GD.S")
        c.execute("ALTER SESSION SET USE_CACHED_RESULT=FALSE")
        graph = {}
        for row in c.execute("SHOW DYNAMIC TABLES").fetchall():
            for col, parents in json.loads(row[-1]).items():
                graph["GD.S." + row[0].removeprefix("LH_DT_") + "." + col] = parents
        sources = {
            f"GD.S.{table}.{col}"
            for table in ("ORDERS", "REFUNDS")
            for col in ("CATEGORY", "CENTS")
        }
        print("LINEAGE", graph, flush=True)
        assert origins("GD.S.MART_SALES.NET", graph, sources) == sources
        net = n * 50 + 40 + 50 * len(range(500000, n, max(1000000, n // 4)))
        for table in ("REBUILT", "MART_SALES"):
            rows = c.execute(
                f"SELECT category,net FROM {table} ORDER BY category"
            ).fetchall()
            validate(
                (dict(zip(("category", "net"), r, strict=True)) for r in rows),
                key=("category",),
                required=("net",),
                checks={"positive": lambda r: r["net"] > 0},
            )
            assert rows == [("0", net - 1), ("1", net)], rows
            print("VERIFIED", table, rows, flush=True)


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("assertions required")
    verify(int(sys.argv[1]), Path(sys.argv[2]), int(os.environ["LH_FLOW_ROWS"]))
