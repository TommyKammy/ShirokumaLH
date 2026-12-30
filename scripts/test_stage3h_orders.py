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

    def test_line_dates(self):
        lines = [(1, 1, 8, "2024-01", 1, 100), (1, 1, 9, "2024-02", 1, 200)]
        rows, _ = settle(lines, [], {8: 1, 9: 1})
        self.assertEqual([r[3] for r in rows], ["2024-01", "2024-02"])
        with self.assertRaises(ValueError):
            settle([lines[0], (1, 2, 9, "2024-01", 1, 200)], [], {8: 1, 9: 1})

    def test_multiple_skus(self):
        orders = [
            (1, 1, 8, None, 3, 900),
            (1, 1, 9, None, 2, 500),
            (2, 2, 9, None, 1, 100),
        ]
        opening = {8: 3, 9: 3}
        partial = (10, 1, 8, "RETURN", 1, 300)
        rows, stock = settle(
            orders, [partial, partial, (11, 1, 9, "CANCEL", 2, 500)], opening
        )
        self.assertEqual([r[-2:] for r in rows], [(2, 600), (0, 0), (1, 100)])
        self.assertEqual(stock, {8: 1, 9: 2})
        for bad in [
            (12, 1, 9, "RETURN", 1, 501),
            (10, 1, 9, "RETURN", 1, 300),
            (12, 1, "RETURN", 1, 200),
            (12, 2, 8, "CANCEL", 1, 100),
        ]:
            with self.assertRaises(ValueError):
                settle(orders, [partial, bad], opening)
        with self.assertRaises(ValueError):
            settle(orders, [], {8: 3, 9: 2})
        self.assertEqual(opening, {8: 3, 9: 3})
