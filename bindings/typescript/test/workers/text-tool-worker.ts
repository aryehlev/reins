// A TypeScript tool worker for the mixed-language tests: it serves the tool text.upper, which
// another language's controller calls (bindings/python/tests/test_mixed.py starts it for a run
// whose controller is a Python worker). With REINS_URL set it is a remote worker instead: it
// connects to that HTTP endpoint (REINS_TOKEN_FILE, REINS_WORKER), prints "ready" once announced,
// and serves the same handler until SIGTERM (the conformance scenario workers-remote-tools).

import { tool } from "../../src/index.ts";
import { serve, serveHTTP } from "../../src/worker.ts";

const upper = tool(
  {
    name: "text.upper",
    description: "Upper-cases a text.",
    input_schema: { type: "object", properties: { text: { type: "string" } }, required: ["text"], additionalProperties: false },
    effects: [],
    idempotent: true,
  },
  async (call, progress) => {
    const text = (call.args as { text: string }).text;
    progress({ characters: text.length });
    const result = text.toUpperCase();
    return {
      value: { text: result, served_by: "typescript" },
      evidence: [{ name: "upper", passed: result === text.toUpperCase(), summary: `${text.length} characters` }],
    };
  },
);

if (process.env["REINS_URL"]) {
  await serveHTTP({ tools: [upper], name: "text-tool-worker", ready: () => process.stdout.write("ready\n") });
} else {
  await serve({ tools: [upper], name: "text-tool-worker" });
}
