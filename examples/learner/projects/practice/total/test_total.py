import unittest

from total import total


class Total(unittest.TestCase):
    def test_every_price_counts(self):
        self.assertEqual(total([5, 7, 1]), 13)
        self.assertEqual(total([]), 0)
