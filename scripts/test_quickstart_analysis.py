"""Failures that ordinary Python numeric equality would miss."""

import unittest
from decimal import Decimal
from unittest.mock import Mock

import pyarrow as pa
from quickstart_analysis import check_result, check_table


class AnalysisTest(unittest.TestCase):
    def test_table(self):
        expected = pa.table({"x": [1, None]})
        check_table("valid", expected.rename_columns(["X"]), expected)
        for invalid, reason in (
            (pa.table({"x": [1.0, None]}), "schema"),
            (pa.table({"x": [None, 1]}), "NULL"),
            (pa.table({"x": [2, None]}), "value"),
            (expected.slice(0, 1), "row count"),
            (expected.rename_columns(["y"]), "schema"),
        ):
            with (
                self.subTest(reason=reason),
                self.assertRaisesRegex(ValueError, reason),
            ):
                check_table("invalid", invalid, expected)

    def test_decimal_and_missing(self):
        expected = pa.table(
            {"x": pa.array([Decimal("1.00"), None], type=pa.decimal128(38, 2))}
        )
        result = Mock()
        result.keys.return_value = ["X"]
        result.cursor.description = [("X", "NUMERIC(38, 2)")]
        result.fetchall.return_value = [(Decimal("1.00"),), (None,)]
        check_result(result, expected)
        for v in (1.0, Decimal("1.0"), Decimal("2.00"), None):
            result.fetchall.return_value = [(v,), (None,)]
            with self.subTest(value=v), self.assertRaisesRegex(ValueError, "scalar"):
                check_result(result, expected)
        result.cursor.description = [("X", "BIGINT")]
        with self.assertRaisesRegex(ValueError, "types"):
            check_result(result, expected)
