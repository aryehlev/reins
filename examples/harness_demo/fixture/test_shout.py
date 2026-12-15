"""Unit tests of the bundled module.

`check_patch` copies this file, unchanged, next to the patched `shout.py` in a temporary
directory and runs it there. It is not part of the test suite of the demo itself.
"""

import unittest

from shout import shout


class ShoutTest(unittest.TestCase):
    def expect(self, got, want):
        if got != want:
            self.fail(f"expected {want!r} but got {got!r}")

    def test_empty_input(self):
        self.expect(shout(""), "")

    def test_shouts(self):
        self.expect(shout("hello"), "HELLO!")


if __name__ == "__main__":
    unittest.main()
