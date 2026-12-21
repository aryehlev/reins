// Types and codecs of revision 1.4, phase 4: run information, provide, context builders and
// observers, artifacts created during a call, structured output and media content, and the
// retry_after_ms helpers of phase 2. The helpers build what the protocol's valid fixtures hold;
// the served handlers and provide are checked against a fake runtime (the wire as the schemas
// define it); the lease steps of the artifact API against the HTTP fixtures. The TypeScript port of
// bindings/python/tests/test_extensions.py.

import assert from "node:assert/strict";
import { readFileSync, readdirSync } from "node:fs";
import { join } from "node:path";
import { describe, test } from "node:test";

import {
  ALL_CAPABILITIES,
  ArtifactKind,
  ChatFeature,
  type ContextRequest,
  type ContextValue,
  DOCUMENT_MEDIA_TYPES,
  HOST_CAPABILITIES,
  IMAGE_MEDIA_TYPES,
  MAX_RETRY_AFTER_MS,
  type ObserverBatch,
  type Provision,
  ReinsError,
  type RunInfo,
  type Withdrawal,
  artifactData,
  artifactPut,
  artifactSource,
  base64Source,
  contextChat,
  imageFromBytes,
  isRunOwned,
  leaseArtifactPut,
  leaseArtifactRead,
  mediaBytes,
  provideParams,
  retryAfterMs,
  runInfoFeatures,
  runInfoHasTool,
  runInfoSupports,
  runInfoTool,
  runInfoToolNames,
  runInfoVerifyRequire,
  textSource,
  toolResultParts,
  userBlocks,
} from "../src/index.ts";
import { type Tree, type TreeObject, parseTree, stringify, toPlain, toTree } from "../src/json.ts";
import { def, validator } from "../src/internal/schema.ts";
import { attachFake, op } from "./helpers.ts";
import { haveProtocol, protocolDir } from "./paths.ts";

const skip = haveProtocol ? false : "the protocol directory is not next to the package";
const FIXTURES = join(protocolDir, "fixtures");

function fixture(kind: string, name: string): any {
  return toPlain(parseTree(readFileSync(join(FIXTURES, "valid", kind, name), "utf8")).value);
}

function plain(value: unknown): any {
  return JSON.parse(stringify(value));
}

function valid(file: string, definition: string, value: unknown): void {
  const problem = validator().validate(def(file, definition), toTree(value));
  assert.equal(problem, undefined, problem === undefined ? "" : `${problem.path}: ${problem.message}`);
}

function rejectsWith(code: string, path?: string): (error: unknown) => boolean {
  return (error: unknown) => {
    assert.ok(error instanceof ReinsError, String(error));
    assert.equal(error.code, code, error.message);
    if (path !== undefined) assert.equal(error.data?.["path"], path, error.message);
    return true;
  };
}

