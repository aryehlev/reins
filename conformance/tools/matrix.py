#!/usr/bin/env python3
"""Generate conformance/MATRIX.md from the scenarios and the runners' results files.

    python3 conformance/tools/matrix.py            # rewrite conformance/MATRIX.md
    python3 conformance/tools/matrix.py --check    # exit 1 when MATRIX.md is not up to date
                                                   # or a result is stale

Inputs: every conformance/scenarios/*.json and every conformance/results/*.json (the format of
conformance/schema/result.schema.json; a runner writes one when REINS_CONFORMANCE_RESULTS names
the results directory, see conformance/README.md). Standard library only; the output depends on
nothing but the inputs, so regenerating without new results changes nothing.

Every result carries the digest of the scenario file the runner ran (the SHA-256 of its text with
every CR LF turned into LF). A result whose digest is not that of the scenario file as it is now is
stale: the scenario changed after the run. The matrix shows it as **STALE**, never as its outcome,
and --check fails until the runner has run again.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SCENARIOS = ROOT / "scenarios"
RESULTS = ROOT / "results"
MATRIX = ROOT / "MATRIX.md"

# Runners in the order of their columns; runners not listed follow in name order.
RUNNER_ORDER = ["rust", "go", "python", "typescript"]
TRANSPORTS = {
    "pipes": "starts reins-runtime and speaks JSON Lines over its standard input and output",
    "attach": "speaks the protocol over streams the host provides (the fake runtime of transport `fake`)",
    "raw": "the runner writes and reads lines itself (transport `raw`)",
    "http": "the HTTP transport of protocol section 11",
}
# How a package reaches the runtime: the columns of the packages table. `raw` is the runner's own
# line writer, not the package's, so scenarios of transport `raw` count apart (RUNTIME_ONLY).
PACKAGE_TRANSPORTS = ["pipes", "attach", "http"]
RUNTIME_ONLY = "raw"
# Worker SDKs that scenarios of category `workers` run as worker processes of the runtime.
WORKER_PACKAGES = {
    "python": "`reins.worker` of bindings/python",
    "typescript": "`reins/worker` of bindings/typescript",
}
CAPABILITIES = ["model", "tool", "finish", "fail", "input", "checkpoint", "signal", "emit",
                "children", "verify", "workspaces", "budget"]
HOST_OPS = ["hello", "start", "events", "subscribe", "unsubscribe", "signal", "resolve", "cancel",
            "resume", "result", "artifact"]
SERVED = ["controllers", "tools", "models", "policies"]
CATEGORIES = ["results", "signals", "resolution", "cancellation", "recovery", "permissions",
              "host-extensions", "workers", "malformed", "unknown-types", "payloads", "version"]
OUTCOMES = ["passed", "failed", "unsupported", "expected_failure", "unexpected_pass"]
# What a cell shows: an outcome, "stale" (a result for another version of the scenario file) or
# None (no result).
CELL = {
    "passed": "pass",
    "failed": "**FAIL**",
    "unsupported": "unsupported",
    "expected_failure": "xfail",
    "unexpected_pass": "**XPASS**",
    "stale": "**STALE**",
    None: "not run",
}
DIGEST = re.compile(r"[0-9a-f]{64}")


def digest(data: bytes) -> str:
    """The digest of a scenario file: the SHA-256 of its bytes with every CR LF turned into LF."""
    return hashlib.sha256(data.replace(b"\r\n", b"\n")).hexdigest()


class InputError(Exception):
    pass


def load_json(path: Path, data: bytes | None = None):
    try:
        return json.loads((path.read_bytes() if data is None else data).decode("utf-8"))
    except (OSError, ValueError) as error:
        raise InputError(f"{path}: {error}") from error


SCENARIO_TRANSPORTS = ["runtime", "raw", "fake"]


def check_scenario(path: Path, scenario) -> None:
    """What the matrix reads of a scenario must be there: a malformed file is an input error
    (exit status 2), never a traceback that `--check` would report as "not up to date"."""
    if not isinstance(scenario, dict) or scenario.get("name") != path.stem:
        raise InputError(f"{path}: the scenario's name must be the file's stem")
    if scenario.get("category") not in CATEGORIES:
        raise InputError(f"{path}: unknown category {scenario.get('category')!r}")
    if not isinstance(scenario.get("title"), str) or not scenario["title"].strip():
        raise InputError(f"{path}: the scenario has no title")
    if scenario.get("transport") not in SCENARIO_TRANSPORTS:
        raise InputError(f"{path}: unknown transport {scenario.get('transport')!r}")
    steps = scenario.get("steps")
    if not isinstance(steps, list) or any(not isinstance(step, dict) or not isinstance(step.get("op"), str)
                                          for step in steps):
        raise InputError(f"{path}: steps must be an array of objects with an op")
    capabilities = scenario.get("capabilities", [])
    if not isinstance(capabilities, list) or any(not isinstance(item, str) for item in capabilities):
        raise InputError(f"{path}: capabilities must be an array of strings")
    if not isinstance(scenario.get("host", {}), dict):
        raise InputError(f"{path}: host must be an object")
    for member in ("expected_failure", "optional"):
        if member in scenario and (not isinstance(scenario[member], dict)
                                   or not isinstance(scenario[member].get("reason"), str)):
            raise InputError(f"{path}: {member} must be an object with a reason")
    packages = scenario.get("worker_packages", [])
    if not isinstance(packages, list) or any(item not in WORKER_PACKAGES for item in packages):
        raise InputError(f"{path}: worker_packages must list some of {', '.join(WORKER_PACKAGES)}")


def load_scenarios() -> tuple[dict[str, dict], dict[str, str]]:
    """The scenarios and the digests of their files, by name."""
    scenarios = {}
    digests = {}
    for path in sorted(SCENARIOS.glob("*.json")):
        try:
            data = path.read_bytes()
        except OSError as error:
            raise InputError(f"{path}: {error}") from error
        scenario = load_json(path, data)
        check_scenario(path, scenario)
        scenarios[path.stem] = scenario
        digests[path.stem] = digest(data)
    if not scenarios:
        raise InputError(f"no scenarios in {SCENARIOS}")
    return scenarios, digests


def load_results() -> list[dict]:
    results = []
    for path in sorted(RESULTS.glob("*.json")) if RESULTS.is_dir() else []:
        report = load_json(path)
        problems = []
        if not isinstance(report, dict):
            problems.append("not an object")
        else:
            if report.get("format") != 1:
                problems.append("format is not 1")
            for member in ("runner", "package", "version", "language"):
                if not isinstance(report.get(member), str) or not report[member]:
                    problems.append(f"{member} is not a non-empty string")
            transports = report.get("transports")
            if not isinstance(transports, list) or any(t not in TRANSPORTS for t in transports):
                problems.append(f"transports must list some of {', '.join(TRANSPORTS)}")
            items = report.get("scenarios")
            if not isinstance(items, list):
                problems.append("scenarios is not an array")
            else:
                seen = set()
                for item in items:
                    if not isinstance(item, dict) or not isinstance(item.get("name"), str):
                        problems.append(f"a scenario entry without a name: {item!r}")
                    elif item.get("outcome") not in OUTCOMES:
                        problems.append(f"{item['name']}: unknown outcome {item.get('outcome')!r}")
                    elif not isinstance(item.get("digest"), str) or not DIGEST.fullmatch(item["digest"]):
                        problems.append(f"{item['name']}: digest is not a SHA-256 in lowercase hex")
                    elif not isinstance(item.get("detail", ""), str):
                        problems.append(f"{item['name']}: detail is not a string")
                    elif item["name"] in seen:
                        problems.append(f"{item['name']} is listed twice")
                    else:
                        seen.add(item["name"])
            if report.get("runner") and path.stem != report["runner"]:
                problems.append(f"the file of runner {report['runner']!r} must be {report['runner']}.json")
        if problems:
            raise InputError(f"{path}: " + "; ".join(problems))
        results.append(report)
    order = {name: index for index, name in enumerate(RUNNER_ORDER)}
    results.sort(key=lambda report: (order.get(report["runner"], len(order)), report["runner"]))
    return results


def escape(text: str) -> str:
    return " ".join(str(text).split()).replace("|", "\\|")


def table(header: list[str], rows: list[list[str]]) -> list[str]:
    lines = ["| " + " | ".join(header) + " |", "|" + "---|" * len(header)]
    lines += ["| " + " | ".join(row) + " |" for row in rows]
    return lines


def host_ops(scenario: dict) -> set[str]:
    """The host operations a scenario's steps make the binding send."""
    if scenario["transport"] == "raw":
        return set()
    ops = {"hello"}
    for step in scenario["steps"]:
        op = step["op"]
        if op in ("start", "events", "signal", "resolve", "cancel", "resume", "result", "artifact"):
            ops.add(op)
        elif op == "subscribe":
            ops.add("subscribe")
            if "count" in step:
                ops.add("unsubscribe")
        elif op == "read_artifact":
            ops.add("artifact")
        elif op == "await":
            ops.add("result" if "status" in step else "events")
    return ops


