from unittest import TestCase

from stage3h_orders import settle


class RefundTests(TestCase):
    def test_replay(self):
        orders = [(1, 1, 9, None, 3, 900), (2, 2, 9, None, 1, 400)]
        partial = (10, 1, "RETURN", 1, 300)
        rows, stock = settle(
            orders, [partial, partial, (11, 1, "CANCEL", 2, 600)], {9: 10}
        )
        self.assertEqual(rows[0][-3:], (900, 0, 0))
        self.assertEqual(stock[9], 9)
        for bad in [
            (10, 1, "RETURN", True, 300),
            (10, 1, "RETURN", 1.0, 300),
            (11, 1, "RETURN", 1, 601),
            (11, 1, "RETURN", 3, 500),
            (11, 1, "CANCEL", 1, 300),
            (10, 1, "RETURN", 1, 301),
            (11, 3, "RETURN", 1, 1),
            (11, 1, "RETURN", 1, -1),
        ]:
            with self.assertRaises(ValueError):
                settle(orders, [partial, bad], {9: 10})
