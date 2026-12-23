// The composition API: the configuration an Agent composes (the plan's sketch, mirrored from the
// Go binding's tests), its errors, and agents against the runtime: a host loop with served
// models, tools and policy, the host's run ID, the capability check, a given client, and the
// SQLite store shared by two agents.

import assert from "node:assert/strict";
import { dirname, join } from "node:path";
import { describe, test } from "node:test";

import {
  Agent,
  type AgentConfig,
  type ChatOutput,
  Client,
  type ModelBinding,
  type ModelCall,
  type PolicyQuery,
  ReinsError,
  SCRIPT_CAPABILITIES,
  type ScriptContext,
  ToolSet,
  anthropic,
  builtinLoop,
  builtinTools,
  disposable,
  finish,
  hostLoop,
  hostPolicy,
  hostTools,
  isCode,
  local,
  memoryStore,
  policyAllow,
  policyDeny,
  replay,
  script,
  servedModel,
  servedPolicy,
  sqliteStore,
  staticPolicy,
  tool,
  userText,
  workerTools,
} from "../src/index.ts";
import * as coding from "../src/coding.ts";
import * as tools from "../src/tools.ts";
import { configWire } from "../src/client.ts";
import { toPlain } from "../src/json.ts";
import { def, validator } from "../src/internal/schema.ts";
import { ALL_CAPABILITIES, WORKER_POLICIES } from "../src/types.ts";
import { servedCapabilities } from "../src/internal/peer.ts";
import { attachFake, connect, needRuntime, noRuntime, op, step, tempDir } from "./helpers.ts";
import { HttpRuntime } from "./http-runtime.ts";

const lint = tool({ name: "lint", description: "Lint.", input_schema: { type: "object" }, effects: ["fs.read", "exec"] }, () => ({
  value: { warnings: 0 },
  evidence: [{ name: "lint", passed: true }],
}));

/** The configuration's wire form, validated against config.schema.json. */
function configJSON(config: AgentConfig | Agent): Record<string, unknown> {
  const agent = config instanceof Agent ? config : new Agent(config);
  const tree = configWire(agent.runConfig());
  const problem = validator().validate(def("config.schema.json", "RunConfig"), tree);
  assert.equal(problem, undefined, `the composed configuration does not validate: ${problem?.message}`);
  return toPlain(tree) as Record<string, unknown>;
}

const finisher = script(async (ctx) => ctx.success({ echoed: (ctx.task as { task?: string }).task ?? null }));

