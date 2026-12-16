// A worker for adversarial.test.ts: tools that return or stream what cannot be sent, throw what
// cannot be described, return evidence that would not validate, and ignore their cancellation.
// Standard error tells the test what the handlers saw.

import { MAX_LINE } from "../../src/json.ts";
import { type Tool, tool } from "../../src/index.ts";
import { serve } from "../../src/worker.ts";

const plain = (name: string, invoke: Parameters<typeof tool>[1]): Tool => tool({ name, description: `The ${name} tool.` }, invoke);

const tools = [
  plain("echo", (call) => ({ value: call.args })),
  plain("huge", () => ({ value: "x".repeat(MAX_LINE) })),
  plain("surrogate", () => ({ value: { text: "\ud83d" } })),
  plain("spam", (_call, progress) => {
    progress("x".repeat(MAX_LINE));
    progress({ text: "\ud83d" });
    progress({ ok: true });
    return { value: { done: true } };
  }),
  // Neither has a string form: before the fix the worker died of an unhandled rejection.
  plain("opaque", () => {
    throw Object.create(null);
  }),
  plain("hostile", () => {
    const trap = () => {
      throw new Error("a trap of the thrown proxy");
    };
    throw new Proxy({}, { get: trap, getPrototypeOf: trap, ownKeys: trap, getOwnPropertyDescriptor: trap });
  }),
  plain("evidence", () => ({ value: 1, evidence: [{ name: "e", passed: "yes" }] }) as never),
  plain("stubborn", (call) => {
    call.signal.addEventListener("abort", () => {
      process.stderr.write(`stubborn ${call.id} ignored its ${(call.signal.reason as Error).name}\n`);
    });
    return new Promise(() => undefined);
  }),
];

await serve({ name: "adversarial-worker", tools, graceMs: 1000 });
