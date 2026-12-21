"""The verified-diff applier beyond the fixtures: refusals the fixtures do not spell out, links around the
root, the size bound, a named pipe, an application interrupted at each of its writes (crash coverage of
step 9), the Windows rules, and ``verified_diff`` of a run's result against a fake runtime. The Python port
of ``bindings/go/vdiff_test.go``, ``vdiff_internal_test.go`` and ``vdiff_unix_test.go``."""

from __future__ import annotations

import asyncio
import hashlib
import json
import os
import shutil
from pathlib import Path
from typing import Any

import pytest

import reins
from reins import vdiff
from reins.types import DiffRef
from reins.vdiff import MAX_VERIFIED_FILE, MODE_LINK, VerifiedDiff

from conftest import run
from test_fake import attach_fake
from test_vdiff_fixtures import check_error, read_tree

posix_only = pytest.mark.skipif(os.name == "nt", reason="symbolic links")


def digest(content: bytes) -> str:
    return "sha256:" + hashlib.sha256(content).hexdigest()


def build(lines: list[tuple], body: str) -> bytes:
    """A verified diff from rev_a to rev_b: lines are (path, base, result[, base mode, result mode]) with
    contents (None where absent)."""
    out = ['reins-diff: {"base_revision":"rev_a","revision":"rev_b","version":1}\n']
    for line in lines:
        path, base, result = line[:3]
        base_mode = line[3] if len(line) > 3 and line[3] else "100644"
        result_mode = line[4] if len(line) > 4 and line[4] else "100644"
        member: dict[str, Any] = {"path": path, "base": None, "base_mode": None, "result": None, "result_mode": None}
        if base is not None:
            member["base"], member["base_mode"] = digest(base.encode()), base_mode
        if result is not None:
            member["result"], member["result_mode"] = digest(result.encode()), result_mode
        out.append("reins-file: " + json.dumps(member, ensure_ascii=False) + "\n")
    out.append("\n" + body)
    return "".join(out).encode("utf-8")


def create_text(path: str, line: str) -> str:
    return f"diff --git a/{path} b/{path}\nnew file mode 100644\n--- /dev/null\n+++ b/{path}\n@@ -0,0 +1,1 @@\n+{line}\n"


def refusal(call: Any, *args: Any) -> reins.Error:
    with pytest.raises(reins.Error) as caught:
        call(*args)
    return caught.value


VALID = build([("a.txt", None, "x\n")], create_text("a.txt", "x"))
ZEROS = "0" * 40


def binary(literal: str) -> bytes:
    return build(
        [("big.bin", None, "x")],
        f"diff --git a/big.bin b/big.bin\nnew file mode 100644\nindex {ZEROS}..{ZEROS}\nGIT binary patch\n{literal}",
    )


def header(text: str) -> bytes:
    return b"reins-diff: " + text.encode("utf-8", "surrogateescape") + b"\n" + VALID.split(b"\n", 1)[1]


