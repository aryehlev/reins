// The platform branches of the worker SDK (WIN-BINDINGS): which signals stop serveHTTP, and the
// stdio a worker gives its child processes. Each branch takes the platform from a stand-in for
// the process, so the Windows branch runs on every host.

import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { EventEmitter } from "node:events";
import { describe, test } from "node:test";

import { childStdio, installStopHandlers, stopSignals } from "../src/worker.ts";

/** A process stand-in: an EventEmitter with a platform. */
class FakeProcess extends EventEmitter {
  readonly platform: string;

  constructor(platform: string) {
    super();
    this.platform = platform;
  }
}

describe("stop handlers", () => {
  test("installStopHandlers on win32 listens to SIGBREAK", () => {
    const proc = new FakeProcess("win32");
    let stops = 0;
    const remove = installStopHandlers(() => stops++, proc);
    assert.equal(proc.listenerCount("SIGBREAK"), 1);
    assert.equal(proc.listenerCount("SIGINT"), 1);
    assert.equal(proc.listenerCount("SIGTERM"), 1);
    proc.emit("SIGBREAK");
    assert.equal(stops, 1);
    // A second signal does not stop twice.
    proc.emit("SIGINT");
    assert.equal(stops, 1);
    remove();
    for (const signal of ["SIGBREAK", "SIGINT", "SIGTERM"]) assert.equal(proc.listenerCount(signal), 0, signal);
  });

  test("elsewhere SIGTERM and SIGINT stop, and SIGBREAK is not listened to", () => {
    for (const platform of ["linux", "darwin", "freebsd"]) {
      const proc = new FakeProcess(platform);
      let stops = 0;
      const remove = installStopHandlers(() => stops++, proc);
      assert.equal(proc.listenerCount("SIGBREAK"), 0, platform);
      proc.emit("SIGTERM");
      assert.equal(stops, 1, platform);
      remove();
      assert.equal(proc.listenerCount("SIGTERM") + proc.listenerCount("SIGINT"), 0, platform);
    }
    assert.deepEqual(stopSignals("win32"), ["SIGTERM", "SIGINT", "SIGBREAK"]);
    assert.deepEqual(stopSignals("linux"), ["SIGTERM", "SIGINT"]);
  });

  test("the real process: SIGINT stops and the listener is removed", { skip: process.platform === "win32" ? "POSIX signals" : false }, async () => {
    const before = process.listenerCount("SIGINT");
    let stopped!: () => void;
    const stopping = new Promise<void>((resolve) => (stopped = resolve));
    const remove = installStopHandlers(() => stopped());
    assert.equal(process.listenerCount("SIGINT"), before + 1);
    // A signal listener does not keep the event loop alive: a timer does until the signal arrives.
    const keep = setTimeout(() => {}, 10_000);
    process.kill(process.pid, "SIGINT");
    await stopping;
    clearTimeout(keep);
    remove();
    assert.equal(process.listenerCount("SIGINT"), before);
  });
});

describe("childStdio", () => {
  test("keeps a child's output off standard output", () => {
    assert.deepEqual([...childStdio], ["ignore", 2, 2]);
    // A child that writes to both streams: with childStdio, nothing reaches this process's
    // standard output (the protocol channel of a worker), all of it its standard error.
    const child = spawnSync(
      process.execPath,
      [
        "-e",
        `const { spawnSync } = require("node:child_process");
         spawnSync(process.execPath, ["-e", "process.stdout.write('out'); process.stderr.write('err')"], { stdio: ${JSON.stringify(childStdio)} });`,
      ],
      { encoding: "utf8" },
    );
    assert.equal(child.status, 0, child.stderr);
    assert.equal(child.stdout, "");
    assert.equal(child.stderr, "outerr");
  });
});
