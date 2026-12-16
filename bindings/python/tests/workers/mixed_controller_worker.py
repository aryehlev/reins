"""A controller worker for the mixed-language tests, served with reins.worker.serve: the script ``shout_file``
reads a file of the run's workspace with the built-in ``workspace.read``, has the TypeScript tool worker's
``text.upper`` (``bindings/typescript/test/workers/text-tool-worker.ts``) upper-case it, writes the result back
with the built-in ``workspace.write`` and finishes with the candidate revision of the default workspace.

``tests/test_mixed.py`` runs it, with the TypeScript worker, through the runtime.
"""

from __future__ import annotations

import reins
from reins import worker


async def shout_file(ctx: reins.ScriptContext, path: str) -> reins.Outcome:
    read = await ctx.tool("workspace.read", path=path)
    upper = await ctx.tool("text.upper", text=read.content)
    written = await ctx.tool("workspace.write", path=path, content=upper.text, base_hash=read.digest)
    ctx.emit("x_mixed.shouted", {"path": path, "served_by": upper.served_by})
    return ctx.success(path=path, text=upper.text, change=written.change, served_by=upper.served_by)


if __name__ == "__main__":
    worker.serve(controllers={"shout_file": reins.Script(shout_file)}, name="mixed-controller-worker")
