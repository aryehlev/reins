// The run configuration (section 9): what a run uses, persisted with it and never changed
// afterwards. It never contains credentials: a provider adapter reads its credential from the
// runtime's own environment.

import type { ModelFunction, ModelProvider, Policy, PolicyFunction } from "./served.ts";
import type { Budget, NamedItem, ProvidedController, ProvidedModel, ToolSpec } from "./types.ts";

/** Controller kinds (section 9). */
export const ControllerKind = {
  Builtin: "builtin",
  Host: "host",
  Worker: "worker",
} as const;

/** Selects the controller of a run. */
export interface ControllerSpec {
  /** "builtin" (compiled into the runtime), "host" (served by this host) or "worker". */
  kind: string;
  name: string;
  /** The key in RunConfig.workers; only for kind "worker". */
  worker?: string;
  /** Options of a built-in controller. */
  options?: Record<string, unknown>;
}

/** A controller compiled into the runtime: "one-pass", "repair", "coding.repair" or "coding.review". */
export function builtin(name: string, options?: Record<string, unknown>): ControllerSpec {
  return options === undefined ? { kind: "builtin", name } : { kind: "builtin", name, options };
}

/** A controller this host serves (ClientOptions.controllers). */
export function hosted(name: string): ControllerSpec {
  return { kind: "host", name };
}

/** A controller a worker of the run serves. */
export function fromWorker(name: string, worker: string): ControllerSpec {
  return { kind: "worker", name, worker };
}

/** One provider binding. */
export interface ModelTarget {
  provider: string;
  model?: string;
  options?: Record<string, unknown>;
}

/**
 * Binds a model role to a provider: built into the runtime ("anthropic", "openai", a replay
 * provider of its settings), or served by this host or a worker. Options never hold a
 * credential; {"api_key_env": "NAME"} names the variable of the runtime's environment that holds it.
 */
export interface ModelBinding extends ModelTarget {
  /** Tried in order when the previous binding fails with model_failed or deadline_exceeded. */
  fallback?: ModelTarget[];
}

/** The key under which a binding made by servedModel or servedPolicy carries its implementation. */
export const SERVED: unique symbol = Symbol("reins.served");

/** A binding that carries the implementation an Agent registers on its connection. */
export type Served<T, I> = T & { readonly [SERVED]?: I };

/**
 * Binds a role to a model this host serves under the provider name, with its implementation: an
 * Agent registers it on the connection it opens. The implementation is not part of the wire form.
 */
export function servedModel(provider: string, model: ModelProvider | ModelFunction): Served<ModelBinding, ModelProvider> {
  const implementation = typeof model === "function" ? { call: model } : model;
  const binding: ModelBinding = { provider };
  Object.defineProperty(binding, SERVED, { value: implementation, enumerable: false });
  return binding as Served<ModelBinding, ModelProvider>;
}

/**
 * Binds a role to the runtime's built-in Anthropic adapter, which reads its credential from the
 * runtime's environment; options such as {"api_key_env": "NAME"} name the variable, never the value.
 */
export function anthropic(model: string, options?: Record<string, unknown>): ModelBinding {
  return options === undefined ? { provider: "anthropic", model } : { provider: "anthropic", model, options };
}

/**
 * Binds a role to the runtime's built-in OpenAI-compatible adapter at baseURL, which the
 * runtime's settings must allow (allowEndpoint, or allowEndpointKey when the binding names a
 * credential with {"api_key_env": "NAME"}).
 */
export function openAI(model: string, baseURL: string, options?: Record<string, unknown>): ModelBinding {
  return { provider: "openai", model, options: { ...options, base_url: baseURL } };
}

/** Binds a role to a replay provider of the runtime's settings (models.replay). */
export function replay(provider: string): ModelBinding {
  return { provider };
}

/** The value of a worker environment variable: a literal that is not a secret, or a copy. */
export type EnvValue = string | { from: string };

/** A literal value. It is stored with the run: never a secret. */
export function envLiteral(value: string): EnvValue {
  return value;
}

/**
 * Copies the runtime's variable when the worker starts; the only way to hand a credential to a
 * worker. The runtime's settings must allow the name (allowEnvFrom), or start fails with denied.
 */
export function envFrom(name: string): EnvValue {
  return { from: name };
}

/** What a worker serves. */
export interface WorkerProvides {
  /** With the capabilities each handles, when it declares them (revision 1.4). */
  controllers?: ProvidedController[];
  tools?: ToolSpec[];
  /** With the chat features each supports, when it declares them (revision 1.4). */
  models?: ProvidedModel[];
  /** Policies (revision 1.4): a worker entry with them needs the host capability worker_policies. */
  policies?: NamedItem[];
  /** Context builders served as context:<name> (section 7.9, revision 1.4). */
  context_builders?: NamedItem[];
  /** Observers served as observer:<name> (section 7.9, revision 1.4). */
  observers?: NamedItem[];
}

