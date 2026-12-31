"""Exercise real Superset chart APIs and DB-API while the dbt job recovers."""

import json
import time
from concurrent.futures import ThreadPoolExecutor

from mart_reader import names, pin


def observe(api, other, c, origin, tmp, save, fetch):
    old, new = json.loads((tmp / "expected.json").read_text())
    if old == new:
        raise ValueError("Need distinguishable generations")

    def register(pair):
        for table in pair:
            c.execute(f"GRANT SELECT ON TABLE GD.S.{table} TO ROLE BI_READ")
        return save(api, origin, pair[0], pair)[1]

    def dashboard(client, ids, expected):
        for chart in ids:
            if fetch(client, chart)[0] != expected:
                raise RuntimeError("Superset generation mismatch")

    def python(pair, expected):
        for sql in (
            f"SELECT category,COUNT(*),SUM(cents) FROM {pair[0]} GROUP BY category ORDER BY category",
            f"SELECT category,n,total FROM {pair[1]} ORDER BY category",
        ):
            if [list(row) for row in c.execute(sql).fetchall()] != expected:
                raise RuntimeError("Python generation mismatch")

    before = pin(c)
    if before != names(0):
        raise RuntimeError("Premature publication")
    charts = register(before)
    started = time.monotonic()
    rounds = [0, 0]
    with ThreadPoolExecutor(max_workers=3) as pool:
        while rounds[1] < 3:
            pair = pin(c)
            if pair == names(1) and not rounds[1]:
                # These requests use the generation selected before the cutover.
                dashboard(api, charts, old)
                python(before, old)
                charts = register(pair)
            if pair not in (before, names(1)) or (rounds[1] and pair == before):
                raise RuntimeError("Invalid generation transition")
            idx = int(pair != before)
            expected = (old, new)[idx]
            jobs = [
                pool.submit(dashboard, client, charts, expected)
                for client in (api, other)
            ]
            jobs.append(pool.submit(python, pair, expected))
            for job in jobs:
                job.result()
            rounds[idx] += 1
            if rounds[0] == 1:
                (tmp / "ready").touch()
            if time.monotonic() - started > 1500:
                raise TimeoutError("Publication timeout")
            time.sleep(0.1)
    if rounds[0] < 2:
        raise RuntimeError("No overlap")
    print("PASS paired reads per client old/new", rounds, flush=True)