describe("the fixtures of revision 1.4", { skip }, () => {
  const definitions: [string, string, string][] = [
    ["controller.schema.json", "RunInfo", "controller/RunInfo"],
    ["common.schema.json", "ProvidedController", "common/ProvidedController"],
    ["common.schema.json", "ProvidedModel", "common/ProvidedModel"],
    ["common.schema.json", "ArtifactPut", "common/ArtifactPut"],
    ["adapter.schema.json", "ContextValue", "adapter/ContextValue"],
    ["model.schema.json", "MediaSource", "model/MediaSource"],
    ["model.schema.json", "ImageBlock", "model/ImageBlock"],
    ["model.schema.json", "DocumentBlock", "model/DocumentBlock"],
    ["model.schema.json", "StructuredRequest", "model/StructuredRequest"],
    ["model.schema.json", "ChatRequest", "model/ChatRequest"],
    ["model.schema.json", "ChatOutput", "model/ChatOutput"],
  ];
  for (const [file, definition, kind] of definitions) {
    test(`${kind} keeps its fixtures through the codec`, () => {
      const directory = join(FIXTURES, "valid", kind);
      const names = readdirSync(directory).filter((name) => name.endsWith(".json"));
      assert.ok(names.length > 0, kind);
      for (const name of names) {
        const text = readFileSync(join(directory, name), "utf8");
        const tree = parseTree(text).value;
        // What a binding reads it writes back unchanged, numbers and member order kept.
        assert.deepEqual(parseTree(stringify(tree)).value, tree, name);
        valid(file, definition, toPlain(tree));
      }
    });
  }

  test("the media helpers build the fixtures", () => {
    assert.deepEqual(base64Source("image/jpeg", mediaBytes(fixture("model/MediaSource", "base64.json"))), fixture("model/MediaSource", "base64.json"));
    assert.deepEqual(textSource("plain words"), fixture("model/MediaSource", "text.json"));
    assert.deepEqual(artifactSource("art_12"), fixture("model/MediaSource", "artifact.json"));
    assert.deepEqual(plain({ type: "image", source: artifactSource("binary_0a1b2c3d4e5f6071", "port.lexer") }), fixture("model/ImageBlock", "artifact-source.json"));
    const webp = fixture("model/ImageBlock", "base64-webp.json");
    assert.deepEqual(imageFromBytes("image/webp", mediaBytes(webp.source)), webp);
    assert.deepEqual(new TextDecoder().decode(mediaBytes(textSource("é"))), "é");
    assert.throws(() => mediaBytes(artifactSource("art_1")), TypeError);
    const message = userBlocks({ type: "text", text: "What does it show?" }, imageFromBytes("image/png", new Uint8Array([137, 80, 78, 71])));
    valid("model.schema.json", "Message", message);
    const result = toolResultParts("call_1", [{ type: "text", text: "rendered" }, imageFromBytes("image/png", new Uint8Array([1]))]);
    valid("model.schema.json", "ContentBlock", result);
    assert.throws(() => toolResultParts("call_1", [{ type: "document", source: textSource("x") } as never]), TypeError);
    assert.deepEqual([...IMAGE_MEDIA_TYPES], ["image/png", "image/jpeg", "image/gif", "image/webp"]);
    assert.deepEqual([...DOCUMENT_MEDIA_TYPES], ["application/pdf", "text/plain"]);
  });

  test("a structured value keeps absent, null and false apart", () => {
    const output = fixture("model/ChatOutput", "structured.json");
    assert.ok(Object.hasOwn(output, "structured"));
    const text = fixture("model/ChatOutput", "text-end.json");
    assert.ok(!Object.hasOwn(text, "structured"));
    for (const value of [false, 0, null]) {
      const decoded = toPlain(parseTree(stringify({ ...text, structured: value })).value) as Record<string, unknown>;
      assert.ok(Object.hasOwn(decoded, "structured"));
      assert.equal(decoded["structured"], value);
    }
  });
});

describe("run information", { skip }, () => {
  test("answers questions about the run", () => {
    const info = fixture("controller/RunInfo", "full.json") as RunInfo;
    assert.deepEqual(runInfoToolNames(info), ["workspace.read", "parity"]);
    assert.equal(runInfoTool(info, "parity")?.isolation, "process");
    assert.ok(runInfoHasTool(info, "workspace.read") && !runInfoHasTool(info, "workspace.discard"));
    assert.deepEqual(runInfoFeatures(info, "coder"), ["structured", "image"]);
    assert.deepEqual(runInfoFeatures(info, "reviewer"), []);
    assert.equal(runInfoFeatures(info, "other"), undefined);
    assert.ok(runInfoSupports(info, "coder", ChatFeature.Image) && !runInfoSupports(info, "reviewer", ChatFeature.Structured));
    assert.deepEqual(runInfoVerifyRequire(info), ["parity"]);
    const minimal = fixture("controller/RunInfo", "minimal.json") as RunInfo;
    assert.deepEqual(runInfoVerifyRequire(minimal), []);
    // Without run information every answer is empty.
    assert.deepEqual([runInfoToolNames(undefined), runInfoHasTool(undefined, "x"), runInfoFeatures(undefined, "coder"), runInfoVerifyRequire(undefined)], [
      [],
      false,
      undefined,
      [],
    ]);
  });
});

