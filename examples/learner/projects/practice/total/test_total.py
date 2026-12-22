import unittest

from total import total_price


class Total(unittest.TestCase):
    def test_every_price_counts(self):
        self.assertEqual(total_price([5, 7, 1]), 13)
        self.assertEqual(total_price([]), 0)
