#!/usr/bin/env python3
"""Merge the bench outputs of one bench/run.sh run into results.json and summary.md.

    python3 bench/summarize.py OUT_DIR

OUT_DIR holds machine.json (written by run.sh) and one JSON document per bench: rust.json (the
reins-bench binary), go.json, python.json and typescript.json. Every latency series carries raw
samples in microseconds, grouped by run; the statistics are computed here, the same way for every
language:

- median: of all samples of the series pooled (the mean of the two middle values when the count
  is even);
- p95: nearest rank, the smallest sample with at least 95 % of the samples at or below it;
- per-run medians: for series with several runs (decision latency: 5 runs of 200 decisions), the
  median of each run, reported as a min-max range to show run-to-run variance;
- the order of the cancellation spans: each measured cancellation gives one sample of each span
  (final, stop, event), so the samples are paired by position, and the count of cancellations in
  which the run was final before the effect was told to stop (and told to stop before the event
  arrived) is what may be said about their order. Medians of two spans say nothing about it.

results.json keeps the raw documents next to the statistics; summary.md has the tables that
docs/benchmarks.md quotes. Uses only the standard library.
"""

from __future__ import annotations

import json
import math
import sys
from pathlib import Path
from typing import Any

BENCHES = ("rust", "go", "python", "typescript")


def median(values: list[float]) -> float:
    ordered = sorted(values)
    n = len(ordered)
    if n == 0:
        raise ValueError("median of no samples")
    middle = n // 2
    if n % 2:
        return ordered[middle]
    return (ordered[middle - 1] + ordered[middle]) / 2


def nearest_rank(values: list[float], percent: float) -> float:
    ordered = sorted(values)
    if not ordered:
        raise ValueError("percentile of no samples")
    rank = max(1, math.ceil(percent / 100 * len(ordered)))
    return ordered[rank - 1]


def stats(series: dict[str, Any]) -> dict[str, Any]:
    runs: list[list[float]] = series["runs"]
    pooled = [x for run in runs for x in run]
    out = {key: value for key, value in series.items() if key != "runs"}
    out.update(
        n=len(pooled),
        runs=len(runs),
        median=median(pooled),
        p95=nearest_rank(pooled, 95),
        min=min(pooled),
        max=max(pooled),
    )
    if len(runs) > 1:
        medians = [median(run) for run in runs]
        out["run_medians"] = medians
        out["run_median_min"] = min(medians)
        out["run_median_max"] = max(medians)
    return out


CANCEL_SPANS = ("final", "stop", "event")


def cancel_order(series: list[dict[str, Any]]) -> list[dict[str, Any]]:
    """Per path and effect: in how many of the measured cancellations each span ended before the next."""
    by_name = {s["name"]: s for s in series}
    out = []
    for path in ("in-process", "pipes"):
        for kind in ("tool", "model"):
            names = [f"cancel_delay/rust/{path}/{kind}/{what}" for what in CANCEL_SPANS]
            if not all(name in by_name for name in names):
                continue
            final, stop, event = (
                [x for run in by_name[name]["runs"] for x in run] for name in names
            )
            if not len(final) == len(stop) == len(event):
                raise ValueError(
                    f"cancel_delay/rust/{path}/{kind}: the spans have {len(final)}, {len(stop)} "
                    f"and {len(event)} samples; they must pair up"
                )
            out.append(
                {
                    "path": path,
                    "kind": kind,
                    "runs": len(final),
                    "final_before_stop": sum(f < s for f, s in zip(final, stop)),
                    "stop_before_event": sum(s < e for s, e in zip(stop, event)),
                }
            )
    return out


def us(value: float) -> str:
    return f"{value:,.1f}"


def table(header: list[str], rows: list[list[str]]) -> list[str]:
    lines = [
        "| " + " | ".join(header) + " |",
        "|" + "|".join(" --- " for _ in header) + "|",
    ]
    lines += ["| " + " | ".join(row) + " |" for row in rows]
    return lines


TRANSPORT = {
    "in-process": "in-process",
    "pipes": "pipes (stdio)",
    "http": "HTTP (remote worker)",
}
CONTROLLER = {
    "rust": "Rust",
    "go": "Go binding",
    "python": "Python binding",
    "typescript": "TypeScript binding",
}


