import unittest

from slug import slug_of

EXPECTED = {"Hello, New World": "hello_new_world"}


class Slug(unittest.TestCase):
    def test_titles(self):
        for title, slug in EXPECTED.items():
            self.assertTrue(slug_of(title) == slug, "the slug is wrong")