describe("provide", { skip }, () => {
  test("params match the fixtures", () => {
    for (const name of ["add-and-withdraw.json", "context-builder.json", "withdraw-only.json"]) {
      const params = fixture("host/ProvideRequest", name).params;
      assert.deepEqual(provideParams(params.provides, params.withdraw), params, name);
    }
  });

  test("params keep an empty capability list and drop empty kinds", () => {
    const params = provideParams({ controllers: [{ name: "plain", capabilities: [] }], tools: [], observers: [] }, { tools: ["a", "a", "b"], models: [] });
    assert.deepEqual(params, { provides: { controllers: [{ name: "plain", capabilities: [] }] }, withdraw: { tools: ["a", "b"] } });
    valid("host.schema.json", "ProvideParams", params);
    const nothing: [Provision | undefined, Withdrawal | undefined][] = [
      [undefined, undefined],
      [{}, {}],
      [{ tools: [] }, { models: [] }],
    ];
    for (const [provision, withdrawal] of nothing) {
      assert.throws(() => provideParams(provision, withdrawal), rejectsWith("invalid_message", "/params"));
    }
  });

  test("the provision of served handlers", async (t) => {
    const declares = (capabilities?: string[]) => ({
      description: "declares",
      ...(capabilities === undefined ? {} : { capabilities }),
      decide: async () => ({ state: {}, action: { type: "finish" as const, output: null } }),
    });
    const model = (features?: string[]) => ({
      description: "declares",
      ...(features === undefined ? {} : { features }),
      call: async () => ({ text: "", tool_calls: [], stop: "end" as const, usage: { input_tokens: 0, output_tokens: 0 } }),
    });
    const { client } = await attachFake(t, {
      controllers: { b: declares(["signal", "signal", "input"]), a: declares([]), plain: declares() },
      models: { vision: model(["image"]), "text-only": model([]), plain: model() },
      contextBuilders: { "repo-map": (request: ContextRequest) => ({ args: request.args, items: [], tokens: 1 }) },
      observers: { audit: { description: "audit", observe: () => {} } },
      capabilities: ["model", "tool", "finish", "fail"],
    });
    const provision = client.provision();
    assert.deepEqual(plain(provision), {
      controllers: [
        { name: "a", description: "declares", capabilities: [] },
        { name: "b", description: "declares", capabilities: ["signal", "input"] },
      ],
      models: [{ name: "vision", description: "declares", features: ["image"] }],
      context_builders: [{ name: "repo-map" }],
      observers: [{ name: "audit", description: "audit" }],
    });
    valid("host.schema.json", "HostProvision", provision);
    assert.ok(client.serves("context_builder", "repo-map") && client.serves("observer", "audit") && !client.serves("observer", "repo-map"));
  });

  test("sends the request and reads the names", async (t) => {
    const { client, fake } = await attachFake(t);
    const params = fixture("host/ProvideRequest", "add-and-withdraw.json").params;
    const asking = client.provide(params.provides, params.withdraw);
    const request = await fake.await(op("provide"));
    assert.deepEqual(request["params"], params);
    const reply = fixture("host/ProvideReply", "names.json");
    fake.send({ ...reply, id: request["id"] });
    assert.deepEqual(plain(await asking), reply.result.provides);
    // An item that does not validate is refused before anything is sent.
    await assert.rejects(client.provide({ controllers: [{ name: "bad name" }] }), (error: unknown) => {
      assert.ok(error instanceof ReinsError && error.code === "invalid_message");
      assert.ok(String(error.data?.["path"]).startsWith("/params/provides/controllers/0"), String(error.data?.["path"]));
      return true;
    });
    await assert.rejects(client.provide(), rejectsWith("invalid_message", "/params"));
    // A reply without provides is not an answer.
    const odd = client.provide(undefined, { tools: ["x"] });
    const second = await fake.await(op("provide"), fake.received.indexOf(request) + 1);
    assert.deepEqual(second["params"], { withdraw: { tools: ["x"] } });
    fake.send({ v: 1, id: second["id"], result: {} });
    await assert.rejects(odd, (error: unknown) => error instanceof ReinsError && error.code === "invalid_message");
    // A refusal of the runtime is the error it sent.
    const refused = client.provide(undefined, { tools: ["y"] });
    const third = await fake.await((message) => message["op"] === "provide" && message["id"] !== request["id"] && message["id"] !== second["id"]);
    fake.send({ v: 1, id: third["id"], error: { code: "unsupported_capability", message: "provide was not negotiated", data: { capability: "provide" } } });
    await assert.rejects(refused, rejectsWith("unsupported_capability"));
    assert.equal(client.hasCapability("provide"), false);
  });
});

function invoke(capability: string, args: unknown, id = "run_1/ctx_1", members: Record<string, unknown> = {}): Record<string, unknown> {
  return { v: 1, id, op: "invoke", run: "run_1", capability, effect: "run_1/3", args, deadline_ms: 10_000, ...members };
}

