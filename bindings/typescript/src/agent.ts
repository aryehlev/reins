// The composition API: an Agent composes a run configuration from a model, a context builder,
// tools, a loop, a verification gate and a policy, starts the runtime with what the
// configuration needs this host to serve, and starts runs of it. It mirrors the Go binding's
// reins.New(reins.Config{...}).

import { isDeepStrictEqual } from "node:util";

import { type CallOptions, Client, type ClientOptions, type EventsPage, type Task } from "./client.ts";
import { ReinsError } from "./errors.ts";
import {
  type ContextSettings,
  type ControllerSpec,
  type Deadlines,
  type ModelBinding,
  type PolicyConfig,
  type RunConfig,
  SERVED,
  type Verify,
  type Worker,
  builtin,
  fromWorker,
  hosted,
} from "./config.ts";
import { ScriptController } from "./script.ts";
import type { Controller, ModelProvider, Policy, Tool } from "./served.ts";
import type { Subscription } from "./subscription.ts";
import type { VerifiedDiff } from "./vdiff.ts";
import {
  type ArtifactChunk,
  type ArtifactRef,
  BASE_CAPABILITIES,
  type Budget,
  type DiffRef,
  type ResolveResult,
  type Response,
  type RunResult,
  type RunSnapshot,
  type SignalReceipt,
} from "./types.ts";

/**
 * Where the runtime keeps runs: a setting of the runtime process (--store), not of a run.
 * memoryStore() is the default.
 */
export interface Store {
  /** The value of --store. */
  readonly spec: string;
}

/** Keeps runs in the runtime's memory: they end with the process. */
export function memoryStore(): Store {
  return { spec: "memory" };
}

/**
 * Keeps runs in the SQLite file at path (created if missing; its directory must exist), shared
 * by every runtime process that opens it.
 */
export function sqliteStore(path: string): Store {
  return { spec: `sqlite:${path}` };
}

/**
 * The tools of a run: names of the runtime's built-in tools, tools this host serves, and tools
 * of worker processes. Build one with builtinTools, hostTools and workerTools, or with
 * "reins/tools", and join sets with with (tools.combine). A set is immutable.
 */
export class ToolSet {
  readonly #names: readonly string[];
  readonly #served: readonly Tool[];
  readonly #workers: Readonly<Record<string, Worker>>;
  readonly #error: Error | undefined;

  constructor(parts: { names?: readonly string[]; served?: readonly Tool[]; workers?: Readonly<Record<string, Worker>>; error?: Error } = {}) {
    this.#names = Object.freeze([...(parts.names ?? [])]);
    this.#served = Object.freeze([...(parts.served ?? [])]);
    this.#workers = Object.freeze({ ...parts.workers });
    this.#error = parts.error;
  }

