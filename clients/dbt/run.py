"""Process-local dbt Core bridge. DuckDB handles dbt catalog housekeeping only."""
import os
import sys

import shirokumalh as lh
from dbt.adapters.contracts.connection import AdapterResponse
from dbt.adapters.duckdb import DuckDBAdapter as BaseAdapter
from dbt.adapters.duckdb import Plugin
from dbt.cli.main import dbtRunner
from dbt_common.clients.agate_helper import empty_table, table_from_data_flat


def result_table(description, rows):
    """Preserve labels and give repeated names a stable unused suffix."""
    labels = [col[0] for col in description]
    reserved = set(labels)
    names = []
    counts = {}
    for name in labels:
        i = counts.get(name, 0) + 1
        if i > 1:
            while f"{name}__{i}" in reserved:
                i += 1
        counts[name] = i
        names.append(name if i == 1 else f"{name}__{i}")
    return table_from_data_flat([dict(zip(names, row, strict=True)) for row in rows], names)


class DuckDBAdapter(BaseAdapter):
    def execute(self, sql, auto_begin=False, fetch=False, limit=None):
        marker = "/*lh*/"
        if not sql.lstrip().startswith(marker):
            return super().execute(sql, auto_begin, fetch, limit)
        with lh.connect("http://localhost:" + str(int(os.environ["LH_PORT"])),
                        token=os.environ["LH_TOKEN"]) as connection:
            cursor = connection.cursor()
            if warehouse := os.getenv("LH_DBT_WAREHOUSE"):
                cursor.execute('USE WAREHOUSE "' + warehouse.replace('"', '""') + '"')
            statement = sql.lstrip()[len(marker):].strip()
            op = os.getenv("LH_DBT_OPERATION") if statement.lower().startswith("merge into monthly ") else None
            observe = os.getenv("LH_READ_BARRIER") and statement.lower().startswith(("merge into monthly ", "merge into gd.s.ledger "))
            if observe:
                import time
                from pathlib import Path
                started = time.monotonic_ns()
            journal = os.getenv("LH_DBT_MERGE_JOURNAL")
            if journal is not None:
                from merge_journal import apply_merge
                if os.getenv("LH_DBT_OPERATION") or fetch or not statement.lower().startswith("merge into "):
                    raise ValueError("Journal requires non-fetch MERGE without explicit operation ID")
                if not apply_merge(cursor, statement, journal, os.environ["LH_DBT_JOB"], os.environ["LH_DBT_SCOPE"],
                                   replace_rejected=os.getenv("LH_DBT_REPLACE_REJECTED")):
                    return AdapterResponse(_message="LH already applied", rows_affected=0), empty_table()
            else:
                cursor.execute(statement, operation_id=op)
            if observe:
                ended = time.monotonic_ns()
                (Path(os.environ["LH_READ_BARRIER"]) / "merge").write_text(f"{started} {ended}")
            # Local fault injection between server success and dbt acknowledgement.
            pause = os.getenv("LH_DBT_STAGE", "monthly")
            delta = statement.lower().startswith("insert overwrite into delta_months ")
            if delta and os.getenv("LH_READ_BARRIER"):
                import time
                from pathlib import Path

                barrier = Path(os.environ["LH_READ_BARRIER"])
                (barrier / "ready").touch(exist_ok=False)
                deadline = time.monotonic() + 20
                while not all((barrier / user).exists() for user in ("python", "admin", "analyst2")):
                    if time.monotonic() >= deadline:
                        raise TimeoutError("missing pre-publication read")
                    time.sleep(0.02)
            if os.getenv("LH_DBT_PAUSE") and (
                (op and pause == "monthly") or (delta and pause == "delta")
            ):
                import time
                from pathlib import Path

                Path(os.environ["LH_DBT_PAUSE"]).touch(exist_ok=False)
                time.sleep(120)
                raise TimeoutError("dbt fault injection timed out")
            affected = None
            if statement.lower().startswith("merge into"):
                inserted, updated, deleted = cursor.fetchone()
                affected = inserted + updated + deleted
            data = empty_table()
            if fetch:
                data = result_table(cursor.description, cursor.fetchall())
            return AdapterResponse(_message="LH OK", query_id=cursor.query_id, rows_affected=affected), data


def invoke(args):
    result = dbtRunner().invoke(args)
    if result.exception:
        raise result.exception
    if "--target-path" in args:
        from trace_model import record
        record(args[args.index("--target-path") + 1])
    if not result.success:
        sys.exit(1)


if __name__ == "__main__":
    Plugin.adapter = DuckDBAdapter
    if sys.argv[1:] == ["--history-worker"]:
        import json

        # One local project and session. Each request still parses its own
        # vars, creates fresh artifacts and executes the actual dbt model.
        print("LH_HISTORY_READY", flush=True)
        for request in sys.stdin:
            invoke(json.loads(request))
            print("LH_HISTORY_COMPLETE", flush=True)
    else:
        invoke(sys.argv[1:])
