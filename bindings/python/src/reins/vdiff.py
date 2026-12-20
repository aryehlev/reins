"""Verified diffs (protocol section 5.6): parse one, check it against a directory, apply it.

A diff artifact whose first line starts with ``reins-diff: `` states the digest and mode of every path it
changes before and after, so that a host can apply it to a copy of the workspace's origin and know that it
got exactly the content of the run, or nothing. :meth:`VerifiedDiff.parse` checks the text (steps 1 to 3),
:meth:`VerifiedDiff.check` also checks a directory without writing (steps 4 to 8) and
:meth:`VerifiedDiff.apply_to` writes it (step 9). A run's diff is read with ``Run.verified_diff``.

Every refusal is an :class:`~reins.Error`: ``stale_revision`` (``data.paths``, ``data.expected``) when a base
differs, otherwise ``validation_failed`` with ``data.stage`` ``input`` and the ``data.reason`` of the first
failing step. The same diff is refused the same way by the Go, Python and TypeScript bindings.
"""

from __future__ import annotations

import base64
import binascii
import errno
import hashlib
import os
import re
import secrets
import stat
import tempfile
import zlib
from dataclasses import dataclass, field
from typing import Any, Callable, Union

from . import _json
from .errors import Code, Error

__all__ = [
    "MAX_VERIFIED_LITERAL",
    "MAX_VERIFIED_FILE",
    "MODE_FILE",
    "MODE_EXECUTABLE",
    "MODE_LINK",
    "REASON_BAD_FORMAT",
    "REASON_BAD_PATH",
    "REASON_NOT_REGULAR",
    "REASON_DIGEST_MISMATCH",
    "REASON_LINKS_UNSUPPORTED",
    "REASON_WINDOWS_NAME",
    "REASON_TOO_LARGE",
    "VerifiedDiff",
    "VerifiedFile",
    "parse_verified_diff",
]

#: The largest binary literal of a verified diff, in bytes (section 5.6, format rule 5).
MAX_VERIFIED_LITERAL = 1 << 30
#: The largest file :meth:`VerifiedDiff.check` and :meth:`VerifiedDiff.apply_to` read at a path the diff
#: names: the bound of a binary literal. A larger file is refused with ``validation_failed``,
#: ``data.reason`` ``too_large``, ``data.file``, ``data.limit`` and ``data.size``.
MAX_VERIFIED_FILE = MAX_VERIFIED_LITERAL

MODE_FILE = "100644"
MODE_EXECUTABLE = "100755"
MODE_LINK = "120000"
_MODES = (MODE_FILE, MODE_EXECUTABLE, MODE_LINK)

REASON_BAD_FORMAT = "bad_format"
REASON_BAD_PATH = "bad_path"
REASON_NOT_REGULAR = "not_regular"
REASON_DIGEST_MISMATCH = "digest_mismatch"
#: On Windows, a diff that would create a symbolic link, refused before anything is written.
REASON_LINKS_UNSUPPORTED = "links_unsupported"
#: On Windows, a path with a segment that cannot be a Windows file name.
REASON_WINDOWS_NAME = "windows_name"
#: A file at a path of the diff larger than :data:`MAX_VERIFIED_FILE`.
REASON_TOO_LARGE = "too_large"

_DIGEST = re.compile(r"sha256:[0-9a-f]{64}")
_REVISION = re.compile(r"[!-~]{1,200}")
_HUNK = re.compile(r"@@ -(0|[1-9][0-9]*),(0|[1-9][0-9]*) \+(0|[1-9][0-9]*),(0|[1-9][0-9]*) @@")
_INDEX = re.compile(r"index ([0-9a-f]{40})\.\.([0-9a-f]{40})(?: (100644|100755|120000))?")
_LITERAL = re.compile(r"literal (0|[1-9][0-9]*)")
_NO_NEWLINE = "\\ No newline at end of file"
_EMPTY_DIGEST = "sha256:" + hashlib.sha256(b"").hexdigest()
_TEMP_PREFIX = ".reins-vdiff-"
# Unicode's White_Space property: a path does not end with one of them (str.isspace differs).
_WHITE_SPACE = frozenset(
    "\t\n\u000b\u000c\r \u0085\u00a0\u1680\u2000\u2001\u2002\u2003\u2004\u2005\u2006"
    "\u2007\u2008\u2009\u200a\u2028\u2029\u202f\u205f\u3000"
)
_NOT_PATH = re.compile("[\u0000-\u001f\u007f-\u009f\u2028\u2029\\\\]")
_WINDOWS_FORBIDDEN = re.compile('[\u0000-\u001f<>:"\\\\|?*]')
_ASCII_LETTERS = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ"

# The Windows rules (no links, Windows file names); a module variable so that tests exercise them on every
# platform.
_WINDOWS = os.name == "nt"
# When set, called before each write of apply_to with the kind of write ("mkdir", "temporary", "rename",
# "remove") and the path; an exception it raises stops apply_to there, as a failure of that write would.
_write_hook: Callable[[str, str], None] | None = None

