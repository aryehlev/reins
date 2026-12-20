"""A policy worker for tests/test_worker_policies_runtime.py, served with reins.worker (protocol sections 7.8,
9 and 11.6, revision 1.4). It serves two policies:

* ``review``, a coroutine: denies ``erase``, defers ``ask`` to a person and allows anything else;
* ``slow``, a plain function run in a thread: it never answers. It waits for ``query.cancelled``, which is
  set when the runtime cancels the query (over HTTP: refuses the renewal of its lease) or the query's
  deadline passes, and records which of the two came first.

The first argument is a directory: each policy appends the tool of each query to ``<policy>.log``, and
``slow`` writes ``slow.ended`` (``cancelled`` or ``deadline``) when it stops waiting.

The runtime starts it from a run's ``config.workers``. With ``$REINS_URL`` set it is a remote worker instead
(reins.worker.serve_http): it announces itself as ``$REINS_WORKER`` with the token in ``$REINS_TOKEN_FILE``,
prints ``ready`` once the runtime took both of its announcements, and serves until SIGTERM.
"""

from __future__ import annotations

import os
import sys
from pathlib import Path

import reins
from reins import worker

#: The longest the slow policy waits, in seconds; its query's deadline or cancellation comes first.
SLOW_LIMIT = 60.0

DIR = Path(sys.argv[1]) if len(sys.argv) > 1 else Path(".")


def record(name: str, line: str) -> None:
    with open(DIR / name, "a", encoding="utf-8") as file:
        file.write(line + "\n")


async def review(query: reins.PolicyQuery) -> reins.PolicyDecision:
    record("review.log", query.tool)
    if query.tool == "erase":
        return reins.policy_deny("erasing needs a person")
    if query.tool == "ask":
        return reins.policy_defer("a person decides")
    return reins.policy_allow("reviewed")


def slow(query: reins.PolicyQuery) -> reins.PolicyDecision:
    record("slow.log", query.tool)
    query.cancelled.wait(SLOW_LIMIT)
    remaining = query.remaining()
    record("slow.ended", "cancelled" if remaining is not None and remaining > 0 else "deadline")
    raise reins.Error(reins.Code.CANCELLED, "the slow policy never answers")


POLICIES = {"review": review, "slow": slow}


if __name__ == "__main__":
    if os.environ.get(worker.URL_ENV):
        worker.serve_http(policies=POLICIES, name="py-policies", ready=lambda _: print("ready", flush=True))
    else:
        worker.serve(policies=POLICIES, name="py-policies")
