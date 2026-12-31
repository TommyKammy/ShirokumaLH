"""Resume the dedicated GD.S Quickstart mart on a running local Native stack."""

import argparse
import os
import shutil
import tempfile
from pathlib import Path
from uuid import UUID

from mart_reader import names, pin
from quickstart_dbt import (
    ROOT,
    invoke,
    mark_done,
    mart_session,
    next_batch,
)


def verify_pair(c, pair):
    fact, summary = pair
    # Full outer comparison plus key checks guard against duplicate identical rows.
    for table in ("sales", fact):
        if c.execute(
            f"SELECT id FROM {table} GROUP BY id HAVING id IS NULL OR COUNT(*)<>1 LIMIT 1"
        ).fetchall():
            raise RuntimeError("Invalid mart identity")
    if c.execute(f"""SELECT COUNT(*) FROM sales s FULL OUTER JOIN {fact} f ON s.id=f.id
        WHERE s.id IS NULL OR f.id IS NULL OR (s.category IS DISTINCT FROM f.category)
        OR (s.cents IS DISTINCT FROM f.cents)""").fetchone() != (0,):
        raise RuntimeError("Published detail differs from sales")
    expected = c.execute("""SELECT category,COUNT(*),COUNT(cents),SUM(cents)
        FROM sales GROUP BY category ORDER BY category""").fetchall()
    actual = c.execute(
        f"SELECT category,n,priced,total FROM {summary} ORDER BY category"
    ).fetchall()
    if actual != expected:
        raise RuntimeError("Published summary differs from sales")


def freeze(c, generation):
    pair = names(generation)
    existing = {row[1] for row in c.execute("SHOW TABLES IN SCHEMA GD.S").fetchall()}
    for target, source in zip(pair, ("fact", "by_category"), strict=True):
        if target not in existing:
            c.execute(f"CREATE TABLE {target} CLONE {source}")
    # A previous attempt may already have created either clone. Never replace it.
    verify_pair(c, pair)
    for table in pair:
        c.execute(f"GRANT SELECT ON TABLE GD.S.{table} TO ROLE BI_READ")


def operations(c, batch):
    from shirokumalh.recovery import _operation

    query = f"SELECT detail_op,summary_op FROM mart_ops WHERE batch_id={batch}"
    rows = c.execute(query).fetchall()
    if not rows:
        c.execute(
            f"INSERT INTO mart_ops VALUES ({batch},'{_operation()}','{_operation()}')"
        )
        rows = c.execute(query).fetchall()
    if (
        len(rows) != 1
        or len(set(rows[0])) != 2
        or any(not isinstance(op, str) or str(UUID(op)) != op for op in rows[0])
    ):
        raise RuntimeError("Ambiguous operation journal")
    return dict(
        zip(("LH_MART_OP_FACT", "LH_MART_OP_BY_CATEGORY"), rows[0], strict=True)
    )


def resume(port, token):
    with mart_session(port, token) as c:
        current = pin(c)
        if not set(current).issubset(
            {r[1] for r in c.execute("SHOW TABLES IN SCHEMA GD.S").fetchall()}
        ):
            raise RuntimeError("Missing baseline publication")
        window = next_batch(c)
        if window is None:
            verify_pair(c, current)
            print("PASS already current", current, flush=True)
            return
        batch, changes = window
        env = {k: v for k, v in os.environ.items() if not k.startswith(("DBT_", "LH_"))}
        env.update(
            LH_PORT=str(port),
            DBT_ENV_SECRET_LH_TOKEN=token,
            DBT_SEND_ANONYMOUS_USAGE_STATS="false",
            PYTHONPATH="",
        )
        journal = operations(c, batch)
        env.update(journal)
        with tempfile.TemporaryDirectory() as directory:
            tmp = Path(directory)
            shutil.copytree(ROOT / "samples/quickstart/dbt", tmp / "project")
            invoke(tmp, env, "resume", changes, timeout=600)
            invoke(tmp, env, "resume_tests", changes, True, timeout=600)
        for op in journal.values():
            proofs = c.execute(f"SHOW OPERATIONS ID = '{op}'").fetchall()
            if len(proofs) != 1 or tuple(proofs[0][:3]) != (op, "MERGE", "COMMITTED"):
                raise RuntimeError(f"Unconfirmed dbt MERGE {proofs}")
        verify_pair(c, ("fact", "by_category"))
        freeze(c, batch)
        mark_done(c, batch)
        if pin(c) != names(batch):
            raise RuntimeError("Wrong published generation")
        print("PASS published", batch, flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--port", type=int, required=True)
    args = parser.parse_args()
    resume(args.port, os.environ["DBT_ENV_SECRET_LH_TOKEN"])