_State = tuple  # (digest, mode)
_Node = tuple  # (mode, content)


def _digest(content: bytes) -> str:
    return "sha256:" + hashlib.sha256(content).hexdigest()


def _error(reason: str, message: str, **data: Any) -> Error:
    return Error(
        Code.VALIDATION_FAILED, "input validation failed: " + message, data={"stage": "input", "reason": reason, **data}
    )


def _bad_format(why: str) -> Error:
    return _error(REASON_BAD_FORMAT, "the verified diff is malformed: " + why)


def _file_error(reason: str, path: str, why: str, **data: Any) -> Error:
    return _error(reason, f"the path {path!r} {why}", file=path, **data)


def _number(text: str) -> int:
    """A decimal number of a header; one too long for a machine integer is a huge number, which fails
    later as it would unbounded (and int() refuses texts beyond 4300 digits)."""
    return int(text) if len(text) <= 18 else 1 << 62


@dataclass(frozen=True)
class VerifiedFile:
    """One ``reins-file`` line: a path and its state before and after. ``base`` and ``result`` are digests
    (``sha256:<hex>``) or ``None`` where the path is absent (``base`` ``None``: created; ``result``
    ``None``: deleted); the modes are ``100644``, ``100755``, ``120000`` or ``None`` where it is absent."""

    path: str
    base: str | None
    result: str | None
    base_mode: str | None
    result_mode: str | None


@dataclass
class _Section:
    op: str  # "create", "delete" or "modify"
    old_mode: str | None
    new_mode: str | None
    hunks: list | None = None
    binary: tuple[bytes, bytes] | None = None  # (forward, reverse)


@dataclass
class _Entry:
    path: str
    base: _State | None
    result: _State | None
    sections: list = field(default_factory=list)


def _json_line(text: str, members: tuple[str, ...]) -> dict[str, Any]:
    """The JSON object of a verification line, which has exactly the members."""
    try:
        value = _json.parse_strict(text)
    except _json.Malformed as exc:
        raise _bad_format(f"a verification line is not JSON: {exc}") from None
    if not isinstance(value, dict) or set(value) != set(members) or len(value) != len(members):
        raise _bad_format(f"a verification line does not have exactly the members {', '.join(members)}")
    if _json.unpaired_surrogate(value) is not None:
        # A path that is not Unicode text is refused rather than changed.
        raise _bad_format("a verification line holds an unpaired surrogate escape")
    return value


def _side(entry: dict[str, Any], digest_key: str, mode_key: str) -> _State | None:
    digest, mode = entry[digest_key], entry[mode_key]
    if digest is None and mode is None:
        return None
    if not isinstance(digest, str) or not _DIGEST.fullmatch(digest) or not isinstance(mode, str) or mode not in _MODES:
        raise _bad_format(f"{digest_key} and {mode_key} are not a digest and a mode, or both null")
    return (digest, mode)


# The code points HFS+ ignores in names (git's is_hfs_dotgit list).
_HFS_IGNORABLE = re.compile("[\u200c-\u200f\u202a-\u202e\u206a-\u206f\ufeff]")


def _is_git_alias(segment: str) -> bool:
    """Whether a segment is .git, or a name NTFS or HFS+ reads as .git, as reins-tools' is_git_alias and git's
    is_ntfs_dotgit and is_hfs_dotgit decide: .git in any ASCII letter case once the code points HFS+ ignores
    (U+200C-U+200F, U+202A-U+202E, U+206A-U+206F, U+FEFF) are removed, everything from the first ":" (an NTFS
    alternate data stream) is cut and trailing dots and spaces (which Win32 drops) are trimmed; or the 8.3 short
    name "git~" followed by digits. Every platform refuses them, because a checkout written on one may be read
    on another."""
    trimmed = _HFS_IGNORABLE.sub("", segment).split(":", 1)[0].rstrip(". ")
    if not trimmed.isascii():
        return False
    lowered = trimmed.lower()
    if lowered == ".git":
        return True
    return len(lowered) > 4 and lowered.startswith("git~") and all("0" <= c <= "9" for c in lowered[4:])


def _path_problem(path: str) -> str | None:
    """Why a reins-file path breaks the rules of section 5.6, step 2; None when it does not."""
    if not path:
        return "is empty"
    if path.startswith("/") or (len(path) >= 2 and path[0] in _ASCII_LETTERS and path[1] == ":"):
        return "is absolute"
    if _NOT_PATH.search(path):
        return "contains a control character, a line or paragraph separator or a backslash"
    if path[-1] in _WHITE_SPACE:
        return "ends with white space"
    for segment in path.split("/"):
        if segment in ("", ".", ".."):
            return "has an empty, `.` or `..` segment"
        if _is_git_alias(segment):
            return "has a `.git` segment, or one that NTFS or HFS+ reads as `.git`"
    return None


