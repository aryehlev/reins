"""Copy protocol/schema/*.schema.json into the package (src/reins/schema/).

Run it after the specification's schemas change: python3 tests/sync_schemas.py
"""

from __future__ import annotations

import shutil
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
SOURCE = ROOT / "protocol" / "schema"
TARGET = Path(__file__).resolve().parents[1] / "src" / "reins" / "schema"


def main() -> None:
    TARGET.mkdir(parents=True, exist_ok=True)
    for stale in TARGET.glob("*.schema.json"):
        if not (SOURCE / stale.name).exists():
            stale.unlink()
    for path in sorted(SOURCE.glob("*.schema.json")):
        shutil.copyfile(path, TARGET / path.name)
        print(f"copied {path.name}")


if __name__ == "__main__":
    main()
