"""Tests of the benchmark scripts, not of what they measure.

    python3 -m pytest bench -q

* summarize.py computes the statistics docs/benchmarks.md describes, and pairs the cancellation spans per
  cancellation instead of comparing their medians;
* every number section 4 of docs/benchmarks.md quotes is that of bench/results/2026-12-16.json;
* run.sh passes SIGTERM on to the bench it is waiting for, so that nothing keeps running after it;
* each binding script, terminated while it measures over HTTP, stops the HTTP runtime it started.

Standard library and pytest only; offline. The binding-script tests need a reins-runtime binary
($REINS_RUNTIME, else target/release or target/debug) and skip a script whose interpreter or compiler is missing.
"""

from __future__ import annotations

import json
import os
import re
import shutil
import signal
import subprocess
import sys
import time
from pathlib import Path

import pytest

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
DOC = ROOT / "docs" / "benchmarks.md"
REFERENCE = HERE / "results" / "2026-12-16.json"

sys.path.insert(0, str(HERE))
import summarize  # noqa: E402


# ---------------------------------------------------------------------------------------------------------------
# summarize.py


def test_statistics_are_those_the_method_describes():
    assert summarize.median([3.0, 1.0, 2.0]) == 2.0
    assert summarize.median([4.0, 1.0, 3.0, 2.0]) == 2.5
    samples = [float(x) for x in range(1, 21)]
    assert summarize.nearest_rank(samples, 95) == 19.0  # ceil(0.95 * 20) = 19th smallest
    assert summarize.nearest_rank(samples[:3], 95) == 3.0
    series = {"name": "x", "runs": [[1.0, 2.0, 3.0], [10.0, 20.0, 30.0]]}
    stats = summarize.stats(series)
    assert (stats["n"], stats["runs"], stats["median"], stats["min"], stats["max"]) == (6, 2, 6.5, 1.0, 30.0)
    assert stats["run_medians"] == [2.0, 20.0]


def test_the_order_of_cancellation_spans_is_counted_per_cancellation():
    # The medians say "final before stop" (1 < 2) and "stop before event"; per cancellation, the third one
    # was final after it was stopped, and its event came first.
    spans = {"final": [1.0, 1.0, 10.0], "stop": [2.0, 2.0, 5.0], "event": [3.0, 3.0, 4.0]}

    def series(path, kind):
        return [{"name": f"cancel_delay/rust/{path}/{kind}/{what}", "runs": [samples]} for what, samples in spans.items()]

    order = summarize.cancel_order(series("pipes", "tool"))
    assert order == [{"path": "pipes", "kind": "tool", "runs": 3, "final_before_stop": 2, "stop_before_event": 2}]
    broken = series("in-process", "model")
    broken[1]["runs"] = [[2.0, 2.0]]
    with pytest.raises(ValueError, match="must pair up"):
        summarize.cancel_order(broken)


# ---------------------------------------------------------------------------------------------------------------
# docs/benchmarks.md against the reference results


def section(title: str) -> str:
    text = DOC.read_text()
    start = text.index(f"### {title}")
    end = text.find("\n### ", start + 1)
    return text[start:end if end > 0 else None]


def table_rows(text: str) -> list[list[str]]:
    rows = [line for line in text.splitlines() if line.startswith("|")]
    return [[cell.strip() for cell in row.strip("|").split("|")] for row in rows[2:]]


def us(value: float) -> str:
    return summarize.us(value)


@pytest.fixture(scope="module")
def reference() -> dict:
    return json.loads(REFERENCE.read_text())


def test_decision_latency_quoted_is_the_reference(reference):
    stats = {s["name"]: s for s in reference["stats"]}
    names = {
        ("Rust, in the engine (no runtime)", "in-process", "memory"): "decide_latency/rust/in-process",
        ("Rust host (bench harness)", "pipes (stdio)", "memory"): "decide_latency/rust/pipes/memory",
        ("Rust host (bench harness)", "pipes (stdio)", "SQLite"): "decide_latency/rust/pipes/sqlite",
    }
    for language in ("Go", "Python", "TypeScript"):
        names[(f"{language} binding", "pipes (stdio)", "memory")] = f"decide_latency/{language.lower()}/pipes"
        names[(f"{language} binding", "HTTP (remote worker)", "memory")] = f"decide_latency/{language.lower()}/http"
    rows = table_rows(section("4.1"))
    assert len(rows) == len(names)
    for controller, transport, store, median, p95, per_run, samples in rows:
        s = stats[names[(controller, transport, store)]]
        assert [median, p95] == [us(s["median"]), us(s["p95"])], controller
        assert per_run == f"{us(s['run_median_min'])} – {us(s['run_median_max'])}", controller
        assert samples == f"{s['runs']} x {s['n'] // s['runs']}"


