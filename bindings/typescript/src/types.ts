// The data of the host API (sections 5, 8 and 10): constants and the shapes of what the runtime
// returns. Objects use the member names of the wire; members this binding does not know are kept.

import * as nodePath from "node:path";

import type { ErrorObject } from "./errors.ts";
import type { JsonObject, JsonValue } from "./json.ts";

/** The version of this binding, sent in hello as host.version unless the options say otherwise. */
export const VERSION = "0.1.0";

/** The protocol major version the binding speaks. */
export const PROTOCOL_VERSION = 1;

/** The state of a run (section 10.1). Completed, failed and cancelled are final. */
export const Status = {
  Running: "running",
  AwaitingApproval: "awaiting_approval",
  AwaitingInput: "awaiting_input",
  Completed: "completed",
  Failed: "failed",
  Cancelled: "cancelled",
} as const;

/** A run status. */
export type RunStatus = (typeof Status)[keyof typeof Status];

/** Whether a status is completed, failed or cancelled. */
export function isFinal(status: string): boolean {
  return status === Status.Completed || status === Status.Failed || status === Status.Cancelled;
}

/** The protocol capabilities of version 1 (section 3.3). */
export const Capability = {
  Model: "model",
  Tool: "tool",
  Finish: "finish",
  Fail: "fail",
  Input: "input",
  Checkpoint: "checkpoint",
  Signal: "signal",
  Emit: "emit",
  Children: "children",
  Verify: "verify",
  Workspaces: "workspaces",
  Budget: "budget",
  /** Member deadline_ms of the decide request (revision 1.4). */
  Deadline: "deadline",
  /**
   * Member run_info of the decide request (section 6.1, revision 1.4): the run's tools, the chat
   * features of its model roles, verify, grants and the controller's options (RunInfo).
   */
  RunInfo: "run_info",
} as const;

/**
 * The worker capability durable_leases (section 11.6, revision 1.4): a lease of a call of a tool
 * that is not idempotent survives a restart of the runtime. A remote worker lists it in its
 * announcement; it is not offered in hello.
 */
export const DURABLE_LEASES = "durable_leases";

/**
 * The worker capability policies (sections 7.2 and 11.6, revision 1.4): a worker serves policies.
 * A worker lists it, and provides.policies, only when the runtime's hello offered it; a remote
 * worker lists it in its first announcement and announces provides.policies in a second one once
 * the runtime's answer lists it.
 */
export const POLICIES = "policies";

/**
 * The host capability remote_workers (section 3.3, revision 1.3): runs may name remote workers.
 * Host capabilities are negotiated in the host hello only and never govern a run; over HTTP every
 * one of them is in effect.
 */
export const REMOTE_WORKERS = "remote_workers";

/**
 * The host capability worker_policies (section 3.3, revision 1.4): runs may name a policy a worker
 * serves (workerPolicy). A host offers it in hello by default.
 */
export const WORKER_POLICIES = "worker_policies";

/**
 * The host capability provide (section 8.15, revision 1.4): the host changes what it serves after
 * hello (Client.provide), and serves context builders and observers. On a worker connection it is
 * the worker capability of the same name (section 7.2). Over HTTP there is no provide request: a
 * remote worker announces again.
 */
export const PROVIDE = "provide";

/**
 * The host capability artifacts (section 7.10, revision 1.4): artifacts created and read during a
 * call in flight (put_artifact, artifact); on a worker connection the worker capability of the
 * same name. It never governs a run.
 */
export const ARTIFACTS = "artifacts";

/**
 * The host capabilities: negotiated in the host hello, never part of the negotiated set of a run.
 * Over HTTP every one is in effect (section 11.4), though provide and put_artifact have no HTTP
 * request.
 */
export const HOST_CAPABILITIES: readonly string[] = [REMOTE_WORKERS, WORKER_POLICIES, PROVIDE, ARTIFACTS];

/**
 * The features of the canonical chat shapes (section 7.7, revision 1.4) that a model provider
 * declares (ProvidedModel.features) and a run's model role has (RunInfo.models).
 */
export const ChatFeature = {
  /** Member structured of a chat request: one JSON value that satisfies a schema. */
  Structured: "structured",
  /** Image blocks. */
  Image: "image",
  /** Document blocks. */
  Document: "document",
} as const;

/** Capabilities that are always negotiated. */
export const BASE_CAPABILITIES: readonly string[] = ["model", "tool", "finish", "fail"];

/**
 * The controller capabilities of version 1, which the binding supports; a host offers them by
 * default (not the host capabilities, HOST_CAPABILITIES, nor the worker capabilities
 * durable_leases and policies).
 */
export const ALL_CAPABILITIES: readonly string[] = Object.values(Capability);