describe("context builders and observers", { skip }, () => {
  test("a served context builder answers with a checked value", async (t) => {
    const seen: ContextRequest[] = [];
    const repoMap = (request: ContextRequest): ContextValue => {
      seen.push(request);
      if (request.role === "negative") return { args: request.args, items: [], tokens: -1 };
      if (request.role === "not-a-value") return 42 as never;
      const chat = contextChat(request);
      return {
        args: { ...request.args, system: "Files follow." },
        items: [{ source: "file", ref: "lexer.py", bytes: 1840, tokens: 512, selected: true }],
        tokens: chat.messages.length + 600,
      };
    };
    const { fake } = await attachFake(t, {
      contextBuilders: { "repo-map": repoMap, plain: { assemble: (request) => ({ args: request.args, items: [], tokens: 0 }) } },
    });
    const reply = async (id: string) => fake.await((message) => message["id"] === id && !Object.hasOwn(message, "op"));
    const args = fixture("adapter/ContextArgs", "with-bounds.json");
    fake.send(
      invoke("context:repo-map", args, "run_1/ctx_1", {
        options: { depth: 2 },
        handles: { workspace: { id: "ws_1", kind: "local", revision: "r1", grants: ["fs.read"] } },
      }),
    );
    let answer = (await reply("run_1/ctx_1")) as any;
    assert.ok(Object.hasOwn(answer, "value"), JSON.stringify(answer));
    assert.equal(answer.value.args.system, "Files follow.");
    assert.equal(answer.value.items[0].ref, "lexer.py");
    const request = seen.at(-1)!;
    assert.deepEqual([request.role, request.maxTokens, request.maxBytes, request.options, request.builder, request.effect], [
      "coder",
      32000,
      262144,
      { depth: 2 },
      "repo-map",
      "run_1/3",
    ]);
    assert.equal(request.workspace?.id, "ws_1");
    assert.ok(request.deadline > Date.now() && request.deadline <= Date.now() + 10_000);
    const chatArgs = fixture("adapter/ContextArgs", "chat-request.json");
    fake.send(invoke("context:plain", chatArgs, "run_1/ctx_2"));
    answer = await reply("run_1/ctx_2");
    assert.deepEqual(answer.value, { args: chatArgs.args, items: [], tokens: 0 });
    // Args that do not validate: invalid_message with the path inside args; the builder is not called.
    const calls = seen.length;
    fake.send(invoke("context:repo-map", { role: "coder", args: {}, max_tokens: 0 }, "run_1/ctx_3"));
    answer = await reply("run_1/ctx_3");
    assert.equal(answer.error.code, "invalid_message", JSON.stringify(answer));
    assert.equal(answer.error.data.path, "/args/max_tokens");
    assert.equal(seen.length, calls);
    // A value that does not validate is the builder's failure: internal, with the path inside the value.
    fake.send(invoke("context:repo-map", { role: "negative", args: {} }, "run_1/ctx_4"));
    answer = await reply("run_1/ctx_4");
    assert.equal(answer.error.code, "internal", JSON.stringify(answer));
    assert.equal(answer.error.data.path, "/value/tokens");
    fake.send(invoke("context:repo-map", { role: "not-a-value", args: {} }, "run_1/ctx_5"));
    answer = await reply("run_1/ctx_5");
    assert.equal(answer.error.code, "internal");
    assert.match(answer.error.message, /ContextValue/);
    fake.send(invoke("context:missing", { role: "coder", args: {} }, "run_1/ctx_6"));
    answer = await reply("run_1/ctx_6");
    assert.equal(answer.error.code, "unsupported_capability", JSON.stringify(answer));
  });

  test("a served observer receives its batches", async (t) => {
    const batches: ObserverBatch[] = [];
    const { fake } = await attachFake(t, {
      observers: {
        audit: { observe: (batch) => void batches.push(batch) },
        failing: () => {
          throw new Error("the audit log is full");
        },
      },
    });
    const reply = async (id: string) => fake.await((message) => message["id"] === id && !Object.hasOwn(message, "op"));
    const args = fixture("adapter/ObserverArgs", "with-dropped.json");
    fake.send(invoke("observer:audit", args, "run_1/obs_1"));
    assert.deepEqual(await reply("run_1/obs_1"), { v: 1, id: "run_1/obs_1", value: {} });
    const batch = batches.at(-1)!;
    assert.deepEqual([batch.observer, batch.run, batch.dropped], ["audit", "run_1", 12]);
    assert.deepEqual(
      batch.events.map((event) => event.type),
      ["step.decided", "tool.completed"],
    );
    fake.send(invoke("observer:audit", fixture("adapter/ObserverArgs", "one-event.json"), "run_1/obs_2"));
    await reply("run_1/obs_2");
    assert.equal(batches.at(-1)!.dropped, 0);
    // A batch is never empty: invalid_message, and the observer is not called.
    fake.send(invoke("observer:audit", { events: [] }, "run_1/obs_3"));
    const empty = (await reply("run_1/obs_3")) as any;
    assert.equal(empty.error.code, "invalid_message");
    assert.equal(empty.error.data.path, "/args/events");
    assert.equal(batches.length, 2);
    fake.send(invoke("observer:failing", args, "run_1/obs_4"));
    const failed = (await reply("run_1/obs_4")) as any;
    assert.equal(failed.error.code, "internal");
    assert.match(failed.error.message, /the audit log is full/);
  });
});

