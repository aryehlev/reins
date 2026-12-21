// Revision 1.4 (phase 4): the run information a decide request carries (capability run_info,
// section 6.1), what a host provides after hello (host capability provide, section 8.15), context
// builders and observers (section 7.9), and artifacts created during a call (capability artifacts,
// section 7.10). These are the types and codecs; the connection serves them (internal/peer.ts).

import type { Verify } from "./config.ts";
import { ReinsError } from "./errors.ts";
import type { ContextItem, ReinsEvent } from "./events.ts";
import { segment } from "./http.ts";
import { def, validator } from "./internal/schema.ts";
import { type JsonObject, type JsonValue, digest, parseTree, stringify } from "./json.ts";
import type { ChatRequest } from "./served.ts";
import {
  type ArtifactChunk,
  type ArtifactRef,
  type NamedItem,
  type ProvidedController,
  type ProvidedModel,
  type RoleFeatures,
  type ToolSpec,
  type WorkspaceHandle,
  chunkBytes,
} from "./types.ts";

// ---------------------------------------------------------------------------------------------
// Run information (section 6.1)

/**
 * The member run_info of a decide request (capability run_info, revision 1.4): the run as the
 * runtime that sends the request resolved it. tools are in the order of config.tools (a tool the
 * runtime could not resolve is absent); models has one entry per model role; verify is
 * config.verify; grants is config.grants ([] when absent); options is
 * config.controller.options. It is computed when the run becomes active and never stored: a
 * controller must not let it change the actions it asked for before (a script's journal does not
 * record it).
 */
export interface RunInfo {
  tools: ToolSpec[];
  models: RoleFeatures[];
  grants: string[];
  verify?: Verify;
  options?: JsonObject;
  [member: string]: unknown;
}

/** The spec of the run's tool with the name, or undefined (also without run information). */
export function runInfoTool(info: RunInfo | undefined, name: string): ToolSpec | undefined {
  return info?.tools?.find((spec) => spec.name === name);
}

/** Whether the run has the tool. */
export function runInfoHasTool(info: RunInfo | undefined, name: string): boolean {
  return runInfoTool(info, name) !== undefined;
}

/** The names of the run's tools, in their order. */
export function runInfoToolNames(info: RunInfo | undefined): string[] {
  return (info?.tools ?? []).map((spec) => spec.name);
}

/** The chat features of the model role (ChatFeature); undefined when the run has no such role. */
export function runInfoFeatures(info: RunInfo | undefined, role: string): string[] | undefined {
  const entry = info?.models?.find((item) => item.role === role);
  return entry === undefined ? undefined : [...(entry.features ?? [])];
}

/** Whether the model role supports the chat feature. */
export function runInfoSupports(info: RunInfo | undefined, role: string, feature: string): boolean {
  return runInfoFeatures(info, role)?.includes(feature) ?? false;
}

/** The evidence names the verification gate requires; empty without a gate. */
export function runInfoVerifyRequire(info: RunInfo | undefined): string[] {
  return [...(info?.verify?.require ?? [])];
}

// ---------------------------------------------------------------------------------------------
// provide (section 8.15)

const KINDS = ["controllers", "tools", "models", "policies", "context_builders", "observers"] as const;

/**
 * What a host adds with provide (HostProvision): an item whose kind and name the host already
 * provides replaces it. Context builders and observers are served as the adapter capabilities
 * context:<name> and observer:<name>.
 */
export interface Provision {
  controllers?: ProvidedController[];
  tools?: ToolSpec[];
  models?: ProvidedModel[];
  policies?: NamedItem[];
  context_builders?: NamedItem[];
  observers?: NamedItem[];
}

/** The names a host stops providing with provide (HostWithdrawal), per kind. Unknown names are ignored. */
export interface Withdrawal {
  controllers?: string[];
  tools?: string[];
  models?: string[];
  policies?: string[];
  context_builders?: string[];
  observers?: string[];
}

