// What a host serves on its connection (sections 6 and 7): controllers that decide the next
// action of a run, tools, model providers and policies. The runtime sends them decide and invoke
// requests; the client answers them.

import { type ErrorObject, ReinsError } from "./errors.ts";
import type { CallArtifacts, RunInfo } from "./extensions.ts";
import {
  JsonNumber,
  type JsonObject,
  type JsonValue,
  type Tree,
  type TreeObject,
  isTreeObject,
  kind,
  parseTree,
  toPlain,
  toTree,
} from "./json.ts";
import type {
  BoundEvidence,
  Budget,
  BudgetRemaining,
  DiffRef,
  Evidence,
  ModelUsage,
  RunStatus,
  Signal,
  ToolSpec,
  WorkspaceHandle,
} from "./types.ts";

// ---------------------------------------------------------------------------------------------
// Controllers (section 6)

/** Controller event types (section 6.2). */
export const ControllerEventType = {
  Start: "start",
  Model: "model",
  Tool: "tool",
  Input: "input",
  Checkpoint: "checkpoint",
  Spawn: "spawn",
  Join: "join",
  Finish: "finish",
} as const;

/**
 * The event a controller receives: "start", or the outcome of the previous action with exactly
 * one of value and error. A "finish" event reports a finish the verification gate rejected
 * (capability verify).
 */
export interface ControllerEvent {
  type: string;
  /** The model role or tool name the action named. */
  name?: string;
  /** The outcome; absent when the action failed. */
  value?: JsonValue;
  /** Set when the action failed. */
  error?: ErrorObject;
  /** Evidence the tool returned, bound by the engine. */
  evidence?: BoundEvidence[];
  [member: string]: unknown;
}

/** One decide request (section 6.1). */
export interface DecideCall {
  /** "<run>/<revision>" by convention; also the effect ID of the proposed action. Do not parse it. */
  id: string;
  run: string;
  /** The controller the runtime asks; set only when the host provides several. */
  controller?: string;
  /** The task input, verbatim and identical in every request of the run. */
  input: JsonValue;
  /** {} in the first request, afterwards the state of the last accepted decision. */
  state: JsonObject;
  /** The outcome of the previous action, or {"type": "start"}. */
  event: ControllerEvent;
  /** Signals accepted since the previous decision, oldest first (capability signal). */
  signals: Signal[];
  /** What is left of each limit (capability budget). */
  budget?: BudgetRemaining;
  /**
   * The milliseconds the runtime waits for the reply, as the request carries them (capability
   * deadline, section 6.1); absent without the capability.
   */
  deadlineMs?: number;
  /**
   * When the runtime stops waiting (milliseconds since the epoch): deadlineMs after the request
   * arrived; absent without a deadline. The signal aborts then, and the request is answered
   * deadline_exceeded.
   */
  deadline?: number;
  /**
   * Aborted when the runtime sends a cancel notification for the request, at its deadline (with a
   * TimeoutError), and when the client closes.
   */
  signal: AbortSignal;
  /**
   * The run as the runtime resolved it (capability run_info, revision 1.4): its tools, the chat
   * features of its model roles, verify, grants and the controller's options; absent without the
   * capability. It is never stored: a controller must not let it change earlier actions.
   */
  runInfo?: RunInfo;
  /**
   * The artifacts of the request (section 7.10, revision 1.4): a controller reads the artifacts
   * the request names (put is conflict not_in_flight); absent when the connection does not serve
   * them (decideCall).
   */
  artifacts?: CallArtifacts;
  /** The request as it arrived, numbers kept exactly (script controllers journal it). */
  readonly raw: { input: Tree; state: Tree; event: Tree };
}

/** A custom event to publish to the host (capability emit). */
export interface EmitItem {
  name: string;
  data?: unknown;
}

/** A controller's reply: the next state, one action, and custom events to publish. */
export interface Decision {
  /** The next controller state; it must be a JSON object. Absent means {}. */
  state?: unknown;
  action: Action;
  emit?: EmitItem[];
}

/**
 * A child run to create with spawn (capability children, section 10.11): its key (a name, unique
 * among the children of one spawn) and its task input, and optionally its controller (absent: the
 * parent's), budget and grants (absent: the parent's; an empty list: none). A script's ctx.spawn
 * writes an input that is undefined as null.
 */
export interface ChildSpec {
  key: string;
  controller?: string;
  input: unknown;
  budget?: Budget;
  grants?: string[];
}

