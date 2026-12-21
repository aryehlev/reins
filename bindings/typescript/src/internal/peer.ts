// What a host connection (client.ts) and a worker (worker.ts) share: splitting the input into
// lines, the checks of section 2.7, and serving the decide and invoke requests of the runtime with
// the controllers, tools, models and policies of this process.

import type { Readable } from "node:stream";

import { type ErrorObject, ReinsError, describeThrown, errorFor } from "../errors.ts";
import type { ReinsEvent } from "../events.ts";
import type {
  CallArtifacts,
  ContextBuilder,
  ContextBuilderFunction,
  ContextRequest,
  ObserverBatch,
  Observer,
  ObserverFunction,
  ProvidedNames,
  Provision,
} from "../extensions.ts";
import {
  JsonNumber,
  MAX_LINE,
  type JsonObject,
  type JsonValue,
  type Tree,
  type TreeObject,
  isTreeObject,
  stringify,
  toPlain,
  toTree,
  utf8Length,
} from "../json.ts";
import {
  type Controller,
  type ControllerFunction,
  type ModelCall,
  type ModelFunction,
  type ModelProvider,
  type Policy,
  type PolicyFunction,
  type PolicyQuery,
  type Tool,
  type ToolCall,
  deadlineOf,
  decideCall,
  decisionReply,
  normalizedSpec,
} from "../served.ts";
import { ALL_CAPABILITIES, type NamedItem, PROTOCOL_VERSION, type ProvidedController, type ProvidedModel, type ToolSpec } from "../types.ts";
import { SchemaError, def, validator } from "./schema.ts";
import { fireAt } from "./timer.ts";

/** The protocol range this binding speaks. */
export const SUPPORTED = { min: PROTOCOL_VERSION, max: PROTOCOL_VERSION };

/** Encodes a message as one line, refusing one longer than 16 MiB (section 2.1). */
export function encodeLine(message: unknown): string {
  const line = stringify(message) + "\n";
  if (line.length > MAX_LINE || utf8Length(line) > MAX_LINE) {
    throw new ReinsError(
      "invalid_message",
      `the message needs ${utf8Length(line)} bytes, more than the ${MAX_LINE} a line may hold; larger content travels as an artifact`,
    );
  }
  return line;
}

/**
 * Splits what input delivers into lines on LF, dropping a CR before it, and calls line for each
 * (with the bytes, without the line end) or tooLong for one longer than 16 MiB, whose bytes are
 * dropped. A last line without LF counts. Resolves when input ends: undefined, or the error of
 * the stream.
 */
export function splitLines(input: Readable, line: (bytes: Uint8Array) => void, tooLong: () => void): Promise<Error | undefined> {
  return new Promise((resolve) => {
    let pieces: Uint8Array[] = [];
    let size = 0;
    let over = false;
    const complete = () => {
      if (over) {
        over = false;
        tooLong();
        return;
      }
      let bytes = pieces.length === 1 ? pieces[0]! : concat(pieces, size);
      pieces = [];
      size = 0;
      if (bytes.length > 0 && bytes[bytes.length - 1] === 0x0a) bytes = bytes.subarray(0, bytes.length - 1);
      if (bytes.length > 0 && bytes[bytes.length - 1] === 0x0d) bytes = bytes.subarray(0, bytes.length - 1);
      line(bytes);
    };
    input.on("data", (chunk: Uint8Array | string) => {
      const data = typeof chunk === "string" ? new TextEncoder().encode(chunk) : chunk;
      let start = 0;
      while (start < data.length) {
        const lf = data.indexOf(0x0a, start);
        const end = lf < 0 ? data.length : lf + 1;
        if (!over) {
          if (size + (end - start) > MAX_LINE) {
            over = true;
            pieces = [];
            size = 0;
          } else {
            pieces.push(data.subarray(start, end));
            size += end - start;
          }
        }
        if (lf < 0) break;
        complete();
        start = end;
      }
    });
    let ended = false;
    const finish = (error?: Error) => {
      if (ended) return;
      ended = true;
      if (size > 0 || over) complete();
      resolve(error);
    };
    input.on("end", () => finish());
    input.on("close", () => finish());
    input.on("error", (error: Error) => finish(error));
  });
}

function concat(pieces: Uint8Array[], size: number): Uint8Array {
  const line = new Uint8Array(size);
  let at = 0;
  for (const piece of pieces) {
    line.set(piece, at);
    at += piece.length;
  }
  return line;
}

/** Resolves true when the promise settles within ms, false otherwise. */
export function within(promise: Promise<unknown>, ms: number): Promise<boolean> {
  return new Promise((resolve) => {
    const cancel = fireAt(Date.now() + Math.max(0, ms), () => resolve(false), { keepAlive: true });
    const settled = () => {
      cancel();
      resolve(true);
    };
    promise.then(settled, settled);
  });
}