/** The names a connection provides after a provide, per kind, each list sorted (ProvideResult.provides). */
export interface ProvidedNames {
  controllers: string[];
  tools: string[];
  models: string[];
  policies: string[];
  context_builders: string[];
  observers: string[];
}

/**
 * The params of provide: the provision's lists and the withdrawal's names that are not empty (a
 * withdrawal without repeats). Nothing to change is invalid_message (data.path "/params"): a
 * provide changes something.
 */
export function provideParams(provision?: Provision, withdrawal?: Withdrawal): JsonObject {
  const params: JsonObject = {};
  const provides: JsonObject = {};
  const withdraw: JsonObject = {};
  for (const kind of KINDS) {
    const items = provision?.[kind];
    if (items !== undefined && items.length > 0) provides[kind] = items as unknown as JsonValue;
    const names = withdrawal?.[kind];
    if (names !== undefined && names.length > 0) withdraw[kind] = [...new Set(names)];
  }
  if (Object.keys(provides).length > 0) params["provides"] = provides;
  if (Object.keys(withdraw).length > 0) params["withdraw"] = withdraw;
  if (Object.keys(params).length === 0) {
    throw new ReinsError("invalid_message", "a provide needs something to provide or to withdraw", { data: { path: "/params" } });
  }
  return params;
}

// ---------------------------------------------------------------------------------------------
// Context builders and observers (section 7.9)

/**
 * One invoke of a served context builder (ContextArgs): the model action to assemble the context
 * for. args are the action's args, usually a ChatRequest; maxTokens and maxBytes are
 * config.context.max_tokens and max_bytes; options are config.context.options; workspace is the
 * run's default workspace with at most the grant fs.read (absent when the run may not read it): a
 * builder never writes. deadline is in milliseconds since the epoch; signal aborts at it, on the
 * runtime's cancel and when the connection closes.
 */
export interface ContextRequest {
  id: string;
  run: string;
  effect: string;
  builder: string;
  role: string;
  args: JsonObject;
  maxTokens?: number;
  maxBytes?: number;
  options?: JsonValue;
  workspace?: WorkspaceHandle;
  deadline: number;
  signal: AbortSignal;
}

/** The args of a context request read as the canonical chat request. */
export function contextChat(request: ContextRequest): ChatRequest {
  return request.args as unknown as ChatRequest;
}

/**
 * What a context builder returns (section 7.9): the assembled args of the model call (a JSON
 * object, which must stay a chat request when it was one), the items the builder considered, as
 * the event context.assembled reports them, and the estimated size in tokens.
 */
export interface ContextValue {
  args: JsonObject | ChatRequest;
  items: ContextItem[];
  tokens?: number;
}

/** A context builder: an object with assemble, or a function (ContextBuilderFunction). */
export interface ContextBuilder {
  description?: string;
  assemble(request: ContextRequest): ContextValue | Promise<ContextValue>;
}

/** A context builder as a function. */
export type ContextBuilderFunction = (request: ContextRequest) => ContextValue | Promise<ContextValue>;

/**
 * One invoke of a served observer (ObserverArgs): committed, redacted events of one run, oldest
 * first and never empty, and dropped, the events of the run dropped since the previous batch
 * because the runtime's queue was full (0 for none). An observer cannot change a run; an error is
 * logged by the runtime and the batch is not sent again.
 */
export interface ObserverBatch {
  id: string;
  run: string;
  observer: string;
  events: ReinsEvent[];
  dropped: number;
  deadline: number;
  signal: AbortSignal;
}

/** An observer: an object with observe, or a function (ObserverFunction). */
export interface Observer {
  description?: string;
  observe(batch: ObserverBatch): void | Promise<void>;
}

/** An observer as a function. */
export type ObserverFunction = (batch: ObserverBatch) => void | Promise<void>;

// ---------------------------------------------------------------------------------------------
// Artifacts created during a call (section 7.10)

/** The bytes a worker's artifact read returns when it names no limit. */
export const DEFAULT_ARTIFACT_READ = 65536;
/** The most bytes one artifact read returns. */
export const MAX_ARTIFACT_READ = 1 << 20;

