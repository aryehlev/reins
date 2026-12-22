// The remote worker of docs/reference/typescript.md: it serves the tool lint to the runtime whose
// endpoint, token file and worker name the environment gives (REINS_URL, REINS_TOKEN_FILE,
// REINS_WORKER), until it gets a signal to stop.

import { serveHTTP } from "../../src/worker.ts";
import { lint } from "../reference-examples.ts";

await serveHTTP({ name: "checks", tools: [lint] });
