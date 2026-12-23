"""The tools built into the Reins runtime, combined with tools this host serves and tools of worker
processes into the :class:`reins.ToolSet` of an agent::

    reins.Agent(tools=tools.combine(tools.editing(), tools.host(lint)), ...)

The built-in tools are those of the runtime's toolbox (docs/reference/tools.md); ``exec.run`` exists only
when the runtime's settings list commands under ``tools.exec``, and the ``code.*`` tools (docs/reference/lsp.md)
only when they name a language server under ``lsp.servers``. This mirrors the Go binding's ``tools`` package.
"""

from __future__ import annotations

from typing import Any

from .agent import ToolSet
from .config import Worker
from .types import Effect

__all__ = [
    "READ", "LIST", "SEARCH", "DIFF", "WRITE", "APPLY_PATCH", "FORK", "DISCARD", "GIT_STATUS", "GIT_DIFF",
    "GIT_LOG", "GIT_SHOW", "CHECK", "CHECK_LIST", "EXEC_RUN", "CODE_DEFINITION", "CODE_REFERENCES", "CODE_SYMBOLS",
    "CODE_DIAGNOSTICS", "ToolSet", "builtins", "is_builtin", "effects", "builtin", "read_only", "editing", "host",
    "worker", "combine", "grants",
]

#: Reads a file of the workspace (fs.read).
READ = "workspace.read"
#: Lists a directory of the workspace (fs.read).
LIST = "workspace.list"
#: Searches the workspace's files (fs.read).
SEARCH = "workspace.search"
#: The change of the workspace against its base (fs.read).
DIFF = "workspace.diff"
#: Writes a file (fs.write).
WRITE = "workspace.write"
#: Applies a unified diff (fs.write).
APPLY_PATCH = "workspace.apply_patch"
#: Forks the workspace into a new one (fs.read).
FORK = "workspace.fork"
#: Discards the workspace it runs in, a fork or another workspace that is not the run's default; a later use of
#: it is not_found (fs.write; protocol revision 1.4).
DISCARD = "workspace.discard"
#: git status of the workspace (fs.read, exec).
GIT_STATUS = "git.status"
#: git diff (fs.read, exec).
GIT_DIFF = "git.diff"
#: git log (fs.read, exec).
GIT_LOG = "git.log"
#: git show (fs.read, exec).
GIT_SHOW = "git.show"
#: Runs a check profile (build, tests, ...) and returns its evidence (fs.read, exec).
CHECK = "check"
#: Lists the check profiles of the workspace (fs.read).
CHECK_LIST = "check.list"
#: Runs a command the runtime's settings allow (fs.read, fs.write, exec).
EXEC_RUN = "exec.run"
#: Finds where a symbol is defined, with a language server (fs.read, exec).
CODE_DEFINITION = "code.definition"
#: Finds every use of a symbol, with a language server (fs.read, exec).
CODE_REFERENCES = "code.references"
#: Lists the symbols of a file or finds them by name, with a language server (fs.read, exec).
CODE_SYMBOLS = "code.symbols"
#: The errors and warnings a language server sees; a hint, not evidence (fs.read, exec).
CODE_DIAGNOSTICS = "code.diagnostics"

_EFFECTS: dict[str, tuple[str, ...]] = {
    READ: (Effect.FS_READ,),
    LIST: (Effect.FS_READ,),
    SEARCH: (Effect.FS_READ,),
    DIFF: (Effect.FS_READ,),
    WRITE: (Effect.FS_WRITE,),
    APPLY_PATCH: (Effect.FS_WRITE,),
    FORK: (Effect.FS_READ,),
    DISCARD: (Effect.FS_WRITE,),
    GIT_STATUS: (Effect.FS_READ, Effect.EXEC),
    GIT_DIFF: (Effect.FS_READ, Effect.EXEC),
    GIT_LOG: (Effect.FS_READ, Effect.EXEC),
    GIT_SHOW: (Effect.FS_READ, Effect.EXEC),
    CHECK: (Effect.FS_READ, Effect.EXEC),
    CHECK_LIST: (Effect.FS_READ,),
    EXEC_RUN: (Effect.FS_READ, Effect.FS_WRITE, Effect.EXEC),
    CODE_DEFINITION: (Effect.FS_READ, Effect.EXEC),
    CODE_REFERENCES: (Effect.FS_READ, Effect.EXEC),
    CODE_SYMBOLS: (Effect.FS_READ, Effect.EXEC),
    CODE_DIAGNOSTICS: (Effect.FS_READ, Effect.EXEC),
}


def builtins() -> list[str]:
    """The names of every tool built into the runtime, sorted."""
    return sorted(_EFFECTS)


def is_builtin(name: str) -> bool:
    return name in _EFFECTS


def effects(name: str) -> list[str]:
    """The effect classes a built-in tool declares; empty for any other name."""
    return list(_EFFECTS.get(name, ()))


def builtin(*names: str) -> ToolSet:
    """Built-in tools by name."""
    return ToolSet.builtin(*names)


def read_only() -> ToolSet:
    """The built-in tools that only read: the workspace's files, its diff, git and the list of checks."""
    return ToolSet.builtin(READ, LIST, SEARCH, DIFF, GIT_STATUS, GIT_DIFF, GIT_LOG, GIT_SHOW, CHECK_LIST)


def editing() -> ToolSet:
    """The tools of the default coding loop: :func:`read_only`, writing, patching and check."""
    return read_only().with_(ToolSet.builtin(WRITE, APPLY_PATCH, CHECK))


def host(*served: Any) -> ToolSet:
    """Tools this host serves on its connection (:class:`reins.Tool`)."""
    return ToolSet.host(*served)


def worker(name: str, config: Worker, *tools: str) -> ToolSet:
    """Tools of the worker process name (started by the runtime for each run), by their names."""
    return ToolSet.worker(name, config, *tools)


def combine(*sets: ToolSet) -> ToolSet:
    """The sets joined; a name in several is listed once, and two different host tools of one name are an
    error the agent reports."""
    combined = ToolSet()
    for tool_set in sets:
        combined = combined.with_(tool_set)
    return combined


def grants(tool_set: ToolSet) -> list[str]:
    """The effect classes the built-in and host tools of the set declare, sorted: what the agent's grants
    must hold for all of them to run. Worker tools are not included: only the worker knows their
    specifications."""
    classes: set[str] = set()
    for name in tool_set.names:
        classes.update(_EFFECTS.get(name, ()))
    for served in tool_set.served:
        classes.update(served.spec.effects or ())
    return sorted(classes)
