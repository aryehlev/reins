// A policy worker for test/worker-policies-runtime.test.ts, served with "reins/worker" (protocol
// sections 7.8, 9 and 11.6, revision 1.4). It serves two policies:
//
//   - review denies erase, defers ask to a person and allows anything else;
//   - slow never answers: it waits for its query's signal, which aborts when the runtime cancels
//     the query (over HTTP: refuses the renewal of its lease) or the query's deadline passes, and
//     records which of the two came first, by the query's deadline.
//
// The first argument is a directory: each policy appends the tool of each query to <policy>.log,
// and slow writes slow.ended ("cancelled" or "deadline") when it stops waiting.
//
// The runtime starts it from a run's config.workers. With REINS_URL set it is a remote worker
// instead (serveHTTP): it announces itself as REINS_WORKER with the token in REINS_TOKEN_FILE,
// prints "ready" once the runtime took both of its announcements, and serves until SIGTERM.

import { appendFileSync } from "node:fs";
import { join } from "node:path";

import { type PolicyDecision, type PolicyQuery, policyAllow, policyDefer, policyDeny } from "../../src/index.ts";
import { serve, serveHTTP } from "../../src/worker.ts";

const dir = process.argv[2] ?? ".";

function record(name: string, line: string): void {
  appendFileSync(join(dir, name), line + "\n");
}

function review(query: PolicyQuery): PolicyDecision {
  record("review.log", query.tool);
  if (query.tool === "erase") return policyDeny("erasing needs a person");
  if (query.tool === "ask") return policyDefer("a person decides");
  return policyAllow("reviewed");
}

async function slow(query: PolicyQuery): Promise<PolicyDecision> {
  record("slow.log", query.tool);
  await new Promise<void>((resolve) => {
    if (query.signal.aborted) resolve();
    else query.signal.addEventListener("abort", () => resolve(), { once: true });
  });
  record("slow.ended", query.deadline !== undefined && Date.now() < query.deadline ? "cancelled" : "deadline");
  throw new Error("the slow policy never answers");
}

const policies = { review, slow };

if (process.env["REINS_URL"]) {
  await serveHTTP({ policies, name: "ts-policies", ready: () => process.stdout.write("ready\n") });
} else {
  await serve({ policies, name: "ts-policies" });
}
