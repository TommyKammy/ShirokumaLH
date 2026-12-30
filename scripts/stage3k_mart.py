"""Local JSON ledger, month replacement via dbt MERGE and an independent oracle."""

import json
import os
import sys
import time
from pathlib import Path

import shirokumalh as lh
from run import DuckDBAdapter, Plugin, dbtRunner
from stage3f_restart import admin_token

MODEL = """{{ config(materialized='json_month') }}
SELECT period, sku, COUNT(*) AS lines, SUM(cents) AS net
FROM (SELECT period, PARSE_JSON(doc):sku::BIGINT AS sku,
 PARSE_JSON(doc):cents::BIGINT AS cents FROM GD.S.raw_orders
 {% if var('delta') %} WHERE period IN (SELECT DISTINCT period FROM GD.S.raw_orders WHERE arrival >= {{ var('watermark') }}) {% endif %}) e
GROUP BY period, sku"""

MACRO = """{% materialization json_month, adapter='duckdb' %}
{% call statement('main') %}/*lh*/
{% if var('delta') %}
MERGE INTO GD.S.ledger t USING ({{ sql }}) s
ON t.period=s.period AND t.sku=s.sku
WHEN MATCHED THEN UPDATE SET lines=s.lines, net=s.net
WHEN NOT MATCHED THEN INSERT (period,sku,lines,net) VALUES(s.period,s.sku,s.lines,s.net)
{% else %}
CREATE TABLE GD.S.{{ var('dest') }} AS {{ sql }}
{% endif %}
{% endcall %}
{{ return({'relations':[this]}) }}
{% endmaterialization %}"""


def expected(size, batches):
    totals = {}
    for b in range(batches):
        for sku in range(10):
            key = (0 if b == 18 else b, sku)
            count, amount = totals.get(key, (0, 0))
            qty = size // 10
            sign = -1 if b == 18 else 1
            totals[key] = count + qty, amount + sign * qty * (sku + 1) * 100
    return sorted((*k, *v) for k, v in totals.items())


def run(port, work):
    n = int(os.getenv("LH_FLOW_ROWS", "10000000"))
    if not __debug__:
        raise RuntimeError("assertions required")
    assert 200 <= n <= 10000000 and n % 200 == 0
    size = n // 20
    token = admin_token(port)
    os.environ.update(LH_PORT=str(port), LH_TOKEN=token)
    Plugin.adapter = DuckDBAdapter
    project = work / "orders"
    for folder in ("models", "macros"):
        (project / folder).mkdir(parents=True)
    (project / "dbt_project.yml").write_text(
        "name: orders\nversion: '1.0'\nprofile: lh_sales\n"
    )
    (project / "models/orders.sql").write_text(MODEL)
    (project / "macros/build.sql").write_text(MACRO)
    profiles = Path(__file__).resolve().parents[1] / "clients/dbt"
    runner = dbtRunner()
    with lh.connect(f"http://localhost:{port}", token=token) as conn:
        c = conn.cursor()
        for sql in [
            "CREATE WAREHOUSE WH",
            "USE WAREHOUSE WH",
            "CREATE DATABASE GD",
            "CREATE SCHEMA GD.S",
            "USE SCHEMA GD.S",
            "ALTER SESSION SET USE_CACHED_RESULT=FALSE",
            "CREATE TABLE raw_orders(arrival BIGINT, period BIGINT, doc VARCHAR)",
        ]:
            c.execute(sql)

        def build(dest, delta, batches):
            start = time.monotonic()
            result = runner.invoke(
                [
                    "run",
                    "--project-dir",
                    str(project),
                    "--profiles-dir",
                    str(profiles),
                    "--vars",
                    json.dumps({"dest": dest, "delta": delta, "watermark": 18}),
                ]
            )
            assert result.success and len(result.result.results) == 1, result.exception
            rows = c.execute(
                f"SELECT period,sku,lines,net FROM {dest} ORDER BY period,sku"
            ).fetchall()
            assert rows == expected(size, batches), rows[:3]
            print(
                "CHECK",
                dest,
                delta,
                len(rows),
                sum(r[2] for r in rows),
                time.monotonic() - start,
                flush=True,
            )
            return rows, c.description

        digits = ",".join(f"({i})" for i in range(10))
        for b in range(20):
            c.execute(f"""INSERT INTO raw_orders WITH d AS (SELECT * FROM (VALUES {digits}) t(x)),
              ids AS (SELECT a.x+10*b.x+100*c.x+1000*d1.x+10000*e.x+100000*f.x AS i
              FROM d a CROSS JOIN d b CROSS JOIN d c CROSS JOIN d d1 CROSS JOIN d e CROSS JOIN d f)
              SELECT {b} AS arrival, {0 if b == 18 else b} AS period, CONCAT('{{"id":',CAST(i+{b * size} AS VARCHAR),',"sku":',CAST(i%10 AS VARCHAR),',"cents":',CAST((i%10+1)*{-100 if b == 18 else 100} AS VARCHAR),'}}') FROM ids WHERE i<{size}""")
            if b == 17:
                build("ledger", False, 18)
        incremental = build("ledger", True, 20)
        replay = build("ledger", True, 20)
        rebuilt = build("rebuilt", False, 20)
        assert replay == incremental == rebuilt
        print("MATCH", n, flush=True)


if __name__ == "__main__":
    run(int(sys.argv[1]), Path(sys.argv[2]))
