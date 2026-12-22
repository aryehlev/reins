"""Repair a failing test with the built-in coding loop, approving every write in code.

    cargo build -p reins-runtime
    python3 examples/quickstart/quickstart.py                              # offline, with a scripted model
    ANTHROPIC_API_KEY=... python3 examples/quickstart/quickstart.py MODEL  # with a live Anthropic model

The project is a small Rust crate in a temporary directory: add() subtracts, so its test fails.
"""

import asyncio
import os
import sys
import tempfile
from pathlib import Path

REPOSITORY = Path(__file__).resolve().parents[2]
BINARY = "reins-runtime.exe" if os.name == "nt" else "reins-runtime"
sys.path.insert(0, str(REPOSITORY / "bindings" / "python" / "src"))  # or: pip install bindings/python
os.environ.setdefault("REINS_RUNTIME", str(REPOSITORY / "target" / "debug" / BINARY))

import reins  # noqa: E402
from reins import coding, events, tools  # noqa: E402


async def fix_tests(project: str, model: reins.ModelBinding) -> None:
    effects = tools.grants(tools.editing())   # fs.read, fs.write, exec
    agent = reins.Agent(
        model=model,
        tools=tools.editing(),                # read, search, patch, git, run checks
        loop=coding.repair(max_repairs=2),    # the built-in loop
        verify=coding.require("cargo.test"),  # the run cannot complete unless this passes
        # Allow everything, but ask this program before a write.
        policy=reins.static_policy(reins.ALLOW, reins.PolicyRule(reins.DEFER, effect="fs.write")),
        grants=effects,
        max_steps=24,
    )
    async with agent:
        workspace = reins.disposable(project, *effects)  # the agent works on a copy
        run = await agent.start(reins.Task("Make the tests pass.", workspace=workspace))
        async for event in await run.subscribe():
            if isinstance(event, events.EvidenceRecorded):
                print("check:  ", event.evidence.summary)
            elif isinstance(event, events.ApprovalRequested):
                print("approve:", event.tool, event.paths)
                await run.resolve(event.id, reins.allow())
        result = await run.result()
        print("result: ", result.status)
        if result.status == reins.Status.COMPLETED:
            for change in result.diffs:       # empty when nothing had to change
                diff = await run.verified_diff(change)
                diff.apply_to(project)        # only now does your project change
        else:
            print("reason: ", result.error)


FILES = {
    "Cargo.toml": '[package]\nname = "calc"\nversion = "0.1.0"\nedition = "2021"\n',
    "Cargo.lock": 'version = 3\n\n[[package]]\nname = "calc"\nversion = "0.1.0"\n',
    ".gitignore": "/target\n",
    "src/lib.rs": """pub fn add(a: i32, b: i32) -> i32 {
    a - b
}

#[test]
fn adds() {
    assert_eq!(add(2, 3), 5);
}
""",
}
PATCH = """--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,3 +1,3 @@
 pub fn add(a: i32, b: i32) -> i32 {
-    a - b
+    a + b
 }
"""


class ScriptedModel:
    """Stands in for a real model: it proposes one patch, then says that it is done."""

    async def call(self, call, delta):
        if any(message.role == "assistant" for message in call.chat().messages):
            return reins.ChatOutput(text="add() now adds.", stop=reins.chat.STOP_END)
        patch = reins.ProposedCall(id="patch_1", name=tools.APPLY_PATCH, args={"patch": PATCH})
        return reins.ChatOutput(tool_calls=[patch], stop=reins.chat.STOP_TOOL_CALLS)


def main() -> None:
    model = reins.anthropic(sys.argv[1]) if len(sys.argv) > 1 else reins.served_model("scripted", ScriptedModel())
    with tempfile.TemporaryDirectory() as directory:
        for name, text in FILES.items():
            path = Path(directory, name)
            path.parent.mkdir(exist_ok=True)
            path.write_text(text, newline="\n")
        asyncio.run(fix_tests(directory, model))
        print()
        print(Path(directory, "src/lib.rs").read_text())


if __name__ == "__main__":
    main()
