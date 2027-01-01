"""Local publication, concurrent charts and publisher process loss."""

import os
import subprocess
import sys
from pathlib import Path

import shirokumalh as lh
from sales_fixture import load
from stage3f_restart import admin_token


def run(port, work, size):
    if size not in (1000000, 100000000):
        raise ValueError(size)
    with lh.connect(f"http://localhost:{port}", token=admin_token(port)) as db:
        c = db.cursor()
        for sql in (
            "CREATE WAREHOUSE WH",
            "USE WAREHOUSE WH",
            "CREATE DATABASE GD",
            "CREATE SCHEMA GD.S",
            "USE SCHEMA GD.S",
            "ALTER SESSION SET USE_CACHED_RESULT=FALSE",
        ):
            c.execute(sql)
        load(c, size, categories=True)
        c.execute(
            "CREATE TABLE by_category AS SELECT category,COUNT(*) AS n,SUM(cents) AS total FROM sales GROUP BY category"
        )
        subprocess.run(
            [
                os.environ["LH_BI_PYTHON"],
                "-B",
                "scripts/quickstart_bi.py",
                port,
                str(work),
                "Models" if os.getenv("LH_MULTI") else "Generations",
            ],
            check=True,
            env=dict(
                os.environ,
                PYTHONPATH="clients/python:clients/bi/tests:clients/bi",
                LH_GENERATION_SIZE=str(size),
            ),
        )
        if os.getenv("LH_MULTI"):
            from stage7_consumers import verify

            verify(port, work, size)


if __name__ == "__main__":
    run(sys.argv[1], Path(sys.argv[2]), int(sys.argv[3]))