export function versionOK(v: Tree | undefined): boolean {
  return v instanceof JsonNumber && v.text === "1";
}

/**
 * The error for a message whose v is not 1 (section 2.7, step 3): another integer is
 * unsupported_version; a missing v, or one that is not an integer, is invalid_message at /v (a
 * missing member or one of the wrong type, as the runtime reports it).
 */
export function versionError(v: Tree | undefined): ReinsError {
  if (!(v instanceof JsonNumber) || !/^-?[0-9]+$/.test(v.text)) {
    return new ReinsError("invalid_message", `the member \`v\` is ${v === undefined ? "missing" : "not an integer"}`, {
      data: { path: "/v" },
    });
  }
  return new ReinsError("unsupported_version", `protocol version ${stringify(v ?? null)} is not supported`, {
    data: { received: v ?? null, supported: SUPPORTED },
  });
}

export function invalid(problem: Error, prefix: string): ReinsError {
  return new ReinsError("invalid_message", prefix + problem.message, problem instanceof SchemaError ? { data: { path: problem.path } } : {});
}

export function surrogateError(path: string): ReinsError {
  return new ReinsError("invalid_message", `${path === "" ? "the message" : path}: a string holds an unpaired surrogate escape`, {
    data: { path },
  });
}

/** The capabilities of version 1 narrowed to what every controller that declares its capabilities handles. */
export function servedCapabilities(controllers: Iterable<Controller> | Map<string, Controller>): string[] {
  let offered = [...ALL_CAPABILITIES];
  const list = controllers instanceof Map ? controllers.values() : controllers;
  for (const controller of list) {
    if (controller.capabilities === undefined) continue;
    const handled = new Set(controller.capabilities);
    offered = offered.filter((name) => handled.has(name));
  }
  return offered;
}

/** {name, description?} of each item, by name. */
export function namedItems(items: Map<string, { description?: string }>): { name: string; description?: string }[] {
  return [...items.keys()].sort().map((name) => {
    const description = items.get(name)!.description;
    return description === undefined || description === "" ? { name } : { name, description };
  });
}

/** What a peer serves, by name. */
export interface Served {
  controllers: Map<string, Controller>;
  tools: Map<string, Tool>;
  models: Map<string, ModelProvider>;
  policies: Map<string, Policy>;
  /** Context builders, served as context:<name> (revision 1.4). */
  contextBuilders: Map<string, ContextBuilder>;
  /** Observers, served as observer:<name> (revision 1.4). */
  observers: Map<string, Observer>;
  /**
   * Names served but not provided, per kind (KINDS): left out of hello, of the provide that
   * follows it and of a remote worker's announcement until a provide names them (deferred), or
   * withdrawn by one (revision 1.4).
   */
  withheld: Map<Kind, Set<string>>;
}

/** The kinds of what a host or a worker provides, in the order of provides (revision 1.4). */
export const KINDS = ["controllers", "tools", "models", "policies", "context_builders", "observers"] as const;
/** One of KINDS. */
export type Kind = (typeof KINDS)[number];
/** Names per kind (a Withdrawal, the names of a Provision, ProvidedNames). */
export type Selection = Partial<Record<Kind, readonly string[]>>;

/** The map of a kind. */
export function servedOf(served: Served, kind: Kind): Map<string, unknown> {
  switch (kind) {
    case "controllers":
      return served.controllers;
    case "tools":
      return served.tools;
    case "models":
      return served.models;
    case "policies":
      return served.policies;
    case "context_builders":
      return served.contextBuilders;
    case "observers":
      return served.observers;
  }
}

/** The names of a kind that are provided (served and not withheld), sorted. */
export function shownNames(served: Served, kind: Kind): string[] {
  const withheld = served.withheld.get(kind);
  return [...servedOf(served, kind).keys()].filter((name) => withheld === undefined || !withheld.has(name)).sort();
}

/**
 * Names per kind from a Withdrawal, ProvidedNames, a Provision (each item's name) or a record of
 * the same shape; a key that is not a kind is a TypeError.
 */
export function selectionOf(selection: unknown): Selection {
  if (selection === undefined || selection === null) return {};
  if (typeof selection !== "object" || Array.isArray(selection)) throw new TypeError("reins: a selection is an object of names per kind");
  const out: Selection = {};
  for (const [kind, names] of Object.entries(selection as Record<string, unknown>)) {
    if (!(KINDS as readonly string[]).includes(kind)) throw new TypeError(`reins: ${JSON.stringify(kind)} is not a kind of provided item (${KINDS.join(", ")})`);
    if (names === undefined || names === null) continue;
    if (!Array.isArray(names)) throw new TypeError(`reins: the names of ${kind} are a list`);
    out[kind as Kind] = names.map((item: unknown) => {
      if (typeof item === "string") return item;
      if (typeof item === "object" && item !== null && typeof (item as { name?: unknown }).name === "string") return (item as { name: string }).name;
      throw new TypeError(`reins: an item of ${kind} has no name`);
    });
  }
  return out;
}

