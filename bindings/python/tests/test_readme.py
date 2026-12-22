"""The package's README and its reference page: every Python block is code of a file that the suite runs, and the
code of the two pages (``readme_examples.py``, ``workers/readme_worker.py``, ``reference_examples.py``) runs here against
the real runtime, offline.
The live model providers talk to a server of this file on a loopback port that answers as they do."""

from __future__ import annotations

import asyncio
import contextlib
import json
import re
import textwrap
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any, Iterator

import pytest

import readme_examples as examples
import reference_examples as reference
import reins
import reins.worker
from reins import coding, tools

from conftest import ROOT, TESTS, run
from http_runtime import HttpRuntime, Principal

README = TESTS.parent / "README.md"
REFERENCE = ROOT / "docs" / "reference" / "python.md"
#: Where the blocks of the two pages come from. The suite runs each of these files.
SOURCES = [
    TESTS / "readme_examples.py",
    TESTS / "reference_examples.py",
    TESTS / "test_script.py",
    TESTS / "workers" / "readme_worker.py",
    ROOT / "examples" / "quickstart" / "quickstart.py",
]
WORKER = TESTS / "workers" / "readme_worker.py"
SRC = str(TESTS.parent / "src")


# --- the pages -----------------------------------------------------------------------------------------------


def blocks(page: Path, language: str) -> list[str]:
    return re.findall(rf"^```{language}\n(.*?)^```", page.read_text(encoding="utf-8"), re.M | re.S)


def is_excerpt(block: str, source: str) -> bool:
    """Whether the block's lines are consecutive lines of the source, all indented by the same amount more."""
    source = re.sub(r"  # noqa: \w+$", "", source, flags=re.M)
    for indent in range(0, 17, 4):
        if "\n" + textwrap.indent(block, " " * indent) in "\n" + source:
            return True
    return False


@pytest.mark.parametrize("page", [README, REFERENCE], ids=["readme", "reference"])
def test_every_python_block_is_tested_code(page: Path) -> None:
    sources = [path.read_text(encoding="utf-8") for path in SOURCES]
    for block in blocks(page, "python"):
        assert any(is_excerpt(block, source) for source in sources), f"not an excerpt of a tested file:\n{block}"


def test_the_quick_start_is_the_one_of_the_repository() -> None:
    """The commands and the output are those of the root README, which test_quickstart.py runs."""
    root = ROOT / "README.md"
    assert blocks(README, "text") == [block for block in blocks(root, "text") if block.startswith("check:")]
    assert any("async def fix_tests" in block for block in blocks(README, "python"))
    commands = {line for block in blocks(root, "sh") for line in block.splitlines()}
    for block in blocks(README, "sh")[:2]:
        assert set(block.splitlines()) <= commands


@pytest.mark.parametrize("page", [README, REFERENCE], ids=["readme", "reference"])
def test_every_name_of_the_package_exists(page: Path) -> None:
    text = re.sub(r"^```.*?^```", "", page.read_text(encoding="utf-8"), flags=re.M | re.S)
    names = {"aio": reins.aio, "coding": coding, "reins": reins, "tools": tools, "worker": reins.worker}
    seen = 0
    for span in re.findall(r"`([^`]+)`", text):
        for path in re.findall(r"(?<![\w./-])(?:aio|coding|reins|tools|worker)(?:\.[A-Za-z_]\w*)+", span):
            first, *rest = path.split(".")
            found: Any = names[first]
            for name in rest:
                assert hasattr(found, name), f"{page.name} names {path}, which does not exist"
                found = getattr(found, name)
            seen += 1
    assert seen


def test_the_pages_lead_to_each_other() -> None:
    assert "docs/reference/python.md" in README.read_text(encoding="utf-8")
    assert "../../bindings/python/README.md" in REFERENCE.read_text(encoding="utf-8")


# --- models --------------------------------------------------------------------------------------------------


class Scripted:
    """A served model that plays back its answers."""

    features = [reins.ChatFeature.STRUCTURED]

    def __init__(self, *answers: reins.ChatOutput):
        self.answers = list(answers)

    async def call(self, call: reins.ModelCall, delta: Any) -> reins.ChatOutput:
        return self.answers.pop(0)


