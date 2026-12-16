// A TypeScript tool worker for the mixed-language tests: it serves the tool text.upper, which
// another language's controller calls (bindings/python/tests/test_mixed.py starts it for a run
// whose controller is a Python worker).

import { tool } from "../../src/index.ts";
import { serve } from "../../src/worker.ts";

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

await serve({ tools: [upper], name: "text-tool-worker" });
