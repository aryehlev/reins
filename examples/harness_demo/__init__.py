"""harness_demo: the importable working example of the Reins project plan.

A host starts a task and receives a structured result with no interactive I/O:

    from harness_demo import start_repair

    run = start_repair()
    while run.pending:
        request = run.pending
        run.resolve(request["id"], allow=request["tool"] == "check_patch")

    result = run.result
    events = run.events()
    assert result["status"] == "completed"

Everything runs in memory against fixed model responses, on the Python standard library
alone. The mini runtime in `runtime` speaks the real wire contract of `protocol/`, so the
same host can let a Python function decide or select a worker written in Python,
TypeScript, Perl or jq. See README.md for what this prototype validates and what remains
planned.
"""

from .controllers import CannotDecide, one_pass, repair
from .demo import EXAMPLE_POLICY, FIRST_PATCH, SECOND_PATCH, TASK, start_one_pass, start_repair
from .errors import HarnessError, ModelError, ToolError
from .provider import ScriptedProvider
from .runtime import Run, start
from .tools import CHECK_PATCH, Tool, ToolCall
from .transport import WORKER_LANGUAGES, worker_command, worker_unavailable
from .workspace import BUNDLE_DIR, Workspace

__version__ = "0.1.0"

__all__ = [
    "BUNDLE_DIR",
    "CHECK_PATCH",
    "CannotDecide",
    "EXAMPLE_POLICY",
    "FIRST_PATCH",
    "HarnessError",
    "ModelError",
    "Run",
    "SECOND_PATCH",
    "ScriptedProvider",
    "TASK",
    "Tool",
    "ToolCall",
    "ToolError",
    "WORKER_LANGUAGES",
    "Workspace",
    "__version__",
    "one_pass",
    "repair",
    "start",
    "start_one_pass",
    "start_repair",
    "worker_command",
    "worker_unavailable",
]