def patch_of(path: str, before: str, after: str) -> str:
    return f"--- a/{path}\n+++ b/{path}\n@@ -1 +1 @@\n-{before}\n+{after}\n"


def proposes(path: str, before: str, after: str) -> reins.ChatOutput:
    call = reins.ProposedCall(id=f"patch_{path}", name=tools.APPLY_PATCH, args={"patch": patch_of(path, before, after)})
    return reins.ChatOutput(tool_calls=[call], stop=reins.chat.STOP_TOOL_CALLS)


def scripted(*answers: reins.ChatOutput) -> reins.ModelBinding:
    return reins.served_model("scripted", Scripted(*answers))


DONE = reins.ChatOutput(text="Done.")


def project_of(directory: Path, **files: str) -> str:
    directory.mkdir()
    for name, text in files.items():
        (directory / f"{name}.py").write_text(text + "\n", encoding="utf-8", newline="\n")
    return str(directory)


def task_on(project: str) -> reins.Task:
    effects = [reins.Effect.FS_READ, reins.Effect.FS_WRITE, reins.Effect.EXEC]
    return reins.Task("Fix it.", workspace=reins.disposable(project, *effects))


class Provider(BaseHTTPRequestHandler):
    """Answers as the two live providers do: with a text, and on the Messages API first with a patch when the request
    offers the tool for it."""

    def log_message(self, *_: Any) -> None:
        pass

    def do_POST(self) -> None:  # noqa: N802
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.seen.append((self.path, dict(self.headers), request))  # type: ignore[attr-defined]
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Connection", "close")
        self.end_headers()
        events = self.anthropic(request) if self.path == "/v1/messages" else self.openai(request)
        for name, data in events:
            text = data if isinstance(data, str) else json.dumps(data)
            self.wfile.write(((f"event: {name}\n" if name else "") + f"data: {text}\n\n").encode())
        self.close_connection = True

    def patch(self, names: list[str], messages: list[dict[str, Any]]) -> tuple[str, dict[str, str]] | None:
        """The call of the patch tool, unless the request offers none or the model has spoken before."""
        names = [name for name in names if "apply_patch" in name]
        if not names or any(message["role"] == "assistant" for message in messages):
            return None
        return names[0], {"patch": patch_of("app.py", "a = 1", "a = 2")}

    def anthropic(self, request: dict[str, Any]) -> Iterator[tuple[str, Any]]:
        call = self.patch([tool["name"] for tool in request.get("tools", [])], request["messages"])
        block: dict[str, Any] = {"type": "text", "text": ""}
        delta = {"type": "text_delta", "text": "Done."}
        stop = "end_turn"
        if call is not None:
            block = {"type": "tool_use", "id": "c1", "name": call[0], "input": {}}
            delta = {"type": "input_json_delta", "partial_json": json.dumps(call[1])}
            stop = "tool_use"
        usage = {"input_tokens": 3, "output_tokens": 1}
        message = {"id": "m1", "type": "message", "role": "assistant", "model": "MODEL", "content": [], "usage": usage}
        for data in (
            {"type": "message_start", "message": message},
            {"type": "content_block_start", "index": 0, "content_block": block},
            {"type": "content_block_delta", "index": 0, "delta": delta},
            {"type": "content_block_stop", "index": 0},
            {"type": "message_delta", "delta": {"stop_reason": stop}, "usage": {"output_tokens": 2}},
            {"type": "message_stop"},
        ):
            yield data["type"], data

    def openai(self, request: dict[str, Any]) -> Iterator[tuple[str, Any]]:
        delta = {"role": "assistant", "content": "Done."}
        for choice in ({"index": 0, "delta": delta, "finish_reason": None}, {"index": 0, "delta": {}, "finish_reason": "stop"}):
            yield "", {"id": "r1", "object": "chat.completion.chunk", "model": "MODEL", "choices": [choice]}
        yield "", "[DONE]"