describe("artifacts", { skip }, () => {
  test("artifactPut builds each kind", () => {
    const cases: [ReturnType<typeof artifactPut>, unknown][] = [
      [artifactPut(ArtifactKind.JSON, { failed: ["empty-input"] }, "application/json"), { kind: "json", content: '{"failed":["empty-input"]}', media_type: "application/json" }],
      [artifactPut("json", new TextEncoder().encode("[1, 2]")), { kind: "json", content: "[1, 2]" }],
      [artifactPut("text", "parity: 410 of 412 cases passed"), fixture("common/ArtifactPut", "text.json")],
      [artifactPut("log", new TextEncoder().encode("line one\n")), { kind: "log", content: "line one\n" }],
      [artifactPut("binary", new Uint8Array(Buffer.from("JVBERi0xLjcK", "base64")), "application/pdf"), fixture("common/ArtifactPut", "binary-base64.json")],
    ];
    for (const [put, expected] of cases) {
      assert.deepEqual(plain(put), expected);
      valid("common.schema.json", "ArtifactPut", put);
    }
    assert.equal(new TextDecoder().decode(artifactData(cases[4]![0])), "%PDF-1.7\n");
    assert.equal(new TextDecoder().decode(artifactData(cases[2]![0])), "parity: 410 of 412 cases passed");
    const cyclic: Record<string, unknown> = {};
    cyclic["self"] = cyclic;
    const refused: [string, unknown, string][] = [
      ["json", "{not json", "/content"],
      ["json", new Uint8Array([0xff]), "/content"],
      ["json", cyclic, "/content"],
      ["text", new Uint8Array([0xff, 0xfe]), "/content"],
      ["log", 12, "/content"],
      ["binary", "text", "/content"],
      ["diff", "---", "/kind"],
    ];
    for (const [kind, content, path] of refused) {
      assert.throws(() => artifactPut(kind, content), rejectsWith("invalid_message", path), `${kind} ${String(content)}`);
    }
    assert.throws(() => artifactPut("diff", "---"), (error: unknown) => error instanceof ReinsError && error.message === 'kind: "diff" is not one of json, text, log, binary');
    assert.throws(() => artifactPut("text", "x", ""), rejectsWith("invalid_message", "/media_type"));
  });

  test("the lease steps match the HTTP fixtures", () => {
    const worker = "/v1/workers/ci-runner";
    const lease = "lease_Qm3nB8xY1cZ5vD0aL6tR2e";
    const http = (operation: string, name: string) => toPlain(parseTree(readFileSync(join(FIXTURES, "http", operation, name), "utf8")).value) as any;
    for (const [name, params] of [
      ["referenced.json", { invoke: "call_7", ref: "art_12", offset: 0, limit: 65536 }],
      ["child-run.json", { invoke: "port/4", ref: "log_5f0c2a9e41b7d3c8", run: "port.lexer", offset: 0, limit: 0 }],
      ["not-referenced.json", { invoke: "call_7", ref: "diff_21" }],
    ] as const) {
      const expected = http("artifact_read", name).request;
      assert.deepEqual(leaseArtifactRead(worker, lease, params), { method: expected.method, target: expected.target }, name);
    }
    const expected = http("artifact_put", "json.json").request;
    const put = artifactPut("json", { failed: ["empty-input"] }, "application/json");
    assert.deepEqual(leaseArtifactPut(worker, lease, put), { method: expected.method, target: expected.target, body: expected.body });
    // Segments are escaped.
    assert.equal(leaseArtifactRead(worker, "a/b", { invoke: "c", ref: "r?x", run: "p q" }).target, `${worker}/leases/a%2Fb/artifacts/r%3Fx?run=p%20q`);
    for (const name of ["baseline.json", "child-run.json"]) {
      valid("adapter.schema.json", "WorkerArtifactRequest", fixture("adapter/WorkerArtifactRequest", name));
    }
  });
});

