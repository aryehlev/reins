"""The worker of the package's README (``test_readme.py`` runs it)."""

import ast
from pathlib import Path

import reins
from reins import worker


@reins.tool("syntax", description="Parse every Python file.", effects=[reins.Effect.FS_READ], idempotent=True)
def syntax(call, progress):
    root = Path(call.workspace.root)
    errors = []
    for path in sorted(root.rglob("*.py")):
        try:
            ast.parse(path.read_text("utf-8"))
        except SyntaxError as error:
            errors.append(f"{path.relative_to(root)}:{error.lineno}: {error.msg}")
    return reins.ToolResult({"errors": errors}, [reins.Evidence("syntax", passed=not errors)])


if __name__ == "__main__":
    worker.serve(tools=[syntax], name="checks")
