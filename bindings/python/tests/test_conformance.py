"""The Python runner of the compatibility suite: every scenario of ``conformance/scenarios`` through the
public API of ``reins`` (conformance/README.md, "Writing a runner").

``REINS_CONFORMANCE_ONLY=a,b`` runs only the scenarios whose names contain one of the substrings, and then
writes no results file; ``REINS_CONFORMANCE_RESULTS=dir`` writes ``dir/python.json`` after an unfiltered run;
``REINS_RUNTIME`` names the runtime (see conftest.py).
"""

from __future__ import annotations

import asyncio
import hashlib
import json
import os
import platform
import time
from pathlib import Path
from typing import Any

import pytest

from reins import aio

from conftest import ROOT, runtime_path
from conformance_runner import known_failure, run_scenario

RUNNER = "python"
CONFORMANCE = ROOT / "conformance"
#: Scenarios that run at once.
PARALLEL = 8


def _only() -> list[str]:
    return [name.strip() for name in os.environ.get("REINS_CONFORMANCE_ONLY", "").split(",") if name.strip()]


def _validator() -> Any:
    """A JSON Schema validator of scenario files when ``jsonschema`` is installed (it is not a dependency of
    the binding), else None: the runner then checks ``format`` and ``name`` only."""
    try:
        import jsonschema  # type: ignore[import-not-found]
    except ImportError:
        return None
    schema = json.loads((CONFORMANCE / "schema" / "scenario.schema.json").read_text(encoding="utf-8"))
    return jsonschema.Draft202012Validator(schema)


#: The digest of each scenario file, by name: the SHA-256 of its text with every CR LF turned into LF, in
#: lowercase hex (conformance/README.md). matrix.py marks a result whose digest is not the scenario's as stale.
DIGESTS: dict[str, str] = {}


def load_scenarios() -> list[dict[str, Any]]:
    paths = sorted((CONFORMANCE / "scenarios").glob("*.json"))
    assert paths, f"no scenarios in {CONFORMANCE / 'scenarios'}"
    validator = _validator()
    only = _only()
    scenarios = []
    for path in paths:
        data = path.read_bytes()
        doc = json.loads(data.decode("utf-8"))
        assert isinstance(doc, dict) and doc.get("name") == path.stem, f"{path}: the scenario's name must be its file's stem"
        assert doc.get("format") == 1, f"{path}: format {doc.get('format')!r} is not 1"
        if validator is not None:
            errors = sorted(validator.iter_errors(doc), key=lambda error: list(error.absolute_path))
            assert not errors, f"{path} does not validate: {errors[0].message} at {list(errors[0].absolute_path)}"
        if not only or any(name in path.stem for name in only):
            scenarios.append(doc)
            DIGESTS[path.stem] = hashlib.sha256(data.replace(b"\r\n", b"\n")).hexdigest()
    return scenarios


SCENARIOS = load_scenarios()


def write_results(directory: str, verdicts: dict[str, dict[str, Any]]) -> None:
    report = {
        "format": 1,
        "runner": RUNNER,
        "package": "reins (bindings/python)",
        "version": aio.VERSION,
        "language": f"Python {platform.python_version()}",
        "transports": ["pipes", "attach", "raw"],
        "scenarios": [verdicts[name] for name in sorted(verdicts)],
    }
    Path(directory).mkdir(parents=True, exist_ok=True)
    path = Path(directory) / f"{RUNNER}.json"
    path.write_text(json.dumps(report, indent=2, sort_keys=True, ensure_ascii=False) + "\n", encoding="utf-8")


async def _play_all(runtime: str) -> dict[str, dict[str, Any]]:
    limit = asyncio.Semaphore(PARALLEL)
    verdicts: dict[str, dict[str, Any]] = {}

    async def one(doc: dict[str, Any]) -> None:
        async with limit:
            started = time.monotonic()
            failure = await run_scenario(doc, runtime)
            expected = known_failure(doc, RUNNER)
            verdict: dict[str, Any] = {"name": doc["name"], "digest": DIGESTS[doc["name"]], "outcome": "passed"}
            if failure is not None and expected:
                verdict.update(outcome="expected_failure", detail=failure)
            elif failure is not None:
                verdict.update(outcome="failed", detail=failure)
            elif expected:
                verdict.update(outcome="unexpected_pass", detail="the scenario is marked expected_failure but passed")
            verdict["seconds"] = round(time.monotonic() - started, 3)
            verdicts[doc["name"]] = verdict

    await asyncio.gather(*(one(doc) for doc in SCENARIOS))
    return verdicts


@pytest.fixture(scope="module")
def verdicts() -> dict[str, dict[str, Any]]:
    runtime = runtime_path()
    results = asyncio.run(_play_all(runtime))
    directory = os.environ.get("REINS_CONFORMANCE_RESULTS", "")
    if directory and not _only():
        write_results(directory, {name: {k: v for k, v in item.items() if k != "seconds"} for name, item in results.items()})
    return results


@pytest.mark.parametrize("name", [doc["name"] for doc in SCENARIOS])
def test_scenario(verdicts: dict[str, dict[str, Any]], name: str) -> None:
    verdict = verdicts[name]
    print(f"{name}: {verdict['outcome']} in {verdict['seconds']}s")
    if verdict["outcome"] in ("failed", "unexpected_pass"):
        pytest.fail(f"{name}: {verdict['outcome']}: {verdict.get('detail', '')}")
