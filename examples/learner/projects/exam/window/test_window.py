import unittest

from window import windows_of


class Window(unittest.TestCase):
    def test_windows(self):
        self.assertEqual(windows_of([1, 2, 3], 2), [[1, 2], [2, 3]])

    def test_sizes_that_make_no_window(self):
        self.assertEqual(windows_of([1, 2, 3], 4), [])
        self.assertEqual(windows_of([1, 2, 3], 0), [])