@pytest.fixture
def provider(monkeypatch: pytest.MonkeyPatch) -> Iterator[ThreadingHTTPServer]:
    """The server, and an environment without the developer's keys."""
    for name in ("ANTHROPIC_AUTH_TOKEN", "OPENAI_API_KEY"):
        monkeypatch.delenv(name, raising=False)
    for name in ("NO_PROXY", "no_proxy"):
        monkeypatch.setenv(name, "127.0.0.1")
    server = ThreadingHTTPServer(("127.0.0.1", 0), Provider)
    server.daemon_threads = True
    server.seen = []  # type: ignore[attr-defined]
    thread = threading.Thread(target=server.serve_forever)
    thread.start()
    yield server
    server.shutdown()
    server.server_close()
    thread.join()


def address(server: ThreadingHTTPServer) -> str:
    return f"http://127.0.0.1:{server.server_address[1]}"


@pytest.fixture(autouse=True)
def runtime_of_the_examples(runtime: str, monkeypatch: pytest.MonkeyPatch) -> None:
    """The examples name no runtime, as the README: they find it through the environment."""
    monkeypatch.setenv("REINS_RUNTIME", runtime)


async def finish(agent: reins.Agent, task: reins.Task) -> reins.RunResult:
    async with agent:
        started = await agent.start(task)
        return await started.wait(60)


# --- the examples --------------------------------------------------------------------------------------------


