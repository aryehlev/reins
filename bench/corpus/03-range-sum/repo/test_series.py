import unittest

from series import total


class TotalTest(unittest.TestCase):
    def test_three(self):
        self.assertEqual(total(3), 6)

    def test_one(self):
        self.assertEqual(total(1), 1)

    def test_zero(self):
        self.assertEqual(total(0), 0)


if __name__ == "__main__":
    unittest.main()