/** A child run a spawn created: its key and its run ID (<effect>/<key>). */
export interface SpawnedChild {
  key: string;
  run: string;
}

/**
 * The final result of a child run, as a join returns it (section 10.11): its terminal status, the
 * output of its finish (absent when it has none), the diffs of its workspaces, its evidence with
 * its original binding, and the error it failed or was cancelled with.
 */
export interface ChildResult {
  key: string;
  run: string;
  status: RunStatus | string;
  output?: JsonValue;
  diffs: DiffRef[];
  evidence: BoundEvidence[];
  error?: ErrorObject;
}

/** An action a controller proposes (section 6.4), in its wire form. Build it with the helpers below. */
export type Action =
  | { type: "model"; name: string; args: unknown }
  | { type: "tool"; name: string; args: unknown; workspace?: string }
  | { type: "finish"; output?: unknown; workspace?: string }
  | { type: "fail"; error: ErrorObject }
  | { type: "input"; prompt: string; schema?: unknown; deadline_ms?: number }
  | { type: "checkpoint"; label?: string }
  | { type: "spawn"; children: ChildSpec[] }
  | { type: "join"; runs?: string[] };

/** Asks the model role for output; args are the request, by convention a ChatRequest. */
export function callModel(role: string, args: unknown): Action {
  return { type: "model", name: role, args };
}

/** Executes a tool on the run's default workspace. */
export function callTool(name: string, args: unknown): Action {
  return { type: "tool", name, args };
}

/** Executes a tool on a workspace of the run (capability workspaces). */
export function callToolIn(workspace: string, name: string, args: unknown): Action {
  return { type: "tool", name, args, workspace };
}

/** Completes the run with output; the candidate revision is the default workspace's. */
export function finish(output?: unknown): Action {
  return output === undefined ? { type: "finish" } : { type: "finish", output };
}

/** Completes the run with the candidate revision of a workspace (capability workspaces). */
export function finishIn(workspace: string, output?: unknown): Action {
  return output === undefined ? { type: "finish", workspace } : { type: "finish", output, workspace };
}

/** Ends the run as failed with the code and message. */
export function fail(code: string, message: string, data?: Record<string, unknown>): Action {
  return { type: "fail", error: errorObject(new ReinsError(code, message, data === undefined ? {} : { data })) };
}

/** Ends the run as failed with the error. */
export function failWith(error: ReinsError | ErrorObject): Action {
  return { type: "fail", error: error instanceof ReinsError ? errorObject(error) : error };
}

/** Ends the run with the conventional code of a controller that gave up. */
export function blocked(message: string, data?: Record<string, unknown>): Action {
  return fail("blocked", message, data);
}

/**
 * Asks the host for information and suspends the run (capability input). schema is the JSON
 * Schema the response must satisfy; deadlineMs is when the request expires.
 */
export function askInput(prompt: string, options: { schema?: unknown; deadlineMs?: number } = {}): Action {
  const action: Action = { type: "input", prompt };
  if (options.schema !== undefined) action.schema = options.schema;
  if (options.deadlineMs !== undefined && options.deadlineMs > 0) action.deadline_ms = Math.max(1, Math.ceil(options.deadlineMs));
  return action;
}

/** Records the state as an explicit recovery point (capability checkpoint). */
export function checkpoint(label?: string): Action {
  return label === undefined || label === "" ? { type: "checkpoint" } : { type: "checkpoint", label };
}

/** Creates child runs (capability children). */
export function spawn(...children: ChildSpec[]): Action {
  return { type: "spawn", children };
}

/** Waits for child runs (capability children); none means every child not yet joined. */
export function join(...runs: string[]): Action {
  return runs.length > 0 ? { type: "join", runs } : { type: "join" };
}

function errorObject(error: ReinsError): ErrorObject {
  return error.toJSON();
}

/**
 * A controller this host serves (section 6). decide must have no effects and should be
 * deterministic: everything it needs to continue belongs in the state, because the next request
 * may come after a restart of either side (section 6.6). The runtime may send a request it already
 * sent; decide answers it as if for the first time. It is called concurrently for different runs.
 */
export interface Controller {
  decide(call: DecideCall): Decision | Promise<Decision>;
  /** Described in hello. */
  description?: string;
  /**
   * The protocol capabilities the controller handles. Capabilities are negotiated per
   * connection, so a client offers only what every controller that declares them handles.
   */
  capabilities?: readonly string[];
}

