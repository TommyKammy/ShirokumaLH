"""Read identical historical generations through real SQLAlchemy and dbt sessions."""

import json
import os
import shutil
import subprocess

from sqlalchemy import create_engine
from stage3f_restart import admin_token
from stage7_models import expected

MACRO = """
{% macro verify_publications(amounts) %}
  {% for amount in amounts %}
    {% do run_query('USE GENERATION ' ~ loop.index0) %}
    {% set data = run_query('SELECT amount FROM CONTROL_TOTALS').rows %}
    {% do run_query('UNSET GENERATION') %}
    {% if data|length != 1 or data[0][0] != amount %}
      {{ exceptions.raise_compiler_error('generation mismatch') }}
    {% endif %}
  {% endfor %}
  {{ log('verified dbt generations', info=True) }}
{% endmacro %}
"""


def verify(port, work, size):
    amounts = [sum(row[2] for row in expected(size, d)) for d in (0, 4, 6)]
    engine = create_engine(
        f"shirokumalh://127.0.0.1:{port}/GD/S?protocol=http",
        connect_args={"token": admin_token(int(port))},
    )
    try:
        with engine.connect() as conn:
            run = conn.exec_driver_sql
            run("USE WAREHOUSE WH")
            run("USE SCHEMA GD.S")
            for g, amount in enumerate(amounts):
                run(f"USE GENERATION {g}")
                try:
                    if (
                        run(
                            "SELECT records_total,amount FROM CONTROL_TOTALS"
                        ).fetchall()
                        != [(size, amount)]
                        or run("SELECT SUM(total) FROM BY_REGION").scalar() != amount
                        or run("SELECT cents FROM ORDERS WHERE id=1").scalar()
                        != [1, 5, 7][g]
                    ):
                        raise ValueError("SQLAlchemy publication mismatch")
                finally:
                    run("UNSET GENERATION")
    finally:
        engine.dispose()
    project = work / "dbt_models"
    (project / "macros").mkdir(parents=True)
    (project / "models").mkdir()
    (project / "dbt_project.yml").write_text(
        "name: generation_probe\nversion: '1.0'\nprofile: lh_sales\n"
    )
    shutil.copy("samples/quickstart/dbt/profiles.yml", project)
    (project / "macros/check.sql").write_text(MACRO)
    subprocess.run(
        [
            "dbt",
            "run-operation",
            "verify_publications",
            "--args",
            json.dumps({"amounts": amounts}),
            "--profiles-dir",
            ".",
        ],
        cwd=project,
        env=dict(
            os.environ,
            LH_PORT=str(port),
            DBT_ENV_SECRET_LH_TOKEN=admin_token(int(port)),
            DBT_SEND_ANONYMOUS_USAGE_STATS="false",
        ),
        check=True,
        timeout=150,
    )
    print("PASS SQLAlchemy and dbt generations", flush=True)
