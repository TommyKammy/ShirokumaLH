"""Local integration fixture, called with a disposable native session."""
from contextlib import nullcontext
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile


def verify(port, token, cur):
    root = Path(__file__).resolve().parents[1]
    project = root / "clients/dbt"
    env = dict(os.environ, PYTHONDONTWRITEBYTECODE="1", LH_PORT=str(port), LH_TOKEN=token,
               PYTHONPATH=str(root / "clients/python"), DBT_SEND_ANONYMOUS_USAGE_STATS="false")
    cur.execute("CREATE TABLE sales (id BIGINT, amount BIGINT)")
    cur.execute("CREATE TABLE refunds (id BIGINT, amount BIGINT)")
    cur.execute("INSERT INTO sales VALUES (1,100),(2,80)")
    cur.execute("INSERT INTO refunds VALUES (1,20)")
    output = os.environ.get("LH_DBT_ARTIFACTS")
    if output:
        output = Path(output).resolve()
        output.mkdir(parents=True, exist_ok=False)
    with (nullcontext(output) if output else tempfile.TemporaryDirectory()) as tmp:
        history = []
        def invoke(name, *args, failures=0):
            dest = Path(tmp) / name
            done = subprocess.run([sys.executable, "run.py", *args, "--profiles-dir", ".",
                            "--target-path", str(dest), "--log-path", str(dest / "logs")],
                           cwd=project, env=env, check=False)
            report = json.loads((dest / "run_results.json").read_text())
            outcomes = [r["status"] for r in report["results"]]
            if args[0] == "test":
                expected = ["fail"] * failures + ["pass"] * (3 - failures)
            else:
                expected = ["success"]
            if done.returncode != int(bool(failures)) or sorted(outcomes) != expected:
                raise RuntimeError(f"{name}: {outcomes}")
            events = json.loads((dest / "lineage.json").read_text())["events"]
            if args[0] == "run":
                assert events[0]["columns"] == {"id": ["sales.id"], "net": ["refunds.amount", "sales.amount"]}
                assert len(events[0]["parents"]) == 2
            history.append(report["metadata"]["invocation_id"])
            return report

        invoke("initial", "run", "--vars", '{"initial": true}')
        query = "SELECT * FROM net_sales ORDER BY id"
        assert cur.execute(query).fetchall() == [(1,80),(2,80)]
        cur.execute("INSERT INTO sales VALUES (3,50)")
        cur.execute("INSERT INTO refunds VALUES (2,10)")
        for name in ("incremental", "repeat"):
            result = invoke(name, "run")
            expected = 2 if name == "incremental" else 0
            assert result["results"][0]["adapter_response"]["rows_affected"] == expected
            assert cur.execute(query).fetchall() == [(1,80),(2,70),(3,50)]
        print("OK dbt CTAS, MERGE and replay")

        def publish(name, initial=False, failures=0):
            checks = invoke(name, "test", failures=failures)
            gate = Path(tmp) / name / "publication.json"
            record = dict(model_run=history[-2], test_run=history[-1], target="published_sales")
            required = {"test.lh_sales." + t for t in ("valid_net", "unique_sale", "reconcile")}
            if {r["unique_id"] for r in checks["results"]} != required:
                raise RuntimeError("unexpected quality suite")
            if any(r["status"] != "pass" for r in checks["results"]):
                gate.write_text(json.dumps(dict(record, status="rejected")))
                return False
            if initial:
                cur.execute("CREATE TABLE published_sales AS SELECT * FROM net_sales")
            else:
                cur.execute("MERGE INTO published_sales t USING net_sales s ON t.id=s.id "
                            "WHEN MATCHED THEN UPDATE SET net=s.net "
                            "WHEN NOT MATCHED THEN INSERT (id,net) VALUES (s.id,s.net)")
            gate.write_text(json.dumps(dict(record, status="published", query=cur.query_id)))
            return True

        if not publish("good", initial=True):
            raise RuntimeError("initial publication failed")
        cur.execute("UPDATE refunds SET amount=200 WHERE id=1")
        invoke("bad_input", "run")
        if publish("reject", failures=1):
            raise RuntimeError("bad candidate was published")
        assert cur.execute("SELECT net FROM published_sales WHERE id=1").fetchall() == [(80,)]
        cur.execute("UPDATE refunds SET amount=25 WHERE id=1")
        invoke("correct", "run")
        if not publish("accept"):
            raise RuntimeError("correction was rejected")
        assert cur.execute("SELECT net FROM published_sales WHERE id=1").fetchall() == [(75,)]
        print("OK dbt quality rejection and corrected publication")
