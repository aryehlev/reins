"""The composition API: reins.Agent with reins.tools and reins.coding, as the Go binding's agent tests."""

from __future__ import annotations

import asyncio
import json
import os
from pathlib import Path
from typing import Any

import pytest

import reins
from reins import _json, _schema, coding, tools

import test_fake
from conftest import Tracer, run
from http_runtime import HttpRuntime, Principal


@reins.tool("lint", description="Lint the workspace.", effects=[reins.Effect.FS_READ])
def lint_tool(call: reins.ToolCall, progress: Any) -> reins.ToolResult:
    return reins.ToolResult({"ok": True}, [reins.Evidence("lint", True, summary="clean")])


def finisher(call: reins.DecideCall) -> reins.Decision:
    return reins.Decision(reins.finish({"echo": call.input}))


def config_json(config: reins.RunConfig) -> dict[str, Any]:
    """The configuration as JSON, validated against the protocol's schema."""
    value = _json.loads(_json.dumps_text(config.to_json()))
    _schema.default().check(_schema.definition("config.schema.json", "RunConfig"), value)
    return value


def test_the_composed_configuration_of_the_plans_sketch() -> None:
    agent = reins.Agent(
        model=reins.anthropic("model-a"),
        context=coding.repo_context(coding.max_entries(200), rules=["AGENTS.md"]),
        tools=tools.combine(tools.editing(), tools.host(lint_tool), tools.builtin(tools.CHECK)),
        loop=coding.repair(coding.max_repairs(2), checks=["lint"]),
        verify=coding.require("parity"),
        policy=reins.static_policy(reins.ALLOW),
        grants=[reins.Effect.FS_READ, reins.Effect.FS_WRITE, reins.Effect.EXEC],
        max_steps=24,
    )
    value = config_json(agent.run_config())
    controller = value["controller"]
    assert controller["kind"] == "builtin" and controller["name"] == "coding.repair"
    # The loop's own check comes first, then the gate's name: "parity" resolves to the tool check,
    # which the run has, so it becomes a check of the loop (Repair::configure).
    assert controller["options"] == {"max_repairs": 2, "checks": ["lint", "parity"]}
    assert value["verify"]["require"] == ["parity", "lint"]
    assert value["models"]["coder"]["provider"] == "anthropic"
    assert value["budget"] == {"max_steps": 24}
    assert value["tools"] == [
        "workspace.read", "workspace.list", "workspace.search", "workspace.diff", "git.status", "git.diff", "git.log",
        "git.show", "check.list", "workspace.write", "workspace.apply_patch", "check", "lint",
    ]
    assert value["context"] == {"builder": "coding.repo", "options": {"repo_context": {"max_entries": 200, "rules": ["AGENTS.md"]}}}
    assert tools.grants(tools.combine(tools.read_only(), tools.host(lint_tool))) == ["exec", "fs.read"]
    assert tools.builtins()[0] == "check" and tools.is_builtin(tools.EXEC_RUN) and tools.effects(tools.WRITE) == ["fs.write"]
    # workspace.discard (protocol revision 1.4) writes: a set with it grants fs.write.
    assert len(tools.builtins()) == 19 and tools.DISCARD == "workspace.discard" and tools.is_builtin(tools.DISCARD)
    assert tools.grants(tools.builtin(tools.FORK, tools.DISCARD)) == ["fs.read", "fs.write"]
    # The language server tools run programs, and exist only when the settings name a server: a set that is used
    # without knowing the settings must not hold them, or the runtime refuses the run.
    code = [tools.CODE_DEFINITION, tools.CODE_DIAGNOSTICS, tools.CODE_REFERENCES, tools.CODE_SYMBOLS]
    assert [name for name in tools.builtins() if name.startswith("code.")] == code
    assert tools.grants(tools.builtin(*code)) == ["exec", "fs.read"]
    assert not set(code) & set(tools.editing().names)


