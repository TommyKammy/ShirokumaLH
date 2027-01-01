"""Disposable Native quality run. The report contains identifiers and counts, never samples."""

import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
from time import perf_counter

import duckdb
import shirokumalh as lh
from quality_report import graph, inspect_rule, projection
from quickstart import load as load_tlc
from stage3f_restart import admin_token
from stage3i import load
from stage6_ids import checked_id

VIEW = """SELECT id AS row_id,
CASE WHEN id=0 THEN 1 ELSE id END AS order_id,
CASE WHEN id=2 THEN NULL WHEN id=3 THEN -1 ELSE units END AS qty,
CASE WHEN id=4 THEN 99 ELSE units END AS product_id
FROM GD.S.MART_SALES"""
COPY = "SELECT row_id,order_id,qty,product_id FROM GD.S.ORDER_STAGE"
MODEL = "SELECT row_id,order_id,qty AS quantity,product_id FROM GD.S.ORDER_COPY"


def build_model(port, token, work):
    project = work / "quality_dbt"
    models = project / "models"
    models.mkdir(parents=True)
    shutil.copy("samples/quickstart/dbt/profiles.yml", project)
    (project / "dbt_project.yml").write_text(
        "name: quality_demo\nversion: '1.0'\nprofile: lh_sales\nquoting: {database: false, schema: false, identifier: false}\n"
    )
    (models / "qa_sales.sql").write_text("{{ config(materialized='view') }}\n" + MODEL)
    subprocess.run(
        ["dbt", "run", "--profiles-dir", "."],
        cwd=project,
        env=dict(
            os.environ,
            LH_PORT=str(port),
            DBT_ENV_SECRET_LH_TOKEN=token,
            DBT_SEND_ANONYMOUS_USAGE_STATS="false",
            PYTHONPATH="",
        ),
        check=True,
        timeout=180,
    )
    (result,) = json.loads((project / "target/run_results.json").read_text())["results"]
    if (
        result["status"] != "success"
        or result["unique_id"] != "model.quality_demo.qa_sales"
    ):
        raise RuntimeError("dbt model not built")
    return projection(
        "GD.S.QA_SALES",
        "dbt",
        result["compiled_code"],
        result["adapter_response"]["query_id"],
    )


def prepare(c, port, token, work):
    c.execute("CREATE TABLE products(product_id BIGINT)")
    c.execute("INSERT INTO products VALUES (1),(2),(3),(4),(5),(6),(7)")
    nodes = []
    for table, kind, statement, sql in [
        ("GD.S.ORDER_STAGE", "VIEW", "CREATE VIEW", VIEW),
        ("GD.S.ORDER_COPY", "CTAS", "CREATE TABLE", COPY),
    ]:
        c.execute(f"{statement} {table} AS {sql}")
        nodes.extend(projection(table, kind, sql, c.query_id))
        print("built", table, flush=True)
    nodes.extend(build_model(port, token, work))
    return nodes


def run(port, work):
    if not __debug__:
        raise RuntimeError("requires assertions")
    token = admin_token(port)
    with (
        lh.connect(f"http://localhost:{port}", token=token) as conn,
        duckdb.connect() as db,
    ):
        c = conn.cursor()
        c.execute("CREATE WAREHOUSE WH")
        c.execute("USE WAREHOUSE WH")
        c.execute("CREATE DATABASE GD")
        c.execute("CREATE SCHEMA GD.S")
        c.execute("USE SCHEMA GD.S")
        load(c, 10_000_000, 20)
        nodes = prepare(c, port, token, work)
        verify(c, db, nodes, work)


def verify(c, db, nodes, work):
    rules = []
    sources = [
        "GD.S.MART_SALES.ID",
        "GD.S.MART_SALES.UNITS",
        "GD.S.SALES.ID",
        "GD.S.SALES.CENTS",
        "GD.S.PRODUCTS.PRODUCT_ID",
    ]
    deps = graph(nodes, sources)
    assert deps["GD.S.QA_SALES.QUANTITY"] == set(sources[:2])
    assert c.execute("SELECT COUNT(*) FROM GD.S.QA_SALES").fetchone() == (10_000_000,)
    for col, kind, options, expected in [
        ("QUANTITY", "required", {}, [(2, None, 1)]),
        ("QUANTITY", "range", {"bounds": [1, 7]}, [(3, -1, 1)]),
        (
            "PRODUCT_ID",
            "reference",
            {"reference": "GD.S.PRODUCTS.PRODUCT_ID"},
            [(4, 99, 1)],
        ),
        ("ORDER_ID", "unique", {}, [(0, 1, 2), (1, 1, 2)]),
    ]:
        start = perf_counter()
        rule, rows = inspect_rule(c, "GD.S.QA_SALES", "ROW_ID", col, kind, **options)
        assert rows == expected, (kind, rows)
        rules.append(rule)
        print("PASS", kind, rule["count"], round(perf_counter() - start, 3), flush=True)
    load_tlc(c, db, True)
    assert (
        c.execute("SELECT id,category,cents FROM sales ORDER BY id").fetchall()
        == db.execute("SELECT id,category,cents FROM sales ORDER BY id").fetchall()
    )
    for kind, condition, options in [
        ("required", "cents IS NULL", {}),
        ("range", "cents<0 OR cents>100000", {"bounds": [0, 100000]}),
    ]:
        rule, rows = inspect_rule(c, "GD.S.SALES", "ID", "CENTS", kind, **options)
        expected = db.execute(
            "SELECT id,cents,COUNT(*) OVER () FROM sales WHERE "
            + condition
            + " ORDER BY id,cents LIMIT 20"
        ).fetchall()
        assert rows == expected
        rules.append(rule)
        print("PASS TLC", kind, rule["count"], flush=True)
    for qid in {checked_id(item["queryId"]) for item in nodes + rules}:
        assert c.execute(
            f"SELECT QUERY_ID FROM TABLE(INFORMATION_SCHEMA.QUERY_HISTORY_BY_USER(QUERY_ID => '{qid}'))"
        ).fetchall() == [(qid,)]
    (work / "quality.json").write_text(
        json.dumps(dict(version=1, nodes=nodes, sources=sources, rules=rules))
    )
    print("PASS quality report", flush=True)


if __name__ == "__main__":
    run(int(sys.argv[1]), Path(sys.argv[2]))
