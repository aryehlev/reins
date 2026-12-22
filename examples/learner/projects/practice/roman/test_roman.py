import unittest

from roman import roman


class Roman(unittest.TestCase):
    def test_numbers(self):
        self.assertEqual(roman(4), "IV")
        self.assertEqual(roman(9), "IX")
        self.assertEqual(roman(40), "XL")
        self.assertEqual(roman(90), "XC")
        self.assertEqual(roman(1987), "MCMLXXXVII")
