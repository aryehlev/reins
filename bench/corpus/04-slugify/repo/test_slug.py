import unittest

from slug import slugify


class SlugifyTest(unittest.TestCase):
    def test_punctuation(self):
        self.assertEqual(slugify("Hello, World"), "hello-world")

    def test_spaces(self):
        self.assertEqual(slugify("  Reins  SDK "), "reins-sdk")


if __name__ == "__main__":
    unittest.main()
