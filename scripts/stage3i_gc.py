"""Local GC test. Run only via stage3f-native.sh --isolated --3i-gc."""

import json
import os
import sqlite3
import sys
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import shirokumalh as lh
from pyarrow import fs
from stage3f_restart import admin_token
from stage3i import load


def wait(path, seconds=90):
    deadline = time.monotonic() + seconds
    while not path.exists():
        if time.monotonic() >= deadline:
            raise TimeoutError(path)
        time.sleep(0.05)


def tick(work, busy=False):
    start = time.monotonic()
    (work / "tick").touch()
    path = work / "reply"
    wait(path)
    result = json.loads(path.read_text())
    path.unlink()
    # Supervisor also acknowledges failed ticks. Never count one as busy.
    assert "GC deferred;" not in (work / "edge.log").read_text()
    print(
        "GC",
        round(time.monotonic() - start, 3),
        {k: v for k, v in result.items() if k != "roots"},
        flush=True,
    )
    if busy:
        assert result == {"busy": True}, result
    else:
        assert "deleted" in result, result
    return result


def files(state, *, all_objects=False):
    # Track managed roots via catalog reads independently of the GC report.
    # Keep dropped paths in scope, excluding unrelated audit writes.
    store, work = state
    roots = tuple(
        {
            root.removeprefix("s3://").rstrip("/") + "/"
            for root in (work / "read.roots").read_text().splitlines()
        }
    )

    return {
        f.path: f.size
        for f in store.get_file_info(fs.FileSelector("warehouse", recursive=True))
        if f.is_file
        and f.path.startswith(roots)
        and (all_objects or f.path.endswith(".parquet"))
    }


def run(port, work):
    endpoint = os.environ["SHIROKUMA_S3_ENDPOINT"]
    if not __debug__ or not endpoint.startswith("http://127.0.0.1:"):
        raise RuntimeError("Expected isolated local stack with assertions")
    store = fs.S3FileSystem(
        endpoint_override=endpoint,
        scheme="http",
        region="us-east-1",
        access_key=os.environ["SHIROKUMA_S3_ACCESS_KEY_ID"],
        secret_key=os.environ["SHIROKUMA_S3_SECRET_ACCESS_KEY"],
    )
    store = (store, work)
    url = f"http://localhost:{port}"
    with (
        lh.connect(url, token=admin_token(port)) as a,
        lh.connect(url, token=admin_token(port)) as b,
    ):
        c = a.cursor()
        r = b.cursor()
        for sql in (
            "CREATE WAREHOUSE wh",
            "USE WAREHOUSE wh",
            "CREATE DATABASE gd",
            "CREATE SCHEMA gd.s",
            "USE SCHEMA gd.s",
        ):
            c.execute(sql)
        r.execute("USE WAREHOUSE wh")
        r.execute("USE SCHEMA gd.s")
        n = int(os.getenv("LH_FLOW_ROWS", "10000000"))
        parts = int(os.getenv("LH_PARTS", "128"))
        assert 2 <= parts <= n // 2 and n <= 10_000_000
        load(c, n, parts)
        c.execute("ALTER TABLE mart_sales SET DATA_RETENTION_TIME_IN_DAYS=0")
        original = files(store)
        mart_root = next(iter(original)).split("/data/")[0] + "/"
        assert len(original) >= parts
        c.execute("CREATE TABLE baseline AS SELECT * FROM mart_sales")
        assert c.execute("SELECT COUNT(*) FROM baseline").fetchone() == (n,)
        query = "SELECT COUNT(*), SUM(id), SUM(net_sales) FROM mart_sales"
        expected = c.execute(query).fetchone()
        assert expected[0] == n
        with ThreadPoolExecutor(1) as pool:
            (work / "read").touch()
            start = time.monotonic()
            future = pool.submit(lambda: r.execute(query + " WHERE id>=0").fetchone())
            try:
                wait(work / "read.held", 10)
                wait(work / "read.target", 2)
                assert (work / "read.target").read_text().rstrip(
                    "/"
                ) + "/" == "s3://" + mart_root
                with sqlite3.connect(
                    f"file:{work}/data/account.sqlite?mode=ro", uri=True
                ) as db:
                    assert (
                        db.execute("SELECT count(*) FROM gc_readers").fetchone() == (1,)
                        and not future.done()
                    )
                tick(work, True)
                time.sleep(2)
                begin = time.monotonic()
                c.execute("ALTER TABLE mart_sales COMPACT")
                print("compact seconds", round(time.monotonic() - begin, 3), flush=True)
                tick(work, True)
                assert not future.done() and original.items() <= files(store).items()
            finally:
                (work / "read.release").touch()
            assert future.result() == expected
            assert not (work / "read.expired").exists()
            print("reader seconds", round(time.monotonic() - start, 3), flush=True)
        before = files(store)
        report = tick(work)
        after = files(store)
        assert before.keys() - after.keys() == original.keys() and report["expired"] > 0
        assert after.items() <= before.items()
        compacted = {k: v for k, v in after.items() if k.startswith(mart_root)}
        assert 0 < len(compacted) < len(original)
        assert report["storage_bytes"] == str(sum(after.values()))
        print(
            "reclaimed Parquet",
            len(original),
            sum(original.values()),
            "remaining mart",
            len(compacted),
            sum(compacted.values()),
            flush=True,
        )
        for lhs, rhs in (("mart_sales", "baseline"), ("baseline", "mart_sales")):
            assert c.execute(
                f"SELECT COUNT(*) FROM (SELECT * FROM {lhs} EXCEPT ALL SELECT * FROM {rhs}) d"
            ).fetchone() == (0,)
        print("OK bidirectional EXCEPT ALL", n, flush=True)
        scenarios(c, store, work)