def _windows_name_problem(path: str) -> str | None:
    """Why a path cannot be a Windows file name; None when it can. The rules are reins-tools'
    windows_name_problem: a device name with any extension (CON, PRN, AUX, NUL, CONIN$, CONOUT$, COM0-9 and
    LPT0-9 with the superscripts 1, 2 and 3), a character of <>:"|?* or a control character, a trailing dot
    or space."""
    for name in path.split("/"):
        why = "is not a valid file name on Windows: " + repr(name)
        if _WINDOWS_FORBIDDEN.search(name):
            return why + " contains a character Windows does not allow in file names"
        if name.endswith(".") or name.endswith(" "):
            return why + " ends with a dot or a space"
        upper = name.split(".", 1)[0].rstrip(" ").upper()
        if upper in ("CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$") or (
            len(upper) == 4 and upper[:3] in ("COM", "LPT") and upper[3] in "0123456789\u00b9\u00b2\u00b3"
        ):
            return why + " is a reserved device name"
    return None


def _base85_line(line: str) -> bytes:
    """One line of git's base85: a length character, then groups of five."""
    if not line or line[0] not in _ASCII_LETTERS:
        raise _bad_format("a base85 line does not start with a length character")
    length = ord(line[0]) - ord("A") + 1 if line[0] <= "Z" else ord(line[0]) - ord("a") + 27
    body = line[1:]
    if len(body) != (length + 3) // 4 * 5:
        raise _bad_format("a base85 line has the wrong length")
    # Git's alphabet is the one of RFC 1924, which base64.b85decode reads; a group above 2^32 - 1 and a
    # character outside the alphabet are errors there.
    try:
        decoded = base64.b85decode(body)
    except (ValueError, binascii.Error):
        raise _bad_format("a base85 line has a character outside the alphabet or a group larger than four bytes") from None
    return decoded[:length]


def _inflate_stored(stream: bytes) -> bytes:
    """The content of a zlib stream made of stored blocks only (format rule 5). Every binding decodes these
    streams itself, so that a compressed block is refused the same way everywhere."""
    if len(stream) < 2:
        raise _bad_format("a zlib stream is too short")
    cmf, flg = stream[0], stream[1]
    if cmf & 0x0F != 8 or (cmf * 256 + flg) % 31 or flg & 0x20:
        raise _bad_format("a binary literal is not a zlib stream")
    position, out = 2, bytearray()
    while True:
        if position + 5 > len(stream):
            raise _bad_format("a zlib stream ends early")
        header = stream[position]
        if (header >> 1) & 3:
            raise _bad_format("a binary literal has a compressed block; only stored blocks are allowed")
        length = int.from_bytes(stream[position + 1 : position + 3], "little")
        if int.from_bytes(stream[position + 3 : position + 5], "little") != length ^ 0xFFFF:
            raise _bad_format("a stored block's length and its complement disagree")
        start = position + 5
        if start + length > len(stream):
            raise _bad_format("a zlib stream ends early")
        out += stream[start : start + length]
        position = start + length
        if header & 1:
            break
    if position + 4 != len(stream):
        raise _bad_format("a zlib stream lacks its checksum or has bytes after it")
    if int.from_bytes(stream[position:], "big") != zlib.adler32(bytes(out)):
        raise _bad_format("a zlib stream's Adler-32 checksum does not match")
    return bytes(out)


class _Reader:
    """The lines of a diff's body, read in order."""

    def __init__(self, lines: list[str], at: int) -> None:
        self.lines, self.at = lines, at

    def peek(self) -> str | None:
        return self.lines[self.at] if self.at < len(self.lines) else None

    def take(self, expected: str | None = None) -> str:
        line = self.peek()
        if line is None:
            raise _bad_format("the diff ends early")
        if expected is not None and line != expected:
            raise _bad_format(f"expected {expected!r}, found {line!r}")
        self.at += 1
        return line

    def literal(self) -> bytes:
        match = _LITERAL.fullmatch(self.take())
        if not match:
            raise _bad_format("expected a `literal <n>` line")
        size = _number(match.group(1))
        if size > MAX_VERIFIED_LITERAL:
            raise _bad_format("a binary literal is larger than 1 GiB")
        stream = bytearray()
        while (line := self.take()) != "":
            stream += _base85_line(line)
        content = _inflate_stored(bytes(stream))
        if len(content) != size:
            raise _bad_format("a binary literal does not hold the number of bytes its header states")
        return content

    def hunks(self) -> list:
        hunks = []
        while (line := self.peek()) is not None and line.startswith("@@ "):
            match = _HUNK.fullmatch(self.take())
            if not match:
                raise _bad_format(f"a bad hunk header {line!r}")
            old_start, old_count, new_count = _number(match.group(1)), _number(match.group(2)), _number(match.group(4))
            if old_count and not old_start:
                raise _bad_format("a hunk that removes or keeps lines starts at line 0")
            body: list[tuple[str, bytes]] = []
            old_left, new_left = old_count, new_count
            old_end = new_end = False
            while old_left or new_left or self.peek() == _NO_NEWLINE:
                text = self.take()
                if text == _NO_NEWLINE:
                    if not body:
                        raise _bad_format("a no-newline marker without a line before it")
                    tag = body[-1][0]
                    if (tag in " -" and old_end) or (tag in " +" and new_end):
                        raise _bad_format("two no-newline markers for one side of a hunk")
                    old_end, new_end = old_end or tag in " -", new_end or tag in " +"
                    continue
                # An empty line belongs to both sides here, as in the reference applier.
                if (old_end and text[:1] in " -") or (new_end and text[:1] in " +"):
                    raise _bad_format("a line follows the no-newline marker of its side")
                if text[:1] == " " and old_left and new_left:
                    old_left, new_left = old_left - 1, new_left - 1
                elif text[:1] == "-" and old_left:
                    old_left -= 1
                elif text[:1] == "+" and new_left:
                    new_left -= 1
                else:
                    raise _bad_format(f"a hunk line {text!r} that does not fit its header")
                body.append((text[0], text[1:].encode("utf-8")))
            hunks.append((old_start, old_count, body, old_end, new_end))
        if not hunks:
            raise _bad_format("a text patch without hunks")
        return hunks


