"""Reins for Python: drive ``reins-runtime``, serve controllers, tools, models and policies, write script
controllers and workers.

* :mod:`reins.aio` is the asyncio API (primary); :class:`reins.Client` is a thin synchronous wrapper.
* :class:`reins.Agent` composes a run configuration from parts (:mod:`reins.tools`, :mod:`reins.coding`).
* :class:`reins.Script` runs a controller written as straight-line ``async`` code by journal replay.
* :mod:`reins.worker` serves controllers, tools and models from a worker process the runtime starts.
"""

from __future__ import annotations

from . import aio, chat, events, script
from .agent import Agent, Loop, Run, ToolSet, builtin_loop, host_loop, memory_store, sqlite_store, worker_loop
from .chat import (
    ChatDelta,
    ChatOutput,
    ChatRequest,
    ChatTool,
    Message,
    ProposedCall,
    TextBlock,
    ToolCallDelta,
    ToolResultBlock,
    ToolUseBlock,
)
from .client import Client, Subscription
from .config import (
    ContextSettings,
    ControllerSpec,
    Deadlines,
    ModelBinding,
    ModelTarget,
    PolicyConfig,
    PolicyRule,
    RunConfig,
    Verify,
    Worker,
    WorkerProvides,
    anthropic,
    builtin,
    env_from,
    from_worker,
    host_policy,
    hosted,
    openai,
    remote_worker,
    replay,
    served_model,
    served_policy,
    static_policy,
    worker_policy,
)
from .errors import CODES, Code, ConnectionClosed, Error, TransportError, code_of
from .events import EVENT_TYPES, Event, EventsPage, UnknownEvent
from .script import (
    DEFAULT_JOURNAL_LIMIT,
    DEFAULT_MCP_ROUNDS,
    MAX_JOURNAL_LIMIT,
    MAX_MCP_ROUNDS,
    MIN_JOURNAL_LIMIT,
    SCRIPT_CAPABILITIES,
    Fields,
    ModelRole,
    Outcome,
    Script,
    ScriptContext,
    ScriptErrorReason,
    ToolOutcome,
    Trial,
    TrialDiff,
    action_digest,
    journal_size,
)
from .served import (
    MISSING,
    Action,
    ChildResult,
    ChildSpec,
    Controller,
    ControllerEvent,
    DecideCall,
    Decision,
    EmitItem,
    ModelCall,
    ModelProvider,
    Policy,
    PolicyDecision,
    PolicyQuery,
    SpawnedChild,
    Tool,
    ToolCall,
    ToolResult,
    ask_input,
    blocked,
    call_model,
    call_tool,
    checkpoint,
    fail,
    fail_with,
    finish,
    join,
    policy_allow,
    policy_defer,
    policy_deny,
    spawn,
    tool,
)
from .types import (
    ALL_CAPABILITIES,
    ALLOW,
    BASE_CAPABILITIES,
    DEFER,
    DENY,
    HOST_CAPABILITIES,
    ArtifactChunk,
    ArtifactRef,
    BoundEvidence,
    Budget,
    BudgetRemaining,
    Capability,
    DiffRef,
    Effect,
    Evidence,
    FileChange,
    HelloResult,
    Isolation,
    ModelUsage,
    NamedItem,
    PeerInfo,
    PendingRequest,
    ResolveResult,
    Response,
    RunResult,
    RunSnapshot,
    Signal,
    SignalReceipt,
    Status,
    Task,
    ToolSpec,
    Usage,
    WorkspaceHandle,
    WorkspaceSpec,
    allow,
    deny,
    disposable,
    local,
    value,
)
from .vdiff import VerifiedDiff, VerifiedFile, parse_verified_diff

from . import coding, tools, vdiff, worker  # noqa: E402  (after the names they use)

__version__ = aio.VERSION

__all__ = [name for name in dir() if not name.startswith("_") and name not in ("annotations",)]
