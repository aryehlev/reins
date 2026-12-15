"""pytest configuration for the example.

`fixture/test_shout.py` is not part of this test suite. It is the unit test of the bundled
module with the bug, it fails until a patch is applied, and only the tool `check_patch`
runs it, in a temporary directory. pytest must not collect it.
"""

collect_ignore = ["fixture"]
