"""Record the decide exchanges of the example runs, or check the recorded ones.

The exchange files under `protocol/fixtures/exchanges` are the conformance material for
controllers. This module produces each of them from a real run of the mini runtime with
the built-in reference controller: the request lines are what the runtime sent and the
reply lines are what the controller answered.

    cd examples
    python3 -m harness_demo.record            # compare with the files on disk, byte for byte
    python3 -m harness_demo.record --write    # write the files
    python3 -m harness_demo.record --out DIR  # use DIR instead of protocol/fixtures/exchanges

The exit status is 0 when every file is identical (or was written), 1 when one differs,
2 when the directory cannot be found.
"""

from __future__ import annotations

import argparse
import sys
from pathlib import Path
from typing import Callable

from .demo import start_one_pass, start_repair
from .runtime import Run

# Where the files live in a checkout of the repository. A copy of this package installed
# elsewhere has no such directory, and --out says where to look instead.
REPOSITORY_EXCHANGES = Path(__file__).resolve().parents[2] / "protocol" / "fixtures" / "exchanges"


def _answer_all(run: Run, allow: bool) -> Run:
    while run.pending:
        run.resolve(run.pending["id"], allow=allow)
    return run


def _one_pass() -> Run:
    """The model is asked once and its patch is the output."""
    return start_one_pass()


def _repair() -> Run:
    """The first patch fails the test, the second passes; the host allows both checks."""
    return _answer_all(start_repair(), allow=True)


def _repair_blocked() -> Run:
    """One attempt, which fails: the controller gives up with `blocked`."""
    return _answer_all(start_repair(run_id="repair-blocked", max_attempts=1), allow=True)


def _repair_denied() -> Run:
    """The host denies the check, so it never runs and the controller fails the run."""
    return _answer_all(start_repair(run_id="repair-denied"), allow=False)


SCENARIOS: dict[str, Callable[[], Run]] = {
    "one-pass": _one_pass,
    "repair": _repair,
    "repair-blocked": _repair_blocked,
    "repair-denied": _repair_denied,
}


def record(name: str) -> str:
    """Run the scenario `name` and return its exchanges as the text of an exchange file."""
    return SCENARIOS[name]().transcript()


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(prog="python3 -m harness_demo.record", description=__doc__.split("\n")[0])
    parser.add_argument("--write", action="store_true", help="write the files instead of comparing them")
    parser.add_argument("--out", type=Path, default=REPOSITORY_EXCHANGES, help="directory of the exchange files")
    options = parser.parse_args(argv)
    if not options.out.is_dir():
        print(f"record: {options.out} is not a directory; pass --out", file=sys.stderr)
        return 2
    differs = False
    for name in SCENARIOS:
        path = options.out / f"{name}.jsonl"
        text = record(name).encode("utf-8")
        if options.write:
            path.write_bytes(text)
            print(f"wrote     {path}")
        elif path.is_file() and path.read_bytes() == text:
            print(f"identical {path}")
        else:
            differs = True
            print(f"DIFFERS   {path}" if path.is_file() else f"MISSING   {path}")
    return 1 if differs else 0


if __name__ == "__main__":
    sys.exit(main())