/** Leaves the names of selection out of what is provided. */
export function withhold(served: Served, selection: unknown): void {
  for (const [kind, names] of Object.entries(selectionOf(selection)) as [Kind, string[]][]) {
    let set = served.withheld.get(kind);
    if (set === undefined) served.withheld.set(kind, (set = new Set()));
    for (const name of names) set.add(name);
  }
}

/** Provides the names of selection again. */
export function release(served: Served, selection: unknown): void {
  for (const [kind, names] of Object.entries(selectionOf(selection)) as [Kind, string[]][]) {
    const set = served.withheld.get(kind);
    if (set === undefined) continue;
    for (const name of names) set.delete(name);
  }
}

/** Serves what other serves too; an item whose kind and name are served already is replaced. */
export function addServed(served: Served, other: Served): void {
  for (const kind of KINDS) {
    const into = servedOf(served, kind);
    for (const [name, item] of servedOf(other, kind)) into.set(name, item);
  }
}

/** What is provided, per kind, each list sorted (as ProvideResult reports it). */
export function providedNames(served: Served): ProvidedNames {
  return {
    controllers: shownNames(served, "controllers"),
    tools: shownNames(served, "tools"),
    models: shownNames(served, "models"),
    policies: shownNames(served, "policies"),
    context_builders: shownNames(served, "context_builders"),
    observers: shownNames(served, "observers"),
  };
}

/** {name, description?} of each provided item of a kind, by name. */
function shownItems(served: Served, kind: Kind): NamedItem[] {
  const items = servedOf(served, kind) as Map<string, { description?: string }>;
  return shownNames(served, kind).map((name) => {
    const description = items.get(name)!.description;
    return description === undefined || description === "" ? { name } : { name, description };
  });
}

function declaredOf(list: readonly string[] | undefined): string[] | undefined {
  return list === undefined ? undefined : [...new Set(list)];
}

/**
 * The provides of hello, of a worker's hello result or of a remote worker's announcement: each
 * list only when it is not empty, without what is withheld; the policies only with policies.
 * With extended (the capability provide is negotiated, revision 1.4) each controller that
 * declares its capabilities lists them, each model that declares chat features lists them, and
 * the context builders and observers are listed.
 */
export function servedProvides(served: Served, policies: boolean, extended: boolean): Record<string, unknown> {
  const provides: Record<string, unknown> = {};
  const controllers = shownItems(served, "controllers") as ProvidedController[];
  if (extended) {
    for (const item of controllers) {
      const declared = declaredOf(served.controllers.get(item.name)!.capabilities);
      if (declared !== undefined) item.capabilities = declared;
    }
  }
  if (controllers.length > 0) provides["controllers"] = controllers;
  const withheldTools = served.withheld.get("tools");
  const tools = [...served.tools.entries()].filter(([name]) => withheldTools === undefined || !withheldTools.has(name));
  if (tools.length > 0) provides["tools"] = tools.map(([, tool]) => normalizedSpec(tool.spec));
  const models = shownItems(served, "models") as ProvidedModel[];
  if (extended) {
    for (const item of models) {
      const features = declaredOf(served.models.get(item.name)!.features);
      if (features !== undefined && features.length > 0) item.features = features;
    }
  }
  if (models.length > 0) provides["models"] = models;
  if (policies) {
    const items = shownItems(served, "policies");
    if (items.length > 0) provides["policies"] = items;
  }
  if (extended) {
    for (const kind of ["context_builders", "observers"] as const) {
      const items = shownItems(served, kind);
      if (items.length > 0) provides[kind] = items;
    }
  }
  return provides;
}

/**
 * What a peer serving these handlers provides that hello cannot carry (sections 7.2, 7.7, 7.9 and
 * 8.15, revision 1.4): each controller that declares its capabilities (an empty list too), each
 * model that declares chat features (features, not empty), every context builder and observer;
 * withheld names left out. Each list is sorted by name; a name declared twice is listed once.
 */
export function servedProvision(served: Served): Provision {
  const provision: Provision = {};
  const controllers: ProvidedController[] = [];
  for (const item of shownItems(served, "controllers")) {
    const declared = declaredOf(served.controllers.get(item.name)!.capabilities);
    if (declared === undefined) continue;
    controllers.push({ ...item, capabilities: declared });
  }
  const models: ProvidedModel[] = [];
  for (const item of shownItems(served, "models")) {
    const declared = declaredOf(served.models.get(item.name)!.features);
    if (declared === undefined || declared.length === 0) continue;
    models.push({ ...item, features: declared });
  }
  const builders: NamedItem[] = shownItems(served, "context_builders");
  const observers: NamedItem[] = shownItems(served, "observers");
  if (controllers.length > 0) provision.controllers = controllers;
  if (models.length > 0) provision.models = models;
  if (builders.length > 0) provision.context_builders = builders;
  if (observers.length > 0) provision.observers = observers;
  return provision;
}

