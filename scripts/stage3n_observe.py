"""Keep the Python client and a saved Superset chart alive across both restarts."""

import sys
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import bi_e2e as bi
import shirokumalh as lh
from stage3f_mart import read_token, saved_chart
from stage3f_restart import admin_token
from stage3i_publication import local_api
from stage3l_publish import READ, expected


def run(port, work):
    deadline = time.monotonic() + 120
    while not (work / "observe").exists():
        if time.monotonic() > deadline:
            raise TimeoutError("setup")
        time.sleep(0.1)
    origin = f"http://localhost:{port}"
    token = admin_token(port)
    with lh.connect(origin, token=token) as conn:
        c = conn.cursor()
        c.execute("USE WAREHOUSE WH")
        c.execute("USE SCHEMA GD.S")
        c.execute("ALTER SESSION SET USE_CACHED_RESULT=FALSE")
        c.execute("""CREATE VIEW monthly AS SELECT CAST('net' AS VARCHAR) AS category, s.id AS lines,p.val AS net
        FROM sales s JOIN refunds r ON s.id=r.id JOIN inventory i ON s.id=i.id JOIN progress p ON s.id=p.id WHERE s.val=1000-10*p.val AND r.val=10*p.val AND i.val=5+p.val""")
        with (
            read_token(port, c, "GD", "WH", local_api, token, monthly_view=True) as pat,
            saved_chart(
                origin,
                pat,
                ("GD", "S", "MONTHLY"),
                {"CATEGORY", "LINES", "NET"},
                "LINES",
                metric="NET",
            ) as (api, cid, profile),
        ):
            ctx = api.get_chart(cid)["query_context"]

            def watch(label):
                versions = []
                failures = 0
                while time.monotonic() < deadline:
                    final = (work / "finished").exists()
                    down = (work / "down").exists()
                    try:
                        result = (
                            c.execute(READ).fetchall()
                            if label == "python"
                            else api.post_chart_data(ctx, force=True)
                        )
                    except (
                        lh.OperationalError,
                        lh.InternalError,
                        AssertionError,
                    ) as exc:
                        if not (work / "arm.lost").exists():
                            raise
                        if isinstance(exc, AssertionError) and not (
                            label == "bi"
                            and (
                                "expected HTTP" in str(exc)
                                or "chart data status" in str(exc)
                            )
                        ):
                            raise
                        if not versions or final:
                            raise
                        failures += 1
                        if down:
                            (work / f"{label}.failed").touch()
                        if failures == 1:
                            print("INTERRUPTION", label, type(exc).__name__, flush=True)
                        time.sleep(0.15)
                        continue
                    if label == "python":
                        (row,) = result
                        v = row[-1]
                        assert row == expected(v), row
                    else:
                        assert not result.get("is_cached")
                        values = bi.chart_aggregate(result, profile)
                        v = values["net"][1]
                        assert values == {"net": (1, v)}, values
                    assert v in range(10) and (not versions or v >= versions[-1]), v
                    if not versions:
                        assert v == 0
                        (work / f"{label}.ready").touch()
                    versions.append(int(v))
                    if final:
                        assert v == 9 and failures
                        print(
                            "READS",
                            label,
                            len(versions),
                            failures,
                            sorted(set(versions)),
                            flush=True,
                        )
                        return
                    time.sleep(0.08)
                raise TimeoutError(label)

            with ThreadPoolExecutor(2) as pool:
                list(pool.map(watch, ["python", "bi"]))


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("assertions required")
    run(int(sys.argv[1]), Path(sys.argv[2]))
