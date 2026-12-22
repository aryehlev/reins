// The worker of the package's README ("Run code in a worker"); readme.test.ts has the runtime start it.

import { readFile, readdir } from "node:fs/promises";
import { join } from "node:path";

import { tool } from "../../src/index.ts";
import { serve } from "../../src/worker.ts";

const json = tool(
  { name: "json", description: "Parse every JSON file.", effects: ["fs.read"], idempotent: true },
  async (call) => {
    const root = call.workspace!.root!; // the copy the run works on
    const errors: string[] = [];
    for (const path of await readdir(root, { recursive: true })) {
      if (!path.endsWith(".json")) continue;
      try {
        JSON.parse(await readFile(join(root, path), "utf8"));
      } catch (error) {
        errors.push(`${path}: ${error}`);
      }
    }
    return { value: { errors }, evidence: [{ name: "json", passed: errors.length === 0 }] };
  },
);

await serve({ name: "checks", tools: [json] });