/** Whether something served needs the capability provide to be provided (revision 1.4). */
export function needsProvide(served: Served): boolean {
  return Object.keys(servedProvision(served)).length > 0;
}

/**
 * The items of the served names of selection as hello and the provide that follows it would send
 * them together: a controller with its declared capabilities, a tool with its spec, a model with
 * its chat features, a policy, a context builder or an observer with its description. A name that
 * is not served is not_found with data.kind and data.name.
 */
export function provisionFor(served: Served, selection: unknown): Provision {
  const chosen = selectionOf(selection);
  for (const [kind, names] of Object.entries(chosen) as [Kind, string[]][]) {
    for (const name of names) {
      if (!servedOf(served, kind).has(name)) {
        throw new ReinsError("not_found", `this connection serves no ${kind} item ${JSON.stringify(name)}`, { data: { kind, name } });
      }
    }
  }
  const described = (kind: Kind, name: string): NamedItem => {
    const description = (servedOf(served, kind).get(name) as { description?: string }).description;
    return description === undefined || description === "" ? { name } : { name, description };
  };
  const sorted = (kind: Kind) => [...new Set(chosen[kind] ?? [])].sort();
  const provision: Provision = {};
  const controllers = sorted("controllers").map((name) => {
    const declared = declaredOf(served.controllers.get(name)!.capabilities);
    return declared === undefined ? described("controllers", name) : { ...described("controllers", name), capabilities: declared };
  });
  if (controllers.length > 0) provision.controllers = controllers;
  const tools: ToolSpec[] = sorted("tools").map((name) => normalizedSpec(served.tools.get(name)!.spec));
  if (tools.length > 0) provision.tools = tools;
  const models = sorted("models").map((name) => {
    const features = declaredOf(served.models.get(name)!.features);
    return features === undefined || features.length === 0 ? described("models", name) : { ...described("models", name), features };
  });
  if (models.length > 0) provision.models = models;
  for (const kind of ["policies", "context_builders", "observers"] as const) {
    const items = sorted(kind).map((name) => described(kind, name));
    if (items.length > 0) provision[kind] = items;
  }
  return provision;
}

/** Builds the maps of what a peer serves, refusing missing items and a tool listed twice. */
export function servedMaps(options: {
  controllers?: Readonly<Record<string, Controller | ControllerFunction>> | undefined;
  tools?: readonly Tool[] | undefined;
  models?: Readonly<Record<string, ModelProvider | ModelFunction>> | undefined;
  policies?: Readonly<Record<string, Policy | PolicyFunction>> | undefined;
  contextBuilders?: Readonly<Record<string, ContextBuilder | ContextBuilderFunction>> | undefined;
  observers?: Readonly<Record<string, Observer | ObserverFunction>> | undefined;
}): Served {
  const served: Served = {
    controllers: new Map(),
    tools: new Map(),
    models: new Map(),
    policies: new Map(),
    contextBuilders: new Map(),
    observers: new Map(),
    withheld: new Map(),
  };
  for (const [name, controller] of Object.entries(options.controllers ?? {})) {
    if (controller === undefined || controller === null) throw new TypeError(`reins: the controller ${JSON.stringify(name)} is missing`);
    served.controllers.set(name, typeof controller === "function" ? { decide: controller } : controller);
  }
  for (const tool of options.tools ?? []) {
    if (tool === undefined || tool === null) throw new TypeError("reins: a tool is missing");
    const name = tool.spec.name;
    if (served.tools.has(name)) throw new TypeError(`reins: the tool ${JSON.stringify(name)} is listed twice`);
    served.tools.set(name, tool);
  }
  for (const [name, model] of Object.entries(options.models ?? {})) {
    if (model === undefined || model === null) throw new TypeError(`reins: the model ${JSON.stringify(name)} is missing`);
    served.models.set(name, typeof model === "function" ? { call: model } : model);
  }
  for (const [name, policy] of Object.entries(options.policies ?? {})) {
    if (policy === undefined || policy === null) throw new TypeError(`reins: the policy ${JSON.stringify(name)} is missing`);
    served.policies.set(name, typeof policy === "function" ? { decide: policy } : policy);
  }
  for (const [name, builder] of Object.entries(options.contextBuilders ?? {})) {
    if (builder === undefined || builder === null) throw new TypeError(`reins: the context builder ${JSON.stringify(name)} is missing`);
    served.contextBuilders.set(name, typeof builder === "function" ? { assemble: builder } : builder);
  }
  for (const [name, observer] of Object.entries(options.observers ?? {})) {
    if (observer === undefined || observer === null) throw new TypeError(`reins: the observer ${JSON.stringify(name)} is missing`);
    served.observers.set(name, typeof observer === "function" ? { observe: observer } : observer);
  }
  return served;
}

