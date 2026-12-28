"""Local integration fixture, called with a disposable native session."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile


def verify(port, token, cur):
    root = Path(__file__).resolve().parents[1]
    project = root / "clients/dbt"
    env = dict(os.environ, LH_PORT=str(port), LH_TOKEN=token,
               PYTHONPATH=str(root / "clients/python"), DBT_SEND_ANONYMOUS_USAGE_STATS="false")
    cur.execute("CREATE TABLE sales (id BIGINT, amount BIGINT)")
    cur.execute("CREATE TABLE refunds (id BIGINT, amount BIGINT)")
    cur.execute("INSERT INTO sales VALUES (1,100),(2,80)")
    cur.execute("INSERT INTO refunds VALUES (1,20)")
    with tempfile.TemporaryDirectory() as tmp:
        def invoke(name, *args):
            dest = Path(tmp) / name
            subprocess.run([sys.executable, "run.py", *args, "--profiles-dir", ".",
                            "--target-path", str(dest), "--log-path", str(dest / "logs")],
                           cwd=project, env=env, check=True)
            return json.loads((dest / "run_results.json").read_text())

        invoke("initial", "run", "--vars", '{"initial": true}')
        query = "SELECT * FROM net_sales ORDER BY id"
        assert cur.execute(query).fetchall() == [(1,80),(2,80)]
        cur.execute("INSERT INTO sales VALUES (3,50)")
        cur.execute("INSERT INTO refunds VALUES (2,10)")
        for name in ("incremental", "repeat"):
            invoke(name, "run")
            assert cur.execute(query).fetchall() == [(1,80),(2,70),(3,50)]
        print("OK dbt CTAS, MERGE and replay")
