// Controllers written as straight-line async code, run by deterministic journal replay with the
// script journal of protocol section 6.8 (revision 1.4). The Rust reference implementation
// (reins_core::script), the Go and the Python bindings keep the same journal: a state written by
// any of them can be continued by the others.

import { type ErrorObject, ReinsError, describeThrown, errorFor } from "./errors.ts";
import {
  EncodeError,
  type JsonValue,
  type Tree,
  type TreeObject,
  canonical,
  digest,
  isTreeObject,
  parseTree,
  quote,
  serdeText,
  toPlain,
  toTree,
  utf8Length,
} from "./json.ts";
import { def, validator } from "./internal/schema.ts";
import { type RunInfo, runInfoFeatures, runInfoHasTool, runInfoVerifyRequire } from "./extensions.ts";
import type { Action, ChildResult, ChildSpec, Controller, DecideCall, Decision, EmitItem, SpawnedChild } from "./served.ts";
import type { BoundEvidence, ToolSpec } from "./types.ts";

/**
 * The default bound of the state a script controller writes: 1 MiB, measured as the length in
 * bytes of its RFC 8785 form (section 6.8.7).
 */
export const DEFAULT_JOURNAL_LIMIT = 1 << 20;

/** The smallest journal bound a script controller takes: 1 KiB. Smaller values are raised to it. */
export const MIN_JOURNAL_LIMIT = 1 << 10;

/** The largest journal bound a script controller takes: 8 MiB. Larger values are lowered to it. */
export const MAX_JOURNAL_LIMIT = 8 << 20;

/** The rounds of input ctx.mcpCall answers before it gives up (section 6.8.8). */
export const DEFAULT_MCP_ROUNDS = 8;

/** The most rounds of input ctx.mcpCall answers; more are lowered to it. */
export const MAX_MCP_ROUNDS = 64;

/**
 * The protocol capabilities a script controller uses, the same as the Rust and Go script
 * controllers': children (spawn and join) and run_info (ctx.runInfo, never journaled), not signal
 * (a signal's arrival is not part of the journal), verify or budget.
 */
export const SCRIPT_CAPABILITIES: readonly string[] = Object.freeze([
  "model",
  "tool",
  "finish",
  "fail",
  "emit",
  "input",
  "checkpoint",
  "workspaces",
  "children",
  "run_info",
]);

/** The tool that discards a workspace of the run (tools.DISCARD, section 5, P7). */
const DISCARD = "workspace.discard";

/** ScriptContext's answer to whether the end of a trial discards its workspace (Trial[Symbol.asyncDispose]). */
const SHOULD_DISCARD = Symbol("shouldDiscard");

/**
 * The data.reason of the internal error a script controller fails a decide request with
 * (section 6.8.7).
 */
export const ScriptErrorReason = {
  /**
   * A replayed action differs from the journal entry data.step, or the script ended before the
   * end of its journal (data.step is then the first entry it did not reach).
   */
  NotDeterministic: "not_deterministic",
  /** The event does not answer the pending action. */
  UnexpectedEvent: "unexpected_event",
  /** The state is not a script's state, or a journal entry's outcome cannot be read. */
  BadJournal: "bad_journal",
  /** The script asked for an action, or ended in a way, it cannot describe. */
  BadArguments: "bad_arguments",
  /** The script awaited something other than its context. */
  AwaitedOutside: "awaited_outside",
  /** The state the decision would write is longer than the journal bound (data.limit, data.size). */
  JournalLimit: "journal_limit",
} as const;

/** A data.reason of a script controller's error. */
export type ScriptErrorReason = (typeof ScriptErrorReason)[keyof typeof ScriptErrorReason];

/** Every script error reason, in the order of the specification. */
export const SCRIPT_ERROR_REASONS: readonly ScriptErrorReason[] = Object.freeze(Object.values(ScriptErrorReason));

/**
 * The reason of an error a script controller returned (its code is internal and its data.reason
 * one of the reasons), else undefined.
 */
export function scriptErrorReason(error: unknown): ScriptErrorReason | undefined {
  if (!(error instanceof ReinsError) || error.code !== "internal" || error.data === undefined) return undefined;
  const reason = error.data["reason"];
  return SCRIPT_ERROR_REASONS.find((known) => known === reason);
}

/**
 * A controller written as straight-line code. It asks for actions through the ScriptContext and
 * ends the run by returning ctx.success, ctx.successIn, ctx.blocked or ctx.fail. A thrown
 * ReinsError (for example a failed action it does not catch) fails the run with blocked and the
 * error in data.cause; any other thrown value, or a script that returns no outcome, fails the
 * decide call with internal without data.reason.
 */
export type ScriptFunction = (ctx: ScriptContext) => Outcome | Promise<Outcome>;

/** How a script ends the run. Build it with the ScriptContext's success, successIn, blocked or fail. */
export class Outcome {
  /** "finish" or "fail". */
  readonly kind: "finish" | "fail";
  /** The output of a finish. */
  readonly output: Tree;
  /** The workspace that holds the candidate revision of a finish, when it is not the default one. */
  readonly workspace: string | undefined;
  /** The error of a fail. */
  readonly error: ReinsError | undefined;

  private constructor(kind: "finish" | "fail", output: Tree, workspace: string | undefined, error: ReinsError | undefined) {
    this.kind = kind;
    this.output = output;
    this.workspace = workspace;
    this.error = error;
  }

  /** @internal */
  static finish(output: Tree, workspace: string | undefined): Outcome {
    return new Outcome("finish", output, workspace, undefined);
  }

  /** @internal */
  static fail(error: ReinsError): Outcome {
    return new Outcome("fail", null, undefined, error);
  }

  /** The action that ends the run. */
  action(): Action {
    if (this.kind === "fail") return { type: "fail", error: this.error!.toJSON() };
    return this.workspace === undefined
      ? { type: "finish", output: this.output }
      : { type: "finish", output: this.output, workspace: this.workspace };
  }
}

/**
 * The value and the bound evidence of a tool action. Encoded as JSON (for example as a member of
 * a script's output) it is its value.
 */
export class ToolOutcome {
  /** The tool's value; null when it returned none. */
  readonly value: JsonValue;
  /** The evidence the engine bound, or null when there is none. */
  readonly evidence: BoundEvidence[] | null;
  /** The value as the journal holds it, numbers kept exactly. */
  readonly raw: Tree;

  /** @internal */
  constructor(raw: Tree, evidence: BoundEvidence[] | null) {
    this.raw = raw;
    this.value = toPlain(raw);
    this.evidence = evidence;
  }

  toJSON(): Tree {
    return this.raw;
  }
}

/**
 * The change of a trial workspace. As JSON it is {"workspace": <id>}; the diff itself reaches the
 * host as the run result's diffs when the run finishes in that workspace.
 */
export class TrialDiff {
  readonly workspace: string;

  constructor(workspace: string) {
    this.workspace = workspace;
  }

  toJSON(): { workspace: string } {
    return { workspace: this.workspace };
  }
}

/** A fork of the run's workspace for one attempt (ctx.workspace.trial). */
export class Trial {
  readonly workspace: string;
  readonly #ctx: ScriptContext;

  /** @internal */
  constructor(ctx: ScriptContext, workspace: string) {
    this.#ctx = ctx;
    this.workspace = workspace;
  }

  /** Executes a tool in the trial workspace. */
  tool(name: string, args?: unknown): Promise<ToolOutcome> {
    return this.#ctx.toolIn(this.workspace, name, args);
  }

