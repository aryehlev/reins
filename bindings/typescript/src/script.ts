// Controllers written as straight-line async code, run by deterministic journal replay with the
// journal format of the Rust reference implementation (reins_core::script) and the Go binding:
// a state written by any of them can be continued by the others.

import { type ErrorObject, ReinsError, describeThrown, errorFor } from "./errors.ts";
import {
  EncodeError,
  type JsonValue,
  type Tree,
  type TreeObject,
  canonical,
  digest,
  isTreeObject,
  jsonEqual,
  parseTree,
  rustDebug,
  serdeText,
  toPlain,
  toTree,
  utf8Length,
} from "./json.ts";
import { def, validator } from "./internal/schema.ts";
import type { Action, Controller, DecideCall, Decision, EmitItem } from "./served.ts";
import type { BoundEvidence } from "./types.ts";

/** The default bound of a script's journal: 1 MiB of serialized JSON. */
export const DEFAULT_JOURNAL_LIMIT = 1 << 20;

/**
 * The protocol capabilities a script controller uses, the same as the Rust and Go script
 * controllers': not signal (a signal's arrival is not part of the journal), verify, budget or
 * children.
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
]);

/**
 * A controller written as straight-line code. It asks for actions through the ScriptContext and
 * ends the run by returning ctx.success, ctx.successIn, ctx.blocked or ctx.fail. A thrown
 * ReinsError (for example a failed action it does not catch) fails the run with blocked and the
 * error in data.cause; any other thrown value fails the decide call with internal.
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
  /** The evidence the engine bound, or null when there is none or the journal's is unreadable. */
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

  /** Ends the run with finish for the trial's candidate revision. */
  success(output?: unknown): Outcome {
    return this.#ctx.success(output, { workspace: this.workspace });
  }

  /**
   * Nothing: the runtime cannot discard a workspace (docs/missing-primitives.md, P7). The fork is
   * left alone and never used again by the script. It lets `await using trial = ...` compile.
   */
  async [Symbol.asyncDispose](): Promise<void> {}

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
   * starts from the same base revision.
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
  broken: ReinsError | undefined;
  /** Set when the decision is taken: later calls of a script that awaited something else do nothing. */
  sealed = false;

  constructor(journal: Tree[]) {
    this.journal = journal;
  }

  get stopped(): boolean {
    return this.sealed || this.broken !== undefined || this.requested !== undefined;
  }
}

function internal(message: string): ReinsError {
  return new ReinsError("internal", message);
}

function notDeterministic(message: string): ReinsError {
  return internal(`the script is not deterministic: ${message}`);
}

const NAME = /^[A-Za-z0-9_][A-Za-z0-9_.-]{0,127}$/;
const WORKSPACE = /^[!-~]{1,200}$/;

function checkName(text: unknown): string {
  if (typeof text !== "string" || !NAME.test(text)) {
    throw internal(`${rustDebug(String(text))} is not a valid name`);
  }
  return text;
}

function checkWorkspace(workspace: unknown): string {
  if (typeof workspace !== "string" || !WORKSPACE.test(workspace)) {
    throw internal(`${rustDebug(String(workspace))} is not a workspace ID`);
  }
  return workspace;
}

function encode(value: unknown, what: string): Tree {
  try {
    return toTree(value);
  } catch (error) {
    if (error instanceof EncodeError || error instanceof TypeError || error instanceof RangeError) {
      throw internal(`${what} cannot be encoded: ${error.message}`);
    }
    throw error;
  }
}

/** The arguments as a JSON object: null is {}, anything else that is not an object is an error. */
function scriptArgs(args: unknown, what: string): TreeObject {
  const tree = encode(args, `the arguments of ${what}`);
  if (tree === null) return Object.create(null) as TreeObject;
  if (isTreeObject(tree)) return tree;
  throw internal(`the arguments of ${what} must be a JSON object, not ${serdeText(tree)}`);
}

function argsDigest(args: TreeObject): string {
  return digest(canonical(args));
}