@pytest.mark.parametrize(
    "options, want",
    [
        ({}, "the agent has no loop"),
        ({"tools": tools.read_only(), "loop": coding.repair(coding.check_call("fmt", "exec.run"))}, "the loop uses the tool exec.run"),
        ({"tools": tools.read_only(), "loop": coding.review(offer_tools=[tools.READ, tools.WRITE])}, "the loop uses the tool workspace.write"),
        ({"tools": tools.read_only(), "loop": coding.review(max_repairs=1)}, "max_repairs is not an option of coding.review"),
        ({"tools": tools.read_only(), "loop": coding.repair(coding.max_corrections(1))}, "max_corrections is not an option of coding.repair"),
        ({"tools": tools.read_only(), "loop": coding.repair(no_such_option=1)}, "no_such_option is not an option of coding.repair"),
        (
            {"tools": tools.combine(tools.host(lint_tool), tools.host(reins.Tool(lint_tool.spec, lambda call, progress: None))),
             "loop": reins.builtin_loop("one-pass")},
            "two different host tools are named 'lint'",
        ),
        (
            {"model": reins.replay("recorded"), "models": {"coder": reins.replay("other")}, "loop": coding.repair()},
            "the model role 'coder' is bound by model and models",
        ),
    ],
)
def test_composition_errors(options: dict[str, Any], want: str) -> None:
    with pytest.raises(reins.Error) as failure:
        reins.Agent(**options).run_config()
    assert failure.value.code == reins.Code.VALIDATION_FAILED and want in failure.value.message


def test_composition_details() -> None:
    # The same host tool given twice is one tool.
    joined = tools.combine(tools.host(lint_tool), tools.host(lint_tool))
    assert joined.error is None and len(joined.served) == 1
    # The reviewer's role defaults to "reviewer".
    config = reins.Agent(model=reins.replay("recorded"), tools=tools.read_only(), loop=coding.review(max_corrections=1)).run_config()
    assert list(config.models or {}) == ["reviewer"]
    config_json(config)
    # Worker tools bring their worker; options with model_options per provider.
    worker = reins.Worker(command=["python3", "-m", "lintworker"])
    config = reins.Agent(
        tools=tools.combine(tools.read_only(), tools.worker("linter", worker, "lint")),
        loop=coding.review(model_options={"anthropic": {"thinking": False}}, offer_tools=[tools.READ, "lint"]),
    ).run_config()
    value = config_json(config)
    assert value["workers"] == {"linter": {"command": ["python3", "-m", "lintworker"]}}
    assert value["controller"]["options"] == {"model_options": {"anthropic": {"thinking": False}}, "tools": ["workspace.read", "lint"]}


def test_an_agent_rejects_a_store_for_a_given_client(runtime: str) -> None:
    async def main() -> None:
        client = await reins.aio.connect(runtime, logger=lambda text: None)
        try:
            agent = reins.Agent(client=client, store=reins.memory_store(), loop=reins.builtin_loop("one-pass"))
            with pytest.raises(reins.Error, match="store is a setting of the runtime process"):
                await agent.start(reins.Task(goal="x"))
            await agent.close()
            assert not client.closed
        finally:
            await client.close()

    run(main())


def test_an_agent_on_a_shared_client_serves_what_is_missing_by_provide(runtime: str, tracer: Tracer) -> None:
    """With the host capability provide (offered by default, revision 1.4) an agent given a client that does not
    serve its controller serves it on that client and provides it; without provide it refuses, naming it."""

    async def main() -> None:
        client = await reins.aio.connect(runtime, trace=tracer, logger=lambda text: None)
        try:
            assert client.can_serve
            agent = reins.Agent(client=client, loop=reins.host_loop("finisher", finisher))
            started = await agent.start(reins.Task(goal="x", input={"n": 1}))
            result = await started.wait(30)
            assert result.status == reins.Status.COMPLETED and result.output["echo"]["n"] == 1
            assert "finisher" in client._conn.handlers.controllers
            sent = [json.loads(line[5:]) for line in tracer.lines if line.startswith("send ")]
            provides = [message for message in sent if message.get("op") == "provide"]
            assert [message["params"] for message in provides] == [{"provides": {"controllers": [{"name": "finisher"}]}}]
            await agent.close()
            assert not client.closed
        finally:
            await client.close()

        offered = [name for name in reins.aio.served_capabilities(None)] + [reins.Capability.WORKER_POLICIES]
        client = await reins.aio.connect(runtime, capabilities=offered, logger=lambda text: None)
        try:
            assert not client.can_serve
            agent = reins.Agent(client=client, loop=reins.host_loop("finisher", finisher))
            with pytest.raises(reins.Error, match="controller finisher"):
                await agent.start(reins.Task(goal="x"))
            assert "finisher" not in client._conn.handlers.controllers
        finally:
            await client.close()

    run(main())


