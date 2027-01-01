"""Single Native Edge. Run only via stage3f-native.sh --isolated --6-dynamic."""

import json
import os
import sys
import time
from pathlib import Path

import shirokumalh as lh
from quality_report import dynamic_nodes, graph, run_checks
from stage3f_restart import admin_token
from stage3i import load
from stage5_dynamic import DDL

KEY = "sold_month,category"
FACT = f"SELECT {KEY}, COUNT(*) AS n, SUM(units) AS total, AVG(units) AS mean_units, COUNT(DISTINCT units) AS kinds FROM GD.S.MART_SALES GROUP BY {KEY}"
RET = (
    f"SELECT {KEY}, COUNT(*) AS n, SUM(units) AS total FROM GD.S.REFUNDS GROUP BY {KEY}"
)
MART = """SELECT a.sold_month,a.category,COUNT(*) AS n, SUM(a.total) AS gross,
 AVG(b.total) AS refunded,COUNT(DISTINCT b.total) AS matched,MAX(a.kinds) AS kinds
 FROM GD.S.FACT a LEFT JOIN GD.S.RET b ON a.sold_month=b.sold_month AND a.category=b.category
 GROUP BY a.sold_month,a.category"""
MODELS = {"FACT": FACT, "RET": RET, "MART": MART}
FULL = MART.replace("GD.S.FACT", "(" + FACT + ")").replace("GD.S.RET", "(" + RET + ")")
ORDER = " ORDER BY 1,2"
READ = "SELECT * FROM GD.S.MART" + ORDER
WORK = Path(os.environ["LH_DYNAMIC_WORK"])


def action(c, model, op):
    c.execute(f"ALTER DYNAMIC TABLE GD.S.{model} {op}")


def wait(c, sql, expected, old=None):
    end = time.monotonic() + 90
    while True:
        rows = c.execute(sql).fetchall()
        if rows == expected:
            return
        if (old is not None and rows != old) or time.monotonic() > end:
            raise AssertionError(
                (
                    sql[:80],
                    rows[:2],
                    expected[:2],
                    c.execute(
                        "SELECT NAME,STATE,ERROR_CODE FROM TABLE(INFORMATION_SCHEMA.TASK_HISTORY()) LIMIT 6"
                    ).fetchall(),
                )
            )
        time.sleep(0.25)


def verify(c, phase, old=None):
    start = time.monotonic()
    expected = c.execute(FULL + ORDER).fetchall()
    elapsed = time.monotonic() - start
    wait(c, READ, expected, old)
    for model, sql in [("FACT", FACT), ("RET", RET)]:
        assert (
            c.execute(f"SELECT * FROM {model}" + ORDER).fetchall()
            == c.execute(sql + ORDER).fetchall()
        )
    for stream in [
        "FACT_LH_CHANGES",
        "RET_LH_CHANGES",
        "MART_LH_LEFT",
        "MART_LH_RIGHT",
    ]:
        wait(c, "SELECT COUNT(*) FROM " + stream, [(0,)])
    print("PASS full", phase, len(expected), round(elapsed, 3), flush=True)
    return expected


def setup(c, count):
    for sql in [
        "CREATE WAREHOUSE WH",
        "USE WAREHOUSE WH",
        "CREATE DATABASE GD",
        "CREATE SCHEMA GD.S",
        "USE SCHEMA GD.S",
    ]:
        c.execute(sql)
    load(c, count, 20)
    c.execute("CREATE TABLE refunds(sold_month DATE,category VARCHAR,units BIGINT)")
    c.execute(
        "INSERT INTO refunds VALUES(DATE '2024-01-01','Books',2),(DATE '2024-01-01','Books',3)"
    )
    ids = {}
    for name, sql in MODELS.items():
        c.execute(DDL.format(name).replace("WH AS", "WH REFRESH_MODE=AUTO AS") + sql)
        ids[name] = c.query_id
    tasks = c.execute("SHOW DYNAMIC TABLES").fetchall()
    assert len(tasks) == 3 and all(r[-4] == "AUTO" for r in tasks)
    (WORK / "ids").write_text(
        json.dumps(
            {
                "GD.S." + k: [next(r[12] for r in tasks if r[0] == "LH_DT_" + k), qid]
                for k, qid in ids.items()
            }
        )
    )
    old = verify(c, "initial")
    action(c, "RET", "SUSPEND")
    c.execute("DELETE FROM refunds WHERE category='Books'")
    action(c, "FACT", "SUSPEND")
    c.execute("UPDATE mart_sales SET units=11 WHERE id=0")
    assert c.execute(
        "SELECT COUNT(*) FROM (SELECT DISTINCT sold_month,category FROM fact_lh_changes) d"
    ).fetchone() == (1,)
    start = time.monotonic()
    action(c, "FACT", "RESUME")
    wait(
        c,
        "SELECT kinds FROM fact WHERE sold_month=DATE '2024-01-01' AND category='Books'",
        [(8,)],
    )
    print("sparse seconds", round(time.monotonic() - start, 3), flush=True)
    for _ in range(6):
        assert c.execute(READ).fetchall() == old
        time.sleep(0.4)
    assert c.execute(
        "SELECT COUNT(*) FROM (SELECT DISTINCT sold_month,category FROM mart_lh_left) d"
    ).fetchone() == (1,)
    action(c, "MART", "SUSPEND")
    action(c, "RET", "RESUME")
    wait(c, "SELECT COUNT(*) FROM ret", [(0,)])
    assert c.execute(READ).fetchall() == old
    (WORK / "old").write_text(repr(old))
    print("PASS stopped parent; child pending", flush=True)


