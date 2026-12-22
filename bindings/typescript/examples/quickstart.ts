// Repair a failing test with the built-in coding loop, approving every write in code.
//
//     cargo build -p reins-runtime                            # in the root of the repository
//     npm ci && npm run build                                 # in bindings/typescript, as the next lines
//     node examples/quickstart.ts                             # offline, with a scripted model
//     ANTHROPIC_API_KEY=... node examples/quickstart.ts MODEL # with a live Anthropic model
//
// The project is a small Rust crate in a temporary directory: add() subtracts, so its test fails.

import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";

import * as reins from "reins";
import * as coding from "reins/coding";
import * as tools from "reins/tools";

async function fixTests(project: string, model: reins.ModelBinding): Promise<void> {
  const effects = tools.grants(tools.editing()); // fs.read, fs.write, exec
  const agent = new reins.Agent({
    model,
    tools: tools.editing(), // read, search, patch, git, run checks
    loop: coding.repair({ maxRepairs: 2 }), // the built-in loop
    verify: coding.requireEvidence("cargo.test"), // the run cannot complete unless this passes
    // Allow everything, but ask this program before a write.
    policy: reins.staticPolicy("allow", { effect: "fs.write", decision: "defer" }),
    grants: effects,
    maxSteps: 24,
  });
  try {
    const workspace = reins.disposable(project, ...effects); // the agent works on a copy
    const run = await agent.start({ goal: "Make the tests pass.", workspace });
    for await (const event of await run.subscribe(0)) {
      if (reins.isEvent(event, "evidence.recorded")) {
        console.log("check:  ", event.evidence.summary);
      } else if (reins.isEvent(event, "approval.requested")) {
        console.log("approve:", event.tool, event.paths);
        await run.resolve(event.id, reins.allow());
      }
    }
    const result = await run.result();
    console.log("result: ", result.status);
    if (result.status === "completed") {
      for (const change of result.diffs) { // empty when nothing had to change
        const diff = await run.verifiedDiff(change);
        await diff.applyTo(project); // only now does your project change
      }
    } else {
      console.log("reason: ", result.error);
    }
  } finally {
    await agent.close();
  }
}

const FILES = {
  "Cargo.toml": '[package]\nname = "calc"\nversion = "0.1.0"\nedition = "2021"\n',
  "Cargo.lock": 'version = 3\n\n[[package]]\nname = "calc"\nversion = "0.1.0"\n',
  ".gitignore": "/target\n",
  "src/lib.rs": `pub fn add(a: i32, b: i32) -> i32 {
    a - b
}

#[test]
fn adds() {
    assert_eq!(add(2, 3), 5);
}
`,
};
const PATCH = `--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,3 +1,3 @@
 pub fn add(a: i32, b: i32) -> i32 {
-    a - b
+    a + b
 }
`;

/** Stands in for a real model: it proposes one patch, then says that it is done. */
function scriptedModel(call: reins.ModelCall): reins.ChatOutput {
  const usage = { input_tokens: 0, output_tokens: 0 };
  if (reins.chatRequest(call).messages.some((message) => message.role === "assistant")) {
    return { text: "add() now adds.", tool_calls: [], stop: "end", usage };
  }
  const patch = { id: "patch_1", name: tools.APPLY_PATCH, args: { patch: PATCH } };
  return { text: "", tool_calls: [patch], stop: "tool_calls", usage };
}

process.env["REINS_RUNTIME"] ??= join(import.meta.dirname, "../../../target/debug/reins-runtime");
const name = process.argv[2];
const model = name ? reins.anthropic(name) : reins.servedModel("scripted", scriptedModel);
const project = mkdtempSync(join(tmpdir(), "calc-"));
try {
  for (const [path, text] of Object.entries(FILES)) {
    mkdirSync(dirname(join(project, path)), { recursive: true });
    writeFileSync(join(project, path), text);
  }
  await fixTests(project, model);
  console.log(`\n${readFileSync(join(project, "src/lib.rs"), "utf8")}`);
} finally {
  rmSync(project, { recursive: true, force: true });
}