/** How a Responder sends and reports. */
export interface Link {
  /** Writes one encoded line; false when the output has ended. */
  write(line: string): boolean;
  /** Whether the connection has ended: nothing more is served or written. */
  closed(): boolean;
  /** Receives diagnostics. */
  log(message: string): void;
}

interface InboundRequest {
  id: string;
  abort: AbortController;
  finished: boolean;
}

/**
 * Serves the decide and invoke requests of the runtime (sections 6 and 7): each runs at once,
 * concurrently with the others, with an AbortSignal that a cancel notification, the request's
 * deadline or the end of the connection aborts. Every request that is not cancelled gets exactly
 * one reply; deltas are sent only before it.
 */
export class Responder {
  readonly served: Served;
  /**
   * Whether a worker's policies are in effect: the runtime listed the worker capability policies
   * in its last hello (or in its answer to the announcement) and the worker then provided them.
   * Until then a worker answers a policy query with unsupported_capability. A host's are always.
   */
  policiesListed = false;
  /**
   * Whether a worker negotiated the worker capability artifacts (section 7.10, revision 1.4): it
   * may then send artifact and put_artifact, and a line from the runtime without op and event is
   * a reply to one of them.
   */
  artifactsListed = false;
  /**
   * Makes the artifacts of a request in flight (section 7.10): (id, request, create), where id is
   * the request's id on this link (a lease ID over HTTP). The host connection and a worker set it.
   */
  callArtifacts: ((id: string, message: TreeObject, create: boolean) => CallArtifacts | undefined) | undefined;
  private readonly link: Link;
  private readonly role: string;
  private readonly inbound = new Map<string, InboundRequest>();
  private readonly handlers = new Set<Promise<void>>();

  constructor(served: Served, link: Link, role: "host" | "worker") {
    this.served = served;
    this.link = link;
    this.role = role;
  }

  /**
   * Handles a request from its version on (section 2.7): op is its op ("" when absent or not a
   * string) and hasOp whether it has one; surrogate is the path of a string with an unpaired
   * surrogate escape.
   */
  request(message: TreeObject, id: string, op: string, hasOp: boolean, surrogate: string | undefined): void {
    if (!versionOK(message["v"])) {
      this.sendError(id, versionError(message["v"]));
      return;
    }
    const kind = hasOp ? op : "decide";
    if (kind !== "decide" && kind !== "invoke") {
      const name = message["op"] ?? null;
      this.sendError(
        id,
        new ReinsError("unsupported_op", `a ${this.role} does not answer the op ${typeof name === "string" ? name : stringify(name)}`, {
          data: { op: name },
        }),
      );
      return;
    }
    const problem = validator().validate(
      kind === "decide" ? def("controller.schema.json", "DecideRequest") : def("adapter.schema.json", "InvokeRequest"),
      message,
    );
    if (problem !== undefined) {
      this.sendError(id, invalid(problem, ""));
      return;
    }
    if (surrogate !== undefined) {
      this.sendError(id, surrogateError(surrogate));
      return;
    }
    if (kind === "decide") this.decide(message, id);
    else this.invoke(message, id);
  }

  /** A cancel notification: aborts the handler of the request, whose reply is then never sent. */
  cancel(id: string): void {
    const request = this.inbound.get(id);
    if (request === undefined) return;
    this.inbound.delete(id);
    request.finished = true;
    request.abort.abort(new DOMException("the runtime cancelled the request", "AbortError"));
  }

  /** The end of the connection: aborts every handler. */
  abortAll(reason: unknown): void {
    for (const request of this.inbound.values()) {
      request.finished = true;
      request.abort.abort(reason);
    }
    this.inbound.clear();
  }

  /** Resolves true once every handler has returned, false after limit ms. */
  waitHandlers(limit: number): Promise<boolean> {
    return within(Promise.allSettled([...this.handlers]).then(() => undefined), Math.max(0, limit));
  }

  /** Sends an error reply. */
  sendError(id: string, error: ReinsError): void {
    try {
      this.link.write(encodeLine({ v: PROTOCOL_VERSION, id, error: error.toJSON() }));
    } catch (failure) {
      this.link.log(`reins: the error reply to ${id} cannot be encoded: ${(failure as Error).message}`);
    }
  }