/** Side-effect classes that policy reasons about (section 5.2). */
export const Effect = {
  FSRead: "fs.read",
  FSWrite: "fs.write",
  Exec: "exec",
  Net: "net",
  Model: "model",
} as const;

/** Isolation levels a tool can require (section 10.12). */
export const Isolation = {
  None: "none",
  Process: "process",
  Sandbox: "sandbox",
} as const;

/** Policy and approval decisions. */
export const DecisionKind = {
  Allow: "allow",
  Deny: "deny",
  Defer: "defer",
} as const;

/** Names an implementation, for diagnostics. */
export interface PeerInfo {
  name: string;
  version: string;
}

/** A controller, model or policy a peer provides. */
export interface NamedItem {
  name: string;
  description?: string;
}

/**
 * A controller a host or a worker provides (revision 1.4): capabilities, when present, are those
 * it handles (an empty list: the base capabilities only); absent, it handles every capability.
 */
export interface ProvidedController {
  name: string;
  description?: string;
  capabilities?: string[];
}

/** A model provider a host or a worker provides (revision 1.4), with the chat features it supports. */
export interface ProvidedModel {
  name: string;
  description?: string;
  features?: string[];
}

/** The chat features of one model role of a run (RunInfo.models, revision 1.4). */
export interface RoleFeatures {
  role: string;
  features: string[];
}

/**
 * Declares a tool: typed input, typed output and side effects (section 5.2). Effects default to
 * none and the input schema to `{"type": "object"}`.
 */
export interface ToolSpec {
  name: string;
  description: string;
  input_schema?: JsonValue | object;
  output_schema?: JsonValue | object;
  effects?: string[];
  idempotent?: boolean;
  isolation?: string;
  /**
   * JSON Pointers into the arguments, each to a string or an array of strings holding a
   * workspace-relative path the call touches (protocol 1.3). With them, policy rules with
   * `paths` match the tool's calls and its approval requests carry the paths; without them the
   * runtime cannot tell which paths a call touches.
   */
  path_args?: string[];
}

/** Evidence a tool returns (section 5.3); the engine binds it to the call. */
export interface Evidence {
  name: string;
  passed: boolean;
  summary?: string;
  data?: unknown;
}

/** Evidence after the engine bound it to a call and a workspace revision. */
export interface BoundEvidence {
  name: string;
  passed: boolean;
  summary?: string;
  data?: JsonValue;
  call: string;
  effect: string;
  tool: string;
  workspace?: string;
  revision?: string;
  [extension: `x_${string}`]: JsonValue;
}

/** What a run consumed so far (section 5.1). */
export interface Usage {
  steps: number;
  input_tokens: number;
  output_tokens: number;
  cost_usd: number;
  elapsed_ms: number;
}

/** What one model call consumed. */
export interface ModelUsage {
  input_tokens: number;
  output_tokens: number;
  cache_read_tokens?: number;
  cache_write_tokens?: number;
  reasoning_tokens?: number;
  cost_usd?: number;
}

/** Describes an artifact the runtime stores (section 5.4). */
export interface ArtifactRef {
  ref: string;
  kind: string;
  bytes: number;
  media_type?: string;
  digest?: string;
}

/** One file a diff touches. */
export interface FileChange {
  path: string;
  change: string;
  from?: string;
}

/** References a unified diff that turns base_revision into revision. */
export interface DiffRef {
  ref: string;
  workspace: string;
  base_revision: string;
  revision: string;
  bytes?: number;
  digest?: string;
  files?: FileChange[];
}

/** The workspace a host attaches to a task (section 10.10). */
export interface WorkspaceSpec {
  /** "local" (in place), "disposable" (a private copy) or an "x_" kind. */
  kind: string;
  /** The absolute path of the directory; required for local and disposable. */
  root?: string;
  /** The side-effect classes permitted on the workspace. */
  grants?: string[];
  /** Options of the workspace implementation. */
  options?: Record<string, unknown>;
}

/**
 * A workspace that works on a private copy of root; the original is never changed. A relative root
 * is taken from the current directory of this process.
 */
export function disposable(root: string, ...grants: string[]): WorkspaceSpec {
  return { kind: "disposable", root: absolute(root), ...(grants.length > 0 ? { grants } : {}) };
}

/** A workspace that works in place on root. A relative root is taken from the current directory of this process. */
export function local(root: string, ...grants: string[]): WorkspaceSpec {
  return { kind: "local", root: absolute(root), ...(grants.length > 0 ? { grants } : {}) };
}