def test_an_agent_refuses_a_name_that_the_client_serves_something_else_under(runtime: str) -> None:
    """A name says which implementation decides a run: an agent refuses a client that serves something else under
    a name it needs, or its runs would get the other agent's. What is made alike from one function is the same."""

    class Shop:
        def answer(self, call: Any, delta: Any) -> str:
            return "a"

    def scripted(answer: str) -> reins.Script:
        async def script(ctx: reins.ScriptContext) -> reins.Outcome:
            return ctx.success(answer)

        return reins.Script(script)

    def allow(query: reins.PolicyQuery) -> str:
        return "allow"

    async def fixed(ctx: reins.ScriptContext) -> reins.Outcome:
        return ctx.success("fixed")

    shop = Shop()

    async def main() -> None:
        client = await reins.aio.connect(runtime, logger=lambda text: None)

        async def connect(**changes: Any) -> None:
            parts: dict[str, Any] = {
                "loop": reins.host_loop("mine", reins.Script(fixed)),
                "model": reins.served_model("m", shop.answer),
                "tools": tools.host(reins.Tool({"name": "lint"}, len)),
                "policy": reins.served_policy("gate", allow),
            }
            await reins.Agent(client=client, **{**parts, **changes}).connect()

        try:
            await connect()
            await connect()  # made anew from the same functions
            await connect(loop=reins.host_loop("yours", scripted("a")))
            for item, changes in {
                "controller named 'yours'": {"loop": reins.host_loop("yours", scripted("b"))},
                "model named 'm'": {"model": reins.served_model("m", Shop().answer)},
                "tool named 'lint'": {"tools": tools.host(reins.Tool({"name": "lint"}, max))},
                "policy named 'gate'": {"policy": reins.served_policy("gate", lambda query: "deny")},
            }.items():
                with pytest.raises(reins.Error, match=f"serves another {item}") as refused:
                    await connect(**changes)
                assert refused.value.code == reins.Code.VALIDATION_FAILED
        finally:
            await client.close()

    run(main())


def test_agents_on_a_shared_client_wait_for_its_provide(monkeypatch: pytest.MonkeyPatch) -> None:
    """Agents on one client that need the same controller take turns: until the runtime took the provide of the
    first, the second starts nothing, because the runtime would refuse its run; and a provide that failed is sent
    again."""
    monkeypatch.setattr(test_fake, "FAKE_CAPABILITIES", [*test_fake.FAKE_CAPABILITIES, "provide"])

    async def main() -> None:
        client, fake = await test_fake.attach_fake()

        async def start() -> None:
            await reins.Agent(client=client, loop=reins.host_loop("finisher", finisher)).start(reins.Task(goal="x"))

        def refuse(request: dict[str, Any], code: str) -> None:
            fake.send({"v": 1, "id": request["id"], "error": {"code": code, "message": "no"}})

        first = asyncio.create_task(start())
        request = await fake.next()
        assert request["op"] == "provide"
        with pytest.raises(asyncio.TimeoutError):
            await asyncio.wait_for(start(), 0.1)
        await fake.silent(0.05)
        refuse(request, "internal")
        with pytest.raises(reins.Error, match="no"):
            await first

        first = asyncio.create_task(start())
        request = await fake.next()
        assert request["op"] == "provide" and request["params"]["provides"] == {"controllers": [{"name": "finisher"}]}
        names = {kind: [] for kind in ("tools", "models", "policies", "context_builders", "observers")}
        fake.send({"v": 1, "id": request["id"], "result": {"provides": {"controllers": ["finisher"], **names}}})
        request = await fake.next()
        assert request["op"] == "start"
        refuse(request, "conflict")
        with pytest.raises(reins.Error) as raised:
            await first
        assert raised.value.code == reins.Code.CONFLICT
        fake.check()
        await client.close()

    run(main())


