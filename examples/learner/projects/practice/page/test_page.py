import unittest

from page import page_of


class Page(unittest.TestCase):
    def test_pages(self):
        self.assertEqual(page_of("abcde", 1, 2), "ab")
        self.assertEqual(page_of("abcde", 3, 2), "e")

    def test_pages_that_do_not_exist(self):
        self.assertEqual(page_of("abcde", -1, 2), "")
        self.assertEqual(page_of("abcde", 1, -2), "")
