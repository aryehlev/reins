"""A strict reader and applier of unified diffs.

Only what the demo needs is supported: patches that modify existing text files. A hunk
applies at exactly the line its header names and only if every context and removed line
matches; there is no fuzz. Creating, deleting and renaming files is refused. A patch is
model output, which is untrusted, so anything unexpected is an error instead of a guess.
"""

from __future__ import annotations

import re
from dataclasses import dataclass, field

_HUNK = re.compile(r"@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@(?: .*)?")
_PREAMBLE = ("diff ", "index ")


class PatchError(ValueError):
    """The text is not a supported unified diff, or it does not apply."""


@dataclass
class Hunk:
    old_start: int
    old_count: int
    new_start: int
    new_count: int
    lines: list[tuple[str, str]] = field(default_factory=list)  # (" " | "-" | "+", text)
    old_no_newline: bool = False  # the old side ends without a final line feed
    new_no_newline: bool = False  # the new side ends without a final line feed


@dataclass
class FilePatch:
    path: str
    hunks: list[Hunk]


def _header_path(line: str, marker: str, prefix: str) -> str:
    path = line[len(marker) :].split("\t", 1)[0]
    if path == "/dev/null":
        raise PatchError("creating or deleting a file is not supported")
    if path.startswith(prefix):
        path = path[len(prefix) :]
    if not path or "\0" in path or "\r" in path:
        raise PatchError("a file header names no usable path")
    return path


def _read_hunk(lines: list[str], index: int, header: re.Match) -> tuple[Hunk, int]:
    old_start, new_start = int(header.group(1)), int(header.group(3))
    old_count = int(header.group(2)) if header.group(2) is not None else 1
    new_count = int(header.group(4)) if header.group(4) is not None else 1
    hunk = Hunk(old_start, old_count, new_start, new_count)
    old_seen = new_seen = 0
    while old_seen < old_count or new_seen < new_count:
        if index >= len(lines):
            raise PatchError("a hunk is shorter than its header says")
        line = lines[index]
        tag, text = (line[0], line[1:]) if line else (" ", "")
        if tag == "\\":
            index = _no_newline_marker(hunk, index)
            continue
        if tag not in " -+":
            raise PatchError(f"unexpected line inside a hunk: {line[:40]!r}")
        if (tag != "+" and hunk.old_no_newline) or (tag != "-" and hunk.new_no_newline):
            raise PatchError("a line follows the 'no newline at end of file' marker of its side")
        old_seen += tag != "+"
        new_seen += tag != "-"
        if old_seen > old_count or new_seen > new_count:
            raise PatchError("a hunk is longer than its header says")
        hunk.lines.append((tag, text))
        index += 1
    if index < len(lines) and lines[index].startswith("\\"):
        index = _no_newline_marker(hunk, index)
    return hunk, index


def _no_newline_marker(hunk: Hunk, index: int) -> int:
    if not hunk.lines:
        raise PatchError("a 'no newline at end of file' marker follows no line")
    tag = hunk.lines[-1][0]
    hunk.old_no_newline = hunk.old_no_newline or tag != "+"
    hunk.new_no_newline = hunk.new_no_newline or tag != "-"
    return index + 1


def parse_patch(text: str) -> list[FilePatch]:
    """Parse a unified diff into one `FilePatch` per file. Raise `PatchError` otherwise."""
    if not isinstance(text, str) or not text.strip():
        raise PatchError("the patch is empty")
    lines = text.split("\n")
    if lines[-1] == "":
        lines.pop()
    files: list[FilePatch] = []
    index = 0
    while index < len(lines):
        line = lines[index]
        if line.startswith(_PREAMBLE):
            index += 1
            continue
        if not line.startswith("--- "):
            raise PatchError(f"expected a '--- ' file header, found {line[:40]!r}")
        if index + 1 >= len(lines) or not lines[index + 1].startswith("+++ "):
            raise PatchError("a '--- ' header is not followed by a '+++ ' header")
        old_path = _header_path(line, "--- ", "a/")
        new_path = _header_path(lines[index + 1], "+++ ", "b/")
        if old_path != new_path:
            raise PatchError("renaming a file is not supported")
        if any(existing.path == old_path for existing in files):
            raise PatchError(f"{old_path} is patched twice")
        index += 2
        hunks: list[Hunk] = []
        while index < len(lines):
            header = _HUNK.fullmatch(lines[index])
            if header is None:
                break
            hunk, index = _read_hunk(lines, index + 1, header)
            hunks.append(hunk)
        if not hunks:
            raise PatchError(f"the patch of {old_path} has no hunk")
        files.append(FilePatch(old_path, hunks))
    if not files:
        raise PatchError("the patch names no file")
    return files


def patch_paths(text: str) -> list[str]:
    """The paths a patch touches, in the order the patch lists them."""
    return [file_patch.path for file_patch in parse_patch(text)]


def apply_patch(original: str, file_patch: FilePatch) -> str:
    """Apply the hunks of one file to its text and return the new text."""
    lines = original.split("\n")
    final_newline = lines[-1] == ""
    if final_newline:
        lines.pop()
    if original == "":
        lines, final_newline = [], True
    output: list[str] = []
    cursor = 0
    for number, hunk in enumerate(file_patch.hunks, 1):
        start = hunk.old_start - 1 if hunk.old_count else hunk.old_start
        if start < cursor or start + hunk.old_count > len(lines):
            raise PatchError(f"hunk {number} does not fit the file")
        expected = [text for tag, text in hunk.lines if tag != "+"]
        if lines[start : start + hunk.old_count] != expected:
            raise PatchError(f"hunk {number} does not match the file at line {hunk.old_start}")
        # The old side carries the marker exactly when it holds the last line of a file
        # that does not end with a line feed.
        at_end = start + hunk.old_count == len(lines)
        holds_last_line = at_end and hunk.old_count > 0
        if hunk.old_no_newline != (holds_last_line and not final_newline):
            raise PatchError(f"hunk {number} disagrees with the file about its final line feed")
        if at_end and not holds_last_line and lines and not final_newline:
            raise PatchError(f"hunk {number} appends to a file whose last line has no line feed")
        if hunk.new_no_newline and not at_end:
            raise PatchError(f"hunk {number} ends the file but is not at its end")
        output.extend(lines[cursor:start])
        output.extend(text for tag, text in hunk.lines if tag != "-")
        cursor = start + hunk.old_count
        if at_end and hunk.new_count:
            final_newline = not hunk.new_no_newline
        elif holds_last_line:
            final_newline = True  # the tail was deleted; the line before it ended with a line feed
    output.extend(lines[cursor:])
    if not output:
        return ""
    return "\n".join(output) + ("\n" if final_newline else "")