/** A controller as a function. */
export type ControllerFunction = (call: DecideCall) => Decision | Promise<Decision>;

// ---------------------------------------------------------------------------------------------
// Tools, models and policies (section 7)

/** One invoke of a served tool (section 7.3). */
export interface ToolCall {
  /** The ID of the invoke request: unique per attempt. */
  id: string;
  run: string;
  /** The effect the call executes; the same in every attempt. */
  effect: string;
  tool: string;
  /** The arguments, validated against the input schema. */
  args: JsonValue;
  /** The scoped handle of the call's workspace, when it has one. */
  workspace?: WorkspaceHandle;
  /** When the runtime stops waiting for the reply (milliseconds since the epoch). */
  deadline: number;
  /** Aborted on a cancel notification, at the deadline, and when the client closes. */
  signal: AbortSignal;
  /**
   * The artifacts of the call (section 7.10, revision 1.4): put creates an artifact the call may
   * return or read, read reads one the call names or created. Absent when the connection does not
   * serve them.
   */
  artifacts?: CallArtifacts;
}

/** What a tool returns: a value (absent means null) and evidence, which the engine binds. */
export interface ToolResult {
  value?: unknown;
  evidence?: Evidence[];
}

/**
 * A tool this host serves. The runtime checks the arguments against the spec's input schema, the
 * grants and the policy before invoke is called, and records the result. progress sends a stream
 * item, which subscribers see as an ephemeral tool.progress event; it does nothing once invoke
 * returned. A thrown ReinsError is sent as it is (the runtime passes through tool_failed,
 * validation_failed, stale_revision, not_found, cancelled, isolation_unavailable, internal and x_
 * codes); anything else is sent as tool_failed.
 */
export interface Tool {
  spec: ToolSpec;
  invoke(call: ToolCall, progress: (delta: unknown) => void): ToolResult | Promise<ToolResult>;
}

/** A tool with the spec and the function. */
export function tool(
  spec: ToolSpec,
  invoke: (call: ToolCall, progress: (delta: unknown) => void) => ToolResult | Promise<ToolResult>,
): Tool {
  return { spec, invoke };
}

/** The spec as the wire wants it: effects [] and input schema {"type": "object"} by default. */
export function normalizedSpec(spec: ToolSpec): ToolSpec {
  return {
    ...spec,
    effects: spec.effects ?? [],
    input_schema: spec.input_schema ?? { type: "object" },
    idempotent: spec.idempotent ?? false,
  };
}

/** One invoke of a served model provider. */
export interface ModelCall {
  id: string;
  run: string;
  effect: string;
  /** The name the host serves the model under. */
  provider: string;
  /** The model role the controller named. */
  role: string;
  /** The provider's model identifier from the run configuration. */
  model?: string;
  /** The provider options from the run configuration. */
  options?: JsonValue;
  /** The request, by convention a ChatRequest. */
  args: JsonValue;
  deadline: number;
  signal: AbortSignal;
}

/** The request of a model call read as the canonical ChatRequest. */
export function chatRequest(call: ModelCall): ChatRequest {
  if (typeof call.args !== "object" || call.args === null || Array.isArray(call.args)) {
    throw new ReinsError("validation_failed", `the request is a JSON ${kind(call.args)}, not a chat request`);
  }
  return call.args as unknown as ChatRequest;
}

/**
 * A model provider this host serves. Runs bind a model role to it by name. call returns the
 * complete output, by convention a ChatOutput for a ChatRequest; delta sends a stream item (by
 * convention a ChatDelta), which subscribers see as an ephemeral model.delta event. A thrown
 * ReinsError is sent as it is (the runtime passes through model_failed, validation_failed,
 * cancelled, internal and x_ codes); anything else is sent as model_failed. Credentials are the
 * provider's own business: never put them in the run configuration.
 */
export interface ModelProvider {
  call(call: ModelCall, delta: (delta: unknown) => void): unknown;
  description?: string;
  /**
   * The chat features the provider supports (ChatFeature, revision 1.4), provided with provide
   * (Client.provision) and listed by a worker.
   */
  features?: readonly string[];
}

/** A model provider as a function. */
export type ModelFunction = (call: ModelCall, delta: (delta: unknown) => void) => unknown;