MALFORMED = {
    "a literal over 1 GiB": binary("literal 1073741825\nAzzzzz\n\nliteral 0\nKcmV+b0RR6000031\n\n"),
    "a length character out of range": binary("literal 1\n0cmV+b\n\nliteral 0\nKcmV+b0RR6000031\n\n"),
    "a base85 line of the wrong length": binary("literal 1\nAcmV+b0R\n\nliteral 0\nKcmV+b0RR6000031\n\n"),
    "a base85 group above four bytes": binary("literal 1\nA|||||\n\nliteral 0\nKcmV+b0RR6000031\n\n"),
    "a hunk count of 5000 digits": build([("a.txt", None, "x\n")], create_text("a.txt", "x").replace("+1,1 @@", "+1," + "9" * 5000 + " @@")),
    "an unpaired surrogate escape": (
        'reins-diff: {"base_revision":"rev_a","revision":"rev_b","version":1}\n'
        'reins-file: {"base":null,"base_mode":null,"path":"\\ud800.txt","result":"' + digest(b"x\n") + '","result_mode":"100644"}'
        "\n\n" + create_text("\ufffd.txt", "x")
    ).encode("utf-8"),
    # Refused at step 1, before step 2 would see a `..` segment: a path that is not Unicode text is not
    # reported as data.file.
    "an unpaired surrogate escape in a path step 2 refuses": (
        'reins-diff: {"base_revision":"rev_a","revision":"rev_b","version":1}\n'
        'reins-file: {"base":null,"base_mode":null,"path":"\\ud800/../x","result":"' + digest(b"x\n") + '","result_mode":"100644"}'
        "\n\n" + create_text("x", "x")
    ).encode("utf-8"),
    "a version written as 1.0": header('{"base_revision":"rev_a","revision":"rev_b","version":1.0}'),
    "a version that is true": header('{"base_revision":"rev_a","revision":"rev_b","version":true}'),
    "a repeated member": header('{"base_revision":"rev_a","revision":"rev_b","version":1,"version":1}'),
    "a mode that is a list": VALID.replace(b'"result_mode": "100644"', b'"result_mode": ["100644"]', 1),
    "not UTF-8": header('{"base_revision":"rev_\udcff","revision":"rev_b","version":1}'),
}


@pytest.mark.parametrize("name", sorted(MALFORMED))
def test_malformed_inputs(name: str) -> None:
    content = MALFORMED[name]
    assert content != VALID
    check_error(refusal(VerifiedDiff.parse, content), "validation_failed", {"stage": "input", "reason": "bad_format"})


def test_valid_inputs_parse() -> None:
    VerifiedDiff.parse(VALID)
    VerifiedDiff.parse(VALID.decode("utf-8"))
    paired = (
        'reins-diff: {"base_revision":"rev_a","revision":"rev_b","version":1}\n'
        'reins-file: {"base":null,"base_mode":null,"path":"\\ud83d\\ude00.txt","result":"' + digest(b"x\n") + '","result_mode":"100644"}'
        "\n\n" + create_text("\U0001f600.txt", "x")
    )
    assert VerifiedDiff.parse(paired).files[0].path == "\U0001f600.txt"
    # A str that is not Unicode text is refused as not UTF-8.
    check_error(refusal(VerifiedDiff.parse, VALID.decode("utf-8") + "\udcff"), "validation_failed", {"reason": "bad_format"})


def test_format_characters_in_paths_apply(tmp_path: Path) -> None:
    """Section 5.6 refuses control characters, line and paragraph separators and backslashes in a path,
    not the other format characters: a path with U+202E applies; one ending with U+00A0 does not."""
    path = "abc\u202etxt.dat"
    VerifiedDiff.parse(build([(path, None, "x\n")], create_text(path, "x"))).apply_to(tmp_path)
    assert read_tree(tmp_path) == {path: ("file", b"x\n")}
    for bad in ("a\u00a0", "a\u0085", "a\u3000", "x/.Git/y", "c:x", "a\\b"):
        check_error(
            refusal(VerifiedDiff.parse, build([(bad, None, "x\n")], create_text(bad, "x"))),
            "validation_failed",
            {"reason": "bad_path", "file": bad},
        )
    # U+FEFF and U+200B are not White_Space (str.isspace and JavaScript's \s disagree about some).
    for fine in ("a\ufeff", "a\u200b", "a\u180e"):
        VerifiedDiff.parse(build([(fine, None, "x\n")], create_text(fine, "x")))