  /** The trial's change: put it in the output of ctx.success to finish in this workspace. */
  get diff(): TrialDiff {
    return new TrialDiff(this.workspace);
  }

  /**
   * Ends the run with finish for the trial's candidate revision. The trial is then selected: its
   * end (Symbol.asyncDispose) leaves it.
   */
  success(output?: unknown): Outcome {
    return this.#ctx.success(output, { workspace: this.workspace });
  }

  /**
   * Discards the trial's workspace now (the tool workspace.discard on it, a journaled tool
   * action): the fork's files are deleted and later actions on it fail. The trial's end does
   * nothing after it.
   */
  discard(): Promise<ToolOutcome> {
    return this.#ctx.toolIn(this.workspace, DISCARD);
  }

  /**
   * The end of the trial (`await using trial = await ctx.workspace.trial(patch)`, or a call in a
   * finally block on a runtime without `await using`): discards the fork (the tool
   * workspace.discard on it, a journaled tool action) unless it was selected for the run's outcome
   * (trial.success, or ctx.success naming the trial), it was discarded already (trial.discard, or
   * the tool workspace.discard on it), or the run does not have the tool: without run information
   * (capability run_info) or when it does not list workspace.discard, the fork stays until the
   * run's workspaces are released, as before revision 1.4. While the script is suspended at an
   * action, or its replay is broken, nothing is discarded. Run information is not journaled, so
   * while the journal still records later steps the end follows the journal instead: it discards
   * exactly when the next recorded step is workspace.discard. A discard that fails does not change
   * the script's outcome: the fork then stays until the run's workspaces are released.
   */
  async [Symbol.asyncDispose](): Promise<void> {
    if (!this.#ctx[SHOULD_DISCARD](this.workspace)) return;
    try {
      await this.discard();
    } catch (error) {
      // A failed discard (journaled) leaves the fork until the run's workspaces are released; it
      // is not the script's outcome.
      if (!(error instanceof ReinsError)) throw error;
    }
  }

  toJSON(): { workspace: string } {
    return { workspace: this.workspace };
  }
}

/** ctx.workspace: trials. */
export interface ScriptWorkspaces {
  /**
   * Forks the run's workspace (the tool workspace.fork), applies patch to the fork
   * (workspace.apply_patch) when one is given, and returns the Trial. patch is the text of a
   * unified diff or an object with a patch member. Every trial forks the run's workspace, so each
   * starts from the same base revision. Hold it with `await using` (or call its
   * Symbol.asyncDispose in a finally block): at its end the fork is discarded when the run has the
   * tool workspace.discard and the run's outcome does not name the trial (see Trial).
   */
  trial(patch?: string | { patch: string } | null): Promise<Trial>;
}

interface Request {
  kind: string;
  name: string | undefined;
  args: string;
  action: Action;
}

class Replay {
  readonly journal: Tree[];
  cursor = 0;
  requested: Request | undefined;
  emits: EmitItem[] = [];
  /** Why the replay cannot continue. The first reason is kept. */
  broken: ReinsError | undefined;
  /** Set when the decision is taken: later calls of a script that awaited something else do nothing. */
  sealed = false;

  constructor(journal: Tree[]) {
    this.journal = journal;
  }

  /** Whether the script is suspended, the replay broken or the decision taken: later actions are not asked for. */
  get stopped(): boolean {
    return this.sealed || this.broken !== undefined || this.requested !== undefined;
  }