def decide_rows(by_name: dict[str, dict[str, Any]]) -> list[list[str]]:
    order = [
        "decide_latency/rust/in-process",
        "decide_latency/rust/pipes/memory",
        "decide_latency/rust/pipes/sqlite",
        "decide_latency/go/pipes",
        "decide_latency/go/http",
        "decide_latency/python/pipes",
        "decide_latency/python/http",
        "decide_latency/typescript/pipes",
        "decide_latency/typescript/http",
    ]
    rows = []
    for name in order:
        s = by_name.get(name)
        if s is None:
            rows.append([name, "missing", "", "", "", "", "", ""])
            continue
        controller = CONTROLLER[s["language"]]
        if s["transport"] == "in-process":
            controller = "Rust, in the engine (no runtime)"
        elif s["language"] == "rust":
            controller = "Rust host (bench harness)"
        rows.append(
            [
                controller,
                TRANSPORT[s["transport"]],
                s["store"],
                us(s["median"]),
                us(s["p95"]),
                f"{us(s['run_median_min'])} - {us(s['run_median_max'])}",
                f"{s['runs']} x {s['n'] // s['runs']}",
                str(s["warmup"]),
            ]
        )
    return rows


def summary(document: dict[str, Any]) -> str:
    machine = document["machine"]
    by_name = {s["name"]: s for s in document["stats"]}
    lines: list[str] = []
    lines.append("# Reins benchmark summary")
    lines.append("")
    lines.append(
        f"One machine, one run ({machine.get('date', 'unknown date')}). Times in microseconds."
    )
    lines.append("")
    lines.append("## Machine")
    lines.append("")
    rows = [
        [key, str(machine.get(key, ""))]
        for key in (
            "cpu",
            "cores",
            "memory",
            "os",
            "kernel",
            "arch",
            "virtualized",
            "loadavg_before",
            "loadavg_after",
            "rustc",
            "cargo",
            "go",
            "node",
            "python",
            "profile",
            "commit",
        )
    ]
    lines += table(["", "value"], rows)
    lines.append("")
    lines.append(
        "loadavg_before and loadavg_after are the 1, 5 and 15 minute load averages right before the "
        "first bench and right after the last."
    )
    lines.append("")

    lines.append("## Warm decision latency (one decide round trip, checkpoint actions)")
    lines.append("")
    lines += table(
        [
            "Controller",
            "Transport",
            "Store",
            "Median",
            "p95",
            "Per-run medians",
            "Runs x samples",
            "Warm-up runs",
        ],
        decide_rows(by_name),
    )
    lines.append("")

    lines.append("## Time to first model output (scripted streaming provider)")
    lines.append("")
    rows = []
    for path in ("in-process", "pipes"):
        for span in ("from-decision", "from-start"):
            s = by_name.get(f"ttfmo/rust/{path}/{span}")
            if s is None:
                continue
            rows.append(
                [
                    TRANSPORT[path],
                    span,
                    us(s["median"]),
                    us(s["p95"]),
                    us(s["min"]),
                    us(s["max"]),
                    str(s["n"]),
                    str(s["warmup"]),
                ]
            )
    lines += table(
        ["Path", "Span", "Median", "p95", "Min", "Max", "Runs", "Warm-up runs"], rows
    )
    lines.append("")

    lines.append("## Cancellation delay (cancel issued to ...)")
    lines.append("")
    rows = []
    order = {(o["path"], o["kind"]): o for o in document["cancel_order"]}
    for path in ("in-process", "pipes"):
        for kind in ("tool", "model"):
            cells = [TRANSPORT[path], f"{kind} in flight"]
            n = ""
            for what in CANCEL_SPANS:
                s = by_name.get(f"cancel_delay/rust/{path}/{kind}/{what}")
                if s is None:
                    cells.append("missing")
                    continue
                cells.append(f"{us(s['median'])} / {us(s['p95'])}")
                n = str(s["n"])
            o = order.get((path, kind))
            cells.append(
                f"{o['final_before_stop']} of {o['runs']}" if o else "missing"
            )
            cells.append(
                f"{o['stop_before_event']} of {o['runs']}" if o else "missing"
            )
            rows.append(cells + [n])
    lines += table(
        [
            "Path",
            "Effect",
            "Run final: median / p95",
            "Effect stopped: median / p95",
            "run.cancelled seen: median / p95",
            "Final before stopped",
            "Stopped before seen",
            "Runs",
        ],
        rows,
    )
    lines.append("")

    lines.append("## Memory per session (runtime RSS, concurrent runs)")
    lines.append("")
    rows = []
    for m in document["memory"]:
        points = {p["sessions"]: p["rss_kib"] for p in m["points"]}
        cells = [m["store"], m["state"], f"{m['baseline_rss_kib'] / 1024:.1f}"]
        cells += [f"{points[k] / 1024:.1f}" for k in sorted(points)]
        cells += [
            f"{m['per_session_kib']:.1f}",
            f"{m['per_session_kib_from_baseline']:.1f}",
        ]
        rows.append(cells)
    sessions = sorted({p["sessions"] for m in document["memory"] for p in m["points"]})
    lines += table(
        ["Store", "Runs are", "Baseline MiB"]
        + [f"RSS at {k} MiB" for k in sessions]
        + [
            f"KiB per run ({sessions[0]} to {sessions[-1]})",
            "KiB per run (from baseline)",
        ],
        rows,
    )
    lines.append("")

    lines.append("## Usage accounting (correctness)")
    lines.append("")
    rows = []
    for u in document["usage"]:
        equal = sum(1 for c in u["checks"] if c["equal"])
        rows.append(
            [
                TRANSPORT.get(u["path"], u["path"]),
                str(u["calls"]),
                f"{equal} of {len(u['checks'])}",
                "pass" if u["pass"] else "FAIL",
            ]
        )
    lines += table(["Path", "Model calls", "Checks equal", "Result"], rows)
    lines.append("")

    tasks = document["tasks"]
    lines.append("## Verified task success")
    lines.append("")
    lines.append(f"Label: {tasks['label']}.")
    lines.append("")
    rows = []
    for r in tasks["results"]:
        error = r.get("error")
        status = r["status"] + (
            f" ({error['code']}: {error['reason']})" if error else ""
        )
        rows.append(
            [
                r["task"],
                r["expected_status"],
                status,
                "yes" if r["success"] else "no",
                "yes" if r["as_expected"] else "NO",
                "-" if r["attempts"] is None else str(r["attempts"]),
                str(r["steps"]),
                str(r["model_calls"]),
                str(r["tool_calls"]),
                str(r["check_runs"]),
            ]
        )
    lines += table(
        [
            "Task",
            "Expected",
            "Status",
            "Verified success",
            "As expected",
            "Attempts",
            "Steps",
            "Model calls",
            "Tool calls",
            "Check runs",
        ],
        rows,
    )
    lines.append("")
    steps = tasks["steps_of_successes"]
    lines.append(
        f"{tasks['succeeded']} of {tasks['tasks']} tasks succeeded (success rate {tasks['success_rate']:.3f}); "
        f"{tasks['as_expected']} of {tasks['tasks']} ended as the fixture expects; steps of the successes: "
        f"median {median([float(s) for s in steps]):g}, min {min(steps)}, max {max(steps)}."
    )
    lines.append("")
    lines.append("## Wall time")
    lines.append("")
    lines += table(
        ["Bench", "Wall time (s)"],
        [[name, f"{ms / 1000:.1f}"] for name, ms in document["wall_ms"].items()],
    )
    lines.append("")
    return "\n".join(lines)