def check_boundary(c):
    # Only this disposable probe deliberately removes a target group.
    c.execute("CREATE TABLE sample_keys(k BIGINT,v BIGINT)")
    c.execute("INSERT INTO sample_keys VALUES (1,0),(2,0),(3,0),(4,0),(5,0)")
    c.execute(
        DDL.format("probe").replace("WH AS", "WH REFRESH_MODE=AUTO AS")
        + "SELECT k,COUNT(*) AS n,SUM(v) AS total FROM GD.S.SAMPLE_KEYS GROUP BY k"
    )
    action(c, "PROBE", "SUSPEND")
    c.execute("DELETE FROM probe WHERE k=5")
    c.execute("UPDATE sample_keys SET v=1 WHERE k=1")
    action(c, "PROBE", "RESUME")
    wait(c, "SELECT total FROM probe WHERE k=1", [(1,)])
    assert c.execute("SELECT COUNT(*) FROM probe").fetchone() == (4,)
    action(c, "PROBE", "SUSPEND")
    c.execute("UPDATE sample_keys SET v=2 WHERE k<=2")
    action(c, "PROBE", "RESUME")
    wait(
        c,
        "SELECT * FROM probe ORDER BY k",
        [(1, 1, 2), (2, 1, 2), (3, 1, 0), (4, 1, 0), (5, 1, 0)],
    )
    print("PASS AUTO incremental 1/4, full 2/4", flush=True)
    c.execute(
        DDL.format("child")
        + "SELECT k,COUNT(*) AS n,SUM(total) AS value_sum FROM GD.S.PROBE GROUP BY k"
    )
    action(c, "CHILD", "SUSPEND")
    c.execute("UPDATE sample_keys SET v=42 WHERE k=1")
    wait(c, "SELECT total FROM probe WHERE k=1", [(42,)])
    wait(c, "SELECT COUNT(*) FROM probe_lh_changes", [(0,)])
    assert c.execute("SELECT value_sum FROM child WHERE k=1").fetchone() == (2,)
    action(c, "CHILD", "RESUME")
    wait(c, "SELECT value_sum FROM child WHERE k=1", [(42,)])
    wait(c, "SELECT COUNT(*) FROM child_lh_changes", [(0,)])
    print("PASS single-parent catch-up", flush=True)

    # Isolate reconciliation scope from net Stream rows: removing a
    # sentinel on the target is deliberate only in this disposable probe.
    for n, changes in [(32, [15, 16]), (33, [32, 33]), (40, [32, 33]), (65, [32, 33])]:
        src = f"BUDGET_KEYS_{n}"
        dst = f"BUDGET_{n}"
        c.execute(f"CREATE TABLE {src}(k BIGINT NOT NULL, v BIGINT)")
        c.execute(
            f"INSERT INTO {src} VALUES " + ",".join(f"({k},1)" for k in range(n + 1))
        )
        c.execute(
            DDL.format(dst).replace("WH AS", "WH REFRESH_MODE=AUTO AS")
            + f"SELECT k, COUNT(*) AS n, SUM(v) AS total FROM GD.S.{src} GROUP BY k"
        )
        action(c, dst, "SUSPEND")
        c.execute(f"DELETE FROM {dst} WHERE k={n}")
        for full, delta in enumerate(changes):
            c.execute(f"UPDATE {src} SET v={delta} WHERE k<{delta}")
            action(c, dst, "RESUME")
            wait(c, f"SELECT COUNT(*) FROM {dst}_lh_changes", [(0,)])
            action(c, dst, "SUSPEND")
            assert c.execute(
                f"SELECT COUNT(*) FROM {dst} WHERE total={delta}"
            ).fetchone() == (delta,)
            assert c.execute(f"SELECT COUNT(*) FROM {dst} WHERE k={n}").fetchone() == (
                full,
            )
        print("PASS AUTO budget", n, changes, flush=True)


