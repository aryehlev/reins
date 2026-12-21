// The extensions test worker of the TypeScript worker SDK (conformance/README.md, "The extensions
// test worker"; protocol revision 1.4). The runtime starts it from a run's config.workers; the
// scenarios workers-run-info, workers-controller-capabilities, workers-context-builder and
// workers-artifacts play it.
//
// Its hello result offers model, tool, finish, fail and run_info and the worker capabilities
// provide and artifacts. Every value it returns and every output it finishes with has served_by
// "typescript". It serves:
// - the controllers ext.run-info (declares no capabilities), ext.signals (declares input and
//   signal) and ext.plain (declares input);
// - the tools ext.capture and ext.parity, which put and read artifacts during their calls;
// - the context builder ext.context.

import {
  type Controller,
  type ContextRequest,
  type ContextValue,
  type DecideCall,
  type Decision,
  ReinsError,
  type Tool,
  artifactPut,
  askInput,
  finish,
  tool,
} from "../../src/index.ts";
import { serve } from "../../src/worker.ts";

const SDK = "typescript";

/** The text artifact ext.capture keeps to itself, per run: ext.parity reads it and must be refused. */
const kept = new Map<string, string>();

const runInfo: Controller = {
  description: "Finishes with the run information of its first decide request.",
  decide: (call: DecideCall): Decision => ({ action: finish({ run_info: call.runInfo ?? null, served_by: SDK }) }),
};

/** Asks for input, then finishes with the response's value (and with the signals' inputs when signals). */
function asker(capabilities: string[], signals: boolean): Controller {
  return {
    capabilities,
    decide: (call: DecideCall): Decision => {
      if (call.event.type === "start") return { action: askInput("Steer?") };
      if (call.event.error !== undefined) throw ReinsError.fromObject(call.event.error);
      const output: Record<string, unknown> = {};
      if (signals) output["signals"] = call.signals.map((signal) => signal.input);
      output["value"] = call.event.value ?? null;
      output["served_by"] = SDK;
      return { action: finish(output) };
    },
  };
}

const capture: Tool = tool(
  {
    name: "ext.capture",
    description: "Puts its content as a json artifact and returns its reference.",
    input_schema: { type: "object", properties: { content: { type: "string" } }, required: ["content"] },
    idempotent: true,
  },
  async (call) => {
    const artifacts = call.artifacts!;
    const args = call.args as { content: string };
    const baseline = await artifacts.putValue("json", args.content, "application/json");
    const secret = await artifacts.putValue("text", "not for parity");
    kept.set(call.run, secret.ref);
    let refused = "accepted";
    try {
      await artifacts.put(artifactPut("diff", "--- a\n+++ b\n"));
    } catch (error) {
      refused = error instanceof ReinsError ? error.code : String(error);
    }
    return { value: { ref: baseline.ref, diff_refused: refused, served_by: SDK } };
  },
);

const parity: Tool = tool(
  {
    name: "ext.parity",
    description: "Reads the baseline artifact it is given and the one ext.capture kept.",
    input_schema: { type: "object", properties: { baseline: { type: "string" } }, required: ["baseline"] },
    idempotent: true,
  },
  async (call) => {
    const artifacts = call.artifacts!;
    const args = call.args as { baseline: string };
    const { content } = await artifacts.readAll(args.baseline);
    let secret = "read";
    try {
      await artifacts.read(kept.get(call.run) ?? "missing");
    } catch (error) {
      secret = error instanceof ReinsError ? error.code : String(error);
    }
    return { value: { baseline: JSON.parse(new TextDecoder().decode(content)) as unknown, secret, served_by: SDK } };
  },
);

/** The model action's args with one message of context before the first message. */
function context(request: ContextRequest): ContextValue {
  const text = `Context from ${SDK}.`;
  const messages = Array.isArray(request.args["messages"]) ? request.args["messages"] : [];
  return {
    args: { ...request.args, messages: [{ role: "user", content: text }, ...messages] },
    items: [{ source: "worker", ref: SDK, bytes: new TextEncoder().encode(text).length, selected: true }],
  };
}

await serve({
  name: "ts-extensions",
  controllers: {
    "ext.run-info": runInfo,
    "ext.signals": asker(["input", "signal"], true),
    "ext.plain": asker(["input"], false),
  },
  tools: [capture, parity],
  contextBuilders: { "ext.context": context },
  capabilities: ["model", "tool", "finish", "fail", "run_info"],
});