@posix_only
def test_links_around_the_root(tmp_path: Path) -> None:
    """The root may be a symbolic link (resolved once); a link inside it, even a loop, is never followed,
    and a path beneath one is refused."""
    real = tmp_path / "real"
    real.mkdir()
    linked = tmp_path / "linked"
    os.symlink(real, linked)
    VerifiedDiff.parse(VALID).apply_to(linked)
    assert read_tree(real) == {"a.txt": ("file", b"x\n")}

    os.symlink("loop", real / "loop")
    through = VerifiedDiff.parse(build([("loop/x", None, "x\n")], create_text("loop/x", "x")))
    check_error(refusal(through.apply_to, real), "validation_failed", {"reason": "bad_path", "file": "loop/x"})
    retarget = VerifiedDiff.parse(
        build(
            [("loop", "loop", "a.txt", MODE_LINK, MODE_LINK)],
            "diff --git a/loop b/loop\n--- a/loop\n+++ b/loop\n@@ -1,1 +1,1 @@\n-loop\n\\ No newline at end of file\n"
            "+a.txt\n\\ No newline at end of file\n",
        )
    )
    retarget.apply_to(real)
    assert read_tree(real) == {"a.txt": ("file", b"x\n"), "loop": ("link", b"a.txt")}
    # The root that does not exist, or is a file, is an OSError.
    with pytest.raises(OSError):
        VerifiedDiff.parse(VALID).apply_to(tmp_path / "missing")
    with pytest.raises(OSError):
        VerifiedDiff.parse(VALID).apply_to(real / "a.txt")


def test_a_file_over_the_bound_is_refused_from_its_size(tmp_path: Path) -> None:
    big = tmp_path / "big.txt"
    big.write_bytes(b"")
    try:
        os.truncate(big, MAX_VERIFIED_FILE + 1)
    except OSError as exc:
        pytest.skip(f"no sparse file here: {exc}")
    diff = VerifiedDiff.parse(
        build([("big.txt", "x\n", None)], "diff --git a/big.txt b/big.txt\ndeleted file mode 100644\n--- a/big.txt\n+++ /dev/null\n@@ -1,1 +0,0 @@\n-x\n")
    )
    check_error(
        refusal(diff.apply_to, tmp_path),
        "validation_failed",
        {"reason": "too_large", "file": "big.txt", "limit": MAX_VERIFIED_FILE, "size": MAX_VERIFIED_FILE + 1},
    )


@pytest.mark.skipif(not hasattr(os, "mkfifo"), reason="named pipes")
def test_a_named_pipe_is_not_regular(tmp_path: Path) -> None:
    os.mkfifo(tmp_path / "a.txt")
    diff = VerifiedDiff.parse(
        build([("a.txt", "x\n", None)], "diff --git a/a.txt b/a.txt\ndeleted file mode 100644\n--- a/a.txt\n+++ /dev/null\n@@ -1,1 +0,0 @@\n-x\n")
    )
    check_error(refusal(diff.apply_to, tmp_path), "validation_failed", {"reason": "not_regular", "file": "a.txt"})
    assert (tmp_path / "a.txt").is_fifo()


INTERRUPTED = build(
    [
        ("a.txt", "one\n", "ONE\n"),
        ("gone.txt", "bye\n", None),
        ("new/deeper/b.txt", None, "b\n"),
        ("to.link", None, "a.txt", None, MODE_LINK),
    ],
    "diff --git a/a.txt b/a.txt\n--- a/a.txt\n+++ b/a.txt\n@@ -1,1 +1,1 @@\n-one\n+ONE\n"
    "diff --git a/gone.txt b/gone.txt\ndeleted file mode 100644\n--- a/gone.txt\n+++ /dev/null\n@@ -1,1 +0,0 @@\n-bye\n"
    "diff --git a/new/deeper/b.txt b/new/deeper/b.txt\nnew file mode 100644\n--- /dev/null\n+++ b/new/deeper/b.txt\n@@ -0,0 +1,1 @@\n+b\n"
    "diff --git a/to.link b/to.link\nnew file mode 120000\n--- /dev/null\n+++ b/to.link\n@@ -0,0 +1,1 @@\n+a.txt\n\\ No newline at end of file\n",
)
WRITES = ["temporary", "mkdir", "mkdir", "temporary", "temporary", "rename", "rename", "rename", "remove"]


