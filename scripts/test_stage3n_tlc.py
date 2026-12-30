"""Local checks using the external Iceberg test environment."""

import unittest
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import Mock

import duckdb
from stage3n_source import verify
from stage3n_tlc import verify_sql


class TlcTest(unittest.TestCase):
    def test_bad_source(self):
        with TemporaryDirectory() as directory:
            path = Path(directory) / "01.parquet"
            path.write_bytes(b"invalid")
            with self.assertRaises(ValueError):
                verify(path, "0" * 64)

    def test_sql_comparison(self):
        db = duckdb.connect()
        db.execute(
            "CREATE VIEW raw AS SELECT 2.5::DOUBLE AS fare_amount,"
            + ",".join(f"{i} AS c{i}" for i in range(18))
        )
        cursor = Mock()
        for rid, amount in [(0, "fare_amount"), (0, "NULL"), (1, "fare_amount")]:
            table = db.execute(
                f"SELECT {rid}::BIGINT AS RID, {amount} AS FARE_AMOUNT,"
                + ",".join(f"c{i} AS C{i}" for i in range(18))
                + " FROM raw"
            ).fetch_arrow_table()
            cursor.execute_batches.return_value.fetch_arrow_batches.return_value = (
                table.to_batches()
            )
            if rid or amount == "NULL":
                with self.assertRaises(AssertionError):
                    verify_sql(cursor, db, 1)
            else:
                verify_sql(cursor, db, 1)


if __name__ == "__main__":
    unittest.main()