  /** Stops the replay with error (the decide call fails with it) unless it already stopped. */
  breakWith(error: ReinsError): ReinsError {
    if (!this.stopped) this.broken = error;
    return error;
  }
}

function scriptError(reason: ScriptErrorReason, message: string, data: Record<string, unknown> = {}): ReinsError {
  return new ReinsError("internal", message, { data: { reason, ...data } });
}

/** An internal error without a reason: the script itself failed (it threw, or returned no outcome). */
function internal(message: string): ReinsError {
  return new ReinsError("internal", message);
}

function notDeterministic(step: number, message: string): ReinsError {
  return scriptError(ScriptErrorReason.NotDeterministic, `the script is not deterministic: ${message}`, { step });
}

function badArguments(message: string): ReinsError {
  return scriptError(ScriptErrorReason.BadArguments, message);
}

function badJournal(message: string): ReinsError {
  return scriptError(ScriptErrorReason.BadJournal, message);
}

function unexpectedEvent(message: string): ReinsError {
  return scriptError(ScriptErrorReason.UnexpectedEvent, message);
}

const NAME = /^[A-Za-z0-9_][A-Za-z0-9_.-]{0,127}$/;
const WORKSPACE = /^[!-~]{1,200}$/;
const DIGEST = /^sha256:[0-9a-f]{64}$/;
const JOURNALED: readonly string[] = ["model", "tool", "input", "checkpoint", "spawn", "join"];

function checkName(text: unknown): string {
  if (typeof text !== "string" || !NAME.test(text)) {
    throw badArguments(`${quote(String(text))} is not a valid name`);
  }
  return text;
}

function checkWorkspace(workspace: unknown): string {
  if (typeof workspace !== "string" || !WORKSPACE.test(workspace)) {
    throw badArguments(`${quote(String(workspace))} is not a workspace ID`);
  }
  return workspace;
}

/** value as a JSON tree, or bad_arguments when it cannot be encoded. */
function encode(value: unknown, what: string): Tree {
  try {
    return toTree(value);
  } catch (error) {
    if (error instanceof EncodeError || error instanceof TypeError || error instanceof RangeError) {
      throw badArguments(`${what} cannot be encoded: ${error.message}`);
    }
    throw error;
  }
}

/** The arguments as a JSON object: null is {}, anything else that is not an object is bad_arguments. */
function scriptArgs(args: unknown, what: string): TreeObject {
  const tree = encode(args, `the arguments of ${what}`);
  if (tree === null) return Object.create(null) as TreeObject;
  if (isTreeObject(tree)) return tree;
  throw badArguments(`the arguments of ${what} must be a JSON object, not ${serdeText(tree)}`);
}

function argsDigest(args: TreeObject): string {
  return digest(canonical(args));
}

function member(value: Tree | undefined, key: string): [Tree | undefined, boolean] {
  if (!isTreeObject(value) || !Object.hasOwn(value, key)) return [undefined, false];
  return [value[key]!, true];
}

/** A member that is a string, else undefined (a name that is not a string counts as absent). */
function text(value: Tree | undefined, key: string): string | undefined {
  const [found] = member(value, key);
  return typeof found === "string" ? found : undefined;
}

/** The object whose digest is the args of a journal entry for the action (section 6.8.4). */
function keyedArgs(action: Record<string, unknown>): TreeObject | undefined {
  const keyed = Object.create(null) as TreeObject;
  switch (action["type"]) {
    case "model":
    case "tool": {
      const args = toTree(action["args"] ?? null);
      if (isTreeObject(args)) Object.assign(keyed, args);
      const workspace = action["workspace"];
      if (action["type"] === "tool" && workspace !== undefined && workspace !== null) keyed["\u0000workspace"] = toTree(workspace);
      return keyed;
    }
    case "input":
      keyed["prompt"] = toTree(action["prompt"] ?? null);
      if (action["schema"] !== undefined && action["schema"] !== null) keyed["schema"] = toTree(action["schema"]);
      return keyed;
    case "checkpoint":
      keyed["label"] = toTree(action["label"] ?? null);
      return keyed;
    case "spawn":
      keyed["children"] = toTree(action["children"] ?? null);
      return keyed;
    case "join": {
      const runs = action["runs"];
      if (Array.isArray(runs) && runs.length > 0) keyed["runs"] = toTree(runs);
      return keyed;
    }
    default:
      return undefined;
  }
}

/**
 * The args digest a journal records for an action (section 6.8.4): the SHA-256 of the RFC 8785
 * form of the action's arguments, with "\u0000workspace" added for a tool on a named workspace;
 * {"prompt"}, plus "schema" when one is given, for input; {"label"} (null without a label) for
 * checkpoint; {"children"} for spawn; {"runs"}, or {} without runs, for join. undefined for an
 * action a journal does not record (finish, fail).
 */
export function actionDigest(action: Action | Record<string, unknown>): string | undefined {
  const keyed = keyedArgs(action as Record<string, unknown>);
  return keyed === undefined ? undefined : argsDigest(keyed);
}

/** The length in bytes of the RFC 8785 form of a state: what the journal bound measures. */
export function journalSize(state: unknown): number {
  return utf8Length(canonical(state));
}

/**
 * Whether value is a journal entry or a pending action as section 6.8.2 requires of every reader:
 * an object with a type a journal records and an args digest.
 */
function recordable(value: Tree | undefined): boolean {
  const kind = text(value, "type");
  const args = text(value, "args");
  return kind !== undefined && JOURNALED.includes(kind) && args !== undefined && DIGEST.test(args);
}

/** Compares strings by code point, as Rust orders the members of a map. */
function byCodePoint(a: string, b: string): number {
  const left = Array.from(a, (character) => character.codePointAt(0)!);
  const right = Array.from(b, (character) => character.codePointAt(0)!);
  for (let index = 0; index < Math.min(left.length, right.length); index++) {
    if (left[index] !== right[index]) return left[index]! - right[index]!;
  }
  return left.length - right.length;
}

/** The journal and pending action of a state, or bad_journal (section 6.8.2). */
function readState(state: Tree | undefined): [Tree[], TreeObject | undefined] {
  if (!isTreeObject(state)) throw badJournal("the script state is not an object");
  const extra = Object.keys(state)
    .filter((key) => key !== "journal" && key !== "pending")
    .sort(byCodePoint);
  if (extra.length > 0) {
    throw badJournal(`the script state has the member ${quote(extra[0]!)}; it holds journal and pending only`);
  }
  let journal: Tree[];
  if (!Object.hasOwn(state, "journal")) journal = [];
  else if (Array.isArray(state["journal"])) {
    if (!state["journal"].every((entry) => recordable(entry))) throw badJournal("an entry of the script journal is not an entry");
    journal = [...state["journal"]];
  } else throw badJournal("the script journal is not an array");
  if (!Object.hasOwn(state, "pending")) return [journal, undefined];
  const pending = state["pending"];
  if (!recordable(pending)) throw badJournal("the pending action of the script is not an action");
  return [journal, pending as TreeObject];
}

/**
 * A copy of an object without the named members whose value is null: the Rust controller reads
 * a journal with serde, for which a null optional member is an absent one.
 */
function withoutNulls(value: Tree | undefined, ...optional: string[]): Tree | undefined {
  if (!isTreeObject(value)) return value;
  const copied: TreeObject = Object.create(null);
  for (const key of Object.keys(value)) {
    if (optional.includes(key) && value[key] === null) continue;
    copied[key] = value[key]!;
  }
  return copied;
}

/**
 * The journal entry of an event, before its args: the event without its null members (other than
 * value), and without the null optional members of its error and evidence (section 6.8.3).
 */
function entryOf(event: TreeObject): TreeObject {
  const entry: TreeObject = Object.create(null);
  for (const key of Object.keys(event)) {
    let value = event[key]!;
    if (value === null && key !== "value") continue;
    if (key === "error") value = withoutNulls(value, "retryable", "data")!;
    else if (key === "evidence" && Array.isArray(value)) {
      value = value.map((item) => withoutNulls(item, "summary", "workspace", "revision")!);
    }
    entry[key] = value;
  }
  return entry;
}

/**
 * The data of the journaled errors as the journal holds it, numbers kept exactly: ctx.mcpCall
 * reads an MCP server's input requests from it.
 */
const journaledData = new WeakMap<ReinsError, TreeObject>();

/** The error journal entry position records, or bad_journal. */
function journaledError(failure: Tree, position: number): ReinsError {
  const cleaned = withoutNulls(failure, "retryable", "data");
  if (validator().validate(def("common.schema.json", "Error"), cleaned) !== undefined) {
    throw badJournal(`journal entry ${position} holds an unreadable error`);
  }
  const error = ReinsError.fromObject(toPlain(cleaned!) as unknown as ErrorObject);
  const [data] = member(cleaned, "data");
  if (isTreeObject(data)) journaledData.set(error, data);
  return error;
}

/**
 * The value of a spawn or join entry without the null members that a child result, its diffs and
 * its evidence may leave out (a null optional member counts as absent, as for the other readers).
 */
function withoutChildNulls(value: Tree): Tree {
  if (!isTreeObject(value) || !Array.isArray(value["children"])) return value;
  const children = value["children"].map((child) => {
    const cleaned = withoutNulls(child, "error")!;
    if (!isTreeObject(cleaned)) return cleaned;
    const diffs = cleaned["diffs"];
    if (Array.isArray(diffs)) cleaned["diffs"] = diffs.map((diff) => withoutNulls(diff, "bytes", "digest", "files")!);
    const evidence = cleaned["evidence"];
    if (Array.isArray(evidence)) {
      cleaned["evidence"] = evidence.map((item) => withoutNulls(item, "summary", "workspace", "revision")!);
    }
    return cleaned;
  });
  const copied: TreeObject = Object.assign(Object.create(null) as TreeObject, value);
  copied["children"] = children;
  return copied;
}

/** One request of an MCP server's input_required failure: an elicitation or a sampling request. */
interface McpRequest {
  key: string;
  prompt: string;
  /** The schema of an elicitation; null without one. */
  schema: Tree;
  /** The role of a sampling request; undefined for an elicitation. */
  role: string | undefined;
  body: TreeObject | undefined;
}

/**
 * The continuation and the requests of an input_required failure, in RFC 8785 order of their keys
 * (UTF-16 code units), or undefined when they cannot be read (section 6.8.8).
 */
function inputRequests(data: TreeObject): { continuation: string; requests: McpRequest[] } | undefined {
  const continuation = data["continuation"];
  const asked = data["input_requests"];
  if (typeof continuation !== "string" || !isTreeObject(asked) || Object.keys(asked).length === 0) return undefined;
  const requests: McpRequest[] = [];
  for (const key of Object.keys(asked)) {
    const item = asked[key];
    if (!isTreeObject(item)) return undefined;
    const kind = item["kind"];
    if (kind === "elicitation") {
      const prompt = item["prompt"];
      const schema = Object.hasOwn(item, "schema") ? item["schema"]! : null;
      if (typeof prompt !== "string" || !(schema === null || typeof schema === "boolean" || isTreeObject(schema))) return undefined;
      requests.push({ key, prompt, schema, role: undefined, body: undefined });
    } else if (kind === "sampling") {
      const role = item["role"];
      const body = item["request"];
      if (typeof role !== "string" || !NAME.test(role) || !isTreeObject(body)) return undefined;
      requests.push({ key, prompt: "", schema: null, role, body });
    } else {
      return undefined;
    }
  }
  // The default sort compares UTF-16 code units, the order of RFC 8785.
  requests.sort((a, b) => (a.key < b.key ? -1 : a.key > b.key ? 1 : 0));
  return { continuation, requests };
}

/** The evidence journal entry position records, or bad_journal. */
function journaledEvidence(evidence: Tree, position: number): BoundEvidence[] {
  if (!Array.isArray(evidence)) throw badJournal(`journal entry ${position} holds unreadable evidence`);
  const items: BoundEvidence[] = [];
  for (const item of evidence) {
    const cleaned = withoutNulls(item, "summary", "workspace", "revision");
    if (validator().validate(def("common.schema.json", "BoundEvidence"), cleaned) !== undefined) {
      throw badJournal(`journal entry ${position} holds unreadable evidence`);
    }
    items.push(toPlain(cleaned!) as unknown as BoundEvidence);
  }
  return items;
}

/** What a journal entry records: its value and evidence, or its error. */
interface Recorded {
  value: Tree;
  evidence: BoundEvidence[] | null;
  error: ReinsError | undefined;
}

/** What journal entry position records; throws bad_journal when its outcome cannot be read. */
function readEntry(entry: Tree, position: number): Recorded {
  const [failure] = member(entry, "error");
  if (failure !== undefined && failure !== null) {
    return { value: null, evidence: null, error: journaledError(failure, position) };
  }
  const [evidence] = member(entry, "evidence");
  const [value, hasValue] = member(entry, "value");
  return {
    value: hasValue ? value! : null,
    evidence: evidence === undefined || evidence === null ? null : journaledEvidence(evidence, position),
    error: undefined,
  };
}

/**
 * The promise of a ctx action. Like a Rust future and a Python awaitable, it does nothing until it
 * is first awaited (or then, catch or finally is called on it): only then does the action take
 * its step of the journal. A script that creates two actions and awaits the second first thus
 * asks for the second first, as in Rust and Python; an action that is never awaited is never
 * asked for. (A Go script's calls block, so there a call is its await.)
 */
class LazyStep<T> extends Promise<T> {
  #perform: (() => Promise<T>) | undefined;
  readonly #settle: (value: T | PromiseLike<T>) => void;