/**
 * The kinds of an artifact a host or a worker creates: never diff, which only the runtime creates
 * from a workspace.
 */
export const ArtifactKind = {
  /** One JSON text. */
  JSON: "json",
  /** UTF-8 text. */
  Text: "text",
  /** UTF-8 text, a log. */
  Log: "log",
  /** Bytes, sent as base64. */
  Binary: "binary",
} as const;

/**
 * An artifact a host or a worker creates during a call (ArtifactPut). encoding is utf8 (absent:
 * content is the text itself) or base64, which binary requires. Build it with artifactPut.
 */
export interface ArtifactPut {
  kind: string;
  content: string;
  encoding?: "utf8" | "base64";
  media_type?: string;
}

const fatal = new TextDecoder("utf-8", { fatal: true });

function utf8Text(bytes: Uint8Array, kind: string): string {
  try {
    return fatal.decode(bytes);
  } catch {
    throw new ReinsError("invalid_message", `a ${kind} artifact is UTF-8${kind === "json" ? "" : "; use binary"}`, { data: { path: "/content" } });
  }
}

/**
 * An artifact of kind (ArtifactKind):
 * - json: a JSON text (a string or UTF-8 bytes, which must parse) or any other value, written as
 *   its JSON text;
 * - text and log: a string, or bytes that are UTF-8;
 * - binary: bytes, sent as base64.
 * Anything else is invalid_message with data.path; mediaType, when given, must not be empty.
 */
export function artifactPut(kind: string, content: unknown, mediaType?: string): ArtifactPut {
  if (mediaType !== undefined && (typeof mediaType !== "string" || mediaType === "")) {
    throw new ReinsError("invalid_message", "the media type of an artifact is a non-empty string", { data: { path: "/media_type" } });
  }
  const media = mediaType === undefined ? {} : { media_type: mediaType };
  switch (kind) {
    case ArtifactKind.JSON: {
      let text: string;
      if (content instanceof Uint8Array || typeof content === "string") {
        text = typeof content === "string" ? content : utf8Text(content, kind);
        try {
          parseTree(text);
        } catch (error) {
          throw new ReinsError("invalid_message", `a json artifact is one JSON text: ${(error as Error).message}`, { data: { path: "/content" } });
        }
      } else {
        try {
          text = stringify(content);
        } catch (error) {
          throw new ReinsError("invalid_message", `the json artifact cannot be encoded: ${(error as Error).message}`, { data: { path: "/content" } });
        }
      }
      return { kind, content: text, ...media };
    }
    case ArtifactKind.Text:
    case ArtifactKind.Log: {
      if (content instanceof Uint8Array) return { kind, content: utf8Text(content, kind), ...media };
      if (typeof content !== "string") {
        throw new ReinsError("invalid_message", `a ${kind} artifact is text, not ${describe(content)}`, { data: { path: "/content" } });
      }
      return { kind, content, ...media };
    }
    case ArtifactKind.Binary: {
      if (!(content instanceof Uint8Array)) {
        throw new ReinsError("invalid_message", `a binary artifact is bytes, not ${describe(content)}`, { data: { path: "/content" } });
      }
      return { kind, encoding: "base64", content: Buffer.from(content.buffer, content.byteOffset, content.byteLength).toString("base64"), ...media };
    }
    default:
      throw new ReinsError("invalid_message", `kind: ${typeof kind === "string" ? JSON.stringify(kind) : describe(kind)} is not one of json, text, log, binary`, {
        data: { path: "/kind" },
      });
  }
}

/** The bytes of an artifact to create. */
export function artifactData(put: ArtifactPut): Uint8Array {
  if (put.encoding === "base64") return new Uint8Array(Buffer.from(put.content, "base64"));
  return new TextEncoder().encode(put.content);
}

function describe(value: unknown): string {
  if (value === null) return "null";
  if (Array.isArray(value)) return "an array";
  return `a ${typeof value}`;
}