def check_multifile(c):
    # Each insert creates a separate Iceberg data file. The first key is
    # a string. The second is nullable and used for bounded target scans.
    for table in ("changes_src", "merge_dst"):
        c.execute(f"CREATE TABLE {table}(region VARCHAR,k BIGINT,v BIGINT)")
    c.execute("INSERT INTO merge_dst VALUES ('A',1,10),('A',NULL,20)")
    c.execute("INSERT INTO merge_dst VALUES ('B',2,30),('B',NULL,40)")
    c.execute("CREATE STREAM key_changes ON TABLE changes_src")
    c.execute("INSERT INTO changes_src VALUES ('A',NULL,5),('B',2,7),('B',3,8)")
    c.execute("""MERGE INTO merge_dst t USING (SELECT region,k,v FROM key_changes) s
        ON (t.region=s.region OR (t.region IS NULL AND s.region IS NULL))
        AND (t.k=s.k OR (t.k IS NULL AND s.k IS NULL))
        WHEN MATCHED THEN UPDATE SET v=s.v
        WHEN NOT MATCHED THEN INSERT (region,k,v) VALUES(s.region,s.k,s.v)""")
    assert c.execute("SELECT region,k,v FROM merge_dst ORDER BY v").fetchall() == [
        ("A", None, 5),
        ("B", 2, 7),
        ("B", 3, 8),
        ("A", 1, 10),
        ("B", None, 40),
    ]
    assert c.execute("SELECT COUNT(*) FROM key_changes").fetchone() == (0,)
    print("PASS multi-file null-safe target", flush=True)


def resume(c):
    c.execute("USE WAREHOUSE WH")
    c.execute("USE SCHEMA GD.S")
    old = c.execute(READ).fetchall()
    assert repr(old) == (WORK / "old").read_text()
    action(c, "MART", "RESUME")
    old = verify(c, "restart", old)
    action(c, "MART", "SUSPEND")
    action(c, "FACT", "SUSPEND")
    c.execute("UPDATE mart_sales SET units=13 WHERE id>=1 AND id<=90")
    changed = c.execute(
        "SELECT COUNT(*) FROM (SELECT DISTINCT sold_month,category FROM fact_lh_changes) d"
    ).fetchone()[0]
    assert changed == 90, changed
    start = time.monotonic()
    action(c, "FACT", "RESUME")
    wait(c, "SELECT COUNT(*) FROM fact WHERE kinds>=8", [(91,)])
    print("dense seconds", round(time.monotonic() - start, 3), flush=True)
    emitted = c.execute(
        "SELECT COUNT(*) FROM (SELECT DISTINCT sold_month,category FROM mart_lh_left) d"
    ).fetchone()[0]
    print("dense downstream keys", emitted, flush=True)
    # Streams expose net changes, not every key visited by MERGE.
    assert emitted == changed, emitted
    action(c, "MART", "RESUME")
    old = verify(c, "dense", old)
    c.execute(
        "INSERT INTO refunds VALUES(DATE '2024-01-01','Books',NULL),(DATE '2024-01-01','Books',4)"
    )
    old = verify(c, "late", old)
    c.execute("INSERT INTO mart_sales VALUES(-1,NULL,'Books',NULL,0)")
    old = verify(c, "null", old)
    c.execute("DELETE FROM mart_sales WHERE id=-1")
    verify(c, "delete", old)
    sources = [
        "GD.S.MART_SALES." + field
        for field in ["SOLD_MONTH", "CATEGORY", "ID", "UNITS", "NET_SALES"]
    ] + ["GD.S.REFUNDS." + field for field in ["SOLD_MONTH", "CATEGORY", "UNITS"]]
    definitions = json.loads((WORK / "ids").read_text())
    nodes = dynamic_nodes(
        c.execute("SHOW DYNAMIC TABLES").fetchall(), definitions, sources
    )
    origins = graph(nodes, sources)
    assert "GD.S.REFUNDS.UNITS" in origins["GD.S.MART.REFUNDED"]
    assert "GD.S.MART_SALES.UNITS" in origins["GD.S.MART.KINDS"]
    checks = [
        {
            "table": "GD.S.MART",
            "key": "CATEGORY",
            "column": col,
            "kind": "range",
            "bounds": bounds,
        }
        for col, bounds in [("N", [1, 1]), ("MATCHED", [0, 1]), ("KINDS", [7, 8])]
    ]
    checks.append(
        {
            "table": "GD.S.MART",
            "key": "CATEGORY",
            "column": "REFUNDED",
            "kind": "required",
        }
    )
    report = run_checks(c, sources, nodes, checks)
    assert [r["count"] for r in report["rules"]] == [0, 0, 0, 119]
    for _, qid in definitions.values():
        assert c.execute(
            f"SELECT QUERY_ID FROM TABLE(INFORMATION_SCHEMA.QUERY_HISTORY_BY_USER(QUERY_ID => '{qid}'))"
        ).fetchall() == [(qid,)]
    (WORK / "quality.json").write_text(json.dumps(report))
    print("PASS dynamic lineage and quality", flush=True)
    check_boundary(c)
    check_multifile(c)


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("assertions required")
    port = int(sys.argv[1])
    phase, size = sys.argv[2].split("-")
    with lh.connect(f"http://localhost:{port}", token=admin_token(port)) as conn:
        if phase == "start":
            setup(conn.cursor(), int(size))
        else:
            resume(conn.cursor())