def _sections(reader: _Reader, entry: _Entry) -> None:
    """The sections of one reins-file line (format rule 4)."""
    base, result = entry.base, entry.result
    if base is None:
        plan = [_Section("create", None, result[1])]
        changed = [result[0] != _EMPTY_DIGEST]
    elif result is None:
        plan = [_Section("delete", base[1], None)]
        changed = [base[0] != _EMPTY_DIGEST]
    elif (base[1] == MODE_LINK) != (result[1] == MODE_LINK):
        plan = [_Section("delete", base[1], None), _Section("create", None, result[1])]
        changed = [base[0] != _EMPTY_DIGEST, result[0] != _EMPTY_DIGEST]
    else:
        plan = [_Section("modify", base[1], result[1])]
        changed = [base[0] != result[0]]
    path = entry.path
    for section, changes in zip(plan, changed):
        reader.take(f"diff --git a/{path} b/{path}")
        if section.op == "create":
            reader.take(f"new file mode {section.new_mode}")
        elif section.op == "delete":
            reader.take(f"deleted file mode {section.old_mode}")
        elif section.old_mode != section.new_mode:
            reader.take(f"old mode {section.old_mode}")
            reader.take(f"new mode {section.new_mode}")
        line = reader.peek()
        if line is not None and line.startswith("--- "):
            reader.take("--- /dev/null" if section.op == "create" else f"--- a/{path}")
            reader.take("+++ /dev/null" if section.op == "delete" else f"+++ b/{path}")
            section.hunks = reader.hunks()
        elif line is not None and line.startswith("index "):
            match = _INDEX.fullmatch(reader.take())
            same = section.old_mode if section.op == "modify" and section.old_mode == section.new_mode else None
            if not match or match.group(3) != same:
                raise _bad_format(f"a bad index line for {path!r}")
            reader.take("GIT binary patch")
            forward = reader.literal()
            reverse = reader.literal()
            section.binary = (forward, reverse)
        has = section.hunks is not None or section.binary is not None
        if has != changes:
            raise _bad_format(f"the section of {path!r} {'lacks' if changes else 'has'} a content part")
    entry.sections = plan


def _split(content: bytes) -> tuple[list[bytes], bool]:
    if not content:
        return [], True
    newline = content.endswith(b"\n")
    return (content[:-1] if newline else content).split(b"\n"), newline


def _join(lines: list[bytes], newline: bool) -> bytes:
    if not lines:
        return b""
    return b"\n".join(lines) + (b"\n" if newline else b"")


def _patch_text(old: bytes, hunks: list) -> bytes:
    """Hunks at exactly their stated positions, no fuzz, no offset (section 5.6, step 6)."""
    lines, newline = _split(old)
    out: list[bytes] = []
    done = 0
    for old_start, old_count, body, old_end, new_end in hunks:
        start = old_start - 1 if old_count else old_start
        if start < done or start + old_count > len(lines):
            raise _bad_format("a hunk overlaps the one before it or lies beyond the end of the file")
        expected = [text for tag, text in body if tag in " -"]
        if lines[start : start + old_count] != expected:
            raise _bad_format("a hunk's context or removed lines do not match at its stated position")
        reaches_end = start + old_count == len(lines)
        if old_end and not (reaches_end and old_count):
            raise _bad_format("a no-newline marker on a line that is not the last line of the old content")
        if reaches_end and old_count and old_end == newline:
            raise _bad_format("a hunk disagrees with the old content about its final line feed")
        if new_end and not reaches_end:
            raise _bad_format("a no-newline marker on a line that is not the last line of the new content")
        out += lines[done:start]
        out += [text for tag, text in body if tag in " +"]
        done = start + old_count
        if reaches_end:
            newline = not new_end
    out += lines[done:]
    return _join(out, newline)