  private decide(message: TreeObject, id: string): void {
    const name = typeof message["controller"] === "string" ? message["controller"] : "";
    const controllers = this.served.controllers;
    let controller: Controller | undefined;
    if (name !== "") controller = controllers.get(name);
    else if (controllers.size === 1) controller = [...controllers.values()][0];
    if (controller === undefined) {
      this.sendError(
        id,
        new ReinsError("not_found", `this ${this.role} serves no controller ${JSON.stringify(name)}`, { data: { controller: name } }),
      );
      return;
    }
    const served = controller;
    // With capability deadline the request carries deadline_ms: the handler's signal aborts at the
    // deadline with a TimeoutError, and the request is answered deadline_exceeded (section 6.1).
    const deadlineMs = deadlineOf(message);
    const deadline = deadlineMs === undefined ? undefined : Date.now() + deadlineMs;
    this.serve(id, deadline, "internal", "the controller", async (signal) => {
      const call = decideCall(message, signal);
      const artifacts = this.callArtifacts?.(id, message, false);
      if (artifacts !== undefined) call.artifacts = artifacts;
      return checked(decisionReply(id, await served.decide(call)), "controller.schema.json", "DecideReply", "internal", "the decision");
    });
  }

  private invoke(message: TreeObject, id: string): void {
    const capability = message["capability"] as string;
    const colon = capability.indexOf(":");
    const kind = colon < 0 ? capability : capability.slice(0, colon);
    const name = colon < 0 ? "" : capability.slice(colon + 1);
    const deadline = Date.now() + Number((message["deadline_ms"] as JsonNumber).text);
    const run = message["run"] as string;
    // The handlers see the request's own id; a remote worker serves a leased request under its
    // lease ID (`id`), which is unique where call IDs are not (section 11.6).
    const callID = typeof message["id"] === "string" ? message["id"] : id;
    const effect = typeof message["effect"] === "string" ? message["effect"] : "";
    const args = toPlain(message["args"] ?? null);
    const unsupported = () =>
      this.sendError(id, new ReinsError("unsupported_capability", `this ${this.role} does not provide ${capability}`, { data: { capability } }));
    switch (kind) {
      case "tool": {
        const served = this.served.tools.get(name);
        if (served === undefined) return unsupported();
        const handles = isTreeObject(message["handles"]) ? message["handles"] : undefined;
        const workspace = handles !== undefined && Object.hasOwn(handles, "workspace") ? toPlain(handles["workspace"]!) : undefined;
        this.serve(id, deadline, "tool_failed", `the tool ${name}`, async (signal, progress) => {
          const call: ToolCall = {
            id: callID,
            run,
            effect,
            tool: name,
            args,
            ...(workspace === undefined ? {} : { workspace: workspace as unknown as ToolCall["workspace"] }),
            deadline,
            signal,
          };
          const artifacts = this.callArtifacts?.(id, message, true);
          if (artifacts !== undefined) call.artifacts = artifacts;
          const result: unknown = (await served.invoke(call, progress)) ?? {};
          if (typeof result !== "object" || result === null || Array.isArray(result)) {
            throw new ReinsError("tool_failed", `the tool returned ${describeResult(result)}, not a ToolResult ({value, evidence})`);
          }
          const { value, evidence } = result as { value?: unknown; evidence?: unknown };
          const reply = replyHead(id);
          try {
            reply["value"] = toTree(value);
          } catch (error) {
            throw new ReinsError("tool_failed", `the value of the tool cannot be encoded: ${describeThrown(error)}`);
          }
          if (evidence !== undefined && !(Array.isArray(evidence) && evidence.length === 0)) {
            try {
              reply["evidence"] = toTree(evidence);
            } catch (error) {
              throw new ReinsError("tool_failed", `the evidence of the tool cannot be encoded: ${describeThrown(error)}`);
            }
          }
          return checked(reply, "adapter.schema.json", "InvokeReply", "tool_failed", "the result of the tool");
        });
        return;
      }
      case "model": {
        const served = this.served.models.get(name);
        if (served === undefined) return unsupported();
        const options = isTreeObject(message["options"]) ? (toPlain(message["options"]) as JsonObject) : {};
        this.serve(id, deadline, "model_failed", `the model ${name}`, async (signal, progress) => {
          const call: ModelCall = {
            id: callID,
            run,
            effect,
            provider: name,
            role: typeof options["role"] === "string" ? options["role"] : "",
            ...(typeof options["model"] === "string" ? { model: options["model"] } : {}),
            ...(options["options"] !== undefined ? { options: options["options"] as JsonValue } : {}),
            args,
            deadline,
            signal,
          };
          const output = await served.call(call, progress);
          const reply = replyHead(id);
          try {
            reply["value"] = toTree(output);
          } catch (error) {
            throw new ReinsError("model_failed", `the output of the model cannot be encoded: ${(error as Error).message}`);
          }
          return reply;
        });
        return;
      }
      case "policy": {
        const served = this.served.policies.get(name);
        if (served === undefined || (this.role === "worker" && !this.policiesListed)) return unsupported();
        const query = (isTreeObject(args) ? args : {}) as Record<string, unknown>;
        this.serve(id, deadline, "internal", `the policy ${name}`, async (signal) => {
          const decision = await served.decide({ ...(query as object), run, deadline, signal } as PolicyQuery);
          const reply = replyHead(id);
          reply["value"] = toTree(decision);
          return reply;
        });
        return;
      }
      case "context": {
        const served = this.served.contextBuilders.get(name);
        if (served === undefined) return unsupported();
        const problem = validator().validate(def("adapter.schema.json", "ContextArgs"), message["args"] ?? null);
        if (problem !== undefined) {
          return this.sendError(
            id,
            new ReinsError("invalid_message", `the context args: ${problem.message}`, { data: { path: "/args" + problem.path } }),
          );
        }
        const body = args as JsonObject;
        const handles = isTreeObject(message["handles"]) ? message["handles"] : undefined;
        const workspace = handles !== undefined && Object.hasOwn(handles, "workspace") ? toPlain(handles["workspace"]!) : undefined;
        this.serve(id, deadline, "internal", `the context builder ${name}`, async (signal) => {
          const request: ContextRequest = {
            id: callID,
            run,
            effect,
            builder: name,
            role: typeof body["role"] === "string" ? body["role"] : "",
            args: (isPlainObject(body["args"]) ? body["args"] : {}) as JsonObject,
            ...(typeof body["max_tokens"] === "number" ? { maxTokens: body["max_tokens"] } : {}),
            ...(typeof body["max_bytes"] === "number" ? { maxBytes: body["max_bytes"] } : {}),
            ...(message["options"] !== undefined ? { options: toPlain(message["options"]!) } : {}),
            ...(workspace === undefined ? {} : { workspace: workspace as unknown as ContextRequest["workspace"] }),
            deadline,
            signal,
          };
          const value: unknown = await served.assemble(request);
          if (typeof value !== "object" || value === null || Array.isArray(value)) {
            throw new ReinsError("internal", `the context builder returned ${describeResult(value)}, not a ContextValue ({args, items})`);
          }
          const reply = replyHead(id);
          try {
            reply["value"] = toTree(value);
          } catch (error) {
            throw new ReinsError("internal", `the value of the context builder cannot be encoded: ${describeThrown(error)}`);
          }
          const invalidValue = validator().validate(def("adapter.schema.json", "ContextValue"), reply["value"]);
          if (invalidValue !== undefined) {
            throw new ReinsError("internal", `the value of the context builder is not valid: ${invalidValue.message}`, {
              data: { path: "/value" + invalidValue.path },
            });
          }
          return reply;
        });
        return;
      }
      case "observer": {
        const served = this.served.observers.get(name);
        if (served === undefined) return unsupported();
        const problem = validator().validate(def("adapter.schema.json", "ObserverArgs"), message["args"] ?? null);
        if (problem !== undefined) {
          return this.sendError(
            id,
            new ReinsError("invalid_message", `the observer args: ${problem.message}`, { data: { path: "/args" + problem.path } }),
          );
        }
        const body = args as JsonObject;
        const dropped = body["dropped"];
        this.serve(id, deadline, "internal", `the observer ${name}`, async (signal) => {
          const batch: ObserverBatch = {
            id: callID,
            run,
            observer: name,
            events: (Array.isArray(body["events"]) ? body["events"] : []) as unknown as ReinsEvent[],
            dropped: typeof dropped === "number" && Number.isSafeInteger(dropped) ? dropped : 0,
            deadline,
            signal,
          };
          await served.observe(batch);
          const reply = replyHead(id);
          reply["value"] = Object.create(null) as TreeObject;
          return reply;
        });
        return;
      }
      default:
        unsupported();
    }
  }