describe("composition", () => {
  test("a workspace takes a relative directory", () => {
    // The runtime may be on another system than this process: only a path that is relative by the
    // rules of both kinds of systems is taken from the current directory.
    const here = process.cwd();
    for (const [root, want] of [
      ["project", join(here, "project")],
      ["path/to/project", join(here, "path", "to", "project")],
      ["../project", join(dirname(here), "project")],
      [".", here],
      ["/srv/project", "/srv/project"],
      ["C:\\project", "C:\\project"],
      ["c:/project", "c:/project"],
      ["\\\\server\\share", "\\\\server\\share"],
      ["\\\\?\\C:\\project", "\\\\?\\C:\\project"],
      ["C:project", "C:project"], // the runtime refuses this and the next two
      ["\\project", "\\project"],
      ["", ""],
    ] as const) {
      assert.deepEqual(disposable(root, "fs.read"), { kind: "disposable", root: want, grants: ["fs.read"] });
      assert.deepEqual(local(root), { kind: "local", root: want });
    }
  });

  test("the composed configuration of the plan's sketch", () => {
    const value = configJSON({
      model: anthropic("model-a"),
      context: coding.repoContext({ maxEntries: 200, rules: ["AGENTS.md"] }),
      tools: tools.combine(tools.editing(), tools.host(lint), tools.builtin(tools.CHECK)),
      loop: coding.repair({ maxRepairs: 2, checks: ["lint"] }),
      verify: coding.requireEvidence("parity"),
      policy: staticPolicy("allow"),
      grants: ["fs.read", "fs.write", "exec"],
      maxSteps: 24,
    });
    const controller = value["controller"] as Record<string, unknown>;
    assert.equal(controller["kind"], "builtin");
    assert.equal(controller["name"], "coding.repair");
    // The loop's own check comes first, then the gate's name: "parity" resolves to the tool
    // check, which the run has, so it becomes a check of the loop (Repair::configure).
    const options = controller["options"] as Record<string, unknown>;
    assert.deepEqual(options["checks"], ["lint", "parity"]);
    assert.equal(options["max_repairs"], 2);
    assert.deepEqual((value["verify"] as { require: string[] }).require, ["parity", "lint"]);
    assert.deepEqual(value["models"], { coder: { provider: "anthropic", model: "model-a" } });
    assert.deepEqual(value["budget"], { max_steps: 24 });
    assert.deepEqual(value["tools"], [
      "workspace.read",
      "workspace.list",
      "workspace.search",
      "workspace.diff",
      "git.status",
      "git.diff",
      "git.log",
      "git.show",
      "check.list",
      "workspace.write",
      "workspace.apply_patch",
      "check",
      "lint",
    ]);
    assert.deepEqual(value["context"], { builder: "coding.repo", options: { repo_context: { max_entries: 200, rules: ["AGENTS.md"] } } });
    assert.deepEqual(value["policy"], { default: "allow" });
    assert.deepEqual(value["grants"], ["fs.read", "fs.write", "exec"]);
    assert.equal(value["version"], 1);
    assert.deepEqual(tools.grants(tools.combine(tools.readOnly(), tools.host(lint))), ["exec", "fs.read"]);
  });

  test("composition errors", () => {
    const cases: [string, AgentConfig, RegExp][] = [
      ["no loop", {} as AgentConfig, /AgentConfig\.loop is empty/],
      ["a check tool the run lacks", { tools: tools.readOnly(), loop: coding.repair({ checks: [coding.checkCall("fmt", "exec.run")] }) }, /the loop uses the tool exec\.run/],
      [
        "an offered tool the run lacks",
        { tools: tools.readOnly(), loop: coding.review({ offerTools: [tools.READ, tools.WRITE] }) },
        /the loop uses the tool workspace\.write/,
      ],
      [
        "a repair option given to the reviewer",
        { tools: tools.readOnly(), loop: coding.review({ maxRepairs: 1 } as coding.ReviewOptions) },
        /max_repairs is not an option of coding\.review/,
      ],
      [
        "a review option given to the loop",
        { tools: tools.readOnly(), loop: coding.repair({ maxCorrections: 1 } as coding.RepairOptions) },
        /max_corrections is not an option of coding\.repair/,
      ],
      ["an unknown option", { loop: coding.repair({ maxRepair: 1 } as coding.RepairOptions) }, /maxRepair is not an option of coding\.repair/],
      [
        "two host tools of one name",
        {
          tools: tools.combine(tools.host(lint), tools.host(tool(lint.spec, () => ({ value: null })))),
          loop: builtinLoop("one-pass"),
        },
        /two different host tools are named "lint"/,
      ],
      [
        "a role bound twice",
        { model: replay("recorded"), models: { coder: replay("other") }, loop: coding.repair() },
        /the model role "coder" is bound by AgentConfig\.model and AgentConfig\.models/,
      ],
      ["a missing host tool", { tools: hostTools(undefined as unknown as typeof lint), loop: builtinLoop("one-pass") }, /a host tool is missing/],
    ];
    for (const [name, config, want] of cases) {
      assert.throws(() => new Agent(config).runConfig(), want, name);
      // Composition errors are validation_failed in every binding.
      assert.throws(() => new Agent(config).runConfig(), (error) => isCode(error, "validation_failed"), name);
    }
    // The same host tool given twice is one tool.
    const set = tools.combine(tools.host(lint), tools.host(lint));
    assert.equal(set.error, undefined);
    assert.equal(set.served.length, 1);
    // The reviewer's role defaults to "reviewer"; the loop's to "coder"; modelRole moves both.
    const reviewer = configJSON({ model: replay("recorded"), tools: tools.readOnly(), loop: coding.review({ maxCorrections: 1 }) });
    assert.deepEqual(Object.keys(reviewer["models"] as object), ["reviewer"]);
    const moved = configJSON({ model: replay("recorded"), loop: coding.repair({ modelRole: "editor" }) });
    assert.deepEqual(moved["models"], { editor: { provider: "recorded" } });
    assert.deepEqual((moved["controller"] as { options: unknown }).options, { model: "editor" });
  });

  test("checks alone, and a gate name that becomes a check", () => {
    // Checks without any other option (the Go binding's coding.Repair panics on this; see the report).
    const only = configJSON({ tools: tools.editing(), loop: coding.repair({ checks: ["check"] }) });
    assert.deepEqual(only["controller"], { kind: "builtin", name: "coding.repair", options: { checks: ["check"] } });
    assert.deepEqual(only["verify"], { require: ["check"] });
    const gate = configJSON({ tools: tools.editing(), loop: coding.repair(), verify: coding.requireEvidence("tests") });
    assert.deepEqual((gate["controller"] as { options: unknown }).options, { checks: ["tests"] });
    // A name whose own tool is in the run calls that tool; an explicit call keeps its arguments.
    const named = configJSON({
      tools: tools.combine(tools.editing(), tools.host(lint)),
      loop: coding.repair({ checks: ["lint", coding.checkCall("fmt", tools.CHECK, { name: "fmt" })], baseline: false }),
    });
    assert.deepEqual((named["controller"] as { options: unknown }).options, {
      baseline: false,
      checks: ["lint", { evidence: "fmt", tool: "check", args: { name: "fmt" } }],
    });
    assert.deepEqual(named["verify"], { require: ["lint", "fmt"] });
    // Without the tool check, a gate name that has no tool stays a gate name only.
    const plain = configJSON({ tools: tools.readOnly(), loop: coding.repair(), verify: coding.requireEvidence("tests") });
    assert.deepEqual(plain["controller"], { kind: "builtin", name: "coding.repair" });
    assert.deepEqual(plain["verify"], { require: ["tests"] });
    // Every option reaches the wire under its schema name.
    const all = configJSON({
      tools: tools.editing(),
      loop: coding.repair({
        system: "s",
        instructions: "i",
        offerTools: [tools.READ],
        maxTurns: 3,
        maxToolResultBytes: 100,
        maxHistoryBytes: 1000,
        maxTokens: 64,
        modelOptions: { anthropic: { temperature: 0 } },
        maxRepairs: 1,
        baseline: true,
        maxDenials: 2,
      }),
    });
    assert.deepEqual((all["controller"] as { options: unknown }).options, {
      system: "s",
      instructions: "i",
      tools: ["workspace.read"],
      max_turns: 3,
      max_tool_result_bytes: 100,
      max_history_bytes: 1000,
      max_tokens: 64,
      model_options: { anthropic: { temperature: 0 } },
      max_repairs: 1,
      baseline: true,
      max_denials: 2,
    });
    const review = configJSON({ tools: tools.readOnly(), loop: coding.review({ allowEffects: ["exec"], maxCorrections: 0 }) });
    assert.deepEqual((review["controller"] as { options: unknown }).options, { allow_effects: ["exec"], max_corrections: 0 });
    assert.deepEqual(coding.repoContext(), { builder: "coding.repo" });
    assert.deepEqual(coding.repoContext({ maxMapBytes: 10, maxRuleBytes: 20 }).options, { repo_context: { max_map_bytes: 10, max_rule_bytes: 20 } });
  });

  test("tool sets, the built-in tools and loops", () => {
    assert.deepEqual(tools.builtins(), [...tools.builtins()].sort());
    assert.equal(tools.builtins().length, 19);
    // workspace.discard (protocol revision 1.4) writes: a set with it grants fs.write.
    assert.ok(tools.DISCARD === "workspace.discard" && tools.isBuiltin(tools.DISCARD));
    assert.deepEqual(tools.grants(tools.builtin(tools.FORK, tools.DISCARD)), ["fs.read", "fs.write"]);
    // The language server tools run programs, and exist only when the settings name a server: a set
    // that is used without knowing the settings must not hold them, or the runtime refuses the run.
    const code = [tools.CODE_DEFINITION, tools.CODE_DIAGNOSTICS, tools.CODE_REFERENCES, tools.CODE_SYMBOLS];
    assert.deepEqual(tools.builtins().filter((name) => name.startsWith("code.")), code);
    assert.deepEqual(tools.grants(tools.builtin(...code)), ["exec", "fs.read"]);
    assert.ok(!code.some((name) => tools.editing().has(name)));
    assert.ok(tools.isBuiltin(tools.EXEC_RUN) && !tools.isBuiltin("lint"));
    assert.deepEqual(tools.effects(tools.EXEC_RUN), ["fs.read", "fs.write", "exec"]);
    assert.deepEqual(tools.effects("lint"), []);
    const worker = { command: ["/bin/true"] };
    const set = tools.combine(builtinTools("a", "b"), workerTools("w", worker, "b", "c"), hostTools(lint));
    assert.deepEqual(set.names, ["a", "b", "c", "lint"]);
    assert.deepEqual(set.workers, { w: worker });
    assert.ok(set.has("c") && !set.has("d"));
    assert.ok(set instanceof ToolSet);
    // A set cannot be changed through what it returns.
    set.names.push("x");
    assert.equal(set.has("x"), false);
    const value = configJSON({ tools: set, loop: hostLoop("finisher", finisher), workers: { extra: { command: ["/bin/false"] } } });
    assert.deepEqual(value["controller"], { kind: "host", name: "finisher" });
    assert.deepEqual(Object.keys(value["workers"] as object).sort(), ["extra", "w"]);
    assert.deepEqual(new Agent({ loop: builtinLoop("one-pass", { x: 1 }) }).runConfig().controller, { kind: "builtin", name: "one-pass", options: { x: 1 } });
    assert.deepEqual(memoryStore(), { spec: "memory" });
    assert.deepEqual(sqliteStore("/tmp/x.db"), { spec: "sqlite:/tmp/x.db" });
  });
});

