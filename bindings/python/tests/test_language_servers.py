"""The Python program in the README of the package for language servers (``adapters/lsp/README.md``) runs against the
real runtime, offline: with a scripted model and a small language server of this file."""

from __future__ import annotations

import json
import re
import sys
from pathlib import Path
from typing import Any

import pytest

import reins
from reins import tools

from conftest import ROOT, run

README = ROOT / "adapters" / "lsp" / "README.md"

#: A language server that knows one thing: where a function of Python files is defined and called. A comment that
#: names the function is no use of it.
SERVER = '''
import json, re, sys
from pathlib import Path
from urllib.parse import unquote, urlparse
from urllib.request import url2pathname

def path(uri):
    # Not `url2pathname` alone: it does not know the drive in `/c%3A/Users`.
    return Path(url2pathname(unquote(urlparse(uri).path)))

def references(root, uri, place):
    line = path(uri).read_text(encoding="utf-8").splitlines()[place["line"]]
    names = [word for word in re.finditer(r"\\w+", line) if word.start() <= place["character"] < word.end()]
    found = []
    for file in sorted(path(root).rglob("*.py")):
        for number, text in enumerate(file.read_text(encoding="utf-8").splitlines()):
            for use in re.finditer(rf"\\b{names[0].group()}(?=\\()", text):
                start, end = ({"line": number, "character": at} for at in use.span())
                inside = file.relative_to(path(root)).as_posix()
                found.append({"uri": f"{root}/{inside}", "range": {"start": start, "end": end}})
    return found

root = ""
while header := sys.stdin.buffer.readline():
    sys.stdin.buffer.readline()
    message = json.loads(sys.stdin.buffer.read(int(header.split(b":")[1])))
    method, params, result = message.get("method"), message.get("params"), None
    if method == "exit":
        break
    if method == "initialize":
        root = params["rootUri"].rstrip("/")
        result = {"capabilities": {"textDocumentSync": 1, "referencesProvider": True}}
    if method == "textDocument/references":
        result = references(root, params["textDocument"]["uri"], params["position"])
    if method and "id" in message:
        body = json.dumps({"jsonrpc": "2.0", "id": message["id"], "result": result}).encode()
        sys.stdout.buffer.write(b"Content-Length: %d\\r\\n\\r\\n%b" % (len(body), body))
        sys.stdout.buffer.flush()
'''


def block(language: str, part: str) -> str:
    """The one block of the README in this language that has ``part``."""
    page = README.read_text(encoding="utf-8")
    found = [text for text in re.findall(rf"^```{language}\n(.*?)^```", page, re.M | re.S) if part in text]
    assert len(found) == 1, found
    return found[0]


class Model:
    """Asks for the uses of a function, then ends. It keeps what it was asked."""

    def __init__(self) -> None:
        self.requests: list[reins.ChatRequest] = []

    async def call(self, call: reins.ModelCall, delta: Any) -> reins.ChatOutput:
        self.requests.append(call.chat())
        if len(self.requests) > 1:
            return reins.ChatOutput(text="Done.")
        uses = reins.ProposedCall(
            id="uses", name=tools.CODE_REFERENCES, args={"path": "price.py", "line": 1, "symbol": "price"}
        )
        return reins.ChatOutput(tool_calls=[uses], stop=reins.chat.STOP_TOOL_CALLS)


def test_the_program_in_the_readme_of_the_language_servers_runs(
    runtime: str, tmp_path: Path, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    project = tmp_path / "shop"
    project.mkdir()
    (project / "price.py").write_text("def price(item):\n    return 2\n", encoding="utf-8")
    (project / "order.py").write_text("from price import price\n\ntotal = price('tea')\n", encoding="utf-8")
    (project / "stock.py").write_text("# The price is elsewhere.\n", encoding="utf-8")
    server = tmp_path / "server.py"
    server.write_text(SERVER, encoding="utf-8")

    # The settings of the README, with the server of this file in place of the presets.
    settings = json.loads(block("json", '"lsp"'))
    assert settings["lsp"]["servers"]["python"] == {"preset": "pyright"}
    settings["lsp"]["servers"] = {"python": {"command": [sys.executable, str(server)], "files": {"py": "python"}}}
    (tmp_path / "settings.json").write_text(json.dumps(settings), encoding="utf-8")
    monkeypatch.chdir(tmp_path)
    monkeypatch.setenv("REINS_RUNTIME", runtime)

    program: dict[str, Any] = {}
    exec(compile(block("python", "async def ask("), str(README), "exec"), program)
    model = Model()
    run(program["ask"](str(project), reins.served_model("scripted", model), "Where is price used?"))

    assert capsys.readouterr().out == "completed Done.\n"
    first, second = model.requests
    offered = [tool.name for tool in first.tools or []]
    assert set(offered) == {tools.READ, tools.SEARCH, *program["CODE"]}
    (result,) = second.messages[-1].content
    assert not result.is_error, result.content
    answer = json.loads(result.content)
    places = [(place["path"], place["line"]) for place in answer["locations"]]
    assert places == [("order.py", 3), ("price.py", 1)]
    # This server does not count an import.
    assert answer["also_in"] == [{"path": "order.py", "lines": [1]}, {"path": "stock.py", "lines": [1]}]
    assert not answer["complete"] and "gives no sign that it has read the whole project" in answer["note"]