def _apply_sections(node: _Node | None, sections: list) -> _Node | None:
    """The new state of one path from its current state (section 5.6, step 6)."""
    for section in sections:
        old = b"" if node is None else node[1]
        new = old
        if section.hunks is not None:
            new = _patch_text(old, section.hunks)
        elif section.binary is not None:
            if section.binary[1] != old:
                raise _bad_format("a reverse binary literal is not the content before")
            new = section.binary[0]
        if section.op == "delete":
            if new:
                raise _bad_format("a deletion leaves content behind")
            node = None
            continue
        node = (section.new_mode, new)
    return node


def _state(node: _Node | None) -> _State | None:
    return None if node is None else (_digest(node[1]), node[0])


def _link_problem(path: str, target: bytes) -> str | None:
    """Why the target of a link the diff writes leaves the root or names .git (or an alias of it,
    :func:`_is_git_alias`), or cannot be a link's target at all (a NUL byte); None when not (step 8)."""
    try:
        text = target.decode("utf-8")
    except UnicodeDecodeError:
        return "would become a link whose target is not UTF-8"
    if "\x00" in text:
        return "would become a link whose target contains a NUL byte"
    if not text or text.startswith("/"):
        return "would become a link with an empty or absolute target"
    resolved = path.split("/")[:-1]
    for segment in text.split("/"):
        if segment in ("", "."):
            continue
        if segment == "..":
            if not resolved:
                return "would become a link that leads outside the directory"
            resolved.pop()
            continue
        if _is_git_alias(segment):
            return "would become a link into .git"
        resolved.append(segment)
    return None


def parse_verified_diff(text: Union[bytes, str]) -> "VerifiedDiff":
    """:meth:`VerifiedDiff.parse`."""
    return VerifiedDiff.parse(text)


