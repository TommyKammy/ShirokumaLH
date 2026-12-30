"""Two real Superset sessions observing one scheduled Native table."""

import json
import sys
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from threading import Barrier

import bi_e2e as bi
import shirokumalh as lh
from stage3f_mart import read_token, saved_chart
from stage3f_restart import admin_token
from stage3i_publication import local_api


def run(port, work, size):
    origin = f"http://localhost:{port}"
    token = admin_token(port)
    old = {str(i): (1, 18 * size // 10 * (i + 1) * 100) for i in range(10)}
    new = {k: (1, v + size // 10) for k, (_, v) in old.items()}
    with (
        lh.connect(origin, token=token) as admin,
        read_token(port, admin.cursor(), "GD", "WH", local_api, token) as pat,
        saved_chart(
            origin,
            pat,
            ("GD", "S", "MART_SALES"),
            {"CATEGORY", "LINES", "NET"},
            "LINES",
            second_user=True,
            metric="NET",
        ) as (first, cid, profile, second),
    ):
        context = first.get_chart(cid)["query_context"]
        gate = Barrier(2, action=lambda: (work / "ready").touch())

        def read(user):
            seen = []
            end = time.monotonic() + 120
            while time.monotonic() < end:
                start = time.time()
                result = user.post_chart_data(context, force=True)
                assert not result.get("is_cached")
                value = bi.chart_aggregate(result, profile)
                assert value in (old, new), value
                seen.append((start, time.time(), value == new))
                if len(seen) == 1:
                    assert value == old
                    gate.wait(30)
                if value == new and (work / "done").exists():
                    assert [x[2] for x in seen] == sorted(x[2] for x in seen)
                    return seen
                time.sleep(0.05)
            raise TimeoutError("automatic refresh")

        with ThreadPoolExecutor(2) as pool:
            runs = list(pool.map(read, [first, second]))
        (work / "reads").write_text(json.dumps(runs))


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("assertions required")
    run(int(sys.argv[1]), Path(sys.argv[2]), int(sys.argv[3]))