def test_time_to_first_output_quoted_is_the_reference(reference):
    stats = {s["name"]: s for s in reference["stats"]}
    rows = table_rows(section("4.2"))
    assert len(rows) == 4
    for path, span, median, p95, low, high, runs in rows:
        s = stats[f"ttfmo/rust/{'pipes' if path.startswith('pipes') else 'in-process'}/{span}"]
        assert [median, p95, low, high, runs] == [us(s["median"]), us(s["p95"]), us(s["min"]), us(s["max"]), str(s["n"])]


def test_cancellation_quoted_is_the_reference_and_its_order_is_counted(reference):
    stats = {s["name"]: s for s in reference["stats"]}
    order = {(o["path"], o["kind"]): o for o in reference["cancel_order"]}
    text = section("4.3")
    rows = table_rows(text)
    assert len(rows) == 4
    for row in rows:
        assert len(row) == 8, f"the table must count the order of the spans per cancellation: {row}"
        path, effect, final, stop, event, final_first, stop_first, runs = row
        path = "pipes" if path.startswith("pipes") else "in-process"
        kind = "tool" if effect == "tool" else "model"
        for what, cell in (("final", final), ("stop", stop), ("event", event)):
            s = stats[f"cancel_delay/rust/{path}/{kind}/{what}"]
            assert cell == f"{us(s['median'])} / {us(s['p95'])}", (path, kind, what)
        o = order[(path, kind)]
        assert [final_first, stop_first, runs] == [f"{o['final_before_stop']} of {o['runs']}",
                                                   f"{o['stop_before_event']} of {o['runs']}", str(o["runs"])]
    total = sum(o["runs"] for o in order.values())
    final_first = sum(o["final_before_stop"] for o in order.values())
    assert f"In {final_first} of the {total} cancellations" in " ".join(text.split())
    if final_first < total:
        assert "On every path" not in text


def test_memory_quoted_is_the_reference(reference):
    rows = table_rows(section("4.4"))
    assert len(rows) == len(reference["memory"])
    for row, m in zip(rows, reference["memory"]):
        points = {p["sessions"]: p["rss_kib"] for p in m["points"]}
        assert row[0] == {"memory": "memory", "sqlite": "SQLite"}[m["store"]]
        assert row[1].startswith(m["state"])
        assert row[2:] == [f"{m['baseline_rss_kib'] / 1024:.1f}", f"{points[100] / 1024:.1f}", f"{points[500] / 1024:.1f}",
                           f"{m['per_session_kib']:.1f}", f"{m['per_session_kib_from_baseline']:.1f}"]


# ---------------------------------------------------------------------------------------------------------------
# Packaging


@pytest.mark.skipif(shutil.which("cargo") is None, reason="needs cargo")
def test_the_crate_package_holds_its_sources_only():
    listed = subprocess.run(["cargo", "package", "--list", "-p", "reins-bench", "--allow-dirty", "--offline"],
                            cwd=ROOT, capture_output=True, text=True, timeout=300)
    assert listed.returncode == 0, listed.stderr
    files = listed.stdout.split()
    extra = [f for f in files if f not in ("Cargo.toml", "Cargo.toml.orig", "Cargo.lock", ".cargo_vcs_info.json")
             and not re.fullmatch(r"src/[a-z_]+\.rs", f)]
    assert extra == [], f"the reins-bench package holds more than its sources: {extra}"
    assert "src/main.rs" in files


# ---------------------------------------------------------------------------------------------------------------
# Processes


def children(pid: int) -> list[tuple[int, str]]:
    """The processes whose parent is `pid`, with their command lines."""
    found = []
    for entry in os.listdir("/proc"):
        if not entry.isdigit():
            continue
        try:
            with open(f"/proc/{entry}/stat") as handle:
                parent = int(handle.read().rsplit(")", 1)[1].split()[1])
            if parent != pid:
                continue
            with open(f"/proc/{entry}/cmdline", "rb") as handle:
                found.append((int(entry), handle.read().replace(b"\0", b" ").decode(errors="replace")))
        except (OSError, IndexError, ValueError):
            continue
    return found


def alive(pid: int) -> bool:
    try:
        with open(f"/proc/{pid}/stat") as handle:
            return handle.read().rsplit(")", 1)[1].split()[0] != "Z"
    except OSError:
        return False


def wait_until(predicate, timeout: float) -> bool:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if predicate():
            return True
        time.sleep(0.05)
    return predicate()