def test_an_agent_serves_the_models_of_its_fallbacks(runtime: str) -> None:
    """A model that only a fallback names is served like a primary one, and two different models of one name are
    refused wherever they are bound."""

    def down(call: reins.ModelCall, delta: Any) -> Any:
        raise reins.Error(reins.Code.MODEL_FAILED, "down")

    def answer(call: reins.ModelCall, delta: Any) -> reins.ChatOutput:
        return reins.ChatOutput(text=f"answered by {call.provider}", stop=reins.chat.STOP_END)

    def another(call: reins.ModelCall, delta: Any) -> Any:
        raise AssertionError("another model")

    model = reins.served_model("down", down)
    model.fallback = [reins.served_model("backup", answer)]

    async def start(models: dict[str, reins.ModelBinding]) -> reins.RunResult:
        async with reins.Agent(runtime=runtime, model=model, models=models, loop=reins.builtin_loop("one-pass")) as agent:
            return await (await agent.start(reins.Task(goal="x"))).wait(30)

    async def main() -> None:
        # The same model as the binding of another role is one model.
        for models in ({}, {"critic": reins.served_model("backup", answer)}):
            result = await start(models)
            assert result.status == reins.Status.COMPLETED and "answered by backup" in json.dumps(result.output), result
        other = reins.served_model("backup", another)
        for binding in (other, reins.ModelBinding("recorded", fallback=[other])):
            with pytest.raises(reins.Error, match="two different served models are named 'backup'") as refused:
                await start({"critic": binding})
            assert refused.value.code == reins.Code.VALIDATION_FAILED

    run(main())


class Declaring:
    """The finisher with the capabilities it declares."""

    def __init__(self, *capabilities: str) -> None:
        self.capabilities = list(capabilities)

    def decide(self, call: reins.DecideCall) -> reins.Decision:
        return finisher(call)


def test_an_agent_takes_a_controller_that_leaves_out_the_base_capabilities(runtime: str) -> None:
    """The base capabilities always apply (section 3.2): a controller need not declare them, and only an optional
    one that it leaves out is a reason to refuse a connection."""

    async def main() -> None:
        client = await reins.aio.connect(runtime, logger=lambda text: None)
        try:
            for name, controller in {"base": Declaring(), "signal": Declaring(reins.Capability.SIGNAL)}.items():
                for options in ({"runtime": runtime}, {"client": client}):
                    async with reins.Agent(loop=reins.host_loop(name, controller), **options) as agent:
                        result = await (await agent.start(reins.Task(goal="echo"))).wait(30)
                        assert result.status == reins.Status.COMPLETED, result
        finally:
            await client.close()
        # Without provide the connection's set governs the controller.
        agent = reins.Agent(
            runtime=runtime,
            runtime_options={"capabilities": [reins.Capability.SIGNAL, reins.Capability.EMIT]},
            loop=reins.host_loop("finisher", Declaring(reins.Capability.SIGNAL)),
        )
        with pytest.raises(reins.Error, match=r"negotiated \['emit'\],") as refused:
            await agent.connect()
        assert refused.value.code == reins.Code.VALIDATION_FAILED

    run(main())