  constructor(perform: () => Promise<T>) {
    let settle!: (value: T | PromiseLike<T>) => void;
    super((resolve) => {
      settle = resolve;
    });
    this.#settle = settle;
    this.#perform = perform;
  }

  override then<A = T, B = never>(
    onFulfilled?: ((value: T) => A | PromiseLike<A>) | null,
    onRejected?: ((reason: unknown) => B | PromiseLike<B>) | null,
  ): Promise<A | B> {
    const perform = this.#perform;
    if (perform !== undefined) {
      this.#perform = undefined;
      this.#settle(perform());
    }
    return super.then(onFulfilled, onRejected);
  }
}
// Promises derived from a step (by then, catch and finally) are plain promises: they never
// construct a LazyStep, whose constructor takes a step, not an executor.
Object.defineProperty(LazyStep, Symbol.species, { get: () => Promise });

/**
 * What an action's outcome function throws when the recorded outcome cannot be read: it has broken
 * the replay, and the script is suspended at the action.
 */
const SUSPEND = Symbol("suspend");

/** A promise that never settles: the script is suspended at the call that returned it. */
function suspended<T>(): Promise<T> {
  return new Promise<T>(() => {});
}

/** A rejected promise that does not count as unhandled when the script never awaits it. */
function rejected<T>(error: unknown): Promise<T> {
  const promise = Promise.reject(error) as Promise<T>;
  promise.catch(() => {});
  return promise;
}

const nextMacrotask: () => Promise<void> =
  typeof setImmediate === "function"
    ? () => new Promise((resolve) => setImmediate(resolve))
    : () => new Promise((resolve) => setTimeout(resolve, 0));

/** What a script receives: the task input and the actions. Every replay gets a fresh one. */
export class ScriptContext {
  /** The run's ID. */
  readonly run: string;
  /** The task input, identical in every replay. */
  readonly task: JsonValue;
  /** The task input with its numbers kept exactly (JsonNumber), for arguments that must keep them. */
  readonly rawTask: Tree;
  /** Trials: forks of the run's workspace (capability workspaces). */
  readonly workspace: ScriptWorkspaces;
  /**
   * The run information of the request being decided (capability run_info, section 6.1, revision
   * 1.4); undefined when the request carries none. Like the task input it is never journaled, and
   * a request sent again after a recovery may carry another value: a script must not let it change
   * which actions it asks for in steps the journal already records.
   */
  readonly runInfo: RunInfo | undefined;
  readonly #replay: Replay;
  /** The workspaces an ending selected for the run's outcome; the end of a trial leaves them. */
  readonly #finishing = new Set<string>();
  /** The workspaces the script asked to discard; the end of a trial does not discard them again. */
  readonly #discarded = new Set<string>();

  /** @internal */
  constructor(run: string, input: Tree, replay: Replay, runInfo?: RunInfo) {
    this.run = run;
    this.rawTask = input;
    this.task = toPlain(input);
    this.#replay = replay;
    this.runInfo = runInfo;
    this.workspace = { trial: (patch) => this.#trial(patch) };
  }

  /** The run's tools, from the run information; empty without it. */
  get tools(): ToolSpec[] {
    return [...(this.runInfo?.tools ?? [])];
  }

  /** The evidence names the verification gate requires, from the run information; empty without it or a gate. */
  get verifyRequire(): string[] {
    return runInfoVerifyRequire(this.runInfo);
  }

  /**
   * The chat features of the model role (ChatFeature), from the run information; undefined
   * without it or for a role the run does not configure.
   */
  features(role: string): string[] | undefined {
    return runInfoFeatures(this.runInfo, role);
  }

  /** @internal Whether the end of a trial discards the workspace (Trial[Symbol.asyncDispose]). */
  [SHOULD_DISCARD](workspace: string): boolean {
    const replay = this.#replay;
    if (replay.stopped || this.#finishing.has(workspace) || this.#discarded.has(workspace)) return false;
    if (replay.cursor < replay.journal.length) {
      // Replaying: the journal decides, not the run information of this request.
      const entry = replay.journal[replay.cursor];
      return text(entry, "type") === "tool" && text(entry, "name") === DISCARD;
    }
    return runInfoHasTool(this.runInfo, DISCARD);
  }

  /**
   * An action, described by build and asked for when its promise is first awaited (or then,
   * catch or finally is called on it), as in the Rust and Python controllers (see LazyStep): the
   * cursor moves then, not when the call is made. An action the script cannot describe
   * (bad_arguments) is not an error the script sees: the replay stops and the decide call fails.
   */
  #step<T>(build: () => Request, outcome: (recorded: Recorded) => T): Promise<T> {
    return new LazyStep(() => {
      const replay = this.#replay;
      if (replay.stopped) return suspended<T>();
      let request: Request;
      try {
        request = build();
      } catch (error) {
        if (!(error instanceof ReinsError)) return rejected<T>(error);
        replay.breakWith(error);
        return suspended<T>();
      }
      return this.#perform(request, outcome);
    });
  }

  /** The journaled outcome of the next action, its journaled error, or suspension at it. */
  #perform<T>(request: Request, outcome: (recorded: Recorded) => T): Promise<T> {
    const replay = this.#replay;
    if (replay.cursor >= replay.journal.length) {
      replay.requested = request;
      return suspended();
    }
    const position = replay.cursor;
    const entry = replay.journal[position]!;
    replay.cursor++;
    // Every entry is an object with a recordable type and args (readState).
    const entryType = text(entry, "type");
    const entryName = text(entry, "name");
    const entryArgs = text(entry, "args");
    if (entryType !== request.kind || entryName !== request.name || entryArgs !== request.args) {
      replay.breakWith(
        notDeterministic(
          position,
          `step ${position + 1} asked for ${request.kind} ${request.name ?? "-"} with arguments ${request.args}, ` +
            `but the journal records ${entryType ?? "?"} ${entryName ?? "-"} with arguments ${entryArgs ?? "?"}`,
        ),
      );
      return suspended();
    }
    let recorded: Recorded;
    try {
      recorded = readEntry(entry, position);
    } catch (error) {
      replay.breakWith(error as ReinsError);
      return suspended();
    }
    if (recorded.error !== undefined) return rejected(recorded.error);
    try {
      return Promise.resolve(outcome(recorded));
    } catch (error) {
      // An outcome that cannot be read broke the replay: the script is suspended there.
      if (error === SUSPEND) return suspended();
      return rejected(error);
    }
  }