/** The tool action a policy decides about. */
export interface PolicyQuery {
  /** The run of the action (not part of the wire query). */
  run: string;
  effect: string;
  tool: string;
  /** The exact arguments. */
  args: JsonValue;
  /** The digest of the RFC 8785 canonical form of args. */
  args_hash: string;
  /** The tool's declared effects. */
  effects: string[];
  workspace?: string;
  workspace_revision?: string;
  paths?: string[];
  patch_ref?: string;
  /**
   * When the runtime stops waiting for the decision (milliseconds since the epoch): the
   * invocation's deadline_ms after it arrived. An answer after it is not used, and the query denies.
   */
  deadline?: number;
  /** Aborted on a cancel notification (section 7.8), at the deadline, and when the client closes. */
  signal: AbortSignal;
}

/** A policy's answer. */
export interface PolicyDecision {
  /** "allow", "deny" or "defer" (an approval request). */
  decision: string;
  reason?: string;
  /** With defer, when the approval request expires. */
  deadline_ms?: number;
}

/**
 * A policy this host serves. The runtime asks it before every tool action that passed the grants
 * check. A thrown error, or a decision that is not allow, deny or defer, denies (section 7.8). A
 * policy cannot widen the grants of a run.
 */
export interface Policy {
  decide(query: PolicyQuery): PolicyDecision | Promise<PolicyDecision>;
  description?: string;
}

/** A policy as a function. */
export type PolicyFunction = (query: PolicyQuery) => PolicyDecision | Promise<PolicyDecision>;

/** Lets the action run. */
export function policyAllow(reason?: string): PolicyDecision {
  return reason === undefined ? { decision: "allow" } : { decision: "allow", reason };
}

/** Refuses the action. */
export function policyDeny(reason?: string): PolicyDecision {
  return reason === undefined ? { decision: "deny" } : { decision: "deny", reason };
}

/** Asks the host for approval; deadlineMs is when the approval request expires. */
export function policyDefer(reason?: string, deadlineMs?: number): PolicyDecision {
  const decision: PolicyDecision = { decision: "defer" };
  if (reason !== undefined) decision.reason = reason;
  if (deadlineMs !== undefined && deadlineMs > 0) decision.deadline_ms = Math.max(1, Math.ceil(deadlineMs));
  return decision;
}

// ---------------------------------------------------------------------------------------------
// The canonical chat shapes of model adapters (section 7.7, schema/model.schema.json)

/** Chat roles. */
export const Role = { User: "user", Assistant: "assistant" } as const;

/** Why a model stopped. */
export const Stop = {
  End: "end",
  ToolCalls: "tool_calls",
  MaxTokens: "max_tokens",
  StopSequence: "stop_sequence",
  Refusal: "refusal",
} as const;

/** The media types an image block may hold (section 7.7, revision 1.4). */
export const IMAGE_MEDIA_TYPES: readonly string[] = ["image/png", "image/jpeg", "image/gif", "image/webp"];
/** The media types a document block may hold (section 7.7, revision 1.4). */
export const DOCUMENT_MEDIA_TYPES: readonly string[] = ["application/pdf", "text/plain"];

/**
 * Where the bytes of an image or a document come from (MediaSource, revision 1.4): base64 data
 * with its media type, an artifact of the run (or of a descendant, run), or text (documents).
 */
export type MediaSource =
  | { type: "base64"; media_type: string; data: string }
  | { type: "artifact"; ref: string; run?: string }
  | { type: "text"; media_type: string; data: string };

/** An image block (revision 1.4; a model role needs the feature image). */
export interface ImageBlock {
  type: "image";
  source: MediaSource;
}

/** A document block (revision 1.4; a model role needs the feature document). */
export interface DocumentBlock {
  type: "document";
  source: MediaSource;
  title?: string;
}

/** A text block. */
export interface TextBlock {
  type: "text";
  text: string;
}

/**
 * A content block: text, a tool call the model proposed (tool_use), its result (text, or text and
 * images since revision 1.4), an image or a document.
 */
export type ContentBlock =
  | TextBlock
  | { type: "tool_use"; id: string; name: string; input: JsonObject }
  | { type: "tool_result"; tool_use_id: string; content: string | (TextBlock | ImageBlock)[]; is_error?: boolean }
  | ImageBlock
  | DocumentBlock;

/** One message of a conversation: content is a string or a list of blocks. */
export interface Message {
  role: string;
  content: string | ContentBlock[];
  raw?: Record<string, JsonValue>;
}

