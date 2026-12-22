import unittest

from initials import initials_of

EXPECTED = {"ada lovelace": "A. L."}


class Initials(unittest.TestCase):
    def test_names(self):
        for name, initials in EXPECTED.items():
            self.assertTrue(initials_of(name) == initials, "the initials are wrong")
