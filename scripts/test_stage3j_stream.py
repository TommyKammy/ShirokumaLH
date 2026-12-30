import unittest

import pyarrow as pa
from stage3j_stream import AMOUNTS, CATEGORIES, MONTHS, NAMES, check


def batch(ids):
    return pa.record_batch(
        [
            pa.array(ids),
            MONTHS.take(ids),
            pa.array(CATEGORIES).take(ids),
            pa.array([i + 1 for i in ids]),
            AMOUNTS.take(ids),
        ],
        names=NAMES,
    )


class StreamTest(unittest.TestCase):
    def test_unordered(self):
        check([batch([2, 0]), batch([1])], 3)

    def test_bad_data(self):
        b = batch([0, 1])
        for batches in [
            [batch([1, 1])],
            [batch([0]), batch([0])],
            [batch([1])],
            [batch([0, 2])],
            [b.set_column(4, NAMES[4], AMOUNTS.slice(1, 2))],
            [b.set_column(2, NAMES[2], pa.array([None, CATEGORIES[1]]))],
        ]:
            with self.subTest(batches=batches), self.assertRaises(AssertionError):
                check(batches, 2)

    def test_swapped_intervals(self):
        from unittest.mock import Mock, patch

        from stage3j_stream import native

        c = Mock()
        c.execute.return_value.fetch_arrow_table.side_effect = [
            pa.Table.from_batches([batch(ids)]) for ids in ([2, 3], [0, 1])
        ]
        with patch("stage3j_stream.BATCH", 2), self.assertRaises(AssertionError):
            list(native(c, 4))