class VerifiedDiff:
    """A parsed verified diff (protocol section 5.6). Parse one with :meth:`parse`, or read one of a run's
    results with ``Run.verified_diff``; then :meth:`check` or :meth:`apply_to` a directory.

    ``base_revision`` is the revision the diff applies to, ``revision`` the one it produces; both are ``""``
    for the empty diff (no change). ``files`` are its ``reins-file`` lines, in order: every path it changes.
    """

    base_revision: str
    revision: str
    files: tuple[VerifiedFile, ...]

    def __init__(self, base_revision: str, revision: str, entries: list[_Entry], *, _parsed: object = None) -> None:
        if _parsed is not _PARSED:
            raise TypeError("a VerifiedDiff comes from VerifiedDiff.parse or Run.verified_diff")
        self.base_revision = base_revision
        self.revision = revision
        self._entries = entries
        self.files = tuple(
            VerifiedFile(
                entry.path,
                entry.base[0] if entry.base else None,
                entry.result[0] if entry.result else None,
                entry.base[1] if entry.base else None,
                entry.result[1] if entry.result else None,
            )
            for entry in entries
        )

    def __repr__(self) -> str:
        return f"VerifiedDiff({self.base_revision!r} -> {self.revision!r}, {len(self.files)} paths)"

    @classmethod
    def parse(cls, text: Union[bytes, str]) -> "VerifiedDiff":
        """Check a verified diff's text: its header lines, its paths and its body (steps 1 to 3 of section
        5.6). A refusal is an :class:`~reins.Error` with code ``validation_failed``, ``data.stage``
        ``input`` and ``data.reason`` ``bad_format``, or ``bad_path`` with ``data.file``. Besides ``.git``,
        step 2 refuses every segment NTFS or HFS+ reads as ``.git`` (``GIT~1``, ``.git.``, ``.git:x``,
        ``.g\u200cit``), on every platform, as reins-tools does. The empty text is the diff of no change."""
        if isinstance(text, str):
            try:
                raw = text.encode("utf-8")
            except UnicodeEncodeError:
                raise _bad_format("the text is not UTF-8") from None
        else:
            raw = bytes(text)
        if not raw:
            return cls("", "", [], _parsed=_PARSED)
        try:
            decoded = raw.decode("utf-8")
        except UnicodeDecodeError:
            raise _bad_format("the text is not UTF-8") from None
        if not decoded.endswith("\n"):
            raise _bad_format("the text does not end with a line feed")
        lines = decoded[:-1].split("\n")
        if not lines[0].startswith("reins-diff: "):
            raise _bad_format("the first line is not a reins-diff line")
        head = _json_line(lines[0][len("reins-diff: ") :], ("version", "base_revision", "revision"))
        if type(head["version"]) is not int or head["version"] != 1:
            raise _bad_format("the reins-diff version is not 1")
        for key in ("base_revision", "revision"):
            if not isinstance(head[key], str) or not _REVISION.fullmatch(head[key]):
                raise _bad_format("base_revision and revision are not revision identifiers")
        entries: list[_Entry] = []
        at = 1
        while at < len(lines) and lines[at].startswith("reins-file: "):
            entry = _json_line(lines[at][len("reins-file: ") :], ("path", "base", "result", "base_mode", "result_mode"))
            path = entry["path"]
            if not isinstance(path, str):
                raise _bad_format("a reins-file path is not a string")
            base = _side(entry, "base", "base_mode")
            result = _side(entry, "result", "result_mode")
            if base is None and result is None:
                raise _bad_format("a reins-file line with neither a base nor a result")
            if base == result:
                raise _bad_format("a reins-file line that changes nothing")
            if entries and entries[-1].path.encode("utf-8") >= path.encode("utf-8"):
                raise _bad_format("the reins-file paths are not in strictly increasing byte order")
            entries.append(_Entry(path, base, result))
            at += 1
        if not entries:
            raise _bad_format("no reins-file line")
        if at >= len(lines) or lines[at] != "":
            raise _bad_format("the reins-file lines are not followed by one empty line")
        for entry in entries:  # step 2
            problem = _path_problem(entry.path)
            if problem:
                raise _file_error(REASON_BAD_PATH, entry.path, problem)
        reader = _Reader(lines, at + 1)  # step 3
        for entry in entries:
            _sections(reader, entry)
        if reader.peek() is not None:
            raise _bad_format("the body has lines after the last section, or a section of a path no reins-file line lists")
        return cls(head["base_revision"], head["revision"], entries, _parsed=_PARSED)

    def check(self, directory: str | os.PathLike[str]) -> None:
        """Run every check of :meth:`apply_to` on the directory (section 5.6, steps 4 to 8) without writing
        anything: it returns exactly when :meth:`apply_to` would write. After an interrupted
        :meth:`apply_to` it reports, as ``stale_revision``, the paths already written."""
        self._prepare(directory)

    def apply_to(self, directory: str | os.PathLike[str]) -> None:
        """Apply the diff to the directory, the root, which may be a symbolic link (it is resolved once),
        with the algorithm of section 5.6. Nothing is written unless every check passes:

        * a path that lies beneath a file or a symbolic link, or that is a directory, is refused with
          ``validation_failed``, ``data.reason`` ``bad_path`` and ``data.file``; a pipe, a socket or a
          device at a path with ``not_regular``; a file larger than :data:`MAX_VERIFIED_FILE` with
          ``too_large`` (``data.limit``, ``data.size``);
        * when any path does not have its base digest and mode, ``stale_revision`` with ``data.paths``
          (every such path, in the order of the diff) and ``data.expected`` (``base_revision``);
        * a patch that does not apply exactly, ``bad_format``; a result that does not have its stated digest
          and mode, ``digest_mismatch`` with ``data.file``;
        * a path written beneath a symbolic link of the result, or a link whose target leaves the root, names
          ``.git`` or a name NTFS or HFS+ reads as ``.git``, or contains a NUL byte, ``bad_path``;
        * on Windows, a symbolic link the diff would create, ``links_unsupported``, and a path that cannot
          be a Windows file name, ``windows_name``, both with ``data.file``.

        Then each new file is written to a temporary file in its directory (mode exactly 0644 or 0755) and
        flushed, each link created as a temporary link, every temporary renamed into place, deleted paths
        removed last (with the directories that leaves empty) and the directories synced. Just before each of
        these writes the directories above its path are checked again: one that another process replaced by a
        symbolic link or a file meanwhile stops the application there with ``bad_path``, so that no write goes
        through it. Each path is replaced atomically, the diff as a whole is not: after an interruption,
        applying it again fails with ``stale_revision`` naming the paths already written. An I/O error is raised
        as it is (:class:`OSError`)."""
        plan = self._prepare(directory)
        if plan is not None:
            plan.write()

    def _prepare(self, directory: str | os.PathLike[str]) -> "_Plan | None":
        """Steps 4 to 8; None when there is nothing to write."""
        entries = self._entries
        if not entries:
            return None
        if _WINDOWS:
            for entry in entries:
                problem = _windows_name_problem(entry.path)
                if problem:
                    raise _file_error(REASON_WINDOWS_NAME, entry.path, problem)
        root = os.path.realpath(os.path.abspath(os.fspath(directory)), strict=True)
        if not os.path.isdir(root):
            raise NotADirectoryError(errno.ENOTDIR, "a verified diff applies to a directory", root)
        current = [_read(root, entry.path) for entry in entries]  # step 4
        stale = [entry.path for entry, node in zip(entries, current) if _state(node) != entry.base]  # step 5
        if stale:
            raise Error(
                Code.STALE_REVISION,
                f"the directory is not at the diff's base revision {self.base_revision}: {', '.join(stale)} differ",
                data={"paths": stale, "expected": self.base_revision},
            )
        updated = [_apply_sections(node, entry.sections) for entry, node in zip(entries, current)]  # step 6
        for entry, node in zip(entries, updated):  # step 7
            if _state(node) != entry.result:
                raise _file_error(REASON_DIGEST_MISMATCH, entry.path, "does not get its result digest")
        written = {entry.path for entry, node in zip(entries, updated) if node is not None}
        for entry, node in zip(entries, updated):  # step 8
            if node is None:
                continue
            parts = entry.path.split("/")
            for depth in range(1, len(parts)):
                # Step 4 refused every file or link of the current tree above a path of the diff, so a
                # file or link above it in the after-tree is one the diff writes.
                if "/".join(parts[:depth]) in written:
                    raise _file_error(REASON_BAD_PATH, entry.path, "lies beneath a file or a link of the result")
            if node[0] == MODE_LINK:
                problem = _link_problem(entry.path, node[1])
                if problem:
                    raise _file_error(REASON_BAD_PATH, entry.path, problem)
        if _WINDOWS:
            for entry, node in zip(entries, updated):
                if node is not None and node[0] == MODE_LINK:
                    raise _file_error(
                        REASON_LINKS_UNSUPPORTED,
                        entry.path,
                        "would become a symbolic link, which this applier does not create on Windows",
                    )
        return _Plan(root, entries, updated)


