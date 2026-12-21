"""Workers of different languages in one run: a Python controller worker
(``workers/mixed_controller_worker.py``) whose run uses a TypeScript tool worker
(``bindings/typescript/test/workers/text-tool-worker.ts``) and the built-in workspace tools. The runtime starts
both workers from the run's configuration; the host only starts the run and reads its result.

The TypeScript worker runs on Node with type stripping (22.18 or later); without such a Node the test is
skipped, saying why.
"""

from __future__ import annotations

import shutil
import subprocess
import sys
from pathlib import Path

import pytest

import reins

from conftest import ROOT, TESTS, Tracer, run

SRC = str(TESTS.parent / "src")
CONTROLLER = TESTS / "workers" / "mixed_controller_worker.py"
TEXT_TOOL = ROOT / "bindings" / "typescript" / "test" / "workers" / "text-tool-worker.ts"
NOTES = "remember the milk\nand the bread\n"


def node_for_typescript() -> str:
    """A Node that runs TypeScript sources as they are; skips the test when there is none."""
    node = shutil.which("node")
    if node is None:
        pytest.skip("node is not installed: the TypeScript worker cannot run")
    version = subprocess.run([node, "--version"], capture_output=True, text=True, check=True).stdout.strip()
    major, minor = (int(part) for part in version.lstrip("v").split(".")[:2])
    if (major, minor) < (22, 18):
        pytest.skip(f"node {version} does not strip TypeScript types (22.18 or later does)")
    if not TEXT_TOOL.is_file():
        pytest.skip(f"{TEXT_TOOL} is not in this checkout")
    return node


def test_a_python_controller_worker_uses_a_typescript_tool_worker_and_the_builtin_tools(
    runtime: str, tracer: Tracer, tmp_path: Path
) -> None:
    node = node_for_typescript()
    source = tmp_path / "source"
    source.mkdir()
    (source / "notes.txt").write_text(NOTES, newline="\n")

    async def main() -> None:
        client = await reins.aio.connect(runtime, trace=tracer, logger=lambda text: None)
        try:
            snapshot = await client.start(
                reins.Task(
                    goal="Shout the notes.",
                    input={"path": "notes.txt"},
                    workspace=reins.disposable(str(source), reins.Effect.FS_READ, reins.Effect.FS_WRITE),
                ),
                reins.RunConfig(
                    controller=reins.from_worker("shout_file", "pyctl"),
                    tools=["workspace.read", "workspace.write", "text.upper"],
                    workers={
                        "pyctl": reins.Worker(command=[sys.executable, str(CONTROLLER)], env={"PYTHONPATH": SRC}),
                        "tsw": reins.Worker(command=[node, str(TEXT_TOOL)]),
                    },
                    policy=reins.static_policy(reins.ALLOW),
                    grants=[reins.Effect.FS_READ, reins.Effect.FS_WRITE],
                ),
            )
            result = await client.wait(snapshot.run, timeout=60)
            page = await client.events(snapshot.run, limit=1000)
            types = [event.type for event in page.events]
            assert result.status == reins.Status.COMPLETED, (result, types, page.events[-1].raw)
            assert result.output == {
                "path": "notes.txt",
                "text": NOTES.upper(),
                "change": "modified",
                "served_by": "typescript",
            }
            # The tool calls went to the built-in tools and to the TypeScript worker, in this order.
            called = [event.raw["tool"] for event in page.events if event.type == "tool.started"]
            assert called == ["workspace.read", "text.upper", "workspace.write"], called
            custom = [event.raw for event in page.events if event.type == "custom"]
            assert [(event["name"], event["data"]) for event in custom] == [
                ("x_mixed.shouted", {"path": "notes.txt", "served_by": "typescript"})
            ]
            # The TypeScript tool's evidence was recorded, bound to the revision it was produced for (the write
            # that followed made a new revision, so it is not evidence of the result).
            recorded = [event.raw for event in page.events if event.type == "evidence.recorded"]
            assert [(item["evidence"]["name"], item["evidence"]["passed"]) for item in recorded] == [("upper", True)], recorded
            # The change is the run's diff; the source directory is untouched (a disposable workspace).
            assert len(result.diffs) == 1 and [change.path for change in result.diffs[0].files] == ["notes.txt"]
            diff, _ = await client.read_artifact(snapshot.run, result.diffs[0].ref)
            assert b"+REMEMBER THE MILK" in diff and b"-remember the milk" in diff
            assert (source / "notes.txt").read_text() == NOTES
        finally:
            await client.close()
        tracer.check()

    run(main())