describe("capabilities", () => {
  test("the names of revision 1.4", () => {
    assert.ok(ALL_CAPABILITIES.includes("run_info"));
    assert.ok(!ALL_CAPABILITIES.includes("provide") && !ALL_CAPABILITIES.includes("artifacts"));
    assert.deepEqual(new Set(HOST_CAPABILITIES), new Set(["remote_workers", "worker_policies", "provide", "artifacts"]));
    assert.deepEqual(Object.values(ChatFeature), ["structured", "image", "document"]);
    valid("host.schema.json", "HostHelloRequest", {
      v: 1,
      id: "h0",
      op: "hello",
      params: { protocol: { min: 1, max: 1 }, host: { name: "t", version: "0" }, capabilities: ["run_info", "provide", "artifacts"] },
    });
  });
});

describe("retry_after_ms (phase 2)", () => {
  const owned = (data: Record<string, unknown> = {}) => new ReinsError("conflict", "another process owns the run", { data: { reason: "run_owned", ...data } });
  const cases: [string, unknown, number | undefined][] = [
    ["1500", owned({ retry_after_ms: 1500 }), 1500],
    ["0", owned({ retry_after_ms: 0 }), 0],
    ["-0", owned({ retry_after_ms: -0 }), 0],
    ["one hour", owned({ retry_after_ms: 3_600_000 }), 3_600_000],
    ["more than an hour", owned({ retry_after_ms: 10 ** 15 }), MAX_RETRY_AFTER_MS],
    ["a bigint", owned({ retry_after_ms: 12345678901234567890n }), MAX_RETRY_AFTER_MS],
    ["a small bigint", owned({ retry_after_ms: 2n }), 2],
    ["absent", owned(), undefined],
    ["negative", owned({ retry_after_ms: -1 }), undefined],
    ["a negative bigint", owned({ retry_after_ms: -1n }), undefined],
    ["fractional", owned({ retry_after_ms: 1.5 }), undefined],
    ["infinite", owned({ retry_after_ms: Number.POSITIVE_INFINITY }), undefined],
    ["NaN", owned({ retry_after_ms: Number.NaN }), undefined],
    ["a string", owned({ retry_after_ms: "1500" }), undefined],
    ["a boolean", owned({ retry_after_ms: true }), undefined],
    ["null", owned({ retry_after_ms: null }), undefined],
    ["another conflict", new ReinsError("conflict", "busy", { data: { reason: "not_in_flight", retry_after_ms: 10 } }), undefined],
    ["another code", new ReinsError("not_found", "gone", { data: { reason: "run_owned", retry_after_ms: 10 } }), undefined],
    ["no data", new ReinsError("conflict", "no data"), undefined],
    ["not a protocol error", new Error("not a protocol error"), undefined],
    ["undefined", undefined, undefined],
  ];
  for (const [label, error, expected] of cases) {
    test(`reads ${label}`, () => {
      assert.equal(retryAfterMs(error), expected);
      assert.ok(!Object.is(retryAfterMs(error), -0));
      const owns = error instanceof ReinsError && error.code === "conflict" && error.data?.["reason"] === "run_owned";
      assert.equal(isRunOwned(error), owns);
    });
  }

  test("reads the wire form", () => {
    const reply = {
      v: 1,
      id: "h3",
      error: { code: "conflict", message: "run_1 is owned by another process", data: { reason: "run_owned", run: "run_1", retry_after_ms: 4200 } },
    };
    valid("common.schema.json", "ErrorReply", reply);
    const tree = parseTree(JSON.stringify(reply.error)).value as TreeObject;
    const error = ReinsError.fromObject(toPlain(tree as Tree) as never);
    assert.ok(isRunOwned(error));
    assert.equal(retryAfterMs(error), 4200);
  });
});