_PARSED = object()


def _too_large(path: str, size: int) -> Error:
    return _file_error(
        REASON_TOO_LARGE, path, f"is larger than {MAX_VERIFIED_FILE} bytes", limit=MAX_VERIFIED_FILE, size=size
    )


def _read(root: str, path: str) -> _Node | None:
    """The current state of path under root, read without following links (step 4)."""
    parts = path.split("/")
    at = root
    for part in parts[:-1]:
        at = os.path.join(at, part)
        try:
            info = os.lstat(at)
        except FileNotFoundError:
            return None
        if not stat.S_ISDIR(info.st_mode):
            raise _file_error(REASON_BAD_PATH, path, "lies beneath a file or a link")
    full = os.path.join(root, *parts)
    try:
        info = os.lstat(full)
    except FileNotFoundError:
        return None
    if stat.S_ISDIR(info.st_mode):
        raise _file_error(REASON_BAD_PATH, path, "is a directory")
    if stat.S_ISLNK(info.st_mode):
        if os.name == "nt":
            target = os.readlink(full).replace("\\", "/").encode("utf-8", "surrogateescape")
        else:
            target = os.readlink(os.fsencode(full))
        return (MODE_LINK, target)
    if not stat.S_ISREG(info.st_mode):
        raise _file_error(REASON_NOT_REGULAR, path, "is not a regular file, a directory or a symbolic link")
    if info.st_size > MAX_VERIFIED_FILE:
        raise _too_large(path, info.st_size)
    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_NONBLOCK", 0) | getattr(os, "O_BINARY", 0)
    handle = os.open(full, flags | getattr(os, "O_CLOEXEC", 0))
    try:
        opened = os.fstat(handle)
        if (opened.st_dev, opened.st_ino) != (info.st_dev, info.st_ino) or not stat.S_ISREG(opened.st_mode):
            raise OSError(errno.EAGAIN, "the file changed while the verified diff was checked", full)
        chunks = []
        size = 0
        while size <= MAX_VERIFIED_FILE:
            chunk = os.read(handle, min(1 << 20, MAX_VERIFIED_FILE + 1 - size))
            if not chunk:
                break
            chunks.append(chunk)
            size += len(chunk)
    finally:
        os.close(handle)
    if size > MAX_VERIFIED_FILE:
        raise _too_large(path, size)
    # Windows has no executable bit: a file there reads as 100644.
    mode = MODE_EXECUTABLE if os.name != "nt" and info.st_mode & 0o100 else MODE_FILE
    return (mode, b"".join(chunks))


def _hook(kind: str, path: str) -> None:
    if _write_hook is not None:
        _write_hook(kind, path)


def _chain(root: str, path: str, depth: int) -> None:
    """Check, immediately before a write, that root and the first depth segments of path under it are still
    directories and not symbolic links: step 4 checked them, but another process may have replaced one since,
    and a write through the link would land wherever it leads (outside the root, or in .git). Otherwise:
    bad_path with data.file. Like reins-tools' host applier, which resolves each directory again before it
    writes, this narrows the window to the moment between the check and the system call; it does not close
    it."""
    parts = path.split("/")
    at = root
    for index in range(depth + 1):
        try:
            info = os.lstat(at)
        except FileNotFoundError:
            info = None
        if info is None or not stat.S_ISDIR(info.st_mode):
            raise _file_error(
                REASON_BAD_PATH,
                path,
                "lies beneath a directory that was replaced (by a link, a file or nothing) while the diff was written",
            )
        if index < depth:
            at = os.path.join(at, parts[index])


