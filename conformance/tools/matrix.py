#!/usr/bin/env python3
"""Generate conformance/MATRIX.md from the scenarios and the runners' results files.

    python3 conformance/tools/matrix.py            # rewrite conformance/MATRIX.md
    python3 conformance/tools/matrix.py --check    # exit 1 when MATRIX.md is not up to date

Inputs: every conformance/scenarios/*.json and every conformance/results/*.json (the format of
conformance/schema/result.schema.json; a runner writes one when REINS_CONFORMANCE_RESULTS names
the results directory, see conformance/README.md). Standard library only; the output depends on
nothing but the inputs, so regenerating without new results changes nothing.
"""

from __future__ import annotations

import argparse
import json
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
CAPABILITIES = ["model", "tool", "finish", "fail", "input", "checkpoint", "signal", "emit",
                "children", "verify", "workspaces", "budget"]
HOST_OPS = ["hello", "start", "events", "subscribe", "unsubscribe", "signal", "resolve", "cancel",
            "resume", "result", "artifact"]
SERVED = ["controllers", "tools", "models", "policies"]
CATEGORIES = ["results", "signals", "resolution", "cancellation", "recovery", "permissions",
              "host-extensions", "malformed", "unknown-types", "payloads", "version"]
OUTCOMES = ["passed", "failed", "unsupported", "expected_failure", "unexpected_pass"]
CELL = {
    "passed": "pass",
    "failed": "**FAIL**",
    "unsupported": "unsupported",
    "expected_failure": "xfail",
    "unexpected_pass": "**XPASS**",
    None: "not run",
}


class InputError(Exception):
    pass


def load_json(path: Path):
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError) as error:
        raise InputError(f"{path}: {error}") from error


def load_scenarios() -> dict[str, dict]:
    scenarios = {}
    for path in sorted(SCENARIOS.glob("*.json")):
        scenario = load_json(path)
        if not isinstance(scenario, dict) or scenario.get("name") != path.stem:
            raise InputError(f"{path}: the scenario's name must be the file's stem")
        if scenario.get("category") not in CATEGORIES:
            raise InputError(f"{path}: unknown category {scenario.get('category')!r}")
        scenarios[path.stem] = scenario
    if not scenarios:
        raise InputError(f"no scenarios in {SCENARIOS}")
    return scenarios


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
                           ("unsupported", "unsupported"), (None, "not run")):
        count = other.count(outcome)
        if count:
            notes.append(f"{count} {label}")
    return text + (" (" + ", ".join(notes) + ")" if notes else "")


def generate(scenarios: dict[str, dict], results: list[dict]) -> str:
    outcomes = {
        report["runner"]: {item["name"]: item for item in report["scenarios"]} for report in results
    }
    runners = [report["runner"] for report in results]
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
        "declares optional; `not run`, no result for it.",
        "",
        "## Packages and transports",
        "",
    ]
    if not results:
        out += ["No results yet.", ""]
    else:
        header = ["Runner", "Package", "Version", "Language"] + [f"`{name}`" for name in TRANSPORTS] + \
                 ["passed", "failed", "xfail", "unsupported", "not run"]
        rows = []
        for report in results:
            items = outcomes[report["runner"]]
            counts = {outcome: 0 for outcome in OUTCOMES}
            for name in scenarios:
                item = items.get(name)
                if item:
                    counts[item["outcome"]] += 1
            missing = sum(1 for name in scenarios if name not in items)
            rows.append([
                f"`{report['runner']}`", escape(report["package"]), escape(report["version"]),
                escape(report["language"]),
                *["yes" if name in report["transports"] else "—" for name in TRANSPORTS],
                str(counts["passed"]), str(counts["failed"] + counts["unexpected_pass"]),
                str(counts["expected_failure"]), str(counts["unsupported"]), str(missing),
            ])
        out += table(header, rows)
        out += [""]
    out += ["Transports:", ""]
    out += [f"* `{name}`: {meaning}." for name, meaning in TRANSPORTS.items()]
    out += [""]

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
            for runner in runners:
                item = outcomes[runner].get(name)
                row.append(CELL[item["outcome"] if item else None])
            rows.append(row)
        out += table(["Scenario", "What it checks", "Transport"] + [f"`{runner}`" for runner in runners], rows)
        out += [""]

    def coverage(title: str, intro: str, column: str, keys: list[str], has) -> list[str]:
        lines = [f"## {title}", "", intro, ""]
        rows = []
        for key in keys:
            names = [name for name, scenario in scenarios.items() if has(scenario, key)]
            row = [f"`{key}`", str(len(names))]
            for runner in runners:
                row.append(tally([outcomes[runner].get(name, {}).get("outcome") for name in names]))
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

    unknown = sorted({(runner, name) for runner in runners for name in outcomes[runner] if name not in scenarios})
    if unknown:
        out += ["## Results for scenarios that no longer exist", ""]
        out += [f"* `{runner}`: `{name}`" for runner, name in unknown]
        out += [""]
    return "\n".join(out)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--check", action="store_true", help="exit 1 when MATRIX.md is not up to date")
    arguments = parser.parse_args()
    try:
        text = generate(load_scenarios(), load_results())
    except InputError as error:
        print(f"matrix.py: {error}", file=sys.stderr)
        return 2
    if arguments.check:
        current = MATRIX.read_text(encoding="utf-8") if MATRIX.exists() else ""
        if current != text:
            print(f"matrix.py: {MATRIX} is not up to date; run python3 conformance/tools/matrix.py", file=sys.stderr)
            return 1
        print(f"{MATRIX} is up to date")
        return 0
    MATRIX.write_text(text, encoding="utf-8")
    print(f"wrote {MATRIX}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
