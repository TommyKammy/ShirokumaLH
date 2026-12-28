"""Process-local dbt Core bridge. DuckDB handles dbt catalog housekeeping only."""
import os
import sys

from dbt.adapters.duckdb import DuckDBAdapter as BaseAdapter, Plugin
from dbt.adapters.contracts.connection import AdapterResponse
from dbt.cli.main import dbtRunner
from dbt_common.clients.agate_helper import empty_table, table_from_data_flat

import shirokumalh as lh


class DuckDBAdapter(BaseAdapter):
    def execute(self, sql, auto_begin=False, fetch=False, limit=None):
        marker = "/*lh*/"
        if not sql.lstrip().startswith(marker):
            return super().execute(sql, auto_begin, fetch, limit)
        with lh.connect("http://localhost:" + str(int(os.environ["LH_PORT"])),
                        token=os.environ["LH_TOKEN"]) as connection:
            cursor = connection.cursor()
            statement = sql.lstrip()[len(marker):].strip()
            cursor.execute(statement)
            affected = cursor.rowcount
            if statement.lower().startswith("merge into"):
                inserted, updated, deleted = cursor.fetchone()
                affected = inserted + updated + deleted
            data = empty_table()
            if fetch:
                names = [col[0].lower() for col in cursor.description]
                data = table_from_data_flat([dict(zip(names, row)) for row in cursor.fetchall()], names)
            return AdapterResponse(_message="LH OK", query_id=cursor.query_id, rows_affected=affected), data


if __name__ == "__main__":
    Plugin.adapter = DuckDBAdapter
    result = dbtRunner().invoke(sys.argv[1:])
    if result.exception:
        raise result.exception
    if "--target-path" in sys.argv:
        from trace_model import record
        record(sys.argv[sys.argv.index("--target-path") + 1])
    sys.exit(0 if result.success else 1)