  /** Joins two sets; a name in both is listed once, and two different host tools of one name are an error. */
  with(other: ToolSet): ToolSet {
    let error = this.#error ?? other.#error;
    const names = [...new Set([...this.#names, ...other.#names])];
    const served: Tool[] = [];
    const byName = new Map<string, Tool>();
    for (const tool of [...this.#served, ...other.#served]) {
      const name = tool.spec.name;
      const previous = byName.get(name);
      if (previous !== undefined) {
        if (!sameServed(previous, tool) && error === undefined) error = composition(`reins: two different host tools are named ${JSON.stringify(name)}`);
        continue;
      }
      byName.set(name, tool);
      served.push(tool);
    }
    return new ToolSet({ names, served, workers: { ...this.#workers, ...other.#workers }, ...(error === undefined ? {} : { error }) });
  }

  /** The tool names of the set, in order. */
  get names(): string[] {
    return [...this.#names];
  }

  /** The tools this host serves. */
  get served(): Tool[] {
    return [...this.#served];
  }

  /** The worker processes the tools need, by name. */
  get workers(): Record<string, Worker> {
    return { ...this.#workers };
  }

  /** Whether the set has a tool of that name. */
  has(name: string): boolean {
    return this.#names.includes(name);
  }

  /** The first problem found while building the set. */
  get error(): Error | undefined {
    return this.#error;
  }
}

/** Tools built into the runtime ("workspace.read", "check", ...), by name. */
export function builtinTools(...names: string[]): ToolSet {
  return new ToolSet({ names });
}

/** Tools this host serves on its connection. */
export function hostTools(...tools: Tool[]): ToolSet {
  const names: string[] = [];
  const served: Tool[] = [];
  let error: Error | undefined;
  for (const tool of tools) {
    if (tool === undefined || tool === null) {
      error ??= composition("reins: a host tool is missing");
      continue;
    }
    names.push(tool.spec.name);
    served.push(tool);
  }
  return new ToolSet({ names, served, ...(error === undefined ? {} : { error }) });
}

/** Tools of the worker process name (started by the runtime for each run), whose configuration is worker. */
export function workerTools(name: string, worker: Worker, ...tools: string[]): ToolSet {
  return new ToolSet({ names: tools, workers: { [name]: worker } });
}

/**
 * The controller of an agent's runs: built into the runtime (coding.repair, coding.review,
 * builtinLoop), served by this host (hostLoop, for example a script) or by a worker (workerLoop).
 */
export interface Loop {
  /** Selects the controller. */
  controller: ControllerSpec;
  /** Controllers this host serves for the loop, by name. */
  serve?: Readonly<Record<string, Controller>>;
  /** Worker processes the loop needs. */
  workers?: Readonly<Record<string, Worker>>;
  /** The model role the loop asks, which AgentConfig.model is bound to; absent means "coder". */
  modelRole?: string;
  /**
   * Adjusts the composed configuration, for example to keep a loop's checks and the verification
   * gate in step (coding.repair does). It may throw to refuse the configuration.
   */
  prepare?: (config: RunConfig) => void;
}

/** A controller built into the runtime with options ("one-pass", "repair", "coding.repair", "coding.review"). */
export function builtinLoop(name: string, options?: Record<string, unknown>): Loop {
  return { controller: builtin(name, options) };
}

/**
 * A controller this host serves under name, for example a script. The runtime the agent starts
 * is offered only the capabilities every served controller handles: with a script, a signal to
 * the run fails with unsupported_capability rather than reaching a script that would drop it.
 */
export function hostLoop(name: string, controller: Controller): Loop {
  return { controller: hosted(name), serve: { [name]: controller } };
}

/** The controller name of the worker process workerName. */
export function workerLoop(name: string, workerName: string, worker: Worker): Loop {
  return { controller: fromWorker(name, workerName), workers: { [workerName]: worker } };
}

/**
 * Composes an agent, as in the plan's sketch:
 *
 *     new Agent({ model, context: coding.repoContext(), tools: tools.combine(...),
 *       loop: coding.repair(...), verify: coding.requireEvidence("parity"), policy, store, maxSteps: 24 })
 *
 * Everything but runtime, client and store becomes the RunConfig of each run the agent starts.
 * store is a setting of the runtime process: the agent passes it as --store to the runtime it
 * starts, and it cannot be combined with a client.
 */
export interface AgentConfig {
  /**
   * The options of the runtime process the agent starts on first use. The agent adds what it
   * serves (the loop's controllers, host tools, served models and the served policy) and --store.
   */
  runtime?: ClientOptions;
  /** An existing connection to use instead; it must serve what the configuration needs. The agent does not close it. */
  client?: Client;
  /** Where the runtime keeps runs. Absent means the runtime's default (memory). */
  store?: Store;
  /** Bound to the loop's model role (Loop.modelRole, "coder" by default). */
  model?: ModelBinding;
  /** Binds further roles. */
  models?: Readonly<Record<string, ModelBinding>>;
  /** Configures the context builder (coding.repoContext() for the repository map). */
  context?: ContextSettings;
  /** The run's tools. */
  tools?: ToolSet;
  /** The controller. */
  loop: Loop;
  /** The verification gate (coding.requireEvidence). */
  verify?: Verify;
  /** Decides about tool actions: staticPolicy, hostPolicy or servedPolicy. Absent denies every tool action. */
  policy?: PolicyConfig;
  /** The side-effect classes runs may cause at all. None when absent. */
  grants?: readonly string[];
  /** Bounds the number of decisions of a run (budget max_steps). */
  maxSteps?: number;
  /** The other limits. */
  budget?: Budget;
  /** Deadlines of single requests. */
  deadlines?: Deadlines;
  /** Further worker processes. */
  workers?: Readonly<Record<string, Worker>>;
}

/** What the agent's runs need this host to serve. */
interface Needed {
  controllers: Map<string, Controller>;
  tools: Tool[];
  models: Map<string, ModelProvider>;
  policies: Map<string, Policy>;
}

/** Options of Agent.start. */
export interface StartOptions extends CallOptions {
  /**
   * The run's ID, chosen by the host (section 8.3); absent lets the runtime choose. A host that
   * did not get the reply to a start can send it again with the same ID: the runtime answers
   * conflict (data.reason run_exists) for a run that exists, and nothing runs twice.
   */
  run?: string;
}

/** Starts runs of one composed configuration. The configuration is checked when it is first used. */
export class Agent {
  readonly #config: AgentConfig;
  #client: Client | undefined;
  #owned = false;
  #connecting: Promise<Client> | undefined;
  #checking: Promise<void> | undefined;

  constructor(config: AgentConfig) {
    this.#config = config;
    this.#client = config.client;
  }

  /** The run configuration the agent starts runs with. It throws when the configuration is not usable. */
  runConfig(): RunConfig {
    const c = this.#config;
    const loop = c.loop;
    if (loop === undefined || loop === null || !loop.controller?.kind || !loop.controller?.name) {
      throw composition("reins: AgentConfig.loop is empty: use coding.repair, coding.review, hostLoop, builtinLoop or workerLoop");
    }
    const tools = c.tools ?? new ToolSet();
    if (tools.error !== undefined) throw tools.error;
    const config: RunConfig = { version: 1, controller: { ...loop.controller } };
    const role = loop.modelRole || "coder";
    const models: Record<string, ModelBinding> = {};
    if (c.model !== undefined && c.model.provider !== "") models[role] = c.model;
    for (const [name, binding] of Object.entries(c.models ?? {})) {
      if (Object.hasOwn(models, name)) {
        throw composition(`reins: the model role ${JSON.stringify(name)} is bound by AgentConfig.model and AgentConfig.models`);
      }
      models[name] = binding;
    }
    if (Object.keys(models).length > 0) config.models = models;
    const names = tools.names;
    if (names.length > 0) config.tools = names;
    const workers = { ...c.workers, ...tools.workers, ...loop.workers };
    if (Object.keys(workers).length > 0) config.workers = workers;
    if (c.policy !== undefined) config.policy = { ...c.policy };
    if (c.verify !== undefined) config.verify = { require: [...c.verify.require] };
    if (c.context !== undefined) config.context = c.context;
    if (c.budget !== undefined) config.budget = { ...c.budget };
    if (c.maxSteps !== undefined && c.maxSteps > 0) config.budget = { ...config.budget, max_steps: c.maxSteps };
    if (c.grants !== undefined && c.grants.length > 0) config.grants = [...c.grants];
    if (c.deadlines !== undefined) config.deadlines = c.deadlines;
    loop.prepare?.(config);
    return config;
  }

  #needed(): Needed {
    const c = this.#config;
    const need: Needed = {
      controllers: new Map(Object.entries(c.loop?.serve ?? {})),
      tools: (c.tools ?? new ToolSet()).served,
      models: new Map(),
      policies: new Map(),
    };
    const bindings: ModelBinding[] = [...Object.values(c.models ?? {})];
    if (c.model !== undefined) bindings.push(c.model);
    for (const target of bindings.flatMap((binding) => [binding, ...(binding.fallback ?? [])])) {
      const implementation = servedOf<ModelProvider>(target);
      if (implementation === undefined) continue;
      const previous = need.models.get(target.provider);
      if (previous !== undefined && !sameServed(previous, implementation)) {
        throw composition(`reins: two different served models are named ${JSON.stringify(target.provider)}`);
      }
      need.models.set(target.provider, implementation);
    }
    const policy = c.policy;
    if (policy !== undefined && "kind" in policy && policy.kind === "host") {
      const implementation = servedOf<Policy>(policy);
      if (implementation !== undefined) need.policies.set(policy.name, implementation);
    }
    return need;
  }

  /**
   * The agent's connection, starting the runtime on first use (and again after an owned
   * connection ended). The signal stops waiting; a runtime being started is kept for the next call.
   */
  async connect(options: CallOptions = {}): Promise<Client> {
    options.signal?.throwIfAborted();
    const client = this.#client;
    if (client !== undefined) {
      if (client.error === undefined || !this.#owned) {
        if (!this.#owned) {
          this.#checking ??= this.#check(client).finally(() => {
            this.#checking = undefined;
          });
          await raceSignal(this.#checking, options.signal);
        }
        return client;
      }
      this.#client = undefined;
    }
    this.#connecting ??= this.#open().finally(() => {
      this.#connecting = undefined;
    });
    return raceSignal(this.#connecting, options.signal);
  }

  async #open(): Promise<Client> {
    const need = this.#needed();
    const base = this.#config.runtime ?? {};
    const options: ClientOptions = { ...base };
    const store = this.#config.store;
    if (store !== undefined && store.spec !== "") {
      if (base.store !== undefined && base.store !== store.spec) {
        throw composition(
          `reins: AgentConfig.store (${store.spec}) and AgentConfig.runtime.store (${base.store}) disagree; set one of them`,
        );
      }
      options.store = store.spec;
    }
    options.controllers = mergeServed(base.controllers, need.controllers);
    options.models = mergeServed(base.models, need.models);
    options.policies = mergeServed(base.policies, need.policies);
    const tools = [...(base.tools ?? [])];
    const have = new Set(tools.map((tool) => tool.spec.name));
    for (const tool of need.tools) if (!have.has(tool.spec.name)) tools.push(tool);
    options.tools = tools;
    const client = await Client.connect(options);
    try {
      checkCapabilities(client, need.controllers);
    } catch (error) {
      await client.close().catch(() => undefined);
      throw error;
    }
    this.#client = client;
    this.#owned = true;
    return client;
  }

  /**
   * Verifies that a given client serves what the configuration needs. A client that can serve
   * more (Client.canServe: the host capability provide, or a remote worker over HTTP) is given
   * what is missing with Client.serve (revision 1.4); any other is refused.
   */
  async #check(client: Client): Promise<void> {
    if (this.#owned) return;
    if (this.#config.store !== undefined && this.#config.store.spec !== "") {
      throw composition(
        "reins: AgentConfig.store is a setting of the runtime process and cannot be applied to an existing AgentConfig.client; start that runtime with --store, or leave client unset",
      );
    }
    const need = this.#needed();
    await client.exclusive(async () => {
      const missing: string[] = [];
      const serves = (kind: "controllers" | "tools" | "models" | "policies", what: string, name: string, item: unknown): boolean => {
        const served = client.providedItem(kind, name);
        if (served !== undefined && !sameServed(served, item)) {
          throw composition(
            `reins: AgentConfig.client serves another ${what} named ${JSON.stringify(name)}; name each differently, or make it once and use it for all agents of the client`,
          );
        }
        return served !== undefined;
      };
      const controllers: Record<string, Controller> = {};
      const tools: Tool[] = [];
      const models: Record<string, ModelProvider> = {};
      const policies: Record<string, Policy> = {};
      for (const [name, controller] of need.controllers) {
        if (serves("controllers", "controller", name, controller)) continue;
        missing.push(`controller ${name}`);
        controllers[name] = controller;
      }
      for (const tool of need.tools) {
        if (serves("tools", "tool", tool.spec.name, tool)) continue;
        missing.push(`tool ${tool.spec.name}`);
        tools.push(tool);
      }
      for (const [name, model] of need.models) {
        if (serves("models", "model", name, model)) continue;
        missing.push(`model ${name}`);
        models[name] = model;
      }
      for (const [name, policy] of need.policies) {
        if (serves("policies", "policy", name, policy)) continue;
        missing.push(`policy ${name}`);
        policies[name] = policy;
      }
      if (missing.length > 0) {
        if (!client.canServe) {
          missing.sort();
          // Over HTTP the capability is always in effect, and only a worker name is missing.
          if (client.hasCapability("provide")) {
            throw composition(
              `reins: AgentConfig.client does not serve what the configuration needs (${missing.join(", ")}); an HTTP client serves it under a worker name: connect with the option worker of Client.connectHTTP, a name the token's principal may serve`,
            );
          }
          throw composition(
            `reins: AgentConfig.client does not serve what the configuration needs (${missing.join(", ")}) and cannot provide it (the host capability provide was not negotiated); serve it in the ClientOptions of Client.connect, or leave client unset so that the agent connects`,
          );
        }
        // A shared client that negotiated provide serves the rest itself (revision 1.4).
        await client.serveNow({ controllers, tools, models, policies });
      }
    });
    checkCapabilities(client, need.controllers);
  }

  /** Starts a run of the task, with the ID options.run or one the runtime chooses. */
  async start(task: Task, options: StartOptions = {}): Promise<Run> {
    const config = this.runConfig();
    const client = await this.connect(options);
    const snapshot = await client.start(
      { task, config, ...(options.run === undefined || options.run === "" ? {} : { run: options.run }) },
      options.signal === undefined ? {} : { signal: options.signal },
    );
    return new Run(snapshot.run, client);
  }

  /** A handle for a run started earlier, possibly by another process (after resume). */
  async run(id: string, options: CallOptions = {}): Promise<Run> {
    return new Run(id, await this.connect(options));
  }

  /** Closes the connection the agent opened; a given AgentConfig.client stays open. */
  async close(): Promise<void> {
    if (this.#connecting !== undefined) await this.#connecting.catch(() => undefined);
    const client = this.#client;
    if (client === undefined || !this.#owned) return;
    this.#client = undefined;
    this.#owned = false;
    await client.close();
  }

  async [Symbol.asyncDispose](): Promise<void> {
    await this.close();
  }
}

/** One run of an agent: the host operations bound to its ID. */
export class Run {
  readonly id: string;
  readonly client: Client;

  constructor(id: string, client: Client) {
    this.id = id;
    this.client = client;
  }

  /** Reads the run's durable events after the cursor. */
  events(after: number, options: CallOptions & { limit?: number; waitMs?: number } = {}): Promise<EventsPage> {
    return this.client.events(this.id, after, options);
  }

  /** Streams the run's events after the cursor. */
  subscribe(after: number, options: CallOptions = {}): Promise<Subscription> {
    return this.client.subscribe(this.id, after, options);
  }

  /** Supplies a correction or a new constraint. */
  signal(input: unknown, options: CallOptions = {}): Promise<SignalReceipt> {
    return this.client.signal(this.id, input, options);
  }

  /** Answers a pending request. */
  resolve(request: string, response: Response, options: CallOptions = {}): Promise<ResolveResult> {
    return this.client.resolve(this.id, request, response, options);
  }

  /** Stops the run. */
  cancel(options: CallOptions & { reason?: string } = {}): Promise<RunSnapshot> {
    return this.client.cancel(this.id, options);
  }

  /** Recovers the run from the store. */
  resume(options: CallOptions = {}): Promise<RunSnapshot> {
    return this.client.resume(this.id, options);
  }

  /** Reads the run's result. */
  result(options: CallOptions & { waitMs?: number } = {}): Promise<RunResult> {
    return this.client.result(this.id, options);
  }

  /** Waits until the run is final or waits for the host. */
  wait(options: CallOptions & { timeoutMs?: number } = {}): Promise<RunResult> {
    return this.client.wait(this.id, options);
  }

  /** Reads part of an artifact of the run. */
  artifact(ref: string, options: CallOptions & { offset?: number; limit?: number } = {}): Promise<ArtifactChunk> {
    return this.client.artifact(this.id, ref, options);
  }

  /** Reads a whole artifact of the run, checked against its descriptor. */
  readArtifact(ref: string, options: CallOptions = {}): Promise<{ content: Uint8Array; artifact: ArtifactRef }> {
    return this.client.readArtifact(this.id, ref, options);
  }

  /** Reads and parses the verified diff of one of the run's results; see Client.verifiedDiff. */
  verifiedDiff(ref: DiffRef, options: CallOptions = {}): Promise<VerifiedDiff> {
    return this.client.verifiedDiff(this.id, ref, options);
  }
}

/**
 * Refuses a connection that negotiated more than a controller the loop serves declares it
 * handles: the runtime would accept, say, a signal that the controller drops. The base
 * capabilities always apply (section 3.2), so a declaration may leave them out.
 */
function checkCapabilities(client: Client, controllers: Map<string, Controller>): void {
  for (const name of [...controllers.keys()].sort()) {
    const declared = controllers.get(name)!.capabilities;
    if (declared === undefined) continue;
    const handled = new Set([...BASE_CAPABILITIES, ...declared]);
    // With the host capability provide the runtime governs the controller's runs by what it
    // declared (revision 1.4); otherwise by the connection's set.
    const extra = client.controllerCapabilities(name).filter((capability) => !handled.has(capability));
    if (extra.length > 0) {
      throw composition(
        `reins: the connection negotiated ${JSON.stringify(extra)}, which the controller ${JSON.stringify(name)} does not handle; ` +
          "leave ClientOptions.capabilities unset (the agent then offers only what its controllers handle) or keep it within what the controller declares",
      );
    }
  }
}

/**
 * How the composition layer refuses a configuration: a ReinsError with validation_failed, as in
 * the Python and Go bindings, so that a host can test for it with isCode in every language.
 */
function composition(message: string): ReinsError {
  return new ReinsError("validation_failed", message);
}

function servedOf<T>(binding: object): T | undefined {
  return (binding as { [SERVED]?: T })[SERVED];
}

/**
 * Whether two served implementations are the same one: one object, or two scripts, tools, models
 * or policies made alike from one function.
 */
function sameServed(a: unknown, b: unknown): boolean {
  if (a === b) return true;
  if (a instanceof ScriptController && b instanceof ScriptController) return a.script === b.script && a.journalLimit === b.journalLimit;
  if (!isPlain(a) || !isPlain(b)) return false;
  const keys = Object.keys(a);
  return (
    keys.length === Object.keys(b).length &&
    keys.every((key) => Object.hasOwn(b, key) && (a[key] === b[key] || (key === "spec" && isDeepStrictEqual(a[key], b[key]))))
  );
}

function isPlain(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && Object.getPrototypeOf(value) === Object.prototype;
}

/** base's items, then those of extra whose names base does not have. */
function mergeServed<T, U>(base: Readonly<Record<string, T>> | undefined, extra: Map<string, U>): Record<string, T | U> {
  const merged: Record<string, T | U> = { ...base };
  for (const [name, item] of extra) if (!Object.hasOwn(merged, name)) merged[name] = item;
  return merged;
}

/** The promise, or the signal's reason when it aborts first. */
function raceSignal<T>(promise: Promise<T>, signal: AbortSignal | undefined): Promise<T> {
  if (signal === undefined) return promise;
  if (signal.aborted) return Promise.reject(signal.reason);
  return new Promise<T>((resolve, reject) => {
    const onAbort = () => reject(signal.reason);
    signal.addEventListener("abort", onAbort, { once: true });
    promise.then(
      (value) => {
        signal.removeEventListener("abort", onAbort);
        resolve(value);
      },
      (error) => {
        signal.removeEventListener("abort", onAbort);
        reject(error);
      },
    );
  });
}
