import unittest

from slug import slug


class Slug(unittest.TestCase):
    def test_punctuation(self):
        self.assertEqual(slug("What's new?"), "whats-new")

    def test_spaces(self):
        self.assertEqual(slug("  Two  words "), "two-words")