def test_an_agent_serves_its_policy_over_http(runtime: str, tmp_path: Path) -> None:
    """Over HTTP a host serves nothing itself: start names the policy that the client serves, like the controller,
    as its remote worker's. A policy that the client does not serve stays the host's, and is refused."""
    server = HttpRuntime(runtime, tmp_path / "http", [Principal("host", host=True, workers=["py-host"])]).start()
    asked: list[str] = []

    def gate(query: reins.PolicyQuery) -> reins.PolicyDecision:
        asked.append(query.tool)
        return reins.policy_allow("fine") if query.tool == "lint" else reins.policy_deny("only lint")

    @reins.tool("erase", description="Erase.", effects=[])
    def erase(call: reins.ToolCall, progress: Any) -> Any:
        raise AssertionError("a denied tool ran")

    async def both(ctx: reins.ScriptContext) -> reins.Outcome:
        await ctx.tool("lint", {})
        with pytest.raises(reins.Error) as denied:
            await ctx.tool("erase", {})
        return ctx.success(denied.value.code)

    async def main() -> None:
        client = await reins.aio.connect_http(server.endpoint, server.tokens["host"], worker="py-host", logger=lambda text: None)
        try:

            def agent(policy: reins.PolicyConfig) -> reins.Agent:
                return reins.Agent(
                    client=client,
                    tools=tools.host(lint_tool, erase),
                    loop=reins.host_loop("both", reins.Script(both)),
                    policy=policy,
                    grants=[reins.Effect.FS_READ],
                )

            workspace = reins.disposable(str(tmp_path), reins.Effect.FS_READ)
            started = await agent(reins.served_policy("gate", gate)).start(reins.Task(workspace=workspace))
            result = await started.wait(60)
            assert result.status == reins.Status.COMPLETED and result.output == reins.Code.DENIED, result
            assert asked == ["lint", "erase"]
            with pytest.raises(reins.Error) as refused:
                await agent(reins.host_policy("elsewhere")).start(reins.Task())
            assert refused.value.code == reins.Code.VALIDATION_FAILED and refused.value.data["path"] == "/config/policy/kind"
        finally:
            await client.close()

    try:
        run(main())
    finally:
        server.close()


def test_an_agent_needs_a_worker_name_over_http(runtime: str, tmp_path: Path) -> None:
    """Over HTTP an agent serves what its configuration needs under the worker name of the client. The error for a
    client without one says so."""
    server = HttpRuntime(runtime, tmp_path / "http", [Principal("host", host=True, workers=["py-host"])]).start()

    async def main() -> None:
        client = await reins.aio.connect_http(server.endpoint, server.tokens["host"], logger=lambda text: None)
        try:
            agent = reins.Agent(
                client=client,
                model=reins.served_model("scripted", lambda call, delta: None),
                tools=tools.host(lint_tool),
                loop=reins.host_loop("finisher", finisher),
            )
            with pytest.raises(reins.Error, match="worker= of reins.aio.connect_http") as refused:
                await agent.start(reins.Task(goal="x"))
            assert refused.value.code == reins.Code.VALIDATION_FAILED
            assert "(controller finisher, model scripted, tool lint)" in refused.value.message
            assert "capability provide" not in refused.value.message
        finally:
            await client.close()

    try:
        run(main())
    finally:
        server.close()


