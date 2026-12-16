import unittest

from words import reverse_words


class ReverseWordsTest(unittest.TestCase):
    def test_two_words(self):
        self.assertEqual(reverse_words("hello world"), "world hello")

    def test_one_word(self):
        self.assertEqual(reverse_words("reins"), "reins")


if __name__ == "__main__":
    unittest.main()