  /**
   * Runs a handler for an inbound request and sends its reply, unless the request was cancelled
   * first. Stream items are sent only before the reply.
   */
  private serve(
    id: string,
    deadline: number | undefined,
    fallback: string,
    what: string,
    handler: (signal: AbortSignal, progress: (delta: unknown) => void) => Promise<unknown>,
  ): void {
    if (this.link.closed()) return;
    if (this.inbound.has(id)) {
      this.link.log(`reins: ignored a second request with the id ${JSON.stringify(id)} while the first is in flight`);
      return;
    }
    const abort = new AbortController();
    const request: InboundRequest = { id, abort, finished: false };
    this.inbound.set(id, request);
    // A deadline can be up to 2^53-1 ms away; fireAt chains timers past what setTimeout honours.
    const disarm =
      deadline === undefined
        ? undefined
        : fireAt(deadline, () => abort.abort(new DOMException(`${what} passed the deadline of its request`, "TimeoutError")));
    const progress = (delta: unknown) => {
      if (request.finished || this.link.closed()) return;
      let line: string;
      try {
        line = encodeLine({ v: PROTOCOL_VERSION, id, delta: toTree(delta) });
      } catch (error) {
        this.link.log(`reins: a delta of ${what} cannot be sent: ${(error as Error).message}`);
        return;
      }
      this.link.write(line);
    };
    const running = (async () => {
      let payload: unknown;
      let failure: unknown;
      let failed = false;
      try {
        payload = await handler(abort.signal, progress);
      } catch (error) {
        failed = true;
        failure = error;
      }
      disarm?.();
      try {
        this.respond(request, what, payload, failed, failure, fallback);
      } catch (error) {
        // respond guards every step it knows can fail; this keeps anything else from becoming an
        // unhandled rejection, which would end the process, and still answers the request.
        this.link.log(`reins: answering the request ${JSON.stringify(id)} of ${what} failed: ${stackOf(error)}`);
        if (!request.finished) {
          request.finished = true;
          if (this.inbound.get(id) === request) this.inbound.delete(id);
          if (!this.link.closed()) this.sendError(id, new ReinsError(fallback, `${what} failed and its reply cannot be sent`));
        }
      }
    })();
    this.handlers.add(running);
    void running.finally(() => this.handlers.delete(running));
  }