/**
 * A relative path, against the current directory. The runtime may be on another system, so a path
 * that is absolute by the rules of POSIX or of Windows stays as it is. So does one with a drive or a
 * leading backslash that is not absolute (`C:x`, `\x`), and an empty one: the runtime refuses them,
 * where a guess could mean another directory.
 */
function absolute(root: string): string {
  return /^(?:[/\\]|[A-Za-z]:|$)/.test(root) ? root : nodePath.resolve(root);
}

/** The scoped handle an adapter receives for one call (section 5.5). */
export interface WorkspaceHandle {
  id: string;
  kind: string;
  root?: string;
  revision: string;
  grants: string[];
}

/** The limits of a run. An absent member means no limit. */
export interface Budget {
  max_steps?: number;
  max_tokens?: number;
  max_elapsed_ms?: number;
  max_cost_usd?: number;
  max_concurrency?: number;
}

/** What is left of each configured limit (capability budget). */
export interface BudgetRemaining {
  steps?: number;
  tokens?: number;
  elapsed_ms?: number;
  cost_usd?: number;
}

/** A correction or a new constraint the host supplied, as a controller receives it. */
export interface Signal {
  id: string;
  input: JsonValue;
}

/** The answer to hello. */
export interface HelloResult {
  protocol: number;
  runtime: PeerInfo;
  capabilities: string[];
}

/** Where a run stands. */
export interface RunSnapshot {
  run: string;
  status: RunStatus;
  /** The sequence number of the run's last durable event. */
  seq: number;
}

/** The reply to signal. */
export interface SignalReceipt {
  signal: string;
  /** The sequence number of the signal.accepted event. */
  seq: number;
}

/** The reply to resolve. */
export interface ResolveResult {
  run: string;
  request: string;
  status: RunStatus;
  seq: number;
}

/** Kinds of pending requests. */
export const PendingKind = {
  Approval: "approval",
  Input: "input",
} as const;

/** An approval or input request that awaits resolve. */
export interface PendingRequest {
  /** "approval" or "input". */
  kind: string;
  id: string;
  /** The sequence number of the approval.requested or input.requested event. */
  seq: number;
  tool?: string;
  effect?: string;
  workspace?: string;
  workspace_revision?: string;
  patch_ref?: string;
  args?: JsonObject;
  args_ref?: string;
  args_hash?: string;
  effects?: string[];
  paths?: string[];
  base_hashes?: Record<string, string | null>;
  reason?: string;
  prompt?: string;
  schema?: JsonValue;
  expires_at?: string;
}

/** The reply to result: status, output, diffs, evidence, usage and error. */
export interface RunResult {
  run: string;
  status: RunStatus;
  /** The output of the accepted finish action; absent when there is none. */
  output?: JsonValue;
  /** The diffs of the candidate revision, or of the partial result. */
  diffs: DiffRef[];
  /** Evidence bound to that revision. */
  evidence: BoundEvidence[];
  usage: Usage;
  /** Set exactly when the status is failed. */
  error?: ErrorObject;
  /** The requests that await resolve. */
  pending: PendingRequest[];
}

/** The reply to artifact: part of an artifact's content. */
export interface ArtifactChunk {
  artifact: ArtifactRef;
  /** The offset of the first returned byte. */
  offset: number;
  /** The offset of the first byte not returned. */
  next: number;
  /** True when next is the size of the artifact. */
  eof: boolean;
  /** "utf8" (content is the text) or "base64". */
  encoding: string;
  content: string;
}

/** The bytes of an artifact chunk, decoded. */
export function chunkBytes(chunk: ArtifactChunk): Uint8Array {
  if (chunk.encoding === "base64") return decodeBase64(chunk.content);
  return new TextEncoder().encode(chunk.content);
}

function decodeBase64(text: string): Uint8Array {
  if (!/^[A-Za-z0-9+/]*={0,2}$/.test(text) || text.length % 4 !== 0) {
    throw new TypeError("the content is not base64");
  }
  const binary = atob(text);
  const bytes = new Uint8Array(binary.length);
  for (let index = 0; index < binary.length; index++) bytes[index] = binary.charCodeAt(index);
  return bytes;
}

/** An answer to a pending request: an approval response or an input response. */
export type Response =
  | { decision: "allow" | "deny"; reason?: string; identity?: string }
  | { value: unknown; identity?: string };

/** Approves an approval request. */
export function allow(options: { reason?: string; identity?: string } = {}): Response {
  return { decision: "allow", ...options };
}

/** Refuses an approval request; the controller receives denied (with the reason). */
export function deny(options: { reason?: string; identity?: string } = {}): Response {
  return { decision: "deny", ...options };
}

/** Answers an input request with a value, which must satisfy the request's schema. */
export function value(input: unknown, options: { identity?: string } = {}): Response {
  return { value: input, ...options };
}
