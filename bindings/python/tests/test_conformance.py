"""The Python runner of the compatibility suite: every scenario of ``conformance/scenarios`` through the
public API of ``reins`` (conformance/README.md, "Writing a runner"), once over the scenario's own transport
(pipes, attach or raw) and once over HTTP. A scenario that declares ``not_applicable`` for a transport is
recorded as not applicable there, with its reason, and skipped.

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


def native_transport(doc: dict[str, Any]) -> str:
    """How the package reaches the runtime in a scenario's run other than HTTP."""
    return {"fake": "attach", "raw": "raw"}.get(doc.get("transport", "runtime"), "pipes")


def not_applicable(doc: dict[str, Any], transport: str) -> str | None:
    """The scenario's reason why it cannot be played over the transport, or None."""
    declared = doc.get("not_applicable") or {}
    return declared.get("http" if transport == "http" else "pipes")


#: Every (scenario, transport) pair the runner plays or records as not applicable.
PAIRS = [(doc["name"], transport) for doc in SCENARIOS for transport in (native_transport(doc), "http")]


def write_results(directory: str, verdicts: dict[tuple[str, str], dict[str, Any]]) -> None:
    report = {
        "format": 1,
        "runner": RUNNER,
        "package": "reins (bindings/python)",
        "version": aio.VERSION,
        "language": f"Python {platform.python_version()}",
        "transports": ["pipes", "attach", "raw", "http"],
        "scenarios": [verdicts[key] for key in sorted(verdicts)],
    }
    Path(directory).mkdir(parents=True, exist_ok=True)
    path = Path(directory) / f"{RUNNER}.json"
    path.write_text(json.dumps(report, indent=2, sort_keys=True, ensure_ascii=False) + "\n", encoding="utf-8")


async def _play_all(runtime: str) -> dict[tuple[str, str], dict[str, Any]]:
    limit = asyncio.Semaphore(PARALLEL)
    verdicts: dict[tuple[str, str], dict[str, Any]] = {}

    async def one(doc: dict[str, Any], transport: str) -> None:
        verdict: dict[str, Any] = {"name": doc["name"], "transport": transport, "digest": DIGESTS[doc["name"]], "outcome": "passed"}
        reason = not_applicable(doc, transport)
        if reason is not None:
            verdict.update(outcome="not_applicable", detail=reason, seconds=0.0)
            verdicts[(doc["name"], transport)] = verdict
            return
        async with limit:
            started = time.monotonic()
            failure = await run_scenario(doc, runtime, http=transport == "http")
            expected = known_failure(doc, RUNNER)
            if failure is not None and expected:
                verdict.update(outcome="expected_failure", detail=failure)
            elif failure is not None:
                verdict.update(outcome="failed", detail=failure)
            elif expected:
                verdict.update(outcome="unexpected_pass", detail="the scenario is marked expected_failure but passed")
            verdict["seconds"] = round(time.monotonic() - started, 3)
            verdicts[(doc["name"], transport)] = verdict

    by_name = {doc["name"]: doc for doc in SCENARIOS}
    await asyncio.gather(*(one(by_name[name], transport) for name, transport in PAIRS))
    return verdicts


@pytest.fixture(scope="module")
def verdicts() -> dict[tuple[str, str], dict[str, Any]]:
    runtime = runtime_path()
    results = asyncio.run(_play_all(runtime))
    directory = os.environ.get("REINS_CONFORMANCE_RESULTS", "")
    if directory and not _only():
        write_results(directory, {key: {k: v for k, v in item.items() if k != "seconds"} for key, item in results.items()})
    return results


@pytest.mark.parametrize(("name", "transport"), PAIRS, ids=[f"{name}/{transport}" for name, transport in PAIRS])
def test_scenario(verdicts: dict[tuple[str, str], dict[str, Any]], name: str, transport: str) -> None:
    verdict = verdicts[(name, transport)]
    if verdict["outcome"] == "not_applicable":
        pytest.skip(f"not applicable over {transport}: {verdict['detail']}")
    print(f"{name}/{transport}: {verdict['outcome']} in {verdict['seconds']}s")
    if verdict["outcome"] in ("failed", "unexpected_pass"):
        pytest.fail(f"{name}/{transport}: {verdict['outcome']}: {verdict.get('detail', '')}")
