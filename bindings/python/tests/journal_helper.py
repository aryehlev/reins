"""The Python script runner of the cross-language journal tests of the other bindings
(``bindings/typescript/test/journal.test.ts``): it runs the scripts of ``journal.py`` with this binding's
script controller. It reads one JSON object per line on standard input and writes one per line on standard
output, as the Rust and Go helpers do:

* in: ``{"script": "repair" | "probe" | "echo" | "unstable" | "deferred" | "children" | "mcp", "request": <DecideRequest>}``
* out: ``{"reply": <DecideReply>}`` or ``{"error": <ErrorObject>}``

Run it with Python 3.10 or later: ``python3 tests/journal_helper.py``.
"""

from __future__ import annotations

import json
import sys
from pathlib import Path

TESTS = Path(__file__).resolve().parent
sys.path.insert(0, str(TESTS))
sys.path.insert(0, str(TESTS.parent / "src"))

import journal  # noqa: E402


def main() -> None:
    sys.stdin.reconfigure(encoding="utf-8", newline="\n")  # type: ignore[union-attr]
    sys.stdout.reconfigure(encoding="utf-8", newline="\n")  # type: ignore[union-attr]
    for line in sys.stdin:
        line = line.rstrip("\n")
        if not line.strip():
            continue
        members = journal.raw_members(line)
        script = json.loads(members["script"])
        decided = journal.python_decide(script, members["request"])
        sys.stdout.write(decided.line + "\n")
        sys.stdout.flush()


if __name__ == "__main__":
    main()
