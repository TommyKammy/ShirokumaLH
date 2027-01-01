"""Real dbt Core, SQLAlchemy and Superset query generation on local Native."""

import json
import os
import shutil
import subprocess
import sys
from pathlib import Path

import shirokumalh as lh
from stage3f_restart import admin_token
from stage3m_marts import MARTS, charts
from stage6_ids import verify_ids


def build(port, work):
    token = admin_token(port)
    project = work / "generated"
    models = project / "models"
    models.mkdir(parents=True)
    shutil.copy("samples/quickstart/dbt/profiles.yml", project)
    (project / "dbt_project.yml").write_text("""name: mart_check
version: '1.0'
profile: lh_sales
quoting:
  database: false
  schema: false
  identifier: false
""")
    (models / "stage_facts.sql").write_text("""{{ config(materialized='view') }}
select f.id as "Order Key", d.id as "Dim Key", f.event_at, d.category, f.cents, f.visits, f.units
from GD.S.facts f join GD.S.dim d on f.id=d.id""")
    for name, (metric, _) in MARTS.items():
        (models / f"mart_{name.lower()}.sql").write_text(
            """{{ config(materialized='table') }}
select "Order Key" as lines,event_at,category,"""
            + metric
            + """ as net
from {{ ref('stage_facts') }} where "Order Key"="Dim Key" """
        )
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
        env = dict(
            os.environ,
            LH_PORT=str(port),
            DBT_ENV_SECRET_LH_TOKEN=token,
            DBT_SEND_ANONYMOUS_USAGE_STATS="false",
            PYTHONPATH="",
        )
        subprocess.run(
            ["dbt", "run", "--profiles-dir", "."],
            cwd=project,
            env=env,
            check=True,
            timeout=150,
        )
        results = json.loads((project / "target/run_results.json").read_text())[
            "results"
        ]
        if len(results) != 4 or any(
            r["status"] != "success" or not r["adapter_response"]["query_id"]
            for r in results
        ):
            raise RuntimeError("Missing native dbt execution")
        verify_ids(c, "dbt", [r["adapter_response"]["query_id"] for r in results])
        print("PASS dbt 4", flush=True)
    subprocess.run(
        [os.environ["LH_BI_PYTHON"], "-B", __file__, str(port), "bi"],
        env=dict(os.environ, PYTHONPATH="clients/python:clients/bi/tests:clients/bi"),
        check=True,
    )


def analytics(port):
    from datetime import datetime

    from sqlalchemy import column, create_engine, func, select, table

    engine = create_engine(
        f"shirokumalh://127.0.0.1:{port}/GD/S?protocol=http",
        connect_args={"token": admin_token(port)},
    )
    try:
        with engine.connect() as conn:
            conn.exec_driver_sql("USE WAREHOUSE WH")
            conn.exec_driver_sql("USE SCHEMA GD.S")
            ids = []
            for name, (_, total) in MARTS.items():
                t = table(
                    "MART_" + name,
                    column("CATEGORY"),
                    column("EVENT_AT"),
                    column("NET"),
                )
                q = (
                    select(t.c.CATEGORY, func.count(), func.sum(t.c.NET).label("純額"))
                    .where(
                        t.c.EVENT_AT >= datetime.fromisoformat("2024-02-29"),
                        t.c.EVENT_AT < datetime.fromisoformat("2024-03-01"),
                    )
                    .group_by(t.c.CATEGORY)
                )
                result = conn.execute(q)
                ids.append(result.cursor.query_id)
                rows = result.fetchall()
                if rows != [("雪", 2, total)]:
                    raise ValueError(rows)
                print("PASS SQLAlchemy", name, str(q.compile(engine)), flush=True)
            assert len(ids) == len(MARTS)
            with lh.connect(
                f"http://localhost:{port}", token=admin_token(port)
            ) as inspector:
                verify_ids(inspector.cursor(), "SQLAlchemy", ids)
    finally:
        engine.dispose()
    charts(port, trace_ids=True)
    print("PASS Superset 15", flush=True)


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("assertions required by chart checks")
    if sys.argv[2] == "bi":
        analytics(int(sys.argv[1]))
    else:
        build(int(sys.argv[1]), Path(sys.argv[2]))