def rejected(c, sql, code):
    try:
        c.execute(sql)
    except lh.Error as e:
        assert e.code == code, e
    else:
        raise AssertionError(sql)


def scenarios(c, store, work):
    before = files(store)
    for sql in (
        "CREATE TABLE events (id BIGINT)",
        "ALTER TABLE events SET DATA_RETENTION_TIME_IN_DAYS=0",
        "INSERT INTO events VALUES (1)",
        "CREATE STREAM changeset ON TABLE events",
        "CREATE STREAM arrivals ON TABLE events APPEND_ONLY=TRUE",
        "INSERT INTO events VALUES (2)",
        "INSERT INTO events VALUES (3)",
    ):
        c.execute(sql)
    shared = files(store).keys() - before.keys()
    assert len(shared) == 3
    c.execute("ALTER TABLE events COMPACT")
    c.execute("DELETE FROM events WHERE id=2")
    for _ in range(2):
        tick(work)
        assert shared <= files(store).keys()
        assert c.execute("SELECT id FROM changeset ORDER BY id").fetchall() == [(3,)]
        assert c.execute("SELECT id FROM arrivals ORDER BY id").fetchall() == [
            (2,),
            (3,),
        ]
    c.execute("DROP STREAM arrivals")
    tick(work)
    assert shared <= files(store).keys()
    assert c.execute("SELECT id FROM changeset ORDER BY id").fetchall() == [(3,)]
    c.execute("ALTER TABLE events SET MAX_DATA_EXTENSION_TIME_IN_DAYS=0")
    time.sleep(0.05)
    tick(work)
    rejected(c, "SELECT id FROM changeset", "TIME_TRAVEL_DATA_NOT_AVAILABLE")
    assert shared.isdisjoint(files(store))
    print("OK stream retention and expiry", flush=True)
    c.execute("CREATE TABLE app (id BIGINT)")
    c.execute("ALTER TABLE app SET DATA_RETENTION_TIME_IN_DAYS=0")
    c.execute("INSERT INTO app VALUES (1)")
    c.execute("CREATE STREAM only_app ON TABLE app APPEND_ONLY=TRUE")
    c.execute("INSERT INTO app VALUES (2)")
    c.execute("ALTER TABLE app COMPACT")
    c.execute("DELETE FROM app WHERE id=2")
    tick(work)
    assert c.execute("SELECT id FROM only_app").fetchall() == [(2,)]
    c.execute("DROP STREAM only_app")
    tick(work)
    before = files(store)
    existing = files(store, all_objects=True)
    c.execute("CREATE TABLE src (id BIGINT)")
    c.execute("INSERT INTO src VALUES (10)")
    shared = files(store).keys() - before.keys()
    assert len(shared) == 1
    for name in ("first_copy", "second_copy"):
        c.execute(f"CREATE TABLE {name} CLONE src")
        assert c.execute(f"SELECT * FROM {name}").fetchall() == [(10,)]
    assert files(store).keys() - before.keys() == shared
    c.execute("INSERT INTO src VALUES (30)")
    old = files(store)
    c.execute("ALTER TABLE src COMPACT")
    private = files(store).keys() - before.keys() - shared
    assert len(private - old.keys()) == 1
    assert len(private) == 2
    assert tick(work)["storage_bytes"] == str(sum(files(store).values()))
    c.execute("DROP TABLE src")
    assert tick(work)["storage_bytes"] == str(sum(files(store).values()))
    assert private <= files(store).keys()
    c.execute("UNDROP TABLE src")
    assert c.execute("SELECT * FROM src ORDER BY id").fetchall() == [(10,), (30,)]
    c.execute("INSERT INTO first_copy VALUES (20)")
    copy_private = files(store).keys() - before.keys() - shared - private
    assert len(copy_private) == 1
    for name in ("src", "first_copy", "second_copy"):
        c.execute(f"ALTER TABLE {name} SET DATA_RETENTION_TIME_IN_DAYS=0")
        c.execute(f"DROP TABLE {name}")
        rejected(c, f"UNDROP TABLE {name}", "OBJECT_NOT_FOUND")
        report = tick(work)
        assert report["unregistered"] == 1
        assert report["storage_bytes"] == str(sum(files(store).values()))
        rejected(c, f"UNDROP TABLE {name}", "OBJECT_NOT_FOUND")
        assert private.isdisjoint(files(store))
        if name == "first_copy":
            assert copy_private.isdisjoint(files(store))
        if name != "second_copy":
            assert shared <= files(store).keys()
            assert c.execute("SELECT * FROM second_copy").fetchall() == [(10,)]
        if name == "src":
            assert c.execute("SELECT * FROM first_copy ORDER BY id").fetchall() == [
                (10,),
                (20,),
            ]
    assert files(store) == before, files(store).keys() - before.keys()
    remaining = files(store, all_objects=True).keys() - existing.keys()
    assert not remaining, remaining
    assert tick(work)["deleted"] == 0
    print("OK shared clones, undrop and final reclamation", flush=True)


if __name__ == "__main__":
    run(int(sys.argv[1]), Path(sys.argv[2]))
