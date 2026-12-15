"""The two scenarios of the example: `start_repair` and `start_one_pass`.

Both run against fixed model responses. `start_repair` is the working example of the
project plan: the first patch fails a real test, the controller feeds the failure back,
and the second patch passes. `start_one_pass` asks the model once and returns what it
says; its first decision exchange is the one the plan prints.

The example policy authorizes the bundled fixture alone:

* model calls are allowed (they are limited by the configured roles and the budget);
* `check_patch` on a patch of `shout.py`, and of nothing else, is deferred to the host;
* everything else is denied.
"""

from __future__ import annotations

import functools
import time
from typing import Any, Callable, Iterable

from .errors import HarnessError
from .provider import ScriptedProvider
from .runtime import Run, start
from .tools import CHECK_PATCH, Tool
from .transport import WORKER_LANGUAGES, worker_command, worker_unavailable
from .workspace import BUNDLE_DIR, Workspace

TASK = "Return an empty string if the input is empty."

# The fixed model responses. The first patch guards against None only, so the test for the
# empty string still fails. The second one is correct.
FIRST_PATCH = (
    "--- a/shout.py\n"
    "+++ b/shout.py\n"
    "@@ -1,2 +1,4 @@\n"
    " def shout(text):\n"
    "+    if text is None:\n"
    '+        return ""\n'
    '     return text.upper() + "!"\n'
)
SECOND_PATCH = (
    "--- a/shout.py\n"
    "+++ b/shout.py\n"
    "@@ -1,2 +1,4 @@\n"
    " def shout(text):\n"
    "+    if not text:\n"
    '+        return ""\n'
    '     return text.upper() + "!"\n'
)

EXAMPLE_POLICY = {"default": "deny", "rules": [{"tool": "check_patch", "paths": ["shout.py"], "decision": "defer"}]}

_unavailable = functools.lru_cache(maxsize=None)(worker_unavailable)


def _select_controller(controller: Any, name: str) -> tuple[dict, dict, dict]:
    """Turn the `controller` argument into `(config.controller, config.workers, host controllers)`."""
    if controller is None:
        return {"kind": "builtin", "name": name}, {}, {}
    if callable(controller):
        return {"kind": "host", "name": "custom"}, {}, {"custom": controller}
    if isinstance(controller, str):
        if controller not in WORKER_LANGUAGES:
            reason = f"{controller!r} selects no worker; choose one of {', '.join(WORKER_LANGUAGES)}"
            raise HarnessError("validation_failed", reason, {"stage": "config", "reason": reason})
        reason = _unavailable(controller)
        if reason is not None:
            raise HarnessError(
                "validation_failed", f"the {controller} worker cannot run here: {reason}", {"stage": "config", "reason": reason}
            )
        worker, command = controller, worker_command(controller, name)
    elif isinstance(controller, (list, tuple)) and controller and all(isinstance(part, str) and part for part in controller):
        worker, command = "custom", list(controller)
    else:
        reason = "controller is None, a decision function, a worker language or a worker command line"
        raise HarnessError("validation_failed", reason, {"stage": "config", "reason": reason})
    workers = {worker: {"command": command, "handshake": False, "provides": {"controllers": [{"name": name}]}}}
    return {"kind": "worker", "name": name, "worker": worker}, workers, {}


def start_repair(
    *,
    controller: Any = None,
    run_id: str = "repair",
    task: str = TASK,
    max_attempts: int = 2,
    model_responses: list[dict] | None = None,
    max_steps: int = 24,
    config: dict | None = None,
    tools: Iterable[Tool] | None = None,
    workspace: Workspace | None = None,
    clock: Callable[[], float] = time.time,
    decide_op: bool = True,
) -> Run:
    """Start the repair example and return the run, advanced to its first pending request.

    `controller` selects who decides:

    * `None`: the reference controller `repair`, built into the mini runtime;
    * a function `decide(input, state, event) -> (next_state, action)`;
    * `"python"`, `"typescript"`, `"perl"` or `"jq"`: the bundled worker in that language,
      started as a child process and spoken to in JSON Lines over its pipes;
    * a list of strings: the command line of any other worker that serves one controller.

    The task input is `{"task": task, "max_attempts": max_attempts}`. `model_responses`
    replaces the script of the model role `coder`; each entry is `{"value": ...}`,
    optionally with `usage`, or `{"error": ...}`. Members of `config` replace the members
    of the same name in the example configuration, which `run.config` shows.
    """
    selected, workers, controllers = _select_controller(controller, "repair")
    registry = list(tools) if tools is not None else [CHECK_PATCH]
    run_config: dict[str, Any] = {
        "version": 1,
        "controller": selected,
        "models": {"coder": {"provider": "scripted"}},
        "tools": [tool.name for tool in registry],
        "policy": EXAMPLE_POLICY,
        "verify": {"require": ["check_patch"]},
        "budget": {"max_steps": max_steps},
        "grants": ["fs.read", "exec"],
        "deadlines": {"decide_ms": 10000, "tool_ms": 20000},
    }
    if workers:
        run_config["workers"] = workers
    run_config.update(config or {})
    responses = model_responses if model_responses is not None else [{"value": {"patch": FIRST_PATCH}}, {"value": {"patch": SECOND_PATCH}}]
    return start(
        {"task": task, "max_attempts": max_attempts},
        run_config,
        run_id=run_id,
        controllers=controllers,
        providers={"scripted": ScriptedProvider(responses)},
        tools=registry,
        workspace=workspace if workspace is not None else Workspace(BUNDLE_DIR),
        clock=clock,
        decide_op=decide_op,
    )


def start_one_pass(
    *,
    controller: Any = None,
    run_id: str = "one-pass",
    task: str = TASK,
    model_responses: list[dict] | None = None,
    max_steps: int = 24,
    config: dict | None = None,
    decide_op: bool = False,
) -> Run:
    """Start the one-pass example: the model is asked once and its output is the result.

    The run never calls a tool, so nothing is ever pending and it has ended when this
    function returns. `controller` is as for `start_repair`; the reference controller is
    `one-pass`.

    By default the decide requests use the short form without `"op":"decide"`. The
    protocol permits that form and requires every controller to accept it, and it makes
    the first exchange of this run exactly the pair of lines that the project plan prints.
    Pass `decide_op=True` for the form the Reins runtime itself always sends.
    """
    selected, workers, controllers = _select_controller(controller, "one-pass")
    run_config: dict[str, Any] = {
        "version": 1,
        "controller": selected,
        "models": {"coder": {"provider": "scripted"}},
        "budget": {"max_steps": max_steps},
        "deadlines": {"decide_ms": 10000},
    }
    if workers:
        run_config["workers"] = workers
    run_config.update(config or {})
    responses = model_responses if model_responses is not None else [{"value": {"patch": SECOND_PATCH}}]
    return start(
        {"task": task},
        run_config,
        run_id=run_id,
        controllers=controllers,
        providers={"scripted": ScriptedProvider(responses)},
        decide_op=decide_op,
    )