/** A tool the model may propose to call. */
export interface ChatTool {
  name: string;
  description: string;
  input_schema: JsonValue;
}

/**
 * A structured output request (section 7.7, revision 1.4): the answer's structured member is one
 * JSON value that satisfies schema (a JSON Schema: an object or a boolean). A model role needs the
 * feature structured.
 */
export interface StructuredRequest {
  name: string;
  schema: JsonValue | object;
  description?: string;
}

/** The canonical args of a model action. */
export interface ChatRequest {
  system?: string;
  messages: Message[];
  tools?: ChatTool[];
  max_tokens?: number;
  temperature?: number;
  stop?: string[];
  options?: Record<string, JsonObject>;
  /** Revision 1.4: ask for one structured value. */
  structured?: StructuredRequest;
}

/**
 * A tool call the model proposed. It is a proposal only: nothing runs until the controller issues
 * its own tool action, and its name and arguments are untrusted.
 */
export interface ProposedCall {
  id: string;
  name: string;
  args: JsonValue;
}

/** The canonical value of a model event. */
export interface ChatOutput {
  text: string;
  tool_calls: ProposedCall[];
  stop: string;
  usage: ModelUsage;
  /**
   * The structured value of a structured request (revision 1.4). Absent: the model gave none;
   * null, false and 0 are values.
   */
  structured?: JsonValue;
  raw?: Record<string, JsonValue>;
}

/** An increment of one proposed tool call. */
export interface ToolCallDelta {
  index: number;
  id?: string;
  name?: string;
  args_delta?: string;
}

/** The canonical delta of a model adapter. */
export interface ChatDelta {
  text?: string;
  tool_call?: ToolCallDelta;
  usage?: ModelUsage;
}

/** A user message with plain text. */
export function userText(text: string): Message {
  return { role: "user", content: text };
}

/** An assistant message with plain text. */
export function assistantText(text: string): Message {
  return { role: "assistant", content: text };
}

/** The result of a proposed tool call, as text. */
export function toolResultBlock(toolUseID: string, text: string, isError = false): ContentBlock {
  return isError
    ? { type: "tool_result", tool_use_id: toolUseID, content: text, is_error: true }
    : { type: "tool_result", tool_use_id: toolUseID, content: text };
}

/** A media source of base64 data. */
export function base64Source(mediaType: string, data: Uint8Array): MediaSource {
  return { type: "base64", media_type: mediaType, data: Buffer.from(data.buffer, data.byteOffset, data.byteLength).toString("base64") };
}

/** A media source naming an artifact of the run, or of a descendant run. */
export function artifactSource(ref: string, run?: string): MediaSource {
  return run === undefined ? { type: "artifact", ref } : { type: "artifact", ref, run };
}

/** A media source of plain text (documents). */
export function textSource(text: string): MediaSource {
  return { type: "text", media_type: "text/plain", data: text };
}

/** The bytes of a base64 or text media source; an artifact source has none here. */
export function mediaBytes(source: MediaSource): Uint8Array {
  if (source.type === "base64") return new Uint8Array(Buffer.from(source.data, "base64"));
  if (source.type === "text") return new TextEncoder().encode(source.data);
  throw new TypeError(`reins: the media source names the artifact ${source.ref}; read it with readArtifact`);
}

/** An image block of bytes. */
export function imageFromBytes(mediaType: string, data: Uint8Array): ImageBlock {
  return { type: "image", source: base64Source(mediaType, data) };
}

/** A user message of content blocks. */
export function userBlocks(...blocks: ContentBlock[]): Message {
  return { role: "user", content: blocks };
}

/** The result of a proposed tool call as text and image parts (revision 1.4). */
export function toolResultParts(toolUseID: string, parts: readonly (TextBlock | ImageBlock)[], isError = false): ContentBlock {
  for (const part of parts) {
    if (part === null || typeof part !== "object" || (part.type !== "text" && part.type !== "image")) {
      throw new TypeError("reins: a tool result holds text and image blocks only");
    }
  }
  return isError
    ? { type: "tool_result", tool_use_id: toolUseID, content: [...parts], is_error: true }
    : { type: "tool_result", tool_use_id: toolUseID, content: [...parts] };
}