def snapshot(root: Path) -> dict[str, str]:
    """Every entry under root: directories as "dir", files as their content, links as "-> target"."""
    entries: dict[str, str] = {}
    for directory, dirs, files in os.walk(root):
        for name in dirs + files:
            full = os.path.join(directory, name)
            relative = os.path.relpath(full, root).replace(os.sep, "/")
            if os.path.islink(full):
                entries[relative] = "-> " + os.readlink(full)
            elif os.path.isdir(full):
                entries[relative] = "dir"
            else:
                entries[relative] = Path(full).read_bytes().decode()
    return entries


def fresh(root: Path) -> Path:
    root.mkdir()
    (root / "a.txt").write_text("one\n", newline="\n")
    (root / "gone.txt").write_text("bye\n", newline="\n")
    return root


@posix_only
def test_the_writes_in_order(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    writes: list[str] = []
    monkeypatch.setattr(vdiff, "_write_hook", lambda kind, path: writes.append(kind))
    root = fresh(tmp_path / "root")
    VerifiedDiff.parse(INTERRUPTED).apply_to(root)
    # 2 directories, 3 temporaries, 3 renames, 1 deletion.
    assert writes == WRITES
    assert read_tree(root) == {"a.txt": ("file", b"ONE\n"), "new/deeper/b.txt": ("file", b"b\n"), "to.link": ("link", b"a.txt")}


class Interrupted(Exception):
    pass


@posix_only
@pytest.mark.parametrize("k", range(len(WRITES)), ids=lambda k: f"{WRITES[k]}-{k}")
def test_interrupted_at_each_write(k: int, tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    """The crash coverage of the applier's writes: an application interrupted at each of its writes (a
    directory, a temporary, a rename, a deletion) leaves no temporary behind; when nothing was renamed yet
    the directory is exactly as it was and the diff applies afterwards, otherwise check and a new
    application report stale_revision naming exactly the paths already written, and write nothing."""
    diff = VerifiedDiff.parse(INTERRUPTED)
    root = fresh(tmp_path / "root")
    original = snapshot(root)
    calls = 0

    def hook(kind: str, path: str) -> None:
        nonlocal calls
        calls += 1
        if calls == k + 1:
            raise Interrupted(kind)

    monkeypatch.setattr(vdiff, "_write_hook", hook)
    with pytest.raises(Interrupted):
        diff.apply_to(root)
    monkeypatch.setattr(vdiff, "_write_hook", None)
    assert not [path for path in snapshot(root) if ".reins-vdiff-" in path], "a temporary is left"
    renames = WRITES[:k].count("rename")
    written = sorted(["a.txt", "new/deeper/b.txt", "to.link"][:renames] + (["gone.txt"] if k > 8 else []))
    if not written:
        assert snapshot(root) == original, "nothing was renamed, yet the directory changed"
        diff.apply_to(root)
        return
    before = snapshot(root)
    for call in (diff.check, diff.apply_to):
        check_error(refusal(call, root), "stale_revision", {"paths": written, "expected": "rev_a"})
    assert snapshot(root) == before, "a refused application changed the directory"


def test_windows_rules(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    """On Windows the applier creates no symbolic links and refuses names Windows cannot hold, before
    anything is written; the rules are exercised here on every platform."""
    with_link = VerifiedDiff.parse(
        build(
            [("a.txt", None, "a\n"), ("b.link", None, "a.txt", None, MODE_LINK)],
            "diff --git a/a.txt b/a.txt\nnew file mode 100644\n--- /dev/null\n+++ b/a.txt\n@@ -0,0 +1,1 @@\n+a\n"
            "diff --git a/b.link b/b.link\nnew file mode 120000\n--- /dev/null\n+++ b/b.link\n@@ -0,0 +1,1 @@\n+a.txt\n\\ No newline at end of file\n",
        )
    )

    def create(path: str) -> VerifiedDiff:
        return VerifiedDiff.parse(build([(path, None, "x\n")], create_text(path, "x")))

    monkeypatch.setattr(vdiff, "_WINDOWS", True)
    root = tmp_path / "root"
    root.mkdir()
    check_error(refusal(with_link.apply_to, root), "validation_failed", {"reason": "links_unsupported", "file": "b.link"})
    assert snapshot(root) == {}
    for path in ("aux.c", "dir/COM1", "LPT\u00b3.txt", "a/b:c", "q?.txt", "trailing.", "con .txt", "conin$", "x/<y"):
        check_error(refusal(create(path).apply_to, root), "validation_failed", {"reason": "windows_name", "file": path})
    create("aux1.c").apply_to(root)
    create("COM10").apply_to(root)
    monkeypatch.setattr(vdiff, "_WINDOWS", False)
    if os.name != "nt":
        for path in ("aux.c", "a/b:c"):
            create(path).apply_to(root)
        other = tmp_path / "other"
        other.mkdir()
        with_link.apply_to(other)
        assert read_tree(other) == {"a.txt": ("file", b"a\n"), "b.link": ("link", b"a.txt")}


def test_run_verified_diff_against_a_fake_runtime() -> None:
    """verified_diff reads a result's diff, checks it against its reference and parses it."""
    content = VALID
    good = DiffRef(ref="diff_1", workspace="ws_1", base_revision="rev_a", revision="rev_b", bytes=len(content), digest=digest(content))
    cases = [
        (good, None),
        (DiffRef(ref="diff_1", workspace="ws_1", base_revision="rev_a", revision="rev_b", bytes=len(content), digest=digest(b"other")), "digest_mismatch"),
        (DiffRef(ref="diff_1", workspace="ws_1", base_revision="rev_a", revision="rev_b", bytes=len(content) + 1), "digest_mismatch"),
        (DiffRef(ref="diff_1", workspace="ws_1", base_revision="rev_a", revision="rev_c"), "bad_format"),
    ]

    async def main() -> None:
        client, fake = await attach_fake()
        handle = reins.Run("r1", client)
        for ref, reason in cases:
            reading = asyncio.create_task(handle.verified_diff(ref))
            request = await fake.next()
            assert request["op"] == "artifact" and request["params"]["ref"] == "diff_1"
            fake.send({"v": 1, "id": request["id"], "result": {
                "artifact": {"ref": "diff_1", "kind": "diff", "bytes": len(content), "digest": digest(content)},
                "offset": 0, "next": len(content), "eof": True, "encoding": "utf8", "content": content.decode("utf-8")}})
            if reason is None:
                got = await reading
                assert [f.path for f in got.files] == ["a.txt"] and got.revision == "rev_b"
            else:
                with pytest.raises(reins.Error) as caught:
                    await reading
                check_error(caught.value, "validation_failed", {"reason": reason, "ref": "diff_1"})
        fake.check()
        await client.close()

    run(main())


async def edit_files(ctx: reins.ScriptContext, task: Any) -> reins.Outcome:
    """Change, create and delete files of the run's workspace with the built-in workspace.write."""
    notes = await ctx.tool("workspace.read", path="notes.txt")
    await ctx.tool("workspace.write", path="notes.txt", content="one\nTWO\n", base_hash=notes.digest)
    await ctx.tool("workspace.write", path="sub/new.txt", content="new\n", base_hash=None)
    old = await ctx.tool("workspace.read", path="old.txt")
    await ctx.tool("workspace.write", path="old.txt", content=None, base_hash=old.digest)
    return ctx.success(done=True)


def test_the_sync_client_applies_a_runs_diff(runtime: str, tmp_path: Path) -> None:
    """The diff of a run in a disposable workspace, read with Client.verified_diff, applied to a copy of
    the source; the source itself is untouched, and the copy at the result is stale for the diff."""
    source = tmp_path / "source"
    source.mkdir()
    (source / "notes.txt").write_text("one\ntwo\n", newline="\n")
    (source / "old.txt").write_text("old\n", newline="\n")
    (source / "keep.txt").write_text("keep\n", newline="\n")
    with reins.Client(runtime, controllers={"edit": reins.Script(edit_files)}, logger=lambda text: None) as client:
        snapshot = client.start(
            reins.Task(goal="edit", workspace=reins.disposable(str(source), reins.Effect.FS_READ, reins.Effect.FS_WRITE)),
            reins.RunConfig(
                controller=reins.hosted("edit"),
                tools=["workspace.read", "workspace.write"],
                policy=reins.static_policy(reins.ALLOW),
                grants=[reins.Effect.FS_READ, reins.Effect.FS_WRITE],
            ),
        )
        result = client.wait(snapshot.run, timeout=60)
        assert result.status == reins.Status.COMPLETED, result
        assert len(result.diffs) == 1
        diff = client.verified_diff(snapshot.run, result.diffs[0], timeout=30)
    assert [f.path for f in diff.files] == ["notes.txt", "old.txt", "sub/new.txt"]
    assert diff.base_revision == result.diffs[0].base_revision and diff.revision == result.diffs[0].revision
    copy = tmp_path / "copy"
    shutil.copytree(source, copy)
    diff.check(copy)
    diff.apply_to(copy)
    assert read_tree(copy) == {"keep.txt": ("file", b"keep\n"), "notes.txt": ("file", b"one\nTWO\n"), "sub/new.txt": ("file", b"new\n")}
    assert read_tree(source) == {"keep.txt": ("file", b"keep\n"), "notes.txt": ("file", b"one\ntwo\n"), "old.txt": ("file", b"old\n")}
    check_error(refusal(diff.apply_to, copy), "stale_revision", {"paths": ["notes.txt", "old.txt", "sub/new.txt"]})


def create_link(path: str, target: str) -> str:
    return (
        f"diff --git a/{path} b/{path}\nnew file mode 120000\n--- /dev/null\n+++ b/{path}\n@@ -0,0 +1,1 @@\n+{target}\n"
        "\\ No newline at end of file\n"
    )


@pytest.mark.parametrize(
    "path",
    [
        "GIT~1/hooks/pre-commit",
        "sub/git~12/config",
        ".g\u200cit/hooks/pre-commit",
        ".\ufeffgit/config",
        "\u206a.GiT\u202e/config",
        ".git./hooks/x",
        ".git. ./x",
        ".git:stream/x",
        ".GIT::$INDEX_ALLOCATION/x",
    ],
)
def test_git_aliases_are_refused_as_paths(path: str) -> None:
    """A segment NTFS or HFS+ reads as .git (an 8.3 short name, an ignorable code point, a trailing dot or
    space, an alternate data stream) is refused like .git at step 2, on every platform, as reins-tools refuses
    it. Revert check: with the ASCII-only .git comparison these parse and apply."""
    error = refusal(VerifiedDiff.parse, build([(path, None, "evil\n")], create_text(path, "evil")))
    check_error(error, "validation_failed", {"stage": "input", "reason": "bad_path", "file": path})


@posix_only
@pytest.mark.parametrize("target", ["GIT~1/hooks", "x/../.g\u200dit/config", ".git./config", "sub/.Git:x/y", "git~3"])
def test_git_aliases_are_refused_as_link_targets(target: str, tmp_path: Path) -> None:
    """A link whose target names an alias of .git is refused at step 8, as reins-tools refuses it."""
    diff = VerifiedDiff.parse(build([("l", None, target, None, MODE_LINK)], create_link("l", target)))
    check_error(refusal(diff.apply_to, tmp_path), "validation_failed", {"stage": "input", "reason": "bad_path", "file": "l"})
    assert snapshot(tmp_path) == {}


@pytest.mark.parametrize("path", [".github/x", "git~a/x", "git~/x", "x.git/y", "git~1x/y", ".gitignore", "ab:.git/x", "git/x"])
def test_names_that_only_look_like_git_apply(path: str, tmp_path: Path) -> None:
    diff = VerifiedDiff.parse(build([(path, None, "x\n")], create_text(path, "x")))
    if os.name == "nt" and ":" in path:
        check_error(refusal(diff.apply_to, tmp_path), "validation_failed", {"stage": "input", "reason": "windows_name", "file": path})
        return
    diff.apply_to(tmp_path)
    assert read_tree(tmp_path) == {path: ("file", b"x\n")}


def test_a_nul_in_a_link_target_is_bad_path(tmp_path: Path) -> None:
    """A link target with a NUL byte cannot be written: step 8 refuses it as bad_path with data.file, a
    protocol error like every other refusal, and nothing is written. Revert check: without the NUL rule
    apply_to raises the ValueError of os.symlink (and check passes)."""
    target = "a\x00b"
    diff = VerifiedDiff.parse(build([("l", None, target, None, MODE_LINK)], create_link("l", target)))
    for call in (diff.check, diff.apply_to):
        check_error(refusal(call, tmp_path), "validation_failed", {"stage": "input", "reason": "bad_path", "file": "l"})
    assert snapshot(tmp_path) == {}


RECHECKED_MODIFY = build(
    [("src/a.txt", "one\n", "ONE\n")],
    "diff --git a/src/a.txt b/src/a.txt\n--- a/src/a.txt\n+++ b/src/a.txt\n@@ -1,1 +1,1 @@\n-one\n+ONE\n",
)
RECHECKED_CREATE = build(
    [("src/new/b.txt", None, "b\n")],
    "diff --git a/src/new/b.txt b/src/new/b.txt\nnew file mode 100644\n--- /dev/null\n+++ b/src/new/b.txt\n"
    "@@ -0,0 +1,1 @@\n+b\n",
)
RECHECKED_REMOVE = build(
    [("src/gone.txt", "bye\n", None)],
    "diff --git a/src/gone.txt b/src/gone.txt\ndeleted file mode 100644\n--- a/src/gone.txt\n+++ /dev/null\n"
    "@@ -1,1 +0,0 @@\n-bye\n",
)


@posix_only
@pytest.mark.parametrize(
    "kind, text, file",
    [
        pytest.param("mkdir", RECHECKED_CREATE, "src/new/b.txt", id="mkdir-create"),
        pytest.param("temporary", RECHECKED_MODIFY, "src/a.txt", id="temporary-modify"),
        pytest.param("temporary", RECHECKED_CREATE, "src/new/b.txt", id="temporary-create"),
        pytest.param("rename", RECHECKED_MODIFY, "src/a.txt", id="rename-modify"),
        pytest.param("rename", RECHECKED_CREATE, "src/new/b.txt", id="rename-create"),
        pytest.param("remove", RECHECKED_REMOVE, "src/gone.txt", id="remove-delete"),
    ],
)
def test_each_write_rechecks_the_directories(
    kind: str, text: bytes, file: str, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """A directory of the diff replaced by a symbolic link to a directory outside the root while the diff is
    written (by another process, here by the write hook just before each kind of write) is refused with
    bad_path at that write: nothing is created, renamed or deleted outside the root. Revert check: without
    _chain the file lands (or is deleted) outside the root."""
    root, outside = tmp_path / "root", tmp_path / "outside"
    (root / "src").mkdir(parents=True)
    outside.mkdir()
    (root / "src" / "a.txt").write_text("one\n", newline="\n")
    (root / "src" / "gone.txt").write_text("bye\n", newline="\n")
    moved = outside / "moved"
    swapped = []

    def hook(write: str, path: str) -> None:
        if write == kind and not swapped:
            swapped.append(path)
            os.rename(root / "src", moved)
            os.symlink(moved, root / "src")

    diff = VerifiedDiff.parse(text)
    monkeypatch.setattr(vdiff, "_write_hook", hook)
    try:
        diff.apply_to(root)
        error = None
    except reins.Error as caught:
        error = caught
    monkeypatch.setattr(vdiff, "_write_hook", None)
    assert swapped, f"no {kind} write"
    # Outside the root: the directory as it was moved there, untouched.
    assert snapshot(outside) == {"moved": "dir", "moved/a.txt": "one\n", "moved/gone.txt": "bye\n"}, error
    check_error(error, "validation_failed", {"stage": "input", "reason": "bad_path", "file": file})