  /** Stops the replay with error (bad_arguments of an ending) and returns it to throw. */
  #refuse(error: ReinsError): ReinsError {
    return this.#replay.breakWith(error);
  }

  /**
   * Asks the model role for output and returns the complete output (the value of the model's
   * reply). args are the request, by convention a ChatRequest; omitted or null is {}.
   */
  model(role: string, args?: unknown): Promise<JsonValue> {
    return this.#step(
      () => this.#modelRequest(role, args),
      (recorded) => toPlain(recorded.value),
    );
  }

  #modelRequest(role: string, args: unknown): Request {
    const object = scriptArgs(args, "a model call");
    checkName(role);
    return { kind: "model", name: role, args: argsDigest(object), action: { type: "model", name: role, args: object } };
  }

  /**
   * A structured request to the model role: the canonical chat request with one user message, the
   * RFC 8785 JSON of fields, and one offered tool named method; the answer is the arguments of
   * the model's call of that tool (`ctx.ask("editor", "propose_patch", {package, baseline})`). A
   * model that calls no such tool fails the call with validation_failed.
   */
  ask(role: string, method: string, fields: Record<string, unknown> = {}): Promise<JsonValue> {
    return this.#step(
      () => {
        let content: string;
        try {
          content = canonical(fields ?? {});
        } catch (error) {
          throw badArguments(`the fields of ${method} cannot be encoded: ${(error as Error).message}`);
        }
        const request = toTree({
          messages: [{ role: "user", content }],
          tools: [
            {
              name: method,
              description: `Answer the request by calling ${method} with the result.`,
              input_schema: { type: "object" },
            },
          ],
        }) as TreeObject;
        checkName(role);
        return { kind: "model", name: role, args: argsDigest(request), action: { type: "model", name: role, args: request } };
      },
      (recorded) => {
        const [calls] = member(recorded.value, "tool_calls");
        for (const proposed of Array.isArray(calls) ? calls : []) {
          if (!isTreeObject(proposed) || proposed["name"] !== method) continue;
          let args = proposed["args"] ?? null;
          if (typeof args === "string") {
            try {
              args = parseTree(args).value;
            } catch {
              // Not JSON: the text is the answer.
            }
          }
          return toPlain(args);
        }
        throw new ReinsError("validation_failed", `the model role ${role} did not call ${method}`);
      },
    );
  }

  /**
   * Asks the model role for one JSON value that satisfies schema (chat feature structured,
   * section 7.7, revision 1.4) and returns the output's structured value. The request is one user
   * message, the RFC 8785 JSON of fields (any JSON value; undefined is null), and structured
   * {name, schema}, journaled as an ordinary model entry, so a journal written by the Rust, Go or
   * Python script continues here. A name that is not a name, a schema that is neither a JSON
   * object nor a boolean, or fields that cannot be encoded fail the decide call (bad_arguments).
   * An output without structured (or with null) rejects with model_failed and data.reason
   * no_structured_output, as the runtime answers a provider that wrote none. A model without the
   * feature is refused by the runtime (validation_failed); use ctx.ask for it.
   */
  structured(role: string, name: string, fields: unknown, schema: unknown): Promise<JsonValue> {
    return this.#step(
      () => {
        checkName(name);
        const tree = encode(schema, `the schema of the structured call ${name}`);
        if (!isTreeObject(tree) && typeof tree !== "boolean") {
          throw badArguments(`the schema of the structured call ${name} must be a JSON object or a boolean`);
        }
        let content: string;
        try {
          content = canonical(fields);
        } catch (error) {
          throw badArguments(`the fields of the structured call ${name} cannot be encoded: ${(error as Error).message}`);
        }
        const request = Object.create(null) as TreeObject;
        request["messages"] = [Object.assign(Object.create(null) as TreeObject, { role: "user", content })];
        request["structured"] = Object.assign(Object.create(null) as TreeObject, { name, schema: tree });
        checkName(role);
        return { kind: "model", name: role, args: argsDigest(request), action: { type: "model", name: role, args: request } };
      },
      (recorded) => {
        const [value, present] = member(recorded.value, "structured");
        if (!present || value === null || value === undefined) {
          throw new ReinsError(
            "model_failed",
            `the model role ${role} answered the structured call ${name} without a structured value`,
            { data: { reason: "no_structured_output" } },
          );
        }
        return toPlain(value);
      },
    );
  }

  /** Executes the tool on the run's default workspace and returns its value and evidence. */
  tool(name: string, args?: unknown): Promise<ToolOutcome> {
    return this.#toolOn(undefined, name, args);
  }

  /** Executes the tool on a workspace of the run (capability workspaces): its ID or a Trial. */
  toolIn(workspace: string | Trial, name: string, args?: unknown): Promise<ToolOutcome> {
    return this.#toolOn(workspace instanceof Trial ? workspace.workspace : workspace, name, args, true);
  }

  #toolOn(workspace: string | undefined, name: string, args: unknown, named = false): Promise<ToolOutcome> {
    return this.#step(
      () => {
        if (named) checkWorkspace(workspace);
        const object = scriptArgs(args, "a tool call");
        checkName(name);
        // The workspace is part of what is asked for: its ID is hashed with the arguments.
        let keyed = object;
        if (workspace !== undefined && workspace !== "") {
          keyed = Object.assign(Object.create(null) as TreeObject, object);
          keyed["\u0000workspace"] = workspace;
          if (name === DISCARD) this.#discarded.add(workspace);
        }
        const action: Action =
          workspace !== undefined && workspace !== ""
            ? { type: "tool", name, args: object, workspace }
            : { type: "tool", name, args: object };
        return { kind: "tool", name, args: argsDigest(keyed), action };
      },
      (recorded) => new ToolOutcome(recorded.value, recorded.evidence),
    );
  }

  /**
   * Asks the host for information and suspends the run until it answers (capability input); the
   * result is the host's value. schema, a JSON Schema (an object or a boolean), tells the host
   * what the answer must satisfy; it is part of what is asked for, hashed with the prompt
   * (section 6.8.4). Omitted or null means no schema.
   */
  input(prompt: string, schema?: unknown): Promise<JsonValue> {
    return this.#step(
      () => this.#inputRequest(prompt, schema),
      (recorded) => toPlain(recorded.value),
    );
  }

  #inputRequest(prompt: string, schema: unknown): Request {
    if (typeof prompt !== "string") throw badArguments("the prompt of an input action is a string");
    const keyed = Object.assign(Object.create(null) as TreeObject, { prompt });
    if (schema === undefined || schema === null) {
      return { kind: "input", name: undefined, args: argsDigest(keyed), action: { type: "input", prompt } };
    }
    const tree = encode(schema, "the schema of an input");
    if (!isTreeObject(tree) && typeof tree !== "boolean") {
      const written = Array.from(serdeText(tree));
      const shown = quote(written.slice(0, 80).join("")) + (written.length > 80 ? "\u2026" : "");
      throw badArguments(`the schema of an input: invalid JSON Schema ${shown}: expected a JSON object or a boolean`);
    }
    keyed["schema"] = tree;
    return { kind: "input", name: undefined, args: argsDigest(keyed), action: { type: "input", prompt, schema: tree } };
  }

  /** Records an explicit recovery point (capability checkpoint), with a label when one is given. */
  checkpoint(label?: string | null): Promise<void> {
    return this.#step(
      () => {
        if (label !== undefined && label !== null && typeof label !== "string") {
          throw badArguments("the label of a checkpoint is a string");
        }
        const written = label ?? null;
        const args = Object.assign(Object.create(null) as TreeObject, { label: written });
        const action: Action = written === null ? { type: "checkpoint" } : { type: "checkpoint", label: written };
        return { kind: "checkpoint", name: undefined, args: argsDigest(args), action };
      },
      () => undefined,
    );
  }

  /**
   * Creates child runs (capability children, sections 6.8.9 and 10.11) and returns the key and run
   * ID of each, in the order of children. It does not wait for them; join does. The runtime
   * derives the run IDs from the spawn (<effect>/<key>), so a replay returns the IDs the journal
   * recorded and a later join may name them. A refusal, such as validation_failed with data.reason
   * duplicate_key or fan_out, rejects the promise with a ReinsError.
   *
   * A child's input that is undefined is null. No children, or a child that is not a child
   * specification (a key or controller that is not a name, an input that cannot be encoded, a bad
   * budget or grant), fails the decide call (bad_arguments); the script does not see an error.
   */
  spawn(children: readonly ChildSpec[]): Promise<SpawnedChild[]> {
    return this.#step(
      () => {
        if (!Array.isArray(children)) throw badArguments("the children of a spawn are an array");
        if (children.length === 0) throw badArguments("a spawn creates at least one child");
        const trees = children.map((child: unknown, index) => {
          const tree = encode(child, `the child ${index} of a spawn`);
          if (isTreeObject(tree) && !Object.hasOwn(tree, "input")) tree["input"] = null;
          const invalid = validator().validate(def("controller.schema.json", "ChildSpec"), tree);
          if (invalid !== undefined) {
            throw badArguments(`the child ${index} of a spawn is not a child specification: ${invalid.message}`);
          }
          return tree;
        });
        const keyed = Object.assign(Object.create(null) as TreeObject, { children: trees });
        return {
          kind: "spawn",
          name: undefined,
          args: argsDigest(keyed),
          action: { type: "spawn", children: trees as unknown as ChildSpec[] },
        };
      },
      (recorded) => {
        const value = this.#recordedChildren(recorded, "spawn", "SpawnEvent", "a spawn entry does not hold the children of a spawn");
        return toPlain(value["children"]!) as unknown as SpawnedChild[];
      },
    );
  }

  /**
   * Waits for child runs to end (capability children, sections 6.8.9 and 10.11) and returns their
   * results, in the order of their spawns. Without runs (undefined or null) it waits for every
   * child that has not been joined. A refusal, such as validation_failed with data.reason
   * not_a_child, rejects the promise with a ReinsError; a child that failed or was cancelled is a
   * result, not an error.
   *
   * Runs that are given but empty, that name a run twice or that hold a value that is not a run ID
   * fail the decide call (bad_arguments).
   */
  join(runs?: readonly string[] | null): Promise<ChildResult[]> {
    return this.#step(
      () => {
        const keyed = Object.create(null) as TreeObject;
        if (runs === undefined || runs === null) {
          return { kind: "join", name: undefined, args: argsDigest(keyed), action: { type: "join" } };
        }
        if (!Array.isArray(runs)) throw badArguments("the runs of a join are an array");
        if (runs.length === 0) throw badArguments("a join that names runs names at least one");
        const seen = new Set<string>();
        for (const run of runs as unknown[]) {
          if (typeof run !== "string" || !WORKSPACE.test(run)) throw badArguments(`${quote(String(run))} is not a run ID`);
          if (seen.has(run)) throw badArguments(`the join names the run ${run} twice`);
          seen.add(run);
        }
        const listed = [...runs];
        keyed["runs"] = listed;
        return { kind: "join", name: undefined, args: argsDigest(keyed), action: { type: "join", runs: listed } };
      },
      (recorded) => {
        const value = this.#recordedChildren(recorded, "join", "JoinEvent", "a join entry does not hold the results of a join");
        return toPlain(value["children"]!) as unknown as ChildResult[];
      },
    );
  }

  /**
   * The value of a spawn or join entry once it holds what the event of that kind carries; else
   * the replay breaks with bad_journal and SUSPEND is thrown (the step's promise never settles).
   */
  #recordedChildren(recorded: Recorded, kind: string, definition: string, message: string): TreeObject {
    const value = withoutChildNulls(recorded.value);
    const event = Object.assign(Object.create(null) as TreeObject, { type: kind, value });
    const invalid = validator().validate(def("controller.schema.json", definition), event);
    if (invalid !== undefined) {
      this.#replay.breakWith(badJournal(`${message}: ${invalid.message}`));
      throw SUSPEND;
    }
    return value as TreeObject;
  }

  /**
   * Calls the tool tool of the MCP server server (the tool mcp.<server>.<tool>) with args and
   * answers the input it asks for (section 6.8.8): while the call fails with tool_failed and
   * data.reason input_required, each request of data.input_requests, in RFC 8785 order of its key
   * (UTF-16 code units), is an input action (elicitation, with its prompt and schema) or a model
   * action (sampling, on its role with its request), and the responses go to the companion tool
   * mcp.<server> with data.continuation. Every step is an ordinary journaled action.
   *
   * The result is the outcome that ends the loop: the tool's ToolOutcome, else the promise rejects
   * with the tool's error (an input_required whose requests cannot be read included) or the error
   * of an input or model action. After options.maxRounds rounds (DEFAULT_MCP_ROUNDS, clamped into
   * 1 to MAX_MCP_ROUNDS) a server that still asks rejects it with blocked. Like every action, the
   * call starts when it is first awaited. maxRounds that is not an integer fails the decide call
   * (bad_arguments).
   */
  mcpCall(server: string, tool: string, args?: unknown, options: { maxRounds?: number } = {}): Promise<ToolOutcome> {
    return new LazyStep(() => {
      const replay = this.#replay;
      if (replay.stopped) return suspended<ToolOutcome>();
      const asked = options?.maxRounds ?? DEFAULT_MCP_ROUNDS;
      if (typeof asked !== "number" || !Number.isInteger(asked)) {
        replay.breakWith(badArguments("the maxRounds of an MCP call is an integer"));
        return suspended<ToolOutcome>();
      }
      return this.#mcpRounds(server, tool, args, Math.min(Math.max(asked, 1), MAX_MCP_ROUNDS));
    });
  }

  async #mcpRounds(server: string, tool: string, args: unknown, rounds: number): Promise<ToolOutcome> {
    const companion = `mcp.${server}`;
    let call = this.tool(`${companion}.${tool}`, args);
    for (let answered = 0; ; answered++) {
      let failure: unknown;
      try {
        return await call;
      } catch (error) {
        failure = error;
      }
      if (!(failure instanceof ReinsError) || failure.code !== "tool_failed" || failure.data?.["reason"] !== "input_required") {
        throw failure;
      }
      if (answered === rounds) {
        throw new ReinsError("blocked", `the MCP server ${server} kept asking for input after ${rounds} rounds`);
      }
      const read = inputRequests(journaledData.get(failure) ?? (toTree(failure.data) as TreeObject));
      if (read === undefined) throw failure;
      const responses = Object.create(null) as TreeObject;
      for (const request of read.requests) {
        responses[request.key] =
          request.role !== undefined
            ? await this.#step(() => this.#modelRequest(request.role!, request.body), (recorded) => recorded.value)
            : await this.#step(() => this.#inputRequest(request.prompt, request.schema), (recorded) => recorded.value);
      }
      const companionArgs = Object.assign(Object.create(null) as TreeObject, { continuation: read.continuation, responses });
      call = this.tool(companion, companionArgs);
    }
  }

  /**
   * Publishes a custom event with the next decision (capability emit), with data when it is not
   * undefined. Events emitted while recorded steps are replayed were published when those steps
   * were decided and are not repeated. A name that is not a valid name fails the decide call
   * (bad_arguments). The call takes effect at once; awaiting it is optional.
   */
  emit(name: string, data?: unknown): Promise<void> {
    const replay = this.#replay;
    if (replay.stopped) return Promise.resolve();
    try {
      checkName(name);
      if (replay.cursor === replay.journal.length) {
        replay.emits.push(data === undefined ? { name } : { name, data: encode(data, `the data of the custom event ${name}`) });
      }
    } catch (error) {
      if (!(error instanceof ReinsError)) throw error;
      replay.breakWith(error);
    }
    return Promise.resolve();
  }

  /**
   * Ends the run with finish and the output (undefined is null). The run finishes with the
   * candidate revision of options.workspace (an ID, a Trial or a TrialDiff) when given, else of
   * the trial that the output is, or that is a member of the output (`{diff: trial.diff}`), else
   * of the run's default workspace. An ending the script cannot describe fails the decide call
   * (bad_arguments).
   */
  success(output?: unknown, options: { workspace?: string | Trial | TrialDiff } = {}): Outcome {
    let workspace: unknown = options.workspace;
    if (workspace === undefined) {
      const found = new Set<string>();
      const look = (value: unknown) => {
        if (value instanceof Trial || value instanceof TrialDiff) found.add(value.workspace);
      };
      look(output);
      if (typeof output === "object" && output !== null && !Array.isArray(output) && Object.getPrototypeOf(output) === Object.prototype) {
        for (const value of Object.values(output)) look(value);
      }
      if (found.size > 1) {
        throw this.#refuse(badArguments("the output names more than one trial workspace; pass the workspace option"));
      }
      workspace = found.size === 1 ? [...found][0] : undefined;
    }
    if (workspace instanceof Trial || workspace instanceof TrialDiff) workspace = workspace.workspace;
    let outcome: Outcome;
    try {
      if (workspace !== undefined) checkWorkspace(workspace);
      outcome = Outcome.finish(encode(output, "the output"), workspace as string | undefined);
    } catch (error) {
      if (error instanceof ReinsError) throw this.#refuse(error);
      throw error;
    }
    if (outcome.workspace !== undefined) this.#finishing.add(outcome.workspace);
    return outcome;
  }

  /** Ends the run with finish for the candidate revision of a workspace (capability workspaces). */
  successIn(workspace: string | Trial | TrialDiff, output?: unknown): Outcome {
    if (!(workspace instanceof Trial || workspace instanceof TrialDiff)) {
      try {
        checkWorkspace(workspace);
      } catch (error) {
        throw this.#refuse(error as ReinsError);
      }
    }
    return this.success(output, { workspace });
  }

  /**
   * Gives up: fail with blocked, the reason as the message, and data (an object becomes the
   * error's data; null or undefined means none; any other value becomes data.detail).
   */
  blocked(reason: string, data?: unknown): Outcome {
    if (typeof reason !== "string") throw this.#refuse(badArguments("the reason of blocked is a string"));
    let tree: Tree;
    try {
      tree = encode(data, "the data");
    } catch (error) {
      if (error instanceof ReinsError) throw this.#refuse(error);
      throw error;
    }
    let members: TreeObject | undefined;
    if (tree === null) members = undefined;
    else if (isTreeObject(tree)) members = tree;
    else members = Object.assign(Object.create(null) as TreeObject, { detail: tree });
    return Outcome.fail(new ReinsError("blocked", reason, members === undefined ? {} : { data: members }));
  }

  /** Ends the run with fail and the error. */
  fail(error: ReinsError | ErrorObject): Outcome {
    if (error instanceof ReinsError) return Outcome.fail(error);
    if (typeof error === "object" && error !== null && typeof error.code === "string" && typeof error.message === "string") {
      return Outcome.fail(ReinsError.fromObject(error));
    }
    throw this.#refuse(badArguments("ctx.fail needs an error"));
  }

  async #trial(patch?: string | { patch: string } | null): Promise<Trial> {
    const fork = await this.tool("workspace.fork", {});
    const [workspace] = member(fork.raw, "workspace");
    if (typeof workspace !== "string") throw new ReinsError("tool_failed", "workspace.fork returned no workspace");
    const trial = new Trial(this, workspace);
    if (patch !== undefined && patch !== null) {
      const text = typeof patch === "object" ? (patch as { patch?: unknown }).patch : patch;
      if (typeof text !== "string") {
        throw new ReinsError("validation_failed", "a trial patch is the text of a diff or an object with a patch member");
      }
      await trial.tool("workspace.apply_patch", { patch: text });
    }
    return trial;
  }
}