def served(scenario: dict) -> set[str]:
    host = scenario.get("host", {})
    return {kind for kind in SERVED if host.get(kind)}


def tally(cells: list[str | None]) -> str:
    total = len(cells)
    if total == 0:
        return "—"
    passed = sum(1 for cell in cells if cell == "passed")
    other = [cell for cell in cells if cell != "passed"]
    text = f"{passed}/{total}"
    notes = []
    for outcome, label in (("failed", "FAIL"), ("unexpected_pass", "XPASS"), ("expected_failure", "xfail"),
                           ("unsupported", "unsupported"), ("stale", "STALE"), (None, "not run")):
        count = other.count(outcome)
        if count:
            notes.append(f"{count} {label}")
    return text + (" (" + ", ".join(notes) + ")" if notes else "")


def stale_results(digests: dict[str, str], results: list[dict]) -> list[tuple[str, str]]:
    """(runner, scenario) of every result for another version of a scenario file that exists."""
    return [(report["runner"], item["name"]) for report in results for item in report["scenarios"]
            if item["name"] in digests and item["digest"] != digests[item["name"]]]


def generate(scenarios: dict[str, dict], digests: dict[str, str], results: list[dict]) -> str:
    outcomes = {
        report["runner"]: {item["name"]: item for item in report["scenarios"]} for report in results
    }
    runners = [report["runner"] for report in results]

    def state(runner: str, name: str) -> str | None:
        """What the runner's result says of the scenario: its outcome, "stale", or None."""
        item = outcomes[runner].get(name)
        if item is None:
            return None
        return item["outcome"] if item["digest"] == digests[name] else "stale"

    package_scenarios = [name for name, scenario in scenarios.items() if scenario["transport"] != RUNTIME_ONLY]
    runtime_only = [name for name, scenario in scenarios.items() if scenario["transport"] == RUNTIME_ONLY]
    out: list[str] = []
    out += [
        "# Conformance matrix",
        "",
        "Generated by `python3 conformance/tools/matrix.py` from `conformance/scenarios/*.json` and the runners'",
        "results in `conformance/results/*.json`. Do not edit it by hand; [README.md](README.md) says how to produce",
        "the results and regenerate it.",
        "",
        f"{len(scenarios)} scenarios, {len(results)} runner" + ("" if len(results) == 1 else "s") + ".",
        "",
        "Cells: `pass`; `**FAIL**`; `xfail`, a known defect the scenario declares (`expected_failure`); `**XPASS**`, a",
        "scenario declared to fail that passed; `unsupported`, a scenario the binding cannot express that the scenario",
        "declares optional; `**STALE**`, a result for another version of the scenario file (it changed after the",
        "run); `not run`, no result for it. A cell marked † is a scenario of transport `raw`: the runner writes and",
        "reads the lines itself, so it checks the runtime, not the runner's package, and counts apart.",
        "",
        "## Packages and transports",
        "",
    ]
    if not results:
        out += ["No results yet.", ""]
    else:
        header = ["Runner", "Package", "Version", "Language"] + [f"`{name}`" for name in PACKAGE_TRANSPORTS] + \
                 ["passed", "failed", "xfail", "unsupported", "stale", "not run", f"runtime only (`{RUNTIME_ONLY}`)"]
        rows = []
        for report in results:
            runner = report["runner"]
            counts = {outcome: 0 for outcome in [*OUTCOMES, "stale", None]}
            for name in package_scenarios:
                counts[state(runner, name)] += 1
            rows.append([
                f"`{runner}`", escape(report["package"]), escape(report["version"]),
                escape(report["language"]),
                *["yes" if name in report["transports"] else "—" for name in PACKAGE_TRANSPORTS],
                str(counts["passed"]), str(counts["failed"] + counts["unexpected_pass"]),
                str(counts["expected_failure"]), str(counts["unsupported"]), str(counts["stale"]), str(counts[None]),
                tally([state(runner, name) for name in runtime_only]),
            ])
        out += table(header, rows)
        out += [""]
    out += [
        f"The counts are of the {len(package_scenarios)} scenarios the runner plays through its package (transports "
        f"`runtime` and `fake`); the last column, of the {len(runtime_only)} scenarios of transport `{RUNTIME_ONLY}`, "
        "which the runner writes to the runtime itself.",
        "",
        "Transports of the packages:",
        "",
    ]
    out += [f"* `{name}`: {TRANSPORTS[name]}." for name in PACKAGE_TRANSPORTS]
    out += ["", f"`{RUNTIME_ONLY}` in a runner's results says that it plays the scenarios of transport `{RUNTIME_ONLY}`: "
            "it writes and reads their lines itself, without its package.", ""]

    out += ["## Scenarios", ""]
    for category in CATEGORIES:
        names = [name for name, scenario in scenarios.items() if scenario["category"] == category]
        if not names:
            continue
        out += [f"### {category}", ""]
        rows = []
        for name in names:
            scenario = scenarios[name]
            row = [f"[`{name}`](scenarios/{name}.json)", escape(scenario["title"]), f"`{scenario['transport']}`"]
            mark = "†" if scenario["transport"] == RUNTIME_ONLY else ""
            for runner in runners:
                row.append(CELL[state(runner, name)] + mark)
            rows.append(row)
        out += table(["Scenario", "What it checks", "Transport"] + [f"`{runner}`" for runner in runners], rows)
        out += [""]

    def coverage(title: str, intro: str, column: str, keys: list[str], has, label=lambda key: f"`{key}`") -> list[str]:
        lines = [f"## {title}", "", intro, ""]
        rows = []
        for key in keys:
            names = [name for name in package_scenarios if has(scenarios[name], key)]
            row = [label(key), str(len(names))]
            for runner in runners:
                row.append(tally([state(runner, name) for name in names]))
            rows.append(row)
        lines += table([column, "Scenarios"] + [f"`{runner}`" for runner in runners], rows)
        lines += [""]
        return lines

    out += coverage(
        "Capabilities",
        "Protocol capabilities of version 1 (section 3.3), by the scenarios that declare they exercise them: passed "
        "of the scenarios that exercise the capability. The runtime does not offer `children`.",
        "Capability", CAPABILITIES, lambda scenario, key: key in scenario.get("capabilities", []))
    out += coverage(
        "Host operations",
        "Host operations (section 8) the binding sends in each scenario's steps, through its public API.",
        "Operation", HOST_OPS, lambda scenario, key: key in host_ops(scenario))
    out += coverage(
        "Served extensions",
        "What the host serves on its own connection (section 8.12), through the binding's API for it.",
        "Served by the host", SERVED, lambda scenario, key: key in served(scenario))
    out += coverage(
        "Worker packages",
        "Worker SDKs that scenarios run as worker processes of the runtime (`config.workers`), next to a host in the "
        "runner's language: passed of the scenarios whose `worker_packages` name the SDK. The Go binding has no "
        "worker SDK.",
        "Worker SDK", list(WORKER_PACKAGES), lambda scenario, key: key in scenario.get("worker_packages", []),
        lambda key: f"`{key}`: {WORKER_PACKAGES[key]}")

    known = [(name, scenario["expected_failure"]) for name, scenario in scenarios.items()
             if "expected_failure" in scenario]
    out += ["## Known defects", ""]
    if not known:
        out += ["No scenario declares a known defect.", ""]
    else:
        out += ["Scenarios that declare `expected_failure`; the runners named run them and report the outcome.", ""]
        rows = []
        for name, failure in known:
            affected = ", ".join(f"`{runner}`" for runner in failure.get("runners", [])) or "every runner"
            rows.append([f"`{name}`", affected, escape(failure["reason"])])
        out += table(["Scenario", "Runners", "Reason"], rows)
        out += [""]

    optional = [(name, scenario["optional"]) for name, scenario in scenarios.items() if "optional" in scenario]
    if optional:
        out += ["## Optional scenarios", ""]
        out += table(["Scenario", "Why a binding may not express it"],
                     [[f"`{name}`", escape(item["reason"])] for name, item in optional])
        out += [""]

    failures = []
    for runner in runners:
        for name, item in sorted(outcomes[runner].items()):
            if item["outcome"] in ("failed", "unexpected_pass", "unsupported") and item.get("detail"):
                failures.append([f"`{runner}`", f"`{name}`", CELL[item["outcome"]], escape(item["detail"])[:400]])
    out += ["## Failures", ""]
    if failures:
        out += table(["Runner", "Scenario", "Outcome", "Detail"], failures)
    else:
        out += ["None."]
    out += [""]

    stale = stale_results(digests, results)
    if stale:
        out += ["## Stale results", "",
                "Results for another version of the scenario file; run the runner again.", ""]
        out += [f"* `{runner}`: `{name}`" for runner, name in sorted(stale)]
        out += [""]

    unknown = sorted({(runner, name) for runner in runners for name in outcomes[runner] if name not in scenarios})
    if unknown:
        out += ["## Results for scenarios that no longer exist", ""]
        out += [f"* `{runner}`: `{name}`" for runner, name in unknown]
        out += [""]
    return "\n".join(out)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--check", action="store_true",
                        help="exit 1 when MATRIX.md is not up to date or a result is stale")
    arguments = parser.parse_args()
    try:
        scenarios, digests = load_scenarios()
        results = load_results()
        text = generate(scenarios, digests, results)
    except InputError as error:
        print(f"matrix.py: {error}", file=sys.stderr)
        return 2
    stale = stale_results(digests, results)
    if stale:
        listed = ", ".join(f"{runner}: {name}" for runner, name in sorted(stale))
        print(f"matrix.py: {len(stale)} stale result" + ("" if len(stale) == 1 else "s")
              + f" (the scenario changed after the run; run the runner again): {listed}", file=sys.stderr)
    if arguments.check:
        current = MATRIX.read_text(encoding="utf-8") if MATRIX.exists() else ""
        if current != text:
            print(f"matrix.py: {MATRIX} is not up to date; run python3 conformance/tools/matrix.py", file=sys.stderr)
            return 1
        if stale:
            return 1
        print(f"{MATRIX} is up to date")
        return 0
    MATRIX.write_text(text, encoding="utf-8")
    print(f"wrote {MATRIX}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
