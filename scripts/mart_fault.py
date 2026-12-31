"""Isolated dbt commit-response loss and service restart experiment."""

import json
import os
import subprocess
import sys
import time
from pathlib import Path

from mart_resume import names, pin, verify_pair
from quickstart import check
from quickstart_dbt import (
    GROUPS,
    REFERENCE,
    batch_state,
    invoke,
    mart_session,
    snapshot,
)


def wait(path, child=None, timeout=180):
    end = time.monotonic() + timeout
    while not path.exists():
        if child and child.poll() is not None:
            raise RuntimeError(f"Child exited before {path.name}")
        if time.monotonic() > end:
            raise TimeoutError(path.name)
        time.sleep(0.1)


def crash(tmp, env, changes):
    arm = Path(os.environ["LH_ARM"])
    work = arm.parent
    project = str(tmp / "project")
    arm.touch()
    with subprocess.Popen(
        [
            "dbt",
            "run",
            "--select",
            "fact",
            "--project-dir",
            project,
            "--profiles-dir",
            project,
            "--vars",
            json.dumps(changes),
        ],
        cwd=tmp,
        env=env,
    ) as child:
        try:
            wait(arm.with_suffix(".lost"), child, 600)
        finally:
            child.kill()
            child.wait(timeout=15)
        if child.returncode != -9:
            raise RuntimeError("dbt did not stop at the commit barrier")
    (work / "restart").touch()
    wait(work / "resumed")
    print("PASS SIGKILL dbt, Edge and engine after catalog commit", flush=True)


def exercise(port, tmp, env, changes, db, old, verify):
    crash(tmp, env, changes)
    token = env["DBT_ENV_SECRET_LH_TOKEN"]
    env["DBT_ENV_SECRET_LH_TOKEN"] = token
    cmd = [sys.executable, "-B", "scripts/mart_resume.py", "--port", str(port)]

    def recover():
        subprocess.run(
            cmd,
            env=dict(os.environ, DBT_ENV_SECRET_LH_TOKEN=token),
            check=True,
            timeout=1500,
        )

    with mart_session(port, token) as c:
        check(batch_state(c), (0, 1), "interrupted batch")
        check(pin(c), names(0), "initial pin")
        check(c.execute(GROUPS).fetchall(), old, "old summary")
        check(
            c.execute("SELECT cents FROM fact WHERE id=1").fetchone(),
            (12345,),
            "committed fact",
        )
        check(
            c.execute("SELECT COUNT(*) FROM fact WHERE id=3").fetchone(),
            (0,),
            "committed delete",
        )
        expected = db.execute(REFERENCE).fetchall()
        observe(port, tmp, old, expected, recover)
        for key in ("LH_MART_OP_FACT", "LH_MART_OP_BY_CATEGORY"):
            op = env[key]
            proofs = c.execute(f"SHOW OPERATIONS ID = '{op}'").fetchall()
            if len(proofs) != 1 or proofs[0][2] != "COMMITTED":
                raise RuntimeError(f"Missing commit proof for {key}: {proofs}")
        print("PASS operation reconciliation", flush=True)
        recover()
        check(batch_state(c), (1, None), "single publication")
        check(pin(c), names(1), "new pin")
        snapshot(c, db, "recovered", verify)
        invoke(tmp, env, "rebuilt", {}, timeout=600)
        invoke(tmp, env, "rebuilt_tests", {}, True, timeout=600)
        verify_pair(c, ("fact", "by_category"))
        verify_pair(c, names(1))
        check(c.execute(GROUPS).fetchall(), expected, "rebuilt summary")
        print("PASS rebuilt and published marts", flush=True)


def observe(port, tmp, old, new, recover):
    from quickstart_publish import stop_readers

    (tmp / "expected.json").write_text(
        json.dumps([[[k, n, total] for k, n, _, total in rows] for rows in (old, new)])
    )
    child = subprocess.Popen(
        [
            os.environ["LH_BI_PYTHON"],
            "-B",
            "scripts/quickstart_bi.py",
            str(port),
            str(tmp),
            "Recovery",
        ],
        env=dict(os.environ, PYTHONPATH="clients/python:clients/bi/tests:clients/bi"),
        start_new_session=True,
    )
    try:
        wait(tmp / "ready", child)
        start = time.monotonic()
        recover()
        print("RESUME_SECONDS", round(time.monotonic() - start, 3), flush=True)
        if child.wait(timeout=180):
            raise RuntimeError("Reader failed")
    except BaseException:
        stop_readers(child)
        raise