/** The journal bound in effect for a requested one: clamped into MIN_JOURNAL_LIMIT to MAX_JOURNAL_LIMIT. */
function clampJournalLimit(bytes: number): number {
  if (typeof bytes !== "number" || Number.isNaN(bytes)) throw new TypeError("reins: journalLimit is a number of bytes");
  return Math.min(Math.max(Math.trunc(bytes), MIN_JOURNAL_LIMIT), MAX_JOURNAL_LIMIT);
}

/**
 * A controller that runs a script by deterministic journal replay, with the journal of protocol
 * section 6.8.
 *
 * The controller state is {"journal": [...], "pending"?: {...}} and nothing else. The journal holds
 * one entry per completed action: the controller event that answered it without its null members
 * (type, name, value or error, evidence) plus "args", the "sha256:..." digest of the RFC 8785 form
 * of what the script asked with (section 6.8.4; see actionDigest). While an action is outstanding
 * the state also holds "pending": {"type", "name"?, "args"}. On every decide request the controller
 * appends the outcome of the pending action to the journal and runs the script from the beginning:
 * an awaited ctx call that has a journal entry returns the recorded outcome at once; the first one
 * without an entry becomes the decision's action, and the script is suspended there (its promise
 * never settles, so `finally` blocks after that call do not run). When the script returns, its
 * outcome becomes finish or fail.
 *
 * The determinism rule: given the same task input and the same outcomes, a script must ask for
 * the same actions in the same order with the same arguments: no clock, random numbers,
 * environment, files or network, nothing that the engine does not record. A script must await
 * nothing but ctx calls: the controller takes its decision at the first macrotask after it starts
 * the script (all ctx calls of a replay complete within microtasks).
 *
 * Errors (section 6.8.7): a decide request the script controller cannot answer fails with internal
 * and data.reason (ScriptErrorReason): not_deterministic (with data.step, the journal index),
 * unexpected_event, bad_journal, bad_arguments (an action or ending the script cannot describe;
 * the script does not see it as an error it could catch), awaited_outside (it awaited a timer or
 * I/O) and journal_limit (with data.limit and data.size); the run then fails with
 * controller_failed. A failed action rejects its promise with a ReinsError; a script that lets
 * one escape fails the run with blocked ("a script action failed: ...", the error in data.cause).
 * Any other thrown value, or a script that returns no outcome, fails the decide call with internal
 * without data.reason.
 *
 * The state a decision writes is bounded by the length in bytes of its RFC 8785 form (journalSize):
 * 1 MiB by default, journalLimit clamped into 1 KiB to 8 MiB.
 *
 * A script uses emit, input, checkpoint, workspaces, children and run_info besides the base
 * capabilities (SCRIPT_CAPABILITIES). It ignores signals and the budget of a decide request. A
 * finish that the verification gate rejected (capability verify) arrives as a finish event: the
 * script then ends the run with fail and the gate's error.
 */
