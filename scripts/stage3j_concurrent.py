"""Concurrent direct sales scans against one isolated stack and one writer."""

import math
import statistics
import time
from concurrent.futures import ThreadPoolExecutor
from decimal import Decimal
from threading import Barrier

import bi_e2e as bi
import shirokumalh as lh
from stage3f_mart import read_token, saved_chart
from stage3i import CATEGORIES
from stage3i_publication import local_api
from stage3j_scan import monitor, stats


def expected(n, version):
    # Both IDs occur in different categories and different physical files.
    changed = (1, n - 2)
    result = {}
    for k, category in enumerate(CATEGORIES):
        count = (n + 4 - k) // 5
        cycles, rest = divmod(count, 997)
        cents = cycles * 997 * 998 // 2 + sum(
            (k + 5 * i) % 997 + 1 for i in range(rest)
        )
        cents += 100 * version * sum(x % 5 == k for x in changed)
        result[category] = (count, Decimal(cents) / 100)
    return result


def summary(values):
    return [
        len(values),
        round(statistics.median(values), 3),
        round(sorted(values)[math.ceil(len(values) * 0.95) - 1], 3),
    ]


def concurrent(port, origin, token, c, n, rounds, pid, engine, phase):
    table = ("GD", "S", "MART_SALES")
    fields = {"ID", "SOLD_MONTH", "CATEGORY", "UNITS", "NET_SALES"}
    with (
        read_token(port, c, "GD", "WH", local_api, token) as pat,
        saved_chart(origin, pat, table, fields, "ID", second_user=True) as (
            admin,
            cid,
            profile,
            analyst,
        ),
        lh.connect(origin, token=pat) as reader,
    ):
        context = admin.get_chart(cid)["query_context"]

        def python(upper):
            rows = (
                reader.cursor()
                .execute(
                    f"SELECT category,COUNT(*),SUM(net_sales) FROM GD.S.MART_SALES WHERE id < {upper} GROUP BY category"
                )
                .fetchall()
            )
            assert len(rows) == 5
            return {k: (count, v) for k, count, v in rows}

        def chart(user, upper):
            result = user.post_chart_data(context, force=True, where=f"ID < {upper}")
            assert str(upper) in result["query"] and not result.get("is_cached")
            assert len(result["data"]) == 5
            return bi.chart_aggregate(result, profile)

        def update(_upper=None):
            c.execute(
                f"UPDATE mart_sales SET net_sales=net_sales+1 WHERE id IN (1,{n - 2})"
            )

        def timed(call, gate, upper):
            gate.wait(30)
            start = time.perf_counter()
            result = call(upper)
            return start, time.perf_counter(), result

        readers = {
            "python": python,
            "admin": lambda upper: chart(admin, upper),
            "analyst2": lambda upper: chart(analyst, upper),
        }
        for name, call in readers.items():
            value = call(n)
            assert value == expected(n, 0), (name, value, expected(n, 0))
        print("OK three initial readers", flush=True)
        # Invalidate the warm-up version before starting the timed reads.
        update()
        times = {k: [] for k in [*readers, "update"]}
        overlaps = 0
        phase("concurrent")
        stats(engine, True)
        with ThreadPoolExecutor(4) as pool, monitor(pid) as rss:
            for i in range(1, rounds + 1):
                gate = Barrier(4)
                futures = {
                    name: pool.submit(timed, call, gate, n + 4 * i + slot)
                    for slot, (name, call) in enumerate(
                        {**readers, "update": update}.items()
                    )
                }
                results = {k: f.result() for k, f in futures.items()}
                start, end, _ = results["update"]
                versions = {}
                for k, (a, b, value) in results.items():
                    times[k].append(b - a)
                    if k == "update":
                        continue
                    old, new = expected(n, i), expected(n, i + 1)
                    assert value in (old, new), (i, k, value, old, new)
                    assert (a < end or value == new) and (b > start or value == old)
                    versions[k] = i + int(value == new)
                overlap = min(b for _, b, _ in results.values()) - max(
                    a for a, _, _ in results.values()
                )
                overlaps += int(overlap > 0)
                print(
                    "ROUND",
                    i,
                    versions,
                    round(overlap, 4),
                    {k: round(v[-1], 3) for k, v in times.items()},
                    flush=True,
                )
        usage = stats(engine)
        phase("verify")
        for slot, (name, call) in enumerate(readers.items()):
            assert call(n + 4 * (rounds + 1) + slot) == expected(n, rounds + 1), name
        ids = (1, n - 2)
        assert sorted(
            c.execute(
                f"SELECT id,net_sales FROM mart_sales WHERE id IN (1,{n - 2})"
            ).fetchall()
        ) == [(key, Decimal(key % 997 + 1) / 100 + rounds + 1) for key in ids]
        assert overlaps == rounds
        final = stats(engine)
        assert final["spill_used"] == final["spill_files"] == 0
        assert usage["spill_used"] == usage["spill_files"] == 0
        print(
            "RUN",
            overlaps,
            round(max(rss) / 1024, 1),
            {k: summary(v) for k, v in times.items()},
            usage,
            flush=True,
        )