def test_a_workspace_takes_a_relative_directory(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    """The runtime may be on another system than this process: only a path that is relative by the rules of both
    kinds of systems is taken from the current directory."""
    monkeypatch.chdir(tmp_path)
    here = os.getcwd()
    for root, want in {
        "project": os.path.join(here, "project"),
        "path/to/project": os.path.join(here, "path", "to", "project"),
        "../project": os.path.join(os.path.dirname(here), "project"),
        ".": here,
        "/srv/project": "/srv/project",
        "C:\\project": "C:\\project",
        "c:/project": "c:/project",
        "\\\\server\\share": "\\\\server\\share",
        "\\\\?\\C:\\project": "\\\\?\\C:\\project",
        "C:project": "C:project",  # the runtime refuses this and the next two
        "\\project": "\\project",
        "": "",
    }.items():
        assert reins.disposable(root, "fs.read") == reins.WorkspaceSpec(kind="disposable", root=want, grants=["fs.read"])
        assert reins.local(root) == reins.WorkspaceSpec(kind="local", root=want)
    assert reins.disposable(Path("project")).root == os.path.join(here, "project")


def test_an_agent_starts_a_run_with_the_hosts_id(runtime: str, tracer: Tracer) -> None:
    async def main() -> None:
        async with reins.Agent(runtime=runtime, runtime_options={"trace": tracer}, loop=reins.host_loop("finisher", finisher)) as agent:
            started = await agent.start_with(reins.Task(goal="echo"), "chosen-1")
            assert started.id == "chosen-1"
            result = await started.wait()
            assert result.status == reins.Status.COMPLETED and result.output == {"echo": {"task": "echo"}}
            with pytest.raises(reins.Error) as again:
                await agent.start(reins.Task(goal="echo"), run="chosen-1")
            assert again.value.code == reins.Code.CONFLICT and again.value.data_str("reason") == "run_exists"
            handle = await agent.run("chosen-1")
            assert (await handle.result()).output == result.output
        tracer.check()

    run(main())


BROKEN_CALC = "def add(a, b):\n    return a - b\n"
FIX_CALC = """--- a/calc.py
+++ b/calc.py
@@ -1,2 +1,2 @@
 def add(a, b):
-    return a - b
+    return a + b
"""


@reins.tool("parity", description="Checks that add adds.", effects=[reins.Effect.FS_READ])
def parity_tool(call: reins.ToolCall, progress: Any) -> reins.ToolResult:
    if call.workspace is None or not call.workspace.root:
        raise reins.Error(reins.Code.TOOL_FAILED, "no workspace root")
    passed = "a + b" in (Path(call.workspace.root) / "calc.py").read_text()
    return reins.ToolResult({"passed": passed}, [reins.Evidence("parity", passed, summary="add adds" if passed else "add subtracts")])


class Fixer:
    """A served model: it patches calc.py, then ends its turn."""

    def __init__(self) -> None:
        self.requests: list[reins.ChatRequest] = []

    async def call(self, call: reins.ModelCall, delta: Any) -> reins.ChatOutput:
        self.requests.append(call.chat())
        if len(self.requests) == 1:
            return reins.ChatOutput(
                tool_calls=[reins.ProposedCall(id="toolu_1", name=tools.APPLY_PATCH, args={"patch": FIX_CALC})],
                stop=reins.chat.STOP_TOOL_CALLS,
                usage=reins.ModelUsage(input_tokens=100, output_tokens=20),
            )
        return reins.ChatOutput(text="Fixed add.", stop=reins.chat.STOP_END, usage=reins.ModelUsage(input_tokens=150, output_tokens=5))


def test_the_composed_agent_repairs_in_a_disposable_workspace(runtime: str, tracer: Tracer, tmp_path: Path) -> None:
    source = tmp_path / "source"
    source.mkdir()
    (source / "calc.py").write_text(BROKEN_CALC, newline="\n")
    model = Fixer()
    tool_set = tools.combine(tools.editing(), tools.host(parity_tool))

    async def main() -> None:
        agent = reins.Agent(
            runtime=runtime,
            runtime_options={"trace": tracer},
            store=reins.memory_store(),
            model=reins.served_model("scripted", model),
            context=coding.repo_context(),
            tools=tool_set,
            loop=coding.repair(max_repairs=1, max_turns=5),
            verify=coding.require("parity"),
            policy=reins.static_policy(reins.ALLOW),
            grants=tools.grants(tool_set),
            max_steps=40,
        )
        async with agent:
            started = await agent.start(
                reins.Task(goal="Make add() add.", workspace=reins.disposable(str(source), reins.Effect.FS_READ, reins.Effect.FS_WRITE, reins.Effect.EXEC))
            )
            result = await started.wait()
            if result.status != reins.Status.COMPLETED:
                page = await started.events(limit=1000)
                raise AssertionError(f"{result}\n{[event.type for event in page.events]}\n{page.events[-1].raw}")
            output = result.output
            assert output["summary"] == "Fixed add." and output["attempts"] == 1
            assert [(check["name"], check["passed"]) for check in output["checks"]] == [("parity", True)]
            assert len(result.diffs) == 1 and [change.path for change in result.diffs[0].files] == ["calc.py"]
            diff, descriptor = await started.read_artifact(result.diffs[0].ref)
            assert b"+    return a + b" in diff and descriptor.kind == "diff"
            assert any(evidence.name == "parity" and evidence.passed for evidence in result.evidence)
            assert (source / "calc.py").read_text() == BROKEN_CALC
            first = model.requests[0]
            assert "calc.py" in (first.system or "") and tools.APPLY_PATCH in [tool.name for tool in first.tools or []]
            assert result.usage.input_tokens == 250
        tracer.check()

    run(main())


def test_the_reviewer_starts_with_its_options(runtime: str, tracer: Tracer, tmp_path: Path) -> None:
    (tmp_path / "calc.py").write_text(BROKEN_CALC, newline="\n")
    roles: list[str | None] = []

    def unavailable(call: reins.ModelCall, delta: Any) -> Any:
        roles.append(call.role)
        raise reins.Error(reins.Code.MODEL_FAILED, "no model in this test")

    async def main() -> None:
        async with reins.Agent(
            runtime=runtime,
            runtime_options={"trace": tracer},
            model=reins.served_model("unavailable", unavailable),
            tools=tools.read_only(),
            loop=coding.review(max_corrections=1, offer_tools=[tools.READ, tools.LIST], max_turns=3),
            policy=reins.static_policy(reins.ALLOW),
            grants=tools.grants(tools.read_only()),
        ) as agent:
            started = await agent.start(reins.Task(goal="Review the change.", workspace=reins.disposable(str(tmp_path), reins.Effect.FS_READ, reins.Effect.EXEC)))
            result = await started.wait()
            assert result.status == reins.Status.FAILED and result.error is not None and result.error.code == reins.Code.MODEL_FAILED
            assert roles == ["reviewer"]
        # Options the controller does not accept refuse the start, with the path of the option.
        async with reins.Agent(runtime=runtime, runtime_options={"trace": tracer}, tools=tools.read_only(), loop=coding.review(max_corrections=1000)) as bad:
            with pytest.raises(reins.Error) as refused:
                await bad.start(reins.Task(goal="x"))
            assert refused.value.code == reins.Code.VALIDATION_FAILED and "max_corrections" in _json.dumps_text(refused.value.to_json())
        tracer.check()

    run(main())


async def ask_then_finish(ctx: reins.ScriptContext) -> reins.Outcome:
    answer = await ctx.input("go on?")
    return ctx.success({"answer": answer})


def test_a_composed_script_run_refuses_signals(runtime: str, tracer: Tracer) -> None:
    async def main() -> None:
        async with reins.Agent(runtime=runtime, runtime_options={"trace": tracer}, loop=reins.host_loop("s", reins.Script(ask_then_finish))) as agent:
            started = await agent.start(reins.Task(goal="ask"))
            waiting = await started.wait()
            assert waiting.status == reins.Status.AWAITING_INPUT and len(waiting.pending) == 1
            for capability in (reins.Capability.SIGNAL, reins.Capability.VERIFY, reins.Capability.BUDGET):
                assert not started.client.has_capability(capability), started.client.capabilities
            with pytest.raises(reins.Error) as refused:
                await started.signal({"note": "stop"})
            assert refused.value.code == reins.Code.UNSUPPORTED_CAPABILITY
            await started.resolve(waiting.pending[0].id, reins.value(True))
            result = await started.wait()
            assert result.status == reins.Status.COMPLETED and result.output == {"answer": True}
            page = await started.events(limit=1000)
            assert "signal.accepted" not in [event.type for event in page.events]
        tracer.check()

    run(main())


def test_served_controllers_narrow_the_offered_capabilities(runtime: str) -> None:
    script = reins.Script(ask_then_finish)

    async def negotiated(**options: Any) -> list[str]:
        client = await reins.aio.connect(runtime, logger=lambda text: None, **options)
        try:
            return client.capabilities
        finally:
            await client.close()

    async def main() -> None:
        got = await negotiated(controllers={"script": script, "finisher": finisher})
        assert {"input", "checkpoint", "emit", "workspaces"} <= set(got) and not {"signal", "verify", "budget"} & set(got)
        got = await negotiated(controllers={"finisher": finisher})
        assert {"signal", "verify", "budget"} <= set(got)
        got = await negotiated(controllers={"script": script}, capabilities=list(reins.ALL_CAPABILITIES))
        assert {"signal", "verify"} <= set(got)
        wide = await reins.aio.connect(runtime, logger=lambda text: None, controllers={"s": script}, capabilities=list(reins.ALL_CAPABILITIES))
        try:
            given = reins.Agent(client=wide, loop=reins.host_loop("s", script))
            with pytest.raises(reins.Error, match="which the controller 's' does not handle"):
                await given.start(reins.Task(goal="ask"))
        finally:
            await wide.close()
        owned = reins.Agent(runtime=runtime, runtime_options={"capabilities": list(reins.ALL_CAPABILITIES)}, loop=reins.host_loop("s", script))
        with pytest.raises(reins.Error, match="does not handle"):
            await owned.start(reins.Task(goal="ask"))
        await owned.close()

    run(main())
