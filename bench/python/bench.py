#!/usr/bin/env python3
"""Warm decision latency of a controller served by the Python binding (``reins.aio``): over pipes
(the runtime started by ``aio.connect``) and over HTTP (``aio.connect_http``, the controller served
as a remote worker through leases). Every decision is a checkpoint, so each step is one decide
round trip and one store commit. The controller is a coroutine function, which the binding runs on
the connection's event loop (a plain function would run in a thread). Writes raw samples as JSON;
bench/summarize.py computes the statistics. See docs/benchmarks.md.

    python3 bench/python/bench.py --runtime target/release/reins-runtime --out python.json
"""

from __future__ import annotations

import argparse
import asyncio
import json
import secrets
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "bindings" / "python" / "src"))

import reins
from reins import aio


class Stamper:
    """A controller that stamps every decide call and checkpoints until the task's step count."""

    def __init__(self) -> None:
        self.stamps: list[int] = []

    async def __call__(self, call: reins.DecideCall) -> reins.Decision:
        self.stamps.append(time.perf_counter_ns())
        taken = (call.state or {}).get("n", 0)
        if taken < call.input["steps"]:
            return reins.Decision(reins.checkpoint(), state={"n": taken + 1})
        return reins.Decision(reins.finish({"steps": taken}), state={"n": taken})

    def intervals(self) -> list[float]:
        return [(b - a) / 1000 for a, b in zip(self.stamps, self.stamps[1:])]


async def measure(
    client: aio.Client, stamper: Stamper, prefix: str, steps: int, runs: int
) -> list[list[float]]:
    measured: list[list[float]] = []
    for index in range(runs + 1):
        stamper.stamps.clear()
        run = f"{prefix}-{index}"
        await client.start(
            reins.Task(input={"steps": steps}),
            reins.RunConfig(
                controller=reins.hosted("bench"),
                budget=reins.Budget(max_steps=steps + 10),
                deadlines=reins.Deadlines(decide_ms=600_000),
            ),
            run=run,
        )
        result = await client.wait(run, timeout=120)
        if result.status != "completed" or result.usage.steps != steps + 1:
            raise RuntimeError(
                f"the run {run} ended {result.status} after {result.usage.steps} steps"
            )
        if index > 0:
            measured.append(stamper.intervals())
    return measured


def series(transport: str, runs: list[list[float]]) -> dict[str, Any]:
    span = "decide call to the next decide call of one run, in the served controller (checkpoint actions)"
    if transport == "http":
        span += "; the controller is served as a remote worker through leases"
    return {
        "name": f"decide_latency/python/{transport}",
        "metric": "decide_latency",
        "language": "python",
        "transport": transport,
        "store": "memory",
        "span": span,
        "unit": "us",
        "warmup": 1,
        "runs": runs,
    }


async def over_pipes(runtime: str, steps: int, runs: int) -> dict[str, Any]:
    stamper = Stamper()
    client = await aio.connect(
        runtime, store="memory", stderr=sys.stderr, controllers={"bench": stamper}
    )
    try:
        measured = await measure(client, stamper, "pipes", steps, runs)
    finally:
        await client.close()
    return series("pipes", measured)


class HttpRuntime:
    """A runtime serving its HTTP endpoint on a free loopback port, with one principal whose token is
    random and written to a file only (never to an argument or the output)."""

    def __init__(self, runtime: str, directory: Path) -> None:
        self.token = "bench-token-" + secrets.token_hex(28)
        token_file = directory / "bench.token"
        token_file.write_text(self.token + "\n")
        token_file.chmod(0o600)
        settings = {
            "store": "memory",
            "http": {
                "principals": {
                    "bench": {
                        "tokens": [{"file": str(token_file)}],
                        "host": True,
                        "workers": ["bench"],
                    },
                },
            },
        }
        settings_file = directory / "settings.json"
        settings_file.write_text(json.dumps(settings))
        settings_file.chmod(0o600)
        self.address_file = directory / "address"
        self.process = subprocess.Popen(
            [
                runtime,
                "--settings",
                str(settings_file),
                "--http",
                "127.0.0.1:0",
                "--http-address-file",
                str(self.address_file),
            ],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
        )
        self.endpoint = ""

    async def ready(self) -> None:
        deadline = time.monotonic() + 20
        while time.monotonic() < deadline:
            try:
                text = self.address_file.read_text()
            except FileNotFoundError:
                text = ""
            if text.endswith("\n"):
                self.endpoint = "http://" + text.strip()
                return
            if self.process.poll() is not None:
                raise RuntimeError(
                    f"the HTTP runtime exited with {self.process.returncode}"
                )
            await asyncio.sleep(0.01)
        raise RuntimeError("the HTTP runtime did not write its address within 20 s")

    def stop(self) -> None:
        """SIGTERM, then wait for a clean exit (status 0); kill after 15 s."""
        if self.process.poll() is None:
            self.process.send_signal(signal.SIGTERM)
        try:
            status = self.process.wait(timeout=15)
        except subprocess.TimeoutExpired:
            self.process.kill()
            self.process.wait()
            raise RuntimeError(
                "the HTTP runtime did not exit within 15 s of SIGTERM and was killed"
            )
        if status != 0:
            raise RuntimeError(f"the HTTP runtime exited with {status}")


async def over_http(runtime: str, steps: int, runs: int) -> dict[str, Any]:
    with tempfile.TemporaryDirectory(prefix="reins-bench-py-") as directory:
        server = HttpRuntime(runtime, Path(directory))
        try:
            await server.ready()
            stamper = Stamper()
            client = await aio.connect_http(
                server.endpoint,
                server.token,
                worker="bench",
                controllers={"bench": stamper},
            )
            try:
                measured = await measure(client, stamper, "http", steps, runs)
            finally:
                await client.close()
        finally:
            server.stop()
    return series("http", measured)


async def main() -> int:
    # SIGTERM, SIGINT or SIGHUP cancel the measurement: the finally blocks then close the clients and stop
    # the HTTP runtime this script started, which would otherwise outlive it (it does not read standard input).
    loop = asyncio.get_running_loop()
    task = asyncio.current_task()
    stopped_by: list[int] = []

    def stop(signum: int) -> None:
        stopped_by.append(signum)
        task.cancel()

    for signum in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
        loop.add_signal_handler(signum, stop, signum)
    try:
        return await measure_all()
    except asyncio.CancelledError:
        if not stopped_by:
            raise
        sys.stderr.write(f"bench/python: stopped by signal {stopped_by[0]}\n")
        return 128 + stopped_by[0]


async def measure_all() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--runtime", required=True, help="the reins-runtime binary")
    parser.add_argument("--out", help="where the JSON goes (default: standard output)")
    parser.add_argument("--steps", type=int, default=200, help="decisions per run")
    parser.add_argument(
        "--runs", type=int, default=5, help="measured runs, after one warm-up run"
    )
    args = parser.parse_args()
    started = time.monotonic()
    results = [
        await over_pipes(args.runtime, args.steps, args.runs),
        await over_http(args.runtime, args.steps, args.runs),
    ]
    document = {
        "bench": "bench/python",
        "format": 1,
        "language": "python",
        "counts": {"decide_steps": args.steps, "decide_runs": args.runs},
        "series": results,
        "wall_ms": int((time.monotonic() - started) * 1000),
    }
    text = json.dumps(document, indent=2) + "\n"
    if args.out:
        Path(args.out).write_text(text)
    else:
        sys.stdout.write(text)
    return 0


if __name__ == "__main__":
    sys.exit(asyncio.run(main()))