def test_the_anthropic_model_reads_its_key_from_the_environment(
    provider: ThreadingHTTPServer, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setenv("ANTHROPIC_BASE_URL", address(provider))
    monkeypatch.setenv("ANTHROPIC_API_KEY", "test-key")
    result = run(finish(examples.anthropic_agent(), reins.Task("Say something.")))
    assert result.status == reins.Status.COMPLETED, result.error
    ((path, headers, request),) = provider.seen  # type: ignore[attr-defined]
    assert path == "/v1/messages" and request["model"] == "MODEL"
    assert {name.lower(): value for name, value in headers.items()}["x-api-key"] == "test-key"


def test_a_key_goes_only_to_the_address_it_was_allowed_for(
    provider: ThreadingHTTPServer, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setenv("LLM_KEY", "test-key")
    url = address(provider) + "/v1"
    result = run(finish(examples.gateway_agent(url), reins.Task("Say something.")))
    assert result.status == reins.Status.COMPLETED, result.error
    ((path, headers, request),) = provider.seen  # type: ignore[attr-defined]
    assert path == "/v1/chat/completions" and request["model"] == "MODEL"
    assert {name.lower(): value for name, value in headers.items()}["authorization"] == "Bearer test-key"
    # Without the permission the run does not start.
    agent = examples.gateway_agent(url)
    agent.runtime_options = {}
    with pytest.raises(reins.Error) as refused:
        run(finish(agent, reins.Task("Say something.")))
    assert refused.value.code == reins.Code.DENIED
    assert len(provider.seen) == 1  # type: ignore[attr-defined]


def test_a_model_of_the_program() -> None:
    result = run(finish(examples.own_model_agent(), reins.Task("Say something.")))
    assert result.status == reins.Status.COMPLETED and "Say something." in str(result.output)


def test_the_blocking_client(
    provider: ThreadingHTTPServer, monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    monkeypatch.setenv("ANTHROPIC_BASE_URL", address(provider))
    monkeypatch.setenv("ANTHROPIC_API_KEY", "test-key")
    agent = reins.Agent(
        model=reins.anthropic("MODEL"),
        tools=tools.editing(),
        loop=coding.repair(),
        policy=reins.static_policy(reins.ALLOW, reins.PolicyRule(reins.DEFER, effect="fs.write")),
        grants=tools.grants(tools.editing()),
    )
    project = project_of(tmp_path / "project", app="a = 1")
    result = examples.blocking(task_on(project), agent.run_config())
    assert result.status == reins.Status.COMPLETED, result.error
    assert len(result.diffs) == 1 and (tmp_path / "project" / "app.py").read_text() == "a = 1\n"


def test_following_picking_up_and_applying(tmp_path: Path, capsys: pytest.CaptureFixture[str]) -> None:
    """A run waits for an approval when its process stops; another one picks it up, answers and applies the change."""
    project = project_of(tmp_path / "project", app="a = 1", other="b = 1")
    answers = [proposes("other.py", "b = 1", "b = 2"), proposes("app.py", "a = 1", "a = 2"), DONE]

    async def first() -> str:
        async with examples.durable_agent(str(tmp_path), scripted(answers[0])) as agent:
            started = await agent.start(task_on(project))
            assert (await started.wait(60)).status == reins.Status.AWAITING_APPROVAL
            # The loops of the runtime do not take messages.
            with pytest.raises(reins.Error) as refused:
                await started.signal({"note": "Keep the public API."})
            assert refused.value.code == reins.Code.UNSUPPORTED_CAPABILITY
            return started.id

    async def second(run_id: str) -> reins.RunResult:
        return await examples.pick_up(examples.durable_agent(str(tmp_path), scripted(*answers[1:])), run_id, 0)

    async def third(run_id: str) -> None:
        async with examples.durable_agent(str(tmp_path), scripted()) as agent:
            finished = await agent.run(run_id)
            seen = (await finished.events(limit=1000)).events
            capsys.readouterr()
            # Following again after an event of the log prints only what came later.
            last = [event.seq for event in seen if event.type == "tool.completed"][-1]
            await examples.follow(finished, last)
            assert capsys.readouterr().out == ""
            # From the start it meets the first request again, which has its answer.
            with pytest.raises(reins.Error) as refused:
                await examples.follow(finished)
            assert refused.value.code == reins.Code.ALREADY_RESOLVED
            capsys.readouterr()
            result = await finished.result()
            diff = await finished.verified_diff(result.diffs[0])
            assert examples.apply(diff, project)
            assert (tmp_path / "project" / "app.py").read_text() == "a = 2\n"
            assert (tmp_path / "project" / "other.py").read_text() == "b = 1\n"
            assert not examples.apply(diff, project)
            assert "['app.py']" in capsys.readouterr().out

    run_id = run(first())
    result = run(second(run_id))
    assert result.status == reins.Status.COMPLETED, result.error
    printed = capsys.readouterr().out
    assert re.search(r"approve workspace\.apply_patch \['other\.py'\]\n(?:.*\n)*\d+ approve workspace\.apply_patch \['app\.py'\]\n", printed)
    assert "done workspace.apply_patch" in printed
    run(third(run_id))


def test_answering_a_question_and_stopping(monkeypatch: pytest.MonkeyPatch) -> None:
    async def asks(ctx: reins.ScriptContext) -> reins.Outcome:
        return ctx.success(answer=await ctx.input("Which branch? "))

    async def main() -> None:
        async with reins.Agent(loop=reins.host_loop("asks", reins.Script(asks))) as agent:
            result = await examples.follow(await agent.start(reins.Task("Ask.")))
            assert result.output == {"answer": "answer to: Which branch? "}
            waiting = await agent.start(reins.Task("Ask."))
            await waiting.wait(60)
            await examples.stop(waiting)
            assert (await waiting.result()).status == reins.Status.CANCELLED

    monkeypatch.setattr("builtins.input", lambda prompt: f"answer to: {prompt}")
    run(main())


def test_a_tool_of_the_program_is_a_check(tmp_path: Path) -> None:
    project = project_of(tmp_path / "project", app="a = 1  # TODO")
    # The first answer changes nothing: the check fails and the loop asks again.
    model = scripted(DONE, proposes("app.py", "a = 1  # TODO", "a = 2"), DONE)
    result = run(finish(examples.todo_agent(model), task_on(project)))
    assert result.status == reins.Status.COMPLETED, result.error
    assert any(item.name == "todos" and item.passed for item in result.evidence)


def test_a_loop_of_the_program(tmp_path: Path) -> None:
    project = project_of(tmp_path / "project", app="a = 1  # TODO", other="b = 1  # TODO")
    patches = [patch_of("app.py", "a = 1  # TODO", "a = 2"), patch_of("other.py", "b = 1  # TODO", "b = 2")]
    model = scripted(*(reins.ChatOutput(structured={"patch": patch}) for patch in patches))
    result = run(finish(examples.script_agent(model), task_on(project)))
    assert result.status == reins.Status.COMPLETED and result.output == {"attempts": 1}, result.error


def test_a_tool_of_a_worker(tmp_path: Path) -> None:
    project = project_of(tmp_path / "project", app="a = (")
    tool_set, effects = examples.with_worker(str(WORKER))
    tool_set.workers["checks"].env = {"PYTHONPATH": SRC}  # the package is not installed here
    agent = reins.Agent(
        model=scripted(DONE, proposes("app.py", "a = (", "a = ()"), DONE),
        tools=tool_set,
        loop=coding.repair(),
        verify=coding.require("syntax"),
        policy=reins.static_policy(reins.ALLOW),
        grants=effects,
    )
    result = run(finish(agent, task_on(project)))
    assert result.status == reins.Status.COMPLETED, result.error
    assert any(item.name == "syntax" and item.passed for item in result.evidence)


def test_over_http(runtime: str, tmp_path: Path) -> None:
    server = HttpRuntime(runtime, tmp_path / "http", [Principal("app", host=True, workers=["app"])])
    with contextlib.closing(server.start()):
        model = reins.served_model("mine", examples.my_model)
        result = run(examples.over_http(server.endpoint, server.token_file("app"), model, reins.Task("Say something.")))
        assert result.status == reins.Status.COMPLETED and "Say something." in str(result.output)


def test_waiting_for_the_process_that_owns_a_run(tmp_path: Path) -> None:
    calls: list[str] = []

    async def main() -> None:
        started = asyncio.Event()

        async def never(call: reins.ModelCall, delta: Any) -> reins.ChatOutput:
            calls.append("never")
            started.set()
            await asyncio.sleep(3600)
            return DONE

        owner = examples.durable_agent(str(tmp_path), reins.served_model("scripted", never))
        other = examples.durable_agent(str(tmp_path), scripted(DONE))
        for agent in (owner, other):
            agent.runtime_options["lease_ms"] = 4000  # long enough to be renewed on a slow machine
        async with owner, other:
            first = await owner.start(reins.Task("Wait."))
            await asyncio.wait_for(started.wait(), 30)
            second = await other.run(first.id)
            with pytest.raises(reins.Error) as refused:
                await second.resume()
            assert reins.is_run_owned(refused.value) and reins.retry_after(refused.value) is not None
            waiting = asyncio.ensure_future(examples.resume_when_free(second))
            await asyncio.sleep(0.1)
            assert not waiting.done()
            await owner.close()
            await asyncio.wait_for(waiting, 30)
            assert (await second.wait(60)).status == reins.Status.COMPLETED

    run(main())
    assert calls == ["never"]


# --- the examples of the reference page ----------------------------------------------------------------------


def test_the_operations_of_a_connection(tmp_path: Path, capsys: pytest.CaptureFixture[str]) -> None:
    result = run(reference.drive(project_of(tmp_path / "project", app="a = 1")))
    assert result.status == reins.Status.COMPLETED, result.error
    assert result.output == {"lint": {"warnings": 0}, "notes": []}


def test_the_operations_over_http(runtime: str, tmp_path: Path) -> None:
    server = HttpRuntime(runtime, tmp_path / "http", [Principal("app", host=True, workers=["app"])])
    with contextlib.closing(server.start()):
        task = task_on(project_of(tmp_path / "project", app="a = 1"))
        result = run(reference.drive_over_http(server.endpoint, server.tokens["app"], task))
        assert result.status == reins.Status.COMPLETED, result.error


def test_a_composed_agent_with_a_served_model(tmp_path: Path) -> None:
    project = project_of(tmp_path / "project", app="a = 1")
    agent = reference.composed(str(tmp_path), reins.served_model("mine", reference.model))
    agent.runtime_options["state_dir"] = str(tmp_path / "state")
    result = run(finish(agent, task_on(project)))
    assert result.status == reins.Status.COMPLETED, result.error
    query = reins.PolicyQuery(effect="fs.write", tool=tools.APPLY_PATCH, args={}, args_hash="", effects=["fs.write"])
    assert reference.gate(query).decision == reins.DEFER


def test_child_runs() -> None:
    async def main() -> None:
        scripts = {"port_all": reins.Script(reference.port_all), "port_one": reins.Script(reference.port_one)}
        async with await reins.aio.connect(controllers=scripts) as client:
            started = await client.start(reins.Task("Port it."), reins.RunConfig(controller=reins.hosted("port_all")))
            result = await client.wait(started.run, timeout=60)
            assert result.output == {"parts": [{"part": "lexer"}, {"part": "parser"}]}, result.error

    run(main())
