"""A workspace: a directory, an identifier and a revision that names its content state."""

from __future__ import annotations

import hashlib
import os
from pathlib import Path, PurePosixPath

from .wire import digest

# The bundled source: a module with a bug and a real unit test for it.
BUNDLE_DIR = Path(__file__).resolve().parent / "fixture"


class Workspace:
    """A directory the run may read. The demo never changes it: patches are tried on copies.

    Within a run, equal revision identifiers denote identical content (protocol section
    10.10). The revision is recomputed from the files whenever it is asked for, so content
    that changes behind the runtime's back gets a new identifier.
    """

    def __init__(self, root: str | os.PathLike, *, id: str = "ws_1", kind: str = "local", grants=("fs.read", "exec")):
        self.root = Path(root).resolve()
        if not self.root.is_dir():
            raise ValueError(f"workspace root {self.root} is not a directory")
        self.id = id
        self.kind = kind
        self.grants = list(grants)
        self._revisions: dict[str, str] = {}

    def resolve(self, path: str) -> Path:
        """Resolve a workspace-relative path. Refuse every path that leaves the root."""
        if not isinstance(path, str) or not path or "\0" in path or "\\" in path:
            raise ValueError(f"{path!r} is not a workspace-relative path")
        relative = PurePosixPath(path)
        if not relative.parts or relative.is_absolute() or ".." in relative.parts or ":" in relative.parts[0]:
            raise ValueError(f"{path!r} leaves the workspace")
        resolved = (self.root / relative).resolve()
        if resolved != self.root and self.root not in resolved.parents:
            raise ValueError(f"{path!r} leaves the workspace through a link")
        return resolved

    def file_digest(self, path: str) -> str | None:
        """Digest of a file, or None when it does not exist."""
        resolved = self.resolve(path)
        if not resolved.is_file():
            return None
        return digest(resolved.read_bytes())

    def revision(self) -> str:
        """Identifier of the current content state: `rev_1` for the first one seen."""
        state = hashlib.sha256()
        for directory, subdirectories, files in os.walk(self.root):
            subdirectories[:] = sorted(name for name in subdirectories if name != "__pycache__")
            for name in sorted(files):
                path = Path(directory) / name
                if path.is_symlink() or not path.is_file():
                    continue
                relative = path.relative_to(self.root).as_posix()
                state.update(relative.encode("utf-8") + b"\0" + hashlib.sha256(path.read_bytes()).digest())
        return self._revisions.setdefault(state.hexdigest(), f"rev_{len(self._revisions) + 1}")

    def handle(self, effects: list[str], run_grants: list[str]) -> dict:
        """The scoped handle one call receives (protocol section 5.5)."""
        grants = [effect for effect in effects if effect in self.grants and effect in run_grants]
        return {"id": self.id, "kind": self.kind, "root": str(self.root), "revision": self.revision(), "grants": grants}