class _Plan:
    """What apply_to writes once every check passed (step 9)."""

    def __init__(self, root: str, entries: list[_Entry], updated: list) -> None:
        self.root, self.entries, self.updated = root, entries, updated

    def write(self) -> None:
        temporaries: list[tuple[str, str, str]] = []  # (temporary, target, path)
        created: list[str] = []  # directories this application created, outermost first

        def cleanup() -> None:
            for name, _, _ in temporaries:
                try:
                    os.unlink(name)
                except OSError:
                    pass
            for directory in reversed(created):
                try:
                    os.rmdir(directory)
                except OSError:
                    pass

        touched: set[str] = set()
        try:
            for entry, node in zip(self.entries, self.updated):
                if node is None:
                    continue
                target = os.path.join(self.root, *entry.path.split("/"))
                parent = os.path.dirname(target)
                self._mkdirs(entry.path, created)
                touched.add(parent)
                _hook("temporary", parent)
                _chain(self.root, entry.path, entry.path.count("/"))
                temporaries.append((_temporary(parent, node), target, entry.path))
        except BaseException:
            cleanup()
            raise
        for index, (name, target, path) in enumerate(temporaries):
            try:
                _hook("rename", target)
                _chain(self.root, path, path.count("/"))
                os.replace(name, target)
            except BaseException:
                # The temporaries not renamed yet go; a directory that now holds a renamed path is not
                # empty and stays.
                del temporaries[:index]
                cleanup()
                raise
        for entry, node in zip(self.entries, self.updated):
            if node is not None:
                continue
            target = os.path.join(self.root, *entry.path.split("/"))
            _hook("remove", target)
            depth = entry.path.count("/")
            _chain(self.root, entry.path, depth)
            try:
                os.unlink(target)
            except FileNotFoundError:
                pass
            # Directories the deletion leaves empty go too, up to (not including) the root; the first one
            # that stays is synced.
            parent = os.path.dirname(target)
            while depth > 0:
                try:
                    _chain(self.root, entry.path, depth - 1)
                    os.rmdir(parent)
                except (OSError, Error):
                    break
                parent = os.path.dirname(parent)
                depth -= 1
            touched.add(parent)
        if os.name == "nt":
            return  # directories cannot be flushed there
        for directory in sorted(touched):
            _sync_dir(directory)

    def _mkdirs(self, path: str, created: list[str]) -> None:
        """Create the missing directories above path below the root (mode 0755), outermost first, recording
        each. Each one that exists must be a directory, and each one above a directory it creates is checked
        again just before (:func:`_chain`)."""
        parts = path.split("/")
        at = self.root
        for depth in range(1, len(parts)):
            at = os.path.join(at, parts[depth - 1])
            try:
                info = os.lstat(at)
            except FileNotFoundError:
                info = None
            if info is not None:
                if not stat.S_ISDIR(info.st_mode):
                    raise _file_error(
                        REASON_BAD_PATH,
                        path,
                        "lies beneath a directory that was replaced (by a link or a file) while the diff was written",
                    )
                continue
            _hook("mkdir", at)
            _chain(self.root, path, depth - 1)
            os.mkdir(at, 0o755)
            created.append(at)


def _temporary(directory: str, node: _Node) -> str:
    """Write node to a new temporary file or link in directory; its name."""
    mode, content = node
    if mode == MODE_LINK:
        target = content.decode("utf-8")
        if os.name == "nt":
            target = target.replace("/", "\\")
        for attempt in range(17):
            name = os.path.join(directory, _TEMP_PREFIX + secrets.token_hex(8))
            try:
                os.symlink(target, name)
                return name
            except FileExistsError:
                if attempt == 16:
                    raise
        raise AssertionError("unreachable")
    handle, name = tempfile.mkstemp(prefix=_TEMP_PREFIX, dir=directory)
    try:
        try:
            view = memoryview(content)
            while view:
                view = view[os.write(handle, view) :]
            if hasattr(os, "fchmod"):
                os.fchmod(handle, 0o755 if mode == MODE_EXECUTABLE else 0o644)
            os.fsync(handle)
        finally:
            os.close(handle)
    except BaseException:
        try:
            os.unlink(name)
        except OSError:
            pass
        raise
    return name


def _sync_dir(directory: str) -> None:
    """Flush a directory's entries. A directory a later deletion removed, and a file system that cannot
    flush directories, are not errors."""
    try:
        handle = os.open(directory, os.O_RDONLY | getattr(os, "O_DIRECTORY", 0) | getattr(os, "O_CLOEXEC", 0))
    except FileNotFoundError:
        return
    try:
        os.fsync(handle)
    except OSError as exc:
        if exc.errno not in (errno.EINVAL, errno.ENOTSUP, errno.EOPNOTSUPP, errno.EBADF):
            raise
    finally:
        os.close(handle)


def from_artifact(content: bytes, ref: Any) -> VerifiedDiff:
    """The verified diff of one of a run's results, read as ``content``: the content must have the
    reference's digest and size when it states them, and a diff that is not empty must lead from the
    reference's base revision to its revision; otherwise ``validation_failed`` with ``data.reason``
    ``digest_mismatch`` or ``bad_format`` and ``data.ref``."""
    name = getattr(ref, "ref", "")
    digest = getattr(ref, "digest", None)
    size = getattr(ref, "bytes", None)
    if (digest and _digest(content) != digest) or (size is not None and len(content) != size):
        raise _error(
            REASON_DIGEST_MISMATCH, f"the diff {name} does not have the digest and size its reference states", ref=name
        )
    diff = VerifiedDiff.parse(content)
    if diff.files and (diff.base_revision != ref.base_revision or diff.revision != ref.revision):
        raise _bad_format(
            f"the diff {name} leads from {diff.base_revision} to {diff.revision}, its reference from "
            f"{ref.base_revision} to {ref.revision}"
        ).with_data(ref=name)
    return diff
