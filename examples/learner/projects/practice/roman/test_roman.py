import unittest

from roman import to_roman


class Roman(unittest.TestCase):
    def test_numbers(self):
        self.assertEqual(to_roman(4), "IV")
        self.assertEqual(to_roman(1987), "MCMLXXXVII")