/** Checks that a value is a JSON object (null and undefined are {}) and returns its tree. */
export function objectTree(value: unknown, what: string): Tree {
  const tree = value === undefined || value === null ? Object.create(null) : encoded(value, what);
  if (typeof tree !== "object" || tree === null || Array.isArray(tree) || !(Object.getPrototypeOf(tree) === null)) {
    throw new ReinsError("internal", `${what} must be a JSON object, not ${article(kind(tree))}`);
  }
  return tree;
}

/** The tree of a value, or an internal error naming what cannot be encoded. */
function encoded(value: unknown, what: string): Tree {
  try {
    return toTree(value);
  } catch (error) {
    throw new ReinsError("internal", `${what} cannot be encoded: ${(error as Error).message}`);
  }
}

function article(name: string): string {
  return name === "null" ? "null" : name === "array" || name === "object" ? `an ${name}` : `a ${name}`;
}

const ACTION_TYPES = new Set(["model", "tool", "finish", "fail", "input", "checkpoint", "spawn", "join"]);

/** Checks an action and returns its wire form. */
export function actionTree(action: Action): TreeObject {
  if (typeof action !== "object" || action === null) throw new ReinsError("internal", "the decision has no action");
  const type = (action as { type?: unknown }).type;
  if (typeof type !== "string" || type === "") throw new ReinsError("internal", "an action without a type");
  if (!ACTION_TYPES.has(type)) throw new ReinsError("internal", `unknown action type ${JSON.stringify(type)}`);
  const tree = encoded(action, `the ${type} action`) as TreeObject;
  if (type === "model" || type === "tool") {
    tree["args"] = objectTree((action as { args?: unknown }).args, `the arguments of a ${type} action`);
  }
  if (type === "fail" && !isTreeObject(tree["error"])) throw new ReinsError("internal", "a fail action needs an error");
  return tree;
}

/**
 * The decide reply of a decision (section 6.1), as the client sends it: the state (which must be
 * a JSON object; absent is {}), the action and the custom events.
 */
export function decisionReply(id: string, decision: Decision): TreeObject {
  if (typeof decision !== "object" || decision === null) throw new ReinsError("internal", "the controller returned no decision");
  const reply: TreeObject = Object.create(null);
  reply["v"] = new JsonNumber("1");
  reply["id"] = id;
  reply["state"] = objectTree(decision.state, "the controller state");
  reply["action"] = actionTree(decision.action);
  if (decision.emit !== undefined && decision.emit.length > 0) reply["emit"] = encoded(decision.emit, "the custom events");
  return reply;
}

/**
 * The DecideCall of a decide request as the runtime sends it (a JSON text or its tree), for
 * driving a controller without a runtime: tests, and tools that replay recorded exchanges. A
 * missing state is {} and a missing event is start. The request is not validated.
 */
export function decideCall(request: string | TreeObject, signal: AbortSignal = new AbortController().signal): DecideCall {
  const message = typeof request === "string" ? parseTree(request).value : request;
  if (!isTreeObject(message)) throw new TypeError("reins: a decide request is a JSON object");
  const input = message["input"] ?? null;
  const state = message["state"] ?? (Object.create(null) as TreeObject);
  const event = message["event"] ?? toTree({ type: "start" });
  const controller = message["controller"];
  const deadlineMs = deadlineOf(message);
  return {
    id: typeof message["id"] === "string" ? message["id"] : "",
    run: typeof message["run"] === "string" ? message["run"] : "",
    ...(typeof controller === "string" && controller !== "" ? { controller } : {}),
    input: toPlain(input),
    state: (isTreeObject(state) ? toPlain(state) : {}) as JsonObject,
    event: toPlain(event) as unknown as ControllerEvent,
    signals: toPlain(message["signals"] ?? []) as unknown as Signal[],
    ...(message["budget"] !== undefined ? { budget: toPlain(message["budget"]) as unknown as BudgetRemaining } : {}),
    ...(deadlineMs !== undefined ? { deadlineMs, deadline: Date.now() + deadlineMs } : {}),
    ...(isTreeObject(message["run_info"]) ? { runInfo: toPlain(message["run_info"]) as unknown as RunInfo } : {}),
    signal,
    raw: { input, state, event },
  };
}

/** The deadline_ms of a request (a positive integer), or undefined. */
export function deadlineOf(message: TreeObject): number | undefined {
  const value = message["deadline_ms"];
  const ms = value instanceof JsonNumber ? Number(value.text) : typeof value === "number" ? value : Number.NaN;
  return Number.isSafeInteger(ms) && ms >= 1 ? ms : undefined;
}