/**
 * A process the runtime starts and supervises for a run (section 9). No shell is involved; the
 * worker does not inherit the runtime's environment beyond a fixed baseline. A remote worker
 * (kind "remote", see remoteWorker) is no process: it connects to the runtime's HTTP endpoint and
 * leases the run's requests (section 11.6).
 */
export interface Worker {
  /** The program and its arguments; absent for a remote worker. */
  command?: string[];
  /** "remote" for a remote worker; absent for a process. */
  kind?: "remote";
  /** false means the runtime sends no hello; provides then says what it serves. */
  handshake?: boolean;
  /** Variables added to the worker's environment. */
  env?: Record<string, EnvValue>;
  /** Required without a handshake and forbidden with one. */
  provides?: WorkerProvides;
}

/**
 * A remote worker (protocol section 11.6): a program that connects to the runtime's HTTP endpoint
 * with the token of a principal allowed to serve this worker name, announces what it serves and
 * leases the run's requests (serveHTTP of "reins/worker", Client.connectHTTP with worker). Name it
 * in a run's workers; the runtime starts nothing.
 */
export function remoteWorker(): Worker {
  return { kind: "remote" };
}

/** One rule of a static policy (section 10.4). */
export interface PolicyRule {
  /** Matches the tool name; "*" matches any run of characters. */
  tool?: string;
  /** Matches one side-effect class. */
  effect?: string;
  /** Globs over workspace-relative paths; every path of the call must match one. */
  paths?: string[];
  /** "allow", "deny" or "defer". */
  decision: string;
  /** With defer, when the approval request expires. */
  deadline_ms?: number;
}

/** A static policy: the rules in order, then the default. */
export interface StaticPolicy {
  default: string;
  rules?: PolicyRule[];
}

/** A policy this host serves. */
export interface HostPolicy {
  kind: "host";
  name: string;
}

/** A policy a worker of the run serves (section 9, revision 1.4). */
export interface WorkerPolicy {
  kind: "worker";
  /** The key of the worker in the run's workers. */
  worker: string;
  name: string;
}

/** The policy of a run. */
export type PolicyConfig = StaticPolicy | HostPolicy | WorkerPolicy;

/** A static policy: the rules in order, then the default. */
export function staticPolicy(defaultDecision: string, ...rules: PolicyRule[]): StaticPolicy {
  return rules.length > 0 ? { default: defaultDecision, rules } : { default: defaultDecision };
}

/** Refers to a policy this host serves under name. */
export function hostPolicy(name: string): HostPolicy {
  return { kind: "host", name };
}

/**
 * Refers to the policy name that the worker `worker` (its key in the run's workers) serves
 * (section 9, revision 1.4). The runtime asks the worker with invoke policy:<name>, within the
 * query's deadline_ms; an error or no answer in time is deny. Starting such a run needs the host
 * capability worker_policies, which a host offers in hello by default (over HTTP it is always in
 * effect). The worker serves it with serve or serveHTTP of "reins/worker" and options.policies, or
 * Client.connectHTTP with worker and policies: connectHTTP does not rewrite a host policy, so a
 * run of an HTTP client names workerPolicy(options.worker, name).
 */
export function workerPolicy(worker: string, name: string): WorkerPolicy {
  return { kind: "worker", worker, name };
}

/** Refers to a policy this host serves under name, with its implementation, which an Agent registers. */
export function servedPolicy(name: string, policy: Policy | PolicyFunction): Served<HostPolicy, Policy> {
  const implementation = typeof policy === "function" ? { decide: policy } : policy;
  const config: HostPolicy = { kind: "host", name };
  Object.defineProperty(config, SERVED, { value: implementation, enumerable: false });
  return config as Served<HostPolicy, Policy>;
}

/** The verification gate: evidence names that must have passed at the candidate revision (section 10.9). */
export interface Verify {
  require: string[];
}

/** Configures the context builder (section 9). */
export interface ContextSettings {
  builder?: string;
  max_tokens?: number;
  max_bytes?: number;
  options?: Record<string, unknown>;
}

/** Deadlines of single requests, in milliseconds (defaults 30 000, 300 000 and 120 000). */
export interface Deadlines {
  decide_ms?: number;
  model_ms?: number;
  tool_ms?: number;
}

/**
 * The versioned configuration of a run (section 9), in its wire form. version defaults to 1.
 * Extension members start with "x_".
 */
export interface RunConfig {
  version?: number;
  controller: ControllerSpec;
  models?: Record<string, ModelBinding>;
  tools?: string[];
  workers?: Record<string, Worker>;
  /** Absent means {"default": "deny"}: no tool runs. */
  policy?: PolicyConfig;
  verify?: Verify;
  context?: ContextSettings;
  budget?: Budget;
  /** The side-effect classes the task may cause at all. */
  grants?: string[];
  deadlines?: Deadlines;
  [extension: `x_${string}`]: unknown;
}