function member(value: Tree | undefined, key: string): [Tree | undefined, boolean] {
  if (!isTreeObject(value) || !Object.hasOwn(value, key)) return [undefined, false];
  return [value[key]!, true];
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

/** The error a journal entry records. */
function journaledError(failure: Tree | undefined): ReinsError {
  const cleaned = withoutNulls(failure, "retryable", "data");
  if (cleaned === undefined || validator().validate(def("common.schema.json", "Error"), cleaned) !== undefined) {
    return internal("the journal holds an unreadable error");
  }
  return ReinsError.fromObject(toPlain(cleaned) as unknown as ErrorObject);
}

/** The evidence a journal entry records, or null when it is not a list of valid bound evidence. */
function journaledEvidence(evidence: Tree | undefined): BoundEvidence[] | null {
  if (!Array.isArray(evidence)) return null;
  const items: BoundEvidence[] = [];
  for (const item of evidence) {
    const cleaned = withoutNulls(item, "summary", "workspace", "revision");
    if (validator().validate(def("common.schema.json", "BoundEvidence"), cleaned) !== undefined) return null;
    items.push(toPlain(cleaned!) as unknown as BoundEvidence);
  }
  return items;
}

function entryValue(entry: Tree): Tree {
  const [value, present] = member(entry, "value");
  return present ? value! : null;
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
  readonly #replay: Replay;

  /** @internal */
  constructor(run: string, input: Tree, replay: Replay) {
    this.run = run;
    this.rawTask = input;
    this.task = toPlain(input);
    this.#replay = replay;
    this.workspace = { trial: (patch) => this.#trial(patch) };
  }

  /**
   * The journaled outcome of the next action, or suspension at it. The cursor moves when the
   * action's promise is first awaited, not when the call is made, as in the Rust and Python
   * controllers (see LazyStep).
   */
  #perform<T>(request: Request, outcome: (entry: Tree) => T): Promise<T> {
    return new LazyStep(() => this.#performNow(request, outcome));
  }

  #performNow<T>(request: Request, outcome: (entry: Tree) => T): Promise<T> {
    const replay = this.#replay;
    if (replay.stopped) return suspended();
    if (replay.cursor < replay.journal.length) {
      const position = replay.cursor;
      const entry = replay.journal[position]!;
      replay.cursor++;
      const [entryType] = member(entry, "type");
      const [nameValue, nameMember] = member(entry, "name");
      const hasName = nameMember && typeof nameValue === "string";
      const [entryArgs, hasArgs] = member(entry, "args");
      const sameName =
        (request.name === undefined && !hasName) || (request.name !== undefined && hasName && nameValue === request.name);
      if (entryType === request.kind && sameName && entryArgs === request.args) {
        const [failure, failed] = member(entry, "error");
        if (failed) return rejected(journaledError(failure));
        try {
          return Promise.resolve(outcome(entry));
        } catch (error) {
          return rejected(error);
        }
      }
      replay.broken = notDeterministic(
        `step ${position + 1} asked for ${request.kind} ${request.name ?? "-"} with arguments ${request.args}, ` +
          `but the journal records ${typeof entryType === "string" ? entryType : "?"} ${hasName ? (nameValue as string) : "-"} ` +
          `with arguments ${hasArgs && typeof entryArgs === "string" ? entryArgs : "?"}`,
      );
      return suspended();
    }
    replay.requested = request;
    return suspended();
  }

  /** Runs build, which checks the arguments, and performs its request. */
  #step<T>(build: () => Request, outcome: (entry: Tree) => T): Promise<T> {
    let request: Request;
    try {
      request = build();
    } catch (error) {
      if (this.#replay.sealed) return suspended();
      return rejected(error);
    }
    return this.#perform(request, outcome);
  }

  /**
   * Asks the model role for output (a model action) and returns the complete output. args are
   * the request, by convention a ChatRequest; omitted or null is {}.
   */
  model(role: string, args?: unknown): Promise<JsonValue> {
    return this.#step(
      () => {
        const object = scriptArgs(args, "a model call");
        checkName(role);
        return { kind: "model", name: role, args: argsDigest(object), action: { type: "model", name: role, args: object } };
      },
      (entry) => toPlain(entryValue(entry)),
    );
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
        let text: string;
        try {
          text = canonical(fields ?? {});
        } catch (error) {
          throw internal(`the fields of ${method} cannot be encoded: ${(error as Error).message}`);
        }
        const request = toTree({
          messages: [{ role: "user", content: text }],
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
      (entry) => {
        const [calls] = member(entryValue(entry), "tool_calls");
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
        // The workspace is part of what is asked for.
        let keyed = object;
        if (workspace !== undefined && workspace !== "") {
          keyed = Object.assign(Object.create(null) as TreeObject, object);
          keyed["\u0000workspace"] = workspace;
        }
        const action: Action =
          workspace !== undefined && workspace !== ""
            ? { type: "tool", name, args: object, workspace }
            : { type: "tool", name, args: object };
        return { kind: "tool", name, args: argsDigest(keyed), action };
      },
      (entry) => {
        const [evidence, hasEvidence] = member(entry, "evidence");
        return new ToolOutcome(entryValue(entry), hasEvidence ? journaledEvidence(evidence) : null);
      },
    );
  }

  /** Asks the host for information and suspends the run until it answers (capability input). */
  input(prompt: string): Promise<JsonValue> {
    return this.#step(
      () => {
        if (typeof prompt !== "string") throw internal("the prompt of an input action is a string");
        const args = Object.assign(Object.create(null) as TreeObject, { prompt });
        return { kind: "input", name: undefined, args: argsDigest(args), action: { type: "input", prompt } };
      },
      (entry) => toPlain(entryValue(entry)),
    );
  }

  /** Records an explicit recovery point (capability checkpoint), with a label when one is given. */
  checkpoint(label?: string | null): Promise<void> {
    return this.#step(
      () => {
        if (label !== undefined && label !== null && typeof label !== "string") {
          throw internal("the label of a checkpoint is a string");
        }
        const text = label ?? null;
        const args = Object.assign(Object.create(null) as TreeObject, { label: text });
        const action: Action = text === null ? { type: "checkpoint" } : { type: "checkpoint", label: text };
        return { kind: "checkpoint", name: undefined, args: argsDigest(args), action };
      },
      () => undefined,
    );
  }

  /**
   * Publishes a custom event with the next decision (capability emit), with data when it is not
   * undefined. Events emitted while recorded steps are replayed were published when those steps
   * were decided and are not repeated. The call takes effect at once; awaiting it is optional.
   */
  emit(name: string, data?: unknown): Promise<void> {
    const replay = this.#replay;
    if (replay.cursor !== replay.journal.length || replay.stopped) return Promise.resolve();
    if (data === undefined) {
      replay.emits.push({ name });
    } else {
      try {
        replay.emits.push({ name, data: toTree(data) });
      } catch (error) {
        replay.broken = internal(`the data of the custom event ${name} cannot be encoded: ${(error as Error).message}`);
      }
    }
    return Promise.resolve();
  }

  /**
   * Ends the run with finish and the output (undefined is null). The run finishes with the
   * candidate revision of options.workspace (an ID, a Trial or a TrialDiff) when given, else of
   * the trial that the output is, or that is a member of the output (`{diff: trial.diff}`), else
   * of the run's default workspace.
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
      if (found.size > 1) throw internal("the output names more than one trial workspace; pass the workspace option");
      workspace = found.size === 1 ? [...found][0] : undefined;
    }
    if (workspace instanceof Trial || workspace instanceof TrialDiff) workspace = workspace.workspace;
    if (workspace !== undefined) checkWorkspace(workspace);
    return Outcome.finish(encode(output, "the output"), workspace as string | undefined);
  }

  /** Ends the run with finish for the candidate revision of a workspace (capability workspaces). */
  successIn(workspace: string | Trial | TrialDiff, output?: unknown): Outcome {
    if (!(workspace instanceof Trial || workspace instanceof TrialDiff)) checkWorkspace(workspace);
    return this.success(output, { workspace });
  }

  /**
   * Gives up: fail with blocked, the reason as the message, and data (an object becomes the
   * error's data; null or undefined means none; any other value becomes data.detail).
   */
  blocked(reason: string, data?: unknown): Outcome {
    const tree = encode(data, "the data");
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
    throw internal("ctx.fail needs an error");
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

/**
 * A controller that runs a script by deterministic journal replay.
 *
 * The controller state holds a journal, one entry per completed action: the controller event as
 * it arrived (type, name, value or error, evidence) plus "args", the "sha256:..." digest of the
 * RFC 8785 form of the arguments the script asked with. While an action is outstanding the state
 * also holds "pending": {"type", "name"?, "args"}. On every decide request the controller appends
 * the outcome of the pending action to the journal and runs the script from the beginning: a
 * ctx call that has a journal entry returns the recorded outcome at once; the first one without
 * an entry becomes the decision's action, and the script is suspended there (its promise never
 * settles, so `finally` blocks after that call do not run). When the script returns, its outcome
 * becomes finish or fail.
 *
 * The determinism rule: given the same task input and the same outcomes, a script must ask for
 * the same actions in the same order with the same arguments: no clock, random numbers,
 * environment, files or network, nothing that the engine does not record. When a replay asks
 * for something the journal does not record, the decision fails with internal ("the script is not
 * deterministic ...") and the run with controller_failed. A script must await nothing but ctx
 * calls: the controller takes its decision at the first macrotask after it starts the script
 * (all ctx calls of a replay complete within microtasks), so a script that awaits a timer or I/O
 * fails the decision with internal.
 *
 * A script uses emit, input, checkpoint and workspaces besides the base capabilities. It ignores
 * signals and the budget of a decide request. A finish that the verification gate rejected
 * (capability verify) arrives as a finish event: the script then ends the run with fail and the
 * gate's error.
 */
export class ScriptController implements Controller {
  readonly script: ScriptFunction;
  /** The bound of the serialized state, in bytes. */
  readonly journalLimit: number;
  readonly description: string | undefined;
  readonly capabilities: readonly string[] = SCRIPT_CAPABILITIES;

  constructor(script: ScriptFunction, options: { journalLimit?: number; description?: string } = {}) {
    if (typeof script !== "function") throw new TypeError("reins: a script is a function (ctx) => Promise<Outcome>");
    this.script = script;
    this.journalLimit = options.journalLimit ?? DEFAULT_JOURNAL_LIMIT;
    this.description = options.description;
  }

  /** The controller with the serialized state bounded to bytes. */
  withJournalLimit(bytes: number): ScriptController {
    return new ScriptController(this.script, {
      journalLimit: bytes,
      ...(this.description === undefined ? {} : { description: this.description }),
    });
  }

  /** Runs the script for one decide request. A thrown ReinsError fails the decide call. */
  async decide(call: DecideCall): Promise<Decision> {
    const raw = call.raw ?? { input: toTree(call.input ?? null), state: toTree(call.state ?? {}), event: toTree(call.event) };
    const state = raw.state ?? (Object.create(null) as TreeObject);
    if (!isTreeObject(state)) throw internal("the controller state is not an object");
    let journal: Tree[];
    if (!Object.hasOwn(state, "journal")) journal = [];
    else if (Array.isArray(state["journal"])) journal = [...state["journal"]];
    else throw internal("the script state has no journal");

    const event = raw.event;
    if (!isTreeObject(event)) throw internal("the event cannot be journaled");
    const eventType = typeof event["type"] === "string" ? event["type"] : "";
    const hasPending = Object.hasOwn(state, "pending");
    const pending = state["pending"];
    if (eventType === "start" && !hasPending) {
      // The first decision.
    } else if (eventType === "start") {
      throw internal("a start event for a script that already ran");
    } else if (hasPending) {
      // The outcome of the previous action completes the pending journal entry.
      const entry: TreeObject = Object.assign(Object.create(null) as TreeObject, event);
      const [entryTypeValue, hasType] = member(entry, "type");
      const [pendingType, hasPendingType] = member(pending, "type");
      const [entryName, hasName] = member(entry, "name");
      const [pendingName, hasPendingName] = member(pending, "name");
      if (
        hasType !== hasPendingType ||
        !jsonEqual(entryTypeValue, pendingType) ||
        hasName !== hasPendingName ||
        !jsonEqual(entryName, pendingName)
      ) {
        throw notDeterministic(
          `the outcome of ${eventType} arrived while the script waited for ${typeof pendingType === "string" ? pendingType : "?"}`,
        );
      }
      const [args, hasArgs] = member(pending, "args");
      entry["args"] = hasArgs ? args! : null;
      journal.push(entry);
    } else if (eventType === "finish" && isTreeObject(event["error"])) {
      // A finish the verification gate rejected (capability verify): the run fails with the
      // gate's error, as it does when verify is not negotiated.
      const next: TreeObject = Object.create(null);
      next["journal"] = journal;
      return { state: next, action: { type: "fail", error: event["error"] as unknown as ErrorObject } };
    } else {
      throw internal(`a ${eventType} event without a pending script action`);
    }

    const replay = new Replay(journal);
    const ctx = new ScriptContext(call.run, raw.input ?? null, replay);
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
      const text = error instanceof Error ? `${error.name}: ${error.message}` : error === undefined || error === null ? String(error) : describeThrown(error);
      throw internal(`the script threw ${text}`);
    }
    let action: Action;
    let next: TreeObject | undefined;
    if (outcome !== undefined) {
      if (replay.cursor < replay.journal.length) {
        throw notDeterministic(`the script ended after ${replay.cursor} steps, but the journal records ${replay.journal.length}`);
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
      throw internal("the script awaited something other than its context; scripts may only await ctx calls");
    }
    const newState: TreeObject = Object.create(null);
    newState["journal"] = replay.journal;
    if (next !== undefined) newState["pending"] = next;
    const size = utf8Length(serdeText(newState));
    if (size > this.journalLimit) {
      throw internal(`the script journal needs ${size} bytes, more than its limit of ${this.journalLimit} bytes`);
    }
    for (const item of replay.emits) checkName(item.name);
    const decision: Decision = { state: newState, action };
    if (replay.emits.length > 0) decision.emit = replay.emits;
    return decision;
  }
}

/** A controller from a script (see ScriptController). */
export function script(fn: ScriptFunction, options: { journalLimit?: number; description?: string } = {}): ScriptController {
  return new ScriptController(fn, options);
}