@pytest.mark.skipif(not Path("/proc").is_dir(), reason="reads /proc")
def test_run_sh_passes_a_signal_on_to_the_bench_it_waits_for(tmp_path):
    # Stand-ins for the release binaries: the "bench" records its PID and sleeps, as a long bench would.
    release = tmp_path / "target" / "release"
    release.mkdir(parents=True)
    pid_file = tmp_path / "bench.pid"
    (release / "reins-runtime").write_text("#!/bin/sh\nexit 0\n")
    (release / "reins-bench").write_text('#!/bin/sh\necho $$ > "$BENCH_TEST_PID_FILE"\nexec sleep 300\n')
    for binary in release.iterdir():
        binary.chmod(0o755)
    env = dict(os.environ, CARGO_TARGET_DIR=str(tmp_path / "target"), BENCH_TEST_PID_FILE=str(pid_file))
    run = subprocess.Popen(["bash", str(HERE / "run.sh"), "--no-build", "--out", str(tmp_path / "out")],
                           stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, env=env)
    bench = None
    try:
        assert wait_until(lambda: pid_file.exists() and pid_file.read_text().strip(), 60), run.stderr
        bench = int(pid_file.read_text())
        run.send_signal(signal.SIGTERM)
        assert run.wait(timeout=30) == 143
        assert wait_until(lambda: not alive(bench), 10), "the bench run.sh was waiting for is still running"
    finally:
        if run.poll() is None:
            run.kill()
            run.wait()
        if bench is not None and alive(bench):
            os.kill(bench, signal.SIGKILL)  # the stand-in this test started, through run.sh


def runtime_binary() -> str | None:
    for candidate in (os.environ.get("REINS_RUNTIME"), ROOT / "target" / "release" / "reins-runtime",
                      ROOT / "target" / "debug" / "reins-runtime"):
        if candidate and Path(candidate).is_file() and os.access(candidate, os.X_OK):
            return str(candidate)
    return None


def go_command() -> str | None:
    return os.environ.get("GO") or ("/usr/local/go/bin/go" if Path("/usr/local/go/bin/go").exists() else shutil.which("go"))


def script(language: str, tmp_path: Path) -> list[str]:
    if language == "python":
        return [sys.executable, str(HERE / "python" / "bench.py")]
    if language == "typescript":
        node = shutil.which("node")
        if node is None:
            pytest.skip("node is not on PATH")
        return [node, str(HERE / "typescript" / "bench.ts")]
    go = go_command()
    if go is None:
        pytest.skip("go is not installed")
    binary = tmp_path / "bench-go"
    subprocess.run([go, "build", "-o", str(binary), "."], cwd=HERE / "go", check=True, timeout=300,
                   env=dict(os.environ, GOTOOLCHAIN="local", GOFLAGS="-mod=mod"))
    return [str(binary)]


@pytest.mark.skipif(not Path("/proc").is_dir(), reason="reads /proc")
@pytest.mark.parametrize(("language", "signum"), [
    (language, signum) for language in ("python", "typescript", "go") for signum in (signal.SIGTERM, signal.SIGINT)
] + [("go", signal.SIGKILL)])  # Go also starts the runtime with PR_SET_PDEATHSIG; the others cannot outlive SIGKILL
def test_a_binding_script_stopped_while_it_measures_over_http_leaves_no_runtime(language, signum, tmp_path):
    runtime = runtime_binary()
    if runtime is None:
        pytest.skip("no reins-runtime binary: build it with cargo build -p reins-runtime")
    argv = script(language, tmp_path) + ["--runtime", runtime, "--out", str(tmp_path / "out.json"),
                                         "--steps", "100", "--runs", "40"]
    bench = subprocess.Popen(argv, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
    http: list[int] = []
    try:
        def http_runtime() -> bool:
            http[:] = [pid for pid, cmdline in children(bench.pid) if "--http" in cmdline]
            return bool(http) or bench.poll() is not None

        assert wait_until(http_runtime, 180) and http, f"no HTTP runtime appeared: {bench.stderr.read().decode()}"
        time.sleep(0.5)  # in the middle of the measurement over HTTP
        bench.send_signal(signum)
        bench.wait(timeout=60)
        assert wait_until(lambda: not alive(http[0]), 20), f"{language}: the HTTP runtime outlived the script"
        assert bench.returncode != 0, "the script was stopped before it finished"
    finally:
        if bench.poll() is None:
            bench.kill()
            bench.wait()
        for pid in http:
            if alive(pid):
                os.kill(pid, signal.SIGKILL)  # started by the script this test started