def main() -> int:
    if len(sys.argv) != 2:
        sys.stderr.write("usage: summarize.py OUT_DIR\n")
        return 2
    out = Path(sys.argv[1])
    machine = json.loads((out / "machine.json").read_text())
    raw = {name: json.loads((out / f"{name}.json").read_text()) for name in BENCHES}
    series = [s for name in BENCHES for s in raw[name]["series"]]
    rust = raw["rust"]
    document = {
        "format": 1,
        "label": "one machine, one run",
        "machine": machine,
        "counts": {name: raw[name]["counts"] for name in BENCHES},
        "stats": [stats(s) for s in series],
        "cancel_order": cancel_order(raw["rust"]["series"]),
        "usage": rust["usage"],
        "memory": rust["memory"],
        "tasks": rust["tasks"],
        "wall_ms": {name: raw[name]["wall_ms"] for name in BENCHES},
        "raw": raw,
    }
    failures = [u["path"] for u in document["usage"] if not u["pass"]]
    unexpected = [
        r["task"] for r in document["tasks"]["results"] if not r["as_expected"]
    ]
    (out / "results.json").write_text(json.dumps(document, indent=1) + "\n")
    (out / "summary.md").write_text(summary(document))
    if failures or unexpected:
        sys.stderr.write(
            f"summarize: usage accounting failed on {failures}; tasks not as expected: {unexpected}\n"
        )
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