export class ScriptController implements Controller {
  readonly script: ScriptFunction;
  /** The journal bound in effect, in bytes: the value given, clamped into MIN_JOURNAL_LIMIT to MAX_JOURNAL_LIMIT. */
  readonly journalLimit: number;
  readonly description: string | undefined;
  readonly capabilities: readonly string[] = SCRIPT_CAPABILITIES;

  constructor(script: ScriptFunction, options: { journalLimit?: number; description?: string } = {}) {
    if (typeof script !== "function") throw new TypeError("reins: a script is a function (ctx) => Promise<Outcome>");
    this.script = script;
    this.journalLimit = clampJournalLimit(options.journalLimit ?? DEFAULT_JOURNAL_LIMIT);
    this.description = options.description;
  }

  /** The controller with the state it writes bounded to bytes of its RFC 8785 form, clamped into 1 KiB to 8 MiB. */
  withJournalLimit(bytes: number): ScriptController {
    return new ScriptController(this.script, {
      journalLimit: bytes,
      ...(this.description === undefined ? {} : { description: this.description }),
    });
  }

  /**
   * Runs the script for one decide request (section 6.8.5). A thrown ReinsError fails the decide
   * call: internal with a ScriptErrorReason in data.reason when the script cannot decide.
   */
  async decide(call: DecideCall): Promise<Decision> {
    const raw = call.raw ?? { input: toTree(call.input ?? null), state: toTree(call.state ?? {}), event: toTree(call.event) };
    const [journal, pending] = readState(raw.state ?? (Object.create(null) as TreeObject));

    const event = raw.event;
    if (!isTreeObject(event)) throw unexpectedEvent("the event cannot be journaled");
    const eventType = typeof event["type"] === "string" ? event["type"] : "";
    if (eventType === "start") {
      if (pending !== undefined) throw unexpectedEvent("a start event for a script that already ran");
    } else if (pending !== undefined) {
      // The outcome of the previous action completes the pending journal entry.
      const waited = text(pending, "type");
      const waitedName = text(pending, "name");
      const name = text(event, "name");
      if (eventType !== waited || name !== waitedName) {
        throw unexpectedEvent(
          `the outcome of ${eventType} ${name ?? "-"} arrived while the script waited for ${waited ?? "?"} ${waitedName ?? "-"}`,
        );
      }
      const entry = entryOf(event);
      entry["args"] = pending["args"]!;
      journal.push(entry);
    } else if (eventType === "finish" && isTreeObject(event["error"])) {
      // A finish the verification gate rejected (capability verify): the run fails with the
      // gate's error, as it does when verify is not negotiated. Its state is measured too.
      const state: TreeObject = Object.create(null);
      state["journal"] = journal;
      const error = withoutNulls(event["error"], "retryable", "data") as unknown as ErrorObject;
      return this.#decision(state, { type: "fail", error }, []);
    } else {
      throw unexpectedEvent(`a ${eventType} event without a pending script action`);
    }

    const replay = new Replay(journal);
    const ctx = new ScriptContext(call.run, raw.input ?? null, replay, call.runInfo);
    let settled: { value: unknown } | { error: unknown } | undefined;
    try {
      Promise.resolve(this.script(ctx)).then(
        (value) => {
          settled = { value };
        },
        (error: unknown) => {
          settled = { error };
        },
      );
    } catch (error) {
      settled = { error };
    }
    // Every ctx call of a replay completes within microtasks: by the next macrotask the script
    // has returned, or is suspended at its first new action, or awaits something else.
    await nextMacrotask();
    replay.sealed = true;

    if (replay.broken !== undefined) throw replay.broken;
    const outcome = settled;
    if (outcome !== undefined && "error" in outcome && !(outcome.error instanceof ReinsError)) {
      const error = outcome.error;
      const shown = error instanceof Error ? `${error.name}: ${error.message}` : error === undefined || error === null ? String(error) : describeThrown(error);
      throw internal(`the script threw ${shown}`);
    }
    let action: Action;
    let next: TreeObject | undefined;
    if (outcome !== undefined) {
      if (replay.cursor < replay.journal.length) {
        throw notDeterministic(
          replay.cursor,
          `the script ended after ${replay.cursor} steps, but the journal records ${replay.journal.length}`,
        );
      }
      if ("error" in outcome) {
        const cause = errorFor(outcome.error, "internal");
        action = {
          type: "fail",
          error: new ReinsError("blocked", `a script action failed: ${cause.message}`, { data: { cause: cause.toJSON() } }).toJSON(),
        };
      } else if (!(outcome.value instanceof Outcome)) {
        throw internal("the script returned no outcome; end it with ctx.success, ctx.successIn, ctx.blocked or ctx.fail");
      } else {
        action = outcome.value.action();
      }
    } else if (replay.requested !== undefined) {
      const requested = replay.requested;
      action = requested.action;
      next = Object.create(null) as TreeObject;
      next["type"] = requested.kind;
      next["args"] = requested.args;
      if (requested.name !== undefined) next["name"] = requested.name;
    } else {
      throw scriptError(
        ScriptErrorReason.AwaitedOutside,
        "the script awaited something other than its context; scripts may only await ctx calls",
      );
    }
    const state: TreeObject = Object.create(null);
    state["journal"] = replay.journal;
    if (next !== undefined) state["pending"] = next;
    return this.#decision(state, action, replay.emits);
  }

  /** The decision, once its state is known to fit the journal bound (section 6.8.7). */
  #decision(state: TreeObject, action: Action, emits: EmitItem[]): Decision {
    let size: number;
    try {
      size = journalSize(state);
    } catch (error) {
      throw badJournal(`the script state cannot be encoded: ${(error as Error).message}`);
    }
    if (size > this.journalLimit) {
      throw scriptError(
        ScriptErrorReason.JournalLimit,
        `the script journal needs ${size} bytes, more than its limit of ${this.journalLimit} bytes`,
        { limit: this.journalLimit, size },
      );
    }
    const decision: Decision = { state, action };
    if (emits.length > 0) decision.emit = emits;
    return decision;
  }
}

/** A controller from a script (see ScriptController). */
export function script(fn: ScriptFunction, options: { journalLimit?: number; description?: string } = {}): ScriptController {
  return new ScriptController(fn, options);
}