/**
 * The params of the worker request artifact (section 7.10): invoke, the request in flight the
 * read belongs to, and the artifact; run absent means the run of the request, offset absent 0 and
 * limit absent DEFAULT_ARTIFACT_READ (at most MAX_ARTIFACT_READ; 0 returns the descriptor only).
 */
export interface WorkerArtifactParams {
  invoke: string;
  ref: string;
  run?: string;
  offset?: number;
  limit?: number;
}

/**
 * The lease step artifact_read (section 11.6): GET <worker path>/leases/<lease>/artifacts/<ref>
 * with offset, limit and run in the query, in that order, when given.
 */
export function leaseArtifactRead(workerPath: string, lease: string, params: WorkerArtifactParams): { method: "GET"; target: string } {
  const query: string[] = [];
  if (params.offset !== undefined) query.push(`offset=${Math.trunc(params.offset)}`);
  if (params.limit !== undefined) query.push(`limit=${Math.trunc(params.limit)}`);
  if (params.run !== undefined) query.push(`run=${segment(params.run)}`);
  const target = `${workerPath}/leases/${segment(lease)}/artifacts/${segment(params.ref)}`;
  return { method: "GET", target: query.length === 0 ? target : `${target}?${query.join("&")}` };
}

/** The lease step artifact_put (section 11.6): POST <worker path>/leases/<lease>/artifacts with the ArtifactPut. */
export function leaseArtifactPut(workerPath: string, lease: string, put: ArtifactPut): { method: "POST"; target: string; body: ArtifactPut } {
  return { method: "POST", target: `${workerPath}/leases/${segment(lease)}/artifacts`, body: { ...put } };
}

/** How a CallArtifacts creates an artifact: the params of put_artifact without invoke; the descriptor. */
export type PutArtifact = (put: ArtifactPut) => Promise<unknown>;

/** How a CallArtifacts reads a chunk: the params of the read; the ArtifactChunk. */
export type ReadArtifact = (params: { ref: string; run?: string; offset?: number; limit?: number }) => Promise<unknown>;

/**
 * The artifacts of one request in flight (section 7.10, revision 1.4): call.artifacts of a served
 * tool (ToolCall) and of a served controller (DecideCall, which reads but creates none). It is
 * valid while the handler runs.
 * - On the host connection put is the host operation put_artifact naming the call's invoke (host
 *   capability artifacts; the runtime answers unsupported_capability without it) and read the
 *   host operation artifact (section 8.11).
 * - A worker on a pipe sends the worker requests put_artifact and artifact once the worker
 *   capability artifacts is negotiated, which serve does when the runtime offers it; before, both
 *   fail with unsupported_capability (data.capability artifacts) without sending anything.
 * - A remote worker (serveHTTP, Client.connectHTTP with worker) uses the lease steps artifact_put
 *   and artifact_read of the request's lease (section 11.6).
 * The runtime bounds what a call may put and read (artifacts.* settings): over a bound it answers
 * validation_failed with data.reason too_large or too_many. A read of an artifact the request
 * does not name, which the call did not create, is not_found.
 */
export class CallArtifacts {
  /**
   * The request in flight the artifacts belong to: the invoke or decide request's ID on its
   * connection; over HTTP the lease.
   */
  readonly invoke: string;
  /** The run of the request. */
  readonly run: string;
  /** Whether the request may create artifacts: a tool's invoke may, a decide request may not. */
  readonly create: boolean;
  readonly #put: PutArtifact;
  readonly #read: ReadArtifact;

  constructor(invoke: string, run: string, create: boolean, put: PutArtifact, read: ReadArtifact) {
    this.invoke = invoke;
    this.run = run;
    this.create = create;
    this.#put = put;
    this.#read = read;
  }