describe("agents with the runtime", { skip: noRuntime }, () => {
  test("a host loop with a served model, tool and policy; the host's run ID", async (t) => {
    const modelCalls: ModelCall[] = [];
    const queries: PolicyQuery[] = [];
    const controller = script(async (ctx) => {
      const reply = (await ctx.model("coder", { messages: [userText("hi")], max_tokens: 8 })) as unknown as ChatOutput;
      const linted = await ctx.tool("lint", {});
      return ctx.success({ text: reply.text, lint: linted.value });
    });
    const agent = new Agent({
      runtime: { runtime: needRuntime(), log: (message) => t.diagnostic(message) },
      model: servedModel("local", (call: ModelCall): ChatOutput => {
        modelCalls.push(call);
        return { text: "hello", tool_calls: [], stop: "end", usage: { input_tokens: 1, output_tokens: 1 } };
      }),
      tools: tools.host(lint),
      loop: hostLoop("scripted", controller),
      policy: servedPolicy("gate", (query) => {
        queries.push(query);
        return policyAllow("fine");
      }),
      grants: tools.grants(tools.host(lint)),
    });
    t.after(() => agent.close());
    const workspace = { workspace: disposable(tempDir(t, "reins-ts-agent-"), "fs.read", "exec") };
    const run = await agent.start({ goal: "go", ...workspace }, { run: "chosen-1", ...step() });
    assert.equal(run.id, "chosen-1");
    const result = await run.wait(step());
    assert.equal(result.status, "completed", JSON.stringify(result));
    assert.deepEqual(result.output, { text: "hello", lint: { warnings: 0 } });
    assert.deepEqual(modelCalls.map((call) => [call.provider, call.role]), [["local", "coder"]]);
    assert.deepEqual(queries.map((query) => query.tool), ["lint"]);
    // The same ID again is run_exists and starts nothing.
    await assert.rejects(agent.start({ goal: "go", ...workspace }, { run: "chosen-1", ...step() }), (error) => {
      return isCode(error, "conflict") && (error as ReinsError).data?.["reason"] === "run_exists";
    });
    const other = await agent.start({ goal: "go", ...workspace }, step());
    assert.ok(other.id !== "" && other.id !== "chosen-1");
    // The script negotiated what it handles and the runtime offers (run_info once the runtime
    // lists it, revision 1.4): a signal is refused.
    const client = await agent.connect();
    const offered = client.hello.capabilities;
    assert.deepEqual(
      client.capabilities,
      ALL_CAPABILITIES.filter((name) => SCRIPT_CAPABILITIES.includes(name) && offered.includes(name)),
    );
    assert.ok(!client.capabilities.includes("signal"));
    await assert.rejects(run.signal({ stop: true }, step()), (error) => isCode(error, "unsupported_capability"));
    const again = await agent.run("chosen-1");
    assert.equal(again.client, client);
    assert.equal((await again.result(step())).status, "completed");
    // Closing the agent closes its connection; the next use starts another runtime.
    await agent.close();
    assert.ok(client.error !== undefined);
    const fresh = await agent.connect();
    assert.notEqual(fresh, client);
    await assert.rejects(fresh.result("chosen-1", step()), (error) => isCode(error, "not_found"));
  });

  test("an agent refuses a connection that negotiated more than its script handles", async () => {
    const agent = new Agent({
      runtime: { runtime: needRuntime(), capabilities: ALL_CAPABILITIES },
      loop: hostLoop("scripted", finisher),
    });
    await assert.rejects(agent.connect(), (error) =>
      isCode(error, "validation_failed") && /the connection negotiated \[.*"signal".*\], which the controller "scripted" does not handle/.test(String(error)),
    );
    await agent.close();
  });

  test("a given client must serve what the configuration needs, and the agent does not close it", async (t) => {
    // Without the host capability provide the client cannot serve more: what is missing is refused.
    const { client: fixed } = await connect(t, { controllers: { finisher }, capabilities: [...servedCapabilities([finisher]), WORKER_POLICIES] });
    assert.equal(fixed.canServe, false);
    await assert.rejects(new Agent({ client: fixed, loop: hostLoop("missing", finisher) }).start({ goal: "x" }), /\(controller missing\) and cannot provide it/);
    await assert.rejects(new Agent({ client: fixed, loop: hostLoop("missing", finisher) }).start({ goal: "x" }), (error) =>
      isCode(error, "validation_failed"),
    );
    await assert.rejects(
      new Agent({ client: fixed, model: servedModel("m", () => null), tools: tools.host(lint), loop: hostLoop("finisher", finisher) }).start({ goal: "x" }),
      /\(model m, tool lint\)/,
    );
    assert.equal(fixed.serves("controller", "missing"), false);
    const { client } = await connect(t, { controllers: { finisher } });
    await assert.rejects(new Agent({ client, store: memoryStore(), loop: builtinLoop("one-pass") }).start({ goal: "x" }), /AgentConfig\.store/);
    await assert.rejects(new Agent({ client, store: memoryStore(), loop: builtinLoop("one-pass") }).start({ goal: "x" }), (error) =>
      isCode(error, "validation_failed"),
    );
    const agent = new Agent({ client, loop: hostLoop("finisher", finisher) });
    const run = await agent.start({ goal: "echo" }, step());
    assert.deepEqual((await run.wait(step())).output, { echoed: "echo" });
    await agent.close();
    assert.equal(client.error, undefined, "the agent closed a client it did not open");
    // A host loop over a plain controller function declares nothing: nothing is refused.
    const plain = new Agent({ client, loop: hostLoop("plain", { decide: () => ({ action: finish("plain") }) }) });
    assert.equal((await plain.connect()).error, undefined);
  });

  test("an agent on a shared client serves what is missing by provide (revision 1.4)", async (t) => {
    const { client, tracer } = await connect(t, { controllers: { finisher } });
    assert.equal(client.canServe, true);
    const agent = new Agent({ client, loop: hostLoop("missing", finisher) });
    const run = await agent.start({ goal: "served later" }, step());
    assert.deepEqual((await run.wait(step())).output, { echoed: "served later" });
    assert.equal(client.serves("controller", "missing"), true);
    const provides = tracer.sent('"op":"provide"').map((line) => (JSON.parse(line.slice(5)) as { params: unknown }).params);
    // The handshake provided finisher's capabilities; the agent then provided the missing controller with its own.
    assert.equal(provides.length, 2);
    assert.deepEqual(provides[1], { provides: { controllers: [{ name: "missing", capabilities: finisher.capabilities }] } });
    assert.deepEqual(client.controllerCapabilities("missing").sort(), [...finisher.capabilities!].sort());
    // A second start serves nothing more.
    await (await agent.start({ goal: "again" }, step())).wait(step());
    assert.equal(tracer.sent('"op":"provide"').length, 2);
    await agent.close();
    assert.equal(client.error, undefined);
  });

  test("an agent refuses a name that the client serves something else under", async (t) => {
    // A name says which implementation decides a run: the runs would get the other agent's. What is made
    // alike from one function is the same.
    const { client } = await connect(t);
    const scripted = (answer: string) => script((ctx) => ctx.success(answer));
    const fixed = (ctx: ScriptContext) => ctx.success("fixed");
    const answer = () => "a";
    const invoke = () => ({ value: null });
    const allow = () => policyAllow();
    const connected = (changes: Partial<AgentConfig> = {}) =>
      new Agent({
        client,
        loop: hostLoop("mine", script(fixed)),
        model: servedModel("m", answer),
        tools: tools.host(tool({ name: "lint", description: "Lint." }, invoke)),
        policy: servedPolicy("gate", allow),
        ...changes,
      }).connect(step());
    await connected();
    await connected(); // made anew from the same functions
    await connected({ loop: hostLoop("yours", scripted("a")) });
    const others: Record<string, Partial<AgentConfig>> = {
      'controller named "yours"': { loop: hostLoop("yours", scripted("b")) },
      'model named "m"': { model: servedModel("m", () => "b") },
      'tool named "lint"': { tools: tools.host(tool({ name: "lint", description: "Lint." }, () => ({ value: 1 }))) },
      'policy named "gate"': { policy: servedPolicy("gate", () => policyDeny()) },
    };
    for (const [item, changes] of Object.entries(others)) {
      await assert.rejects(connected(changes), (error) => isCode(error, "validation_failed") && String(error).includes(`serves another ${item}`), item);
    }
  });

  test("agents on a shared client wait for its provide", async (t) => {
    // Until the runtime took the provide of the first agent, the second starts nothing, because the
    // runtime would refuse its run; and a provide that failed is sent again.
    const { client, fake } = await attachFake(t, {}, ["model", "tool", "finish", "fail", "signal", "emit", "provide"]);
    const start = () => new Agent({ client, loop: hostLoop("missing", finisher) }).start({ goal: "x" }, step());
    const refuse = (request: Record<string, unknown>, code: string) =>
      fake.send({ v: 1, id: request["id"], error: { code, message: "no" } });
    const first = assert.rejects(start(), (error: unknown) => isCode(error, "internal"));
    const request = await fake.await(op("provide"));
    const second = assert.rejects(start(), (error: unknown) => isCode(error, "conflict"));
    await new Promise((resolve) => setTimeout(resolve, 100));
    assert.equal(fake.received.at(-1), request, "the second agent did not wait");
    refuse(request, "internal");
    await first;
    const again = await fake.await(op("provide"), fake.received.indexOf(request) + 1);
    const kinds = { tools: [], models: [], policies: [], context_builders: [], observers: [] };
    fake.send({ v: 1, id: again["id"], result: { provides: { controllers: ["missing"], ...kinds } } });
    refuse(await fake.await(op("start")), "conflict");
    await second;
  });

  test("an agent serves the models of its fallbacks", async (t) => {
    // A model that only a fallback names is served like a primary one, and two different models of
    // one name are refused wherever they are bound.
    const down = servedModel("down", () => {
      throw new ReinsError("model_failed", "down");
    });
    const backup = servedModel("backup", (call: ModelCall) => ({ text: `answered by ${call.provider}`, tool_calls: [], stop: "end" }));
    down.fallback = [backup];
    const start = async (models?: Record<string, ModelBinding>) => {
      const agent = new Agent({
        runtime: { runtime: needRuntime(), log: (message) => t.diagnostic(message) },
        model: down,
        models,
        loop: builtinLoop("one-pass"),
      });
      try {
        return await (await agent.start({ goal: "x" }, step())).wait(step());
      } finally {
        await agent.close();
      }
    };
    // The same model as the binding of another role is one model.
    for (const models of [undefined, { critic: backup }]) {
      const result = await start(models);
      assert.equal(result.status, "completed", JSON.stringify(result));
      assert.match(JSON.stringify(result.output), /answered by backup/);
    }
    const other = servedModel("backup", () => {
      throw new Error("another model");
    });
    for (const critic of [other, { ...replay("recorded"), fallback: [other] }]) {
      await assert.rejects(start({ critic }), (error) =>
        isCode(error, "validation_failed") && /two different served models are named "backup"/.test(String(error)),
      );
    }
  });

  test("an agent takes a controller that leaves out the base capabilities", async (t) => {
    // The base capabilities always apply (section 3.2): a controller need not declare them, and only
    // an optional one that it leaves out is a reason to refuse a connection.
    const { client } = await connect(t);
    const declaring = (...capabilities: string[]) => ({ decide: () => ({ action: finish("done") }), capabilities });
    for (const [name, controller] of Object.entries({ base: declaring(), signal: declaring("signal") })) {
      for (const config of [{ runtime: { runtime: needRuntime() } }, { client }]) {
        const agent = new Agent({ ...config, loop: hostLoop(name, controller) });
        t.after(() => agent.close());
        const result = await (await agent.start({ goal: "x" }, step())).wait(step());
        assert.equal(result.status, "completed", JSON.stringify(result));
      }
    }
    // Without provide the connection's set governs the controller.
    const agent = new Agent({ runtime: { runtime: needRuntime(), capabilities: ["signal", "emit"] }, loop: hostLoop("finisher", declaring("signal")) });
    await assert.rejects(agent.connect(step()), (error) => isCode(error, "validation_failed") && /negotiated \["emit"\],/.test(String(error)));
  });

  test("over HTTP an agent needs a client with a worker name to serve something", async (t) => {
    const principals = [{ name: "host", host: true, workers: ["ts-host"] }];
    const server = new HttpRuntime({ runtime: needRuntime(), dir: tempDir(t, "reins-ts-agent-http-"), principals });
    t.after(() => server.close());
    await server.start();
    const client = await Client.connectHTTP(server.endpoint, server.tokens.get("host")!, step());
    t.after(() => client.close());
    const agent = new Agent({ client, model: servedModel("m", () => null), tools: tools.host(lint), loop: hostLoop("finisher", finisher) });
    await assert.rejects(agent.start({ goal: "x" }, step()), (error) => {
      assert.ok(isCode(error, "validation_failed"));
      assert.match(String(error), /\(controller finisher, model m, tool lint\).*the option worker of Client\.connectHTTP/);
      assert.doesNotMatch(String(error), /capability provide/);
      return true;
    });
  });

  test("an agent serves its policy over HTTP", async (t) => {
    // Over HTTP a host serves nothing itself: start names the policy that the client serves, like the
    // controller, as its remote worker's. A policy that the client does not serve stays the host's, and
    // is refused.
    const dir = tempDir(t, "reins-ts-agent-http-");
    const server = new HttpRuntime({ runtime: needRuntime(), dir: join(dir, "http"), principals: [{ name: "host", host: true, workers: ["ts-host"] }] });
    t.after(() => server.close());
    await server.start();
    const client = await Client.connectHTTP(server.endpoint, server.tokens.get("host")!, { worker: "ts-host", ...step() });
    t.after(() => client.close());
    const asked: string[] = [];
    const erase = tool({ name: "erase", description: "Erase.", input_schema: { type: "object" }, effects: [] }, () => assert.fail("a denied tool ran"));
    const toolSet = tools.host(lint, erase);
    const config: AgentConfig = {
      client,
      tools: toolSet,
      loop: hostLoop(
        "both",
        script(async (ctx) => {
          await ctx.tool("lint", {});
          const denied = await ctx.tool("erase", {}).catch((error: unknown) => error);
          return ctx.success(isCode(denied, "denied"));
        }),
      ),
      policy: servedPolicy("gate", (query) => {
        asked.push(query.tool);
        return query.tool === "lint" ? policyAllow("fine") : policyDeny("only lint");
      }),
      grants: tools.grants(toolSet),
    };
    const run = await new Agent(config).start({ workspace: disposable(dir, "fs.read", "exec") }, step());
    const result = await run.wait(step());
    assert.equal(result.status, "completed", JSON.stringify(result));
    assert.equal(result.output, true);
    assert.deepEqual(asked, ["lint", "erase"]);
    await assert.rejects(new Agent({ ...config, policy: hostPolicy("elsewhere") }).start({}, step()), (error) =>
      isCode(error, "validation_failed") && (error as ReinsError).data?.["path"] === "/config/policy/kind",
    );
  });

  test("two agents share runs through a SQLite store", async (t) => {
    const path = join(tempDir(t, "reins-ts-store-"), "runs.db");
    const config = (): AgentConfig => ({
      runtime: { runtime: needRuntime(), log: (message) => t.diagnostic(message) },
      store: sqliteStore(path),
      model: servedModel("fixed", () => ({ text: "done", tool_calls: [], stop: "end", usage: { input_tokens: 1, output_tokens: 1 } })),
      loop: builtinLoop("one-pass"),
    });
    const first = new Agent(config());
    const run = await first.start({ goal: "x" }, { run: "stored-1", ...step() });
    const result = await run.wait(step());
    assert.equal(result.status, "completed", JSON.stringify(result));
    await first.close();
    const second = new Agent(config());
    t.after(() => second.close());
    const again = await second.run("stored-1", step());
    const stored = await again.result(step());
    assert.equal(stored.status, "completed");
    assert.deepEqual(stored.output, result.output);
    const events = await again.events(0, { limit: 1000, ...step() });
    assert.ok(events.events.some((event) => event.type === "run.completed"));
    // runtime.store and store must agree.
    const clash = new Agent({ ...config(), runtime: { runtime: needRuntime(), store: "memory" } });
    await assert.rejects(clash.connect(), /AgentConfig\.store .* and AgentConfig\.runtime\.store .* disagree/);
  });
});
