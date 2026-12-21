// A worker of the TypeScript worker SDK for the end-to-end tests of protocol revision 1.4
// (test/extensions-runtime.test.ts). Over a pipe the runtime starts it from a run's
// config.workers; with REINS_URL set it serves as a remote worker (REINS_TOKEN_FILE,
// REINS_WORKER), prints "ready" once announced and stops on SIGTERM. It serves:
// - the controller look, which declares run_info: it calls the tool snap, reads the image the
//   tool put with the artifacts of its decide request, sends the image to the model role eyes and
//   finishes with what it saw and the role's chat features from its run information;
// - the tool snap: puts a one-pixel PNG as a binary artifact of its call, reads it back whole and
//   returns its reference;
// - the model eyes, which declares the chat feature image: it answers with the first message's
//   text and the media type and size of the image it received;
// - the context builder brief: puts one message before the model action's messages;
// - the observer watch: appends each batch (run, event types, dropped, events) as a JSON line to
//   the file named by REINS_TEST_OBSERVED.

import { appendFileSync } from "node:fs";

import {
  type ContextRequest,
  type ContextValue,
  type Controller,
  type DecideCall,
  type Decision,
  type ModelCall,
  type ObserverBatch,
  ReinsError,
  callModel,
  callTool,
  finish,
  runInfoFeatures,
  tool,
} from "../../src/index.ts";
import { type ServeOptions, serve, serveHTTP } from "../../src/worker.ts";

/** A PNG of one pixel. */
const PIXEL = Buffer.from("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR42mP438AAAAQBAYD718vxAAAAAElFTkSuQmCC", "base64");

const look: Controller = {
  description: "Looks at the picture the tool snap takes.",
  capabilities: ["run_info"],
  async decide(call: DecideCall): Promise<Decision> {
    const event = call.event;
    if (event.type === "start") return { action: callTool("snap", {}) };
    if (event.error !== undefined) throw ReinsError.fromObject(event.error);
    if (event.type === "tool") {
      const image = (event.value as { image: string }).image;
      // A decide request reads the artifacts it names; it creates none.
      const chunk = await call.artifacts!.read(image, { limit: 8 });
      let put = "accepted";
      try {
        await call.artifacts!.putValue("text", "from a decide request");
      } catch (error) {
        put = error instanceof ReinsError ? error.code : String(error);
      }
      const args = {
        messages: [
          {
            role: "user",
            content: [
              { type: "text", text: "What is in the image?" },
              { type: "image", source: { type: "artifact", ref: image } },
            ],
          },
        ],
        max_tokens: 16,
      };
      return { action: callModel("eyes", args), state: { image, read: chunk.next, put } };
    }
    const output: Record<string, unknown> = { ...call.state };
    output["seen"] = (event.value as { text: string }).text;
    output["features"] = runInfoFeatures(call.runInfo, "eyes") ?? null;
    return { action: finish(output) };
  },
};

const snap = tool({ name: "snap", description: "Takes a picture.", input_schema: { type: "object" }, idempotent: true }, async (call) => {
  const artifacts = call.artifacts!;
  const ref = await artifacts.putValue("binary", new Uint8Array(PIXEL), "image/png");
  const { content, artifact } = await artifacts.readAll(ref.ref);
  return { value: { image: ref.ref, same: Buffer.from(content).equals(PIXEL), bytes: artifact.bytes, media_type: artifact.media_type ?? null } };
});

const eyes = {
  features: ["image"],
  call(call: ModelCall) {
    const messages = (call.args as { messages: { content: unknown }[] }).messages;
    const first = messages[0]!.content;
    const blocks = messages.at(-1)!.content as { type: string; source: { type: string; media_type?: string; data?: string } }[];
    const source = blocks.find((block) => block.type === "image")!.source;
    const size = source.type === "base64" ? Buffer.from(source.data!, "base64").length : -1;
    return { text: `${String(first)}|${source.media_type}|${size}`, stop: "end" };
  },
};

function brief(request: ContextRequest): ContextValue {
  const args = { ...request.args } as Record<string, unknown>;
  args["messages"] = [{ role: "user", content: "Brief." }, ...((args["messages"] as unknown[]) ?? [])];
  return { args: args as ContextValue["args"], items: [{ source: "worker", ref: "brief", bytes: 6, selected: true }] };
}

function watch(batch: ObserverBatch): void {
  const line = { run: batch.run, types: batch.events.map((event) => event.type), dropped: batch.dropped, events: batch.events };
  appendFileSync(process.env["REINS_TEST_OBSERVED"]!, JSON.stringify(line) + "\n");
}

const handlers: ServeOptions = {
  controllers: { look },
  tools: [snap],
  models: { eyes },
  contextBuilders: { brief },
  observers: { watch },
  capabilities: ["model", "tool", "finish", "fail", "run_info"],
  name: "ts-served",
};

if (process.env["REINS_URL"]) {
  await serveHTTP({ ...handlers, ready: () => process.stdout.write("ready\n") });
} else {
  await serve(handlers);
}