  /**
   * Creates the artifact (artifactPut builds one) and returns its descriptor. Putting the same
   * content twice gives the same reference (artifacts are content-addressed). A kind a peer may
   * not create (diff) or a put that does not validate is invalid_message with data.path, before
   * anything is sent; in a decide request, conflict with data.reason not_in_flight.
   */
  async put(put: ArtifactPut): Promise<ArtifactRef> {
    if (!this.create) {
      throw new ReinsError("conflict", "a decide request reads artifacts but creates none", { data: { reason: "not_in_flight", invoke: this.invoke } });
    }
    const problem = validator().validate(def("adapter.schema.json", "PutArtifactParams"), { invoke: this.invoke, ...put });
    if (problem !== undefined) {
      throw new ReinsError("invalid_message", `the artifact put is not valid: ${problem.message}`, { data: { path: problem.path } });
    }
    return (await this.#put({ ...put })) as ArtifactRef;
  }

  /** put of artifactPut(kind, content, mediaType). */
  async putValue(kind: string, content: unknown, mediaType?: string): Promise<ArtifactRef> {
    return this.put(artifactPut(kind, content, mediaType));
  }

  /**
   * One chunk of an artifact of the request's run, or of options.run when it is a descendant
   * (section 7.10): offset absent means 0, limit absent DEFAULT_ARTIFACT_READ (at most
   * MAX_ARTIFACT_READ; 0 reads the descriptor only).
   */
  async read(ref: string, options: { run?: string; offset?: number; limit?: number } = {}): Promise<ArtifactChunk> {
    const { run, offset, limit } = options;
    if (limit !== undefined && (!Number.isSafeInteger(limit) || limit < 0 || limit > MAX_ARTIFACT_READ)) {
      throw new ReinsError("invalid_message", `limit is 0 to ${MAX_ARTIFACT_READ}`, { data: { path: "/limit" } });
    }
    if (offset !== undefined && (!Number.isSafeInteger(offset) || offset < 0)) {
      throw new ReinsError("invalid_message", "offset is an integer, at least 0", { data: { path: "/offset" } });
    }
    return (await this.#read({
      ref,
      ...(run !== undefined ? { run } : {}),
      ...(offset !== undefined ? { offset } : {}),
      ...(limit !== undefined ? { limit } : {}),
    })) as ArtifactChunk;
  }

  /**
   * A whole artifact, read in chunks of MAX_ARTIFACT_READ bytes and checked against its
   * descriptor (size and digest; a mismatch is internal with data.reason artifact_mismatch).
   * Every chunk counts toward the runtime's artifacts.call_reads.
   */
  async readAll(ref: string, options: { run?: string } = {}): Promise<{ content: Uint8Array; artifact: ArtifactRef }> {
    const parts: Uint8Array[] = [];
    let total = 0;
    let offset = 0;
    const mismatch = (message: string) => new ReinsError("internal", `the artifact ${ref} ${message}`, { data: { ref, reason: "artifact_mismatch" } });
    for (;;) {
      const chunk = await this.read(ref, { ...options, offset, limit: MAX_ARTIFACT_READ });
      let data: Uint8Array;
      try {
        data = chunkBytes(chunk);
      } catch (error) {
        throw new ReinsError("invalid_message", `the artifact content cannot be decoded: ${(error as Error).message}`);
      }
      if (chunk.offset !== offset || data.length !== chunk.next - chunk.offset) {
        throw mismatch(`was read at ${offset} but its chunk runs from ${chunk.offset} to ${chunk.next}`);
      }
      parts.push(data);
      total += data.length;
      if (chunk.eof) {
        const content = new Uint8Array(total);
        let at = 0;
        for (const part of parts) {
          content.set(part, at);
          at += part.length;
        }
        const expected = chunk.artifact.digest;
        if (total !== chunk.artifact.bytes || (expected !== undefined && expected !== "" && digest(content) !== expected)) {
          throw mismatch("does not match its descriptor");
        }
        return { content, artifact: chunk.artifact };
      }
      if (chunk.next <= offset) throw new ReinsError("internal", "the artifact read made no progress", { data: { ref, reason: "artifact_mismatch" } });
      offset = chunk.next;
    }
  }
}