  /**
   * Sends the reply of a served request, unless the request was cancelled or answered. A reply
   * that cannot be encoded becomes an error reply; an error whose data cannot be encoded is sent
   * without its data.
   */
  private respond(request: InboundRequest, what: string, payload: unknown, failed: boolean, failure: unknown, fallback: string): void {
    const id = request.id;
    let line: string | undefined;
    let error = failed ? failure : undefined;
    let hasError = failed;
    if (!hasError) {
      try {
        line = encodeLine(payload);
      } catch (encodeError) {
        hasError = true;
        error = new ReinsError(fallback, `the reply of ${what} cannot be sent: ${(encodeError as Error).message}`);
      }
    }
    if (hasError) {
      const reason: unknown = request.abort.signal.aborted ? request.abort.signal.reason : undefined;
      // A handler that passes its signal on (timers/promises, fetch) rejects with an AbortError
      // when the deadline aborts it; that is still the deadline, not a cancel.
      if (reason instanceof DOMException && reason.name === "TimeoutError" && isAbortError(error)) error = reason;
      const aborted = request.abort.signal.aborted && error === reason;
      if (!(error instanceof ReinsError) && !request.finished && !aborted) {
        this.link.log(`reins: ${what} failed: ${stackOf(error)}`);
      }
      const reported = errorFor(error, fallback, what);
      try {
        line = encodeLine({ v: PROTOCOL_VERSION, id, error: reported.toJSON() });
      } catch (encodeError) {
        this.link.log(`reins: the error data of ${what} cannot be encoded: ${(encodeError as Error).message}`);
        try {
          const plain: ErrorObject = {
            code: reported.code,
            message: `${reported.message} (its data cannot be encoded: ${(encodeError as Error).message})`,
          };
          if (reported.retryable !== undefined) plain.retryable = reported.retryable;
          line = encodeLine({ v: PROTOCOL_VERSION, id, error: plain });
        } catch {
          line = encodeLine({ v: PROTOCOL_VERSION, id, error: { code: fallback, message: `${what} failed and its error cannot be encoded` } });
        }
      }
    }
    if (request.finished) return;
    request.finished = true;
    if (this.inbound.get(id) === request) this.inbound.delete(id);
    if (this.link.closed()) return;
    this.link.write(line!);
  }
}

/**
 * The reply when it validates against the schema's definition, so that a handler's mistake (evidence
 * that is not a list of evidence objects, an action member of the wrong type) becomes one error
 * reply with the path of the problem instead of a line the runtime rejects.
 */
function checked(reply: TreeObject, schema: string, definition: string, code: string, what: string): TreeObject {
  const problem = validator().validate(def(schema, definition), reply);
  if (problem === undefined) return reply;
  throw new ReinsError(code, `${what} is not valid: ${problem.message}`, { data: { path: problem.path } });
}

/** Whether a thrown value is an AbortError; never throws. */
function isAbortError(value: unknown): boolean {
  try {
    return value instanceof Error && value.name === "AbortError";
  } catch {
    return false;
  }
}

function isPlainObject(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

/** Names what a tool returned instead of a ToolResult. */
function describeResult(value: unknown): string {
  if (Array.isArray(value)) return "an array";
  if (typeof value === "string") return "a string";
  if (typeof value === "function") return "a function";
  return typeof value === "object" ? "null" : `a ${typeof value}`;
}

/** The stack of a thrown Error, or describeThrown of anything else, for diagnostics; never throws. */
function stackOf(value: unknown): string {
  try {
    if (value instanceof Error && typeof value.stack === "string" && value.stack !== "") return value.stack;
  } catch {
    // described below
  }
  return describeThrown(value);
}

function replyHead(id: string): TreeObject {
  const reply: TreeObject = Object.create(null);
  reply["v"] = new JsonNumber("1");
  reply["id"] = id;
  return reply;
}
