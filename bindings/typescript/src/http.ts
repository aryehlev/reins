// The HTTP transport of protocol section 11: a client of a runtime's HTTP endpoint
// (Client.connectHTTP) and the remote-worker lease protocol of section 11.6, which serves
// controllers, tools and models over it with the same handler code as a pipe (Client.connectHTTP
// and serveHTTP of "reins/worker").
//
// It is built on node:http and node:https, not fetch: the WHATWG URL parser that fetch uses
// treats a percent-encoded dot segment ("%2E%2E") as "..", and a run ID of ".." would not reach
// the runtime. Every request uses a connection of its own, so that aborting it closes its socket
// at once; the token goes in the Authorization header and nowhere else (never into an error or a
// diagnostic).

import * as http from "node:http";
import * as https from "node:https";
import { isIP } from "node:net";

import { ClosedError, ReinsError, TransportError, type ErrorObject } from "./errors.ts";
import type { ReinsEvent } from "./events.ts";
import { JsonNumber, type Tree, type TreeObject, isTreeObject, parseMessage, parseTree, setMember, stringify, toPlain } from "./json.ts";
import {
  CallArtifacts,
  type ContextBuilder,
  type ContextBuilderFunction,
  type Observer,
  type ObserverFunction,
  type ProvidedNames,
  type Provision,
  type Withdrawal,
} from "./extensions.ts";
import {
  KINDS,
  type Kind,
  Responder,
  type Selection,
  type Served,
  invalid,
  needsProvide,
  release,
  selectionOf,
  servedOf,
  servedProvides,
  surrogateError,
  withhold,
} from "./internal/peer.ts";
import { def, validator } from "./internal/schema.ts";
import { fireAt } from "./internal/timer.ts";
import {
  type Controller,
  type ControllerFunction,
  type ModelFunction,
  type ModelProvider,
  type Policy,
  type PolicyFunction,
  type Tool,
} from "./served.ts";
import type { Subscription } from "./subscription.ts";
import { ARTIFACTS, DURABLE_LEASES, POLICIES, PROVIDE, type PeerInfo, REMOTE_WORKERS, WORKER_POLICIES } from "./types.ts";

/** The largest body a request or an answer may hold (section 11.3). */
export const MAX_BODY = 16 * 1024 * 1024;

/** The shortest time between two renewals of a lease: a tiny expires_in_ms does not make a tight renew loop. */
const MIN_RENEW_WAIT_MS = 100;
/** The least time a renewal may take; beyond it, a renewal is bounded by the lease's expiry. */
const MIN_RENEW_TIMEOUT_MS = 1000;
/**
 * The first and the longest pause before a renewal, delta or reply that failed with a transport
 * failure is sent again (the worker capability durable_leases, section 11.6): the pause doubles
 * from the first to the longest, and never reaches past the time the lease would expire.
 */
const RESEND_FIRST_MS = 50;
const RESEND_MOST_MS = 1000;
/**
 * The deltas a lease keeps while the runtime does not take them (a transport failure: the runtime
 * is restarting): at most WAITING_DELTAS wait behind the one being sent, of at most
 * WAITING_DELTA_BYTES together. The oldest are dropped to make room for a new one, since a delta
 * is progress that the reply supersedes; the reply is never dropped. A single delta larger than
 * the byte bound still waits, alone.
 */
const WAITING_DELTAS = 64;
const WAITING_DELTA_BYTES = 1024 * 1024;
const TOKEN = /^[A-Za-z0-9\-._~+/]+=*$/;
const UNRESERVED = /^[A-Za-z0-9\-._~]$/;
/** A protocol Name (common.schema.json#/$defs/Name). */
export const NAME = /^[A-Za-z0-9_][A-Za-z0-9_.-]{0,127}$/;

const STATUS: Readonly<Record<string, number>> = {
  invalid_message: 400,
  unsupported_version: 400,
  unsupported_op: 400,
  unsupported_action: 400,
  unsupported_capability: 400,
  unauthorized: 401,
  not_found: 404,
  conflict: 409,
  stale_revision: 409,
  request_not_pending: 409,
  already_resolved: 409,
  mismatched_reply: 409,
  cancelled: 409,
  lease_expired: 410,
  validation_failed: 422,
  isolation_unavailable: 422,
  deadline_exceeded: 504,
};
const ERROR_STATUSES = new Set([400, 401, 404, 409, 410, 422, 500, 504]);
const REPLY_DEFINITIONS: Readonly<Record<string, string>> = {
  start: "StartReply",
  events: "EventsReply",
  signal: "SignalReply",
  resolve: "ResolveReply",
  cancel: "CancelReply",
  resume: "ResumeReply",
  result: "ResultReply",
  artifact: "ArtifactReply",
};
const FINAL_EVENTS = new Set(["run.completed", "run.failed", "run.cancelled"]);

/** TLS settings of an https endpoint (node:https request options). */
export interface HttpTlsOptions {
  /** Certificates to trust instead of the default ones. */
  ca?: string | Buffer | (string | Buffer)[];
  /** A client certificate and its key. */
  cert?: string | Buffer;
  key?: string | Buffer;
  /** false turns certificate checks off; never do that outside a test. */
  rejectUnauthorized?: boolean;
  /** The server name to check the certificate against. */
  servername?: string;
}

/** Options of Client.connectHTTP. */
export interface HttpClientOptions {
  /** Names this program in the announcement of its remote worker. Default {"name": "reins-ts", "version": VERSION}. */
  host?: PeerInfo;
  /**
   * The capabilities announced for the remote worker that serves controllers. Absent means every
   * capability of version 1 narrowed to what every served controller that declares its
   * capabilities handles, as for Client.connect.
   */
  capabilities?: readonly string[];
  /**
   * Controllers, tools, models and policies served over the remote-worker lease protocol (section
   * 11.6) as the remote worker named worker. Policies are announced in a second announcement once
   * the runtime's answer to the first lists the worker capability policies (revision 1.4); a run
   * names one with workerPolicy(worker, name), since start does not rewrite a host policy.
   */
  controllers?: Readonly<Record<string, Controller | ControllerFunction>>;
  tools?: readonly Tool[];
  models?: Readonly<Record<string, ModelProvider | ModelFunction>>;
  policies?: Readonly<Record<string, Policy | PolicyFunction>>;
  /**
   * Context builders and observers (section 7.9, revision 1.4), served as context:<name> and
   * observer:<name>; they are announced, with the capabilities controllers declare and the chat
   * features models declare, in the second announcement once the runtime's answer lists the worker
   * capability provide.
   */
  contextBuilders?: Readonly<Record<string, ContextBuilder | ContextBuilderFunction>>;
  observers?: Readonly<Record<string, Observer | ObserverFunction>>;
  /**
   * Served items, by kind ({tools: ["note"]}), announced only once Client.provide names them
   * (which announces again over HTTP).
   */
  deferred?: Selection;
  /**
   * The remote worker name the served handlers are announced as: required when anything is
   * served, and the token's principal must be allowed to serve it (the runtime's
   * http.principals.<p>.workers). With a worker, connectHTTP announces it even when nothing is
   * served; hello is then the runtime's answer.
   */
  worker?: string;
  /** How many leased requests are handled at once. Default 16. */
  leases?: number;
  /** How long a request may take beyond the wait it asks for (wait_ms). Default 120 000. */
  requestTimeoutMs?: number;
  /** How long an event stream may be silent before it is taken to be dead and reconnected. Default 45 000. */
  streamIdleMs?: number;
  /** How long an event stream keeps trying to reconnect before it ends with a TransportError. Default 60 000. */
  reconnectTimeoutMs?: number;
  /** How long close waits for the handlers of leased requests after aborting them. Default 10 000. */
  shutdownTimeoutMs?: number;
  /** TLS settings of an https endpoint. */
  tls?: HttpTlsOptions;
  /** Receives the binding's diagnostics. It never receives the token. */
  log?: (message: string) => void;
  /** Bounds the announcement. */
  signal?: AbortSignal;
  /** The bounds of the events a subscription holds, as for Client.connect. */
  maxQueuedEvents?: number;
  maxQueuedBytes?: number;
}

/** The HTTP status of an error code (section 11.3). */
export function statusOf(code: string): number {
  return STATUS[code] ?? 500;
}

/**
 * Percent-encodes one path parameter (section 11.3): every byte outside A-Z a-z 0-9 - . _ ~ with
 * upper-case hex digits; a segment made only of dots is encoded completely, so that nothing
 * between the client and the server takes it for "." or "..".
 */
export function segment(value: string): string {
  const bytes = new TextEncoder().encode(value);
  const onlyDots = bytes.length > 0 && bytes.every((byte) => byte === 0x2e);
  let out = "";
  for (const byte of bytes) {
    const char = String.fromCharCode(byte);
    if (byte < 0x80 && UNRESERVED.test(char) && !(onlyDots && byte === 0x2e)) out += char;
    else out += "%" + byte.toString(16).toUpperCase().padStart(2, "0");
  }
  return out;
}

/** Checks a bearer token: 32 to 1024 characters of RFC 6750 b64token. The error never shows it. */
export function checkToken(token: unknown): string {
  if (typeof token !== "string" || token.length < 32 || token.length > 1024 || !TOKEN.test(token)) {
    throw new TypeError("reins: the token must be 32 to 1024 characters of RFC 6750 b64token (A-Z a-z 0-9 - . _ ~ + / and trailing =)");
  }
  return token;
}

function loopback(host: string): boolean {
  const name = host.startsWith("[") && host.endsWith("]") ? host.slice(1, -1) : host;
  if (name.toLowerCase() === "localhost") return true;
  const kind = isIP(name);
  if (kind === 4) return name.startsWith("127.");
  if (kind === 6) return name === "::1";
  return false;
}

function queryInteger(name: string, value: unknown): string {
  const number = value instanceof JsonNumber ? Number(value.text) : value;
  if (typeof number !== "number" || !Number.isSafeInteger(number) || number < 0) {
    throw new ReinsError("invalid_message", `${name}: ${String(value)} is not an integer from 0 to 2^53 - 1`, { data: { path: "/" + name } });
  }
  return String(number);
}

function encodeBody(value: unknown): Buffer {
  const data = Buffer.from(stringify(value), "utf8");
  if (data.length > MAX_BODY) {
    throw new ReinsError(
      "invalid_message",
      `the body needs ${data.length} bytes, more than the ${MAX_BODY} a request may hold; larger content travels as an artifact`,
      { data: { reason: "too_large", limit: MAX_BODY } },
    );
  }
  return data;
}

function header(headers: http.IncomingHttpHeaders, name: string): string {
  const value = headers[name];
  return Array.isArray(value) ? value.join(", ") : (value ?? "");
}

function mediaType(headers: http.IncomingHttpHeaders): { type: string; charset: string } {
  const parts = header(headers, "content-type").split(";").map((part) => part.trim());
  let charset = "utf-8";
  for (const part of parts.slice(1)) {
    const equals = part.indexOf("=");
    if (equals > 0 && part.slice(0, equals).trim().toLowerCase() === "charset") {
      charset = part.slice(equals + 1).trim().replace(/^"|"$/g, "").toLowerCase();
    }
  }
  return { type: (parts[0] ?? "").toLowerCase(), charset };
}

function isJSON(headers: http.IncomingHttpHeaders): boolean {
  const media = mediaType(headers);
  return media.type === "application/json" && media.charset === "utf-8";
}

/** What stands for the client's token wherever a server put it into an error. */
export const REDACTED = "[token]";

/** value with the token replaced in every string and member name. */
function redact(value: unknown, token: string): unknown {
  if (typeof value === "string") return value.replaceAll(token, REDACTED);
  if (Array.isArray(value)) return value.map((item) => redact(item, token));
  if (value !== null && typeof value === "object") {
    const out: Record<string, unknown> = {};
    for (const [name, member] of Object.entries(value)) setMember(out, name.replaceAll(token, REDACTED), redact(member, token));
    return out;
  }
  return value;
}

/** The Retry-After of an answer in milliseconds (at least one second), or undefined. */
export function retryAfter(headers: http.IncomingHttpHeaders): number | undefined {
  const seconds = delayValue(header(headers, "retry-after").trim());
  return seconds === undefined ? undefined : Math.max(1, seconds) * 1000;
}

/**
 * The number of a Retry-After header (seconds) or of a retry field (milliseconds): ASCII digits up
 * to 2^31 - 1, as for the Go binding. Anything else is not a value the protocol defines and is
 * ignored, so that no server can make a client wait without end.
 */
function delayValue(text: string): number | undefined {
  if (!/^[0-9]{1,10}$/.test(text)) return undefined;
  const value = Number(text);
  return value <= 2 ** 31 - 1 ? value : undefined;
}

/** Resolves after ms, or rejects with the signal's reason when it aborts first. Keeps the process alive. */
export function sleep(ms: number, signal?: AbortSignal): Promise<void> {
  return new Promise((resolve, reject) => {
    if (signal?.aborted) {
      reject(signal.reason);
      return;
    }
    const onAbort = () => {
      cancel();
      reject(signal!.reason);
    };
    const cancel = fireAt(
      Date.now() + Math.max(0, ms),
      () => {
        signal?.removeEventListener("abort", onAbort);
        resolve();
      },
      { keepAlive: true },
    );
    signal?.addEventListener("abort", onAbort, { once: true });
  });
}

/** An answer: its status, headers and whole body. */
export interface Answer {
  status: number;
  headers: http.IncomingHttpHeaders;
  body: Buffer;
  /**
   * When the status line and the headers arrived (Date.now()). A lease's expires_in_ms counts from
   * the response (section 11.6), so its time runs from then, not from when its body has been read
   * and checked.
   */
  received: number;
}

/** An open event stream. */
interface Stream {
  request: http.ClientRequest;
  response: http.IncomingMessage;
}

/** How a request is sent. */
export interface SendOptions {
  query?: [string, string][];
  /** A body to encode as JSON. */
  body?: unknown;
  /** A body that is JSON text already. */
  raw?: string;
  /** The wait the request asks for (wait_ms): it may take that much longer. */
  waitMs?: number;
  /** A waiting request is not sent before the Retry-After of an earlier answer. */
  waiting?: boolean;
  signal?: AbortSignal | undefined;
  /** How long each attempt may take, in ms. Default waitMs plus the request timeout. */
  timeoutMs?: number;
}

/** An HTTP endpoint of a runtime and the token of one principal. */
export class Endpoint {
  readonly url: string;
  readonly requestTimeoutMs: number;
  private readonly hostname: string;
  private readonly port: number;
  private readonly authority: string;
  private readonly prefix: string;
  private readonly secure: boolean;
  private readonly tls: HttpTlsOptions;
  /** The token, in a private field: no inspect, JSON or spread of the endpoint shows it. */
  readonly #token: string;
  private closed = false;
  /** Requests in flight, in a private field: their headers carry the token. */
  readonly #requests = new Set<http.ClientRequest>();
  /** A waiting request is not sent before this time (Retry-After of a principal at its limit). */
  private waitsNotBefore = 0;

  constructor(url: string, token: string, options: { requestTimeoutMs?: number | undefined; tls?: HttpTlsOptions | undefined } = {}) {
    let parsed: URL;
    try {
      parsed = new URL(url);
    } catch {
      throw new TypeError(`reins: the endpoint ${JSON.stringify(url)} is not a URL`);
    }
    if ((parsed.protocol !== "http:" && parsed.protocol !== "https:") || parsed.hostname === "") {
      throw new TypeError(`reins: the endpoint ${JSON.stringify(url)} is not an http or https URL with a host`);
    }
    if (parsed.username !== "" || parsed.password !== "" || parsed.search !== "" || parsed.hash !== "" || url.includes("?") || url.includes("#")) {
      throw new TypeError(`reins: the endpoint ${JSON.stringify(url)} must be scheme://host[:port][/path], without user information, query or fragment`);
    }
    if (parsed.protocol === "http:" && !loopback(parsed.hostname)) {
      throw new TypeError(
        `reins: the endpoint ${JSON.stringify(url)} is plain HTTP to a host that is not a loopback address; requests carry a bearer token and must use TLS (protocol section 11.1)`,
      );
    }
    this.url = url;
    this.secure = parsed.protocol === "https:";
    this.hostname = parsed.hostname.startsWith("[") ? parsed.hostname.slice(1, -1) : parsed.hostname;
    this.port = parsed.port === "" ? (this.secure ? 443 : 80) : Number(parsed.port);
    this.authority = parsed.host;
    this.prefix = parsed.pathname.replace(/\/+$/, "");
    this.tls = options.tls ?? {};
    this.#token = checkToken(token);
    this.requestTimeoutMs = options.requestTimeoutMs ?? 120_000;
  }

  /** Aborts every request in flight; later requests fail with a ClosedError. */
  close(): void {
    this.closed = true;
    for (const request of [...this.#requests]) request.destroy();
    this.#requests.clear();
  }

  get isClosed(): boolean {
    return this.closed;
  }

  private open(method: string, path: string, query: [string, string][], body: Buffer | undefined, accept: string, extra: Record<string, string>): http.ClientRequest {
    if (this.closed) throw new ClosedError("the connection to the runtime is closed: close was called");
    let target = this.prefix + path;
    if (query.length > 0) target += "?" + query.map(([name, value]) => `${name}=${value}`).join("&");
    const headers: http.OutgoingHttpHeaders = { Host: this.authority, Authorization: "Bearer " + this.#token, Accept: accept, ...extra };
    if (body !== undefined) {
      headers["Content-Type"] = "application/json";
      headers["Content-Length"] = body.length;
    }
    const options: https.RequestOptions = { host: this.hostname, port: this.port, method, path: target, headers, agent: false };
    const request = this.secure ? https.request({ ...options, ...this.tls }) : http.request(options);
    this.#requests.add(request);
    request.once("close", () => this.#requests.delete(request));
    request.end(body);
    return request;
  }

  private failure(what: string, error: unknown): Error {
    if (this.closed) return new ClosedError("the connection to the runtime is closed: close was called");
    if (error instanceof TransportError || error instanceof ClosedError) return error;
    return new TransportError(`${what}: ${error instanceof Error ? error.message : String(error)}`, { cause: error });
  }

  /** One request and its whole answer, bounded by timeoutMs (default waitMs + requestTimeoutMs) and by the signal. */
  exchange(
    method: string,
    path: string,
    query: [string, string][],
    body: Buffer | undefined,
    waitMs: number,
    signal?: AbortSignal,
    timeoutMs?: number,
  ): Promise<Answer> {
    const what = `${method} ${path}`;
    if (signal?.aborted) return Promise.reject(signal.reason);
    let request: http.ClientRequest;
    try {
      request = this.open(method, path, query, body, "application/json", {});
    } catch (error) {
      return Promise.reject(error);
    }
    const limit = timeoutMs ?? waitMs + this.requestTimeoutMs;
    return new Promise<Answer>((resolve, reject) => {
      let done = false;
      const finish = (outcome: { answer: Answer } | { error: unknown }) => {
        if (done) return;
        done = true;
        cancelTimer();
        signal?.removeEventListener("abort", onAbort);
        if ("error" in outcome) {
          request.destroy();
          reject(outcome.error);
        } else {
          resolve(outcome.answer);
        }
      };
      const onAbort = () => finish({ error: signal!.reason });
      const cancelTimer = fireAt(Date.now() + limit, () => finish({ error: new TransportError(`${what}: no answer within ${limit} ms`) }));
      signal?.addEventListener("abort", onAbort, { once: true });
      const failed = (error: Error) => finish({ error: this.failure(what, error) });
      request.on("error", failed);
      request.on("response", (response) => {
        const received = Date.now();
        const chunks: Buffer[] = [];
        let size = 0;
        let ended = false;
        response.on("data", (chunk: Buffer) => {
          size += chunk.length;
          if (size > MAX_BODY) {
            finish({ error: new TransportError(`${what}: the answer is longer than ${MAX_BODY} bytes`) });
            return;
          }
          chunks.push(chunk);
        });
        response.on("end", () => {
          ended = true;
          finish({ answer: { status: response.statusCode ?? 0, headers: response.headers, body: Buffer.concat(chunks), received } });
        });
        response.on("error", failed);
        response.on("close", () => {
          if (!ended) failed(new Error("the connection closed before the end of the answer"));
        });
      });
    });
  }

  /**
   * Sends a request and classifies its answer: a 2xx answer is returned, an error status with its
   * ErrorBody throws the protocol's ReinsError, anything else a TransportError. A request refused
   * before it ran (500 internal, too_many_requests) is sent again after its Retry-After, at most
   * five times; a Retry-After longer than the request timeout is not waited for, and the refusal is
   * thrown (section 11.7 forbids sending the request sooner).
   */
  async send(method: string, path: string, options: SendOptions = {}): Promise<Answer> {
    const encoded = options.raw !== undefined ? Buffer.from(options.raw, "utf8") : options.body === undefined ? undefined : encodeBody(options.body);
    const what = `${method} ${path}`;
    for (let attempt = 0; ; attempt++) {
      if (options.waiting === true) {
        const delay = this.waitsNotBefore - Date.now();
        if (delay > 0) await sleep(delay, options.signal);
      }
      const answer = await this.exchange(method, path, options.query ?? [], encoded, options.waitMs ?? 0, options.signal, options.timeoutMs);
      const retry = retryAfter(answer.headers);
      if (options.waiting === true && retry !== undefined) this.waitsNotBefore = Math.max(this.waitsNotBefore, Date.now() + retry);
      try {
        this.classify(what, answer);
      } catch (error) {
        if (
          attempt < 5 &&
          error instanceof ReinsError &&
          !(error instanceof TransportError) &&
          error.code === "internal" &&
          error.retryable === true &&
          error.data?.["reason"] === "too_many_requests" &&
          (retry ?? 1000) <= this.requestTimeoutMs
        ) {
          await sleep(retry ?? 1000, options.signal);
          continue;
        }
        throw error;
      }
      return answer;
    }
  }

  /** Checks an answer (section 11.3); throws the protocol's error or a TransportError. */
  classify(what: string, answer: Answer): void {
    if (answer.status === 204) {
      if (answer.body.length > 0) throw new TransportError(`${what}: a 204 answer with a body`);
      return;
    }
    if (answer.status === 200) return;
    if (ERROR_STATUSES.has(answer.status)) {
      if (!isJSON(answer.headers)) throw new TransportError(`${what}: HTTP ${answer.status} without a protocol body`);
      const error = this.errorBody(what, answer.body);
      if (statusOf(error.code) !== answer.status) {
        throw new TransportError(`${what}: HTTP ${answer.status} carries the code ${error.code}, whose status is ${statusOf(error.code)}`);
      }
      throw error;
    }
    throw new TransportError(`${what}: HTTP ${answer.status} is not an answer of the protocol`);
  }

  private errorBody(what: string, body: Buffer): ReinsError {
    let parsed;
    try {
      parsed = parseTree(body);
    } catch (error) {
      throw new TransportError(`${what}: the error body is not JSON: ${(error as Error).message}`);
    }
    const problem = validator().validate(def("common.schema.json", "ErrorBody"), parsed.value);
    if (problem !== undefined) throw new TransportError(`${what}: the error body does not validate: ${problem.message}`);
    // A server or a proxy that echoes the request must not put the token into an error of the client.
    return ReinsError.fromObject(redact(toPlain((parsed.value as TreeObject)["error"]!), this.#token) as unknown as ErrorObject);
  }

  /**
   * The body of a 200 answer, validated against a definition: a host reply definition (the body
   * in a reply envelope, as on a pipe, when envelope is true) or a definition of the body itself.
   * surrogate is the path of a string spelled with an unpaired surrogate escape.
   */
  decode(what: string, answer: Answer, definition: string, envelope: boolean): { value: Tree; surrogate: string | undefined } {
    if (!isJSON(answer.headers)) throw new TransportError(`${what}: a 200 answer of type ${JSON.stringify(header(answer.headers, "content-type"))}`);
    let parsed;
    try {
      parsed = parseTree(answer.body);
    } catch (error) {
      throw new ReinsError("invalid_message", `the answer to ${what} is not JSON: ${(error as Error).message}`);
    }
    let checked: Tree = parsed.value;
    if (envelope) {
      const wrapped: TreeObject = Object.create(null);
      wrapped["v"] = new JsonNumber("1");
      wrapped["id"] = "http";
      wrapped["result"] = parsed.value;
      checked = wrapped;
    }
    const problem = validator().validate(definition, checked);
    if (problem !== undefined) throw invalid(problem, `the answer to ${what} does not validate: `);
    return parsed;
  }

  /** decode, refusing a string with an unpaired surrogate escape. */
  result(what: string, answer: Answer, definition: string, envelope: boolean): Tree {
    const { value, surrogate } = this.decode(what, answer, definition, envelope);
    if (surrogate !== undefined) throw surrogateError(surrogate);
    return value;
  }

  /** Opens an event stream: the response of a 200 text/event-stream answer; throws otherwise. */
  stream(path: string, query: [string, string][], lastEventId: number | undefined, signal?: AbortSignal): Promise<Stream> {
    const what = `GET ${path} (event stream)`;
    if (signal?.aborted) return Promise.reject(signal.reason);
    let request: http.ClientRequest;
    try {
      request = this.open("GET", path, query, undefined, "text/event-stream", lastEventId === undefined ? {} : { "Last-Event-ID": String(lastEventId) });
    } catch (error) {
      return Promise.reject(error);
    }
    return new Promise<Stream>((resolve, reject) => {
      let done = false;
      const finish = (outcome: { stream: Stream } | { error: unknown }) => {
        if (done) return;
        done = true;
        cancelTimer();
        signal?.removeEventListener("abort", onAbort);
        if ("error" in outcome) {
          request.destroy();
          reject(outcome.error);
        } else {
          resolve(outcome.stream);
        }
      };
      const onAbort = () => finish({ error: signal!.reason });
      const cancelTimer = fireAt(Date.now() + this.requestTimeoutMs, () =>
        finish({ error: new TransportError(`${what}: no answer within ${this.requestTimeoutMs} ms`) }),
      );
      signal?.addEventListener("abort", onAbort, { once: true });
      const failed = (error: Error) => finish({ error: this.failure(what, error) });
      request.on("error", failed);
      request.on("response", (response) => {
        const received = Date.now();
        if (response.statusCode === 200 && mediaType(response.headers).type === "text/event-stream") {
          response.on("error", () => undefined);
          finish({ stream: { request, response } });
          return;
        }
        const chunks: Buffer[] = [];
        let size = 0;
        let ended = false;
        response.on("data", (chunk: Buffer) => {
          size += chunk.length;
          if (size > MAX_BODY) {
            finish({ error: new TransportError(`${what}: the answer is longer than ${MAX_BODY} bytes`) });
            return;
          }
          chunks.push(chunk);
        });
        response.on("end", () => {
          ended = true;
          const answer = { status: response.statusCode ?? 0, headers: response.headers, body: Buffer.concat(chunks), received };
          try {
            this.classify(what, answer);
          } catch (error) {
            finish({ error });
            return;
          }
          finish({ error: new TransportError(`${what}: HTTP ${answer.status} of type ${JSON.stringify(header(answer.headers, "content-type"))} is not an event stream`) });
        });
        response.on("error", failed);
        response.on("close", () => {
          if (!ended) failed(new Error("the connection closed before the end of the answer"));
        });
      });
    });
  }
}

/** The HTTP request of a host operation (section 11.4). */
export function hostRequest(
  op: string,
  params: Readonly<Record<string, unknown>>,
): { method: string; path: string; query: [string, string][]; body: Record<string, unknown> | undefined; waitMs: number } {
  const rest: Record<string, unknown> = { ...params };
  const run = rest["run"];
  delete rest["run"];
  const runPath = "/v1/runs/" + segment(typeof run === "string" ? run : String(run ?? ""));
  if (op === "start") return { method: "POST", path: "/v1/runs", query: [], body: { ...params }, waitMs: 0 };
  if (op === "events" || op === "result" || op === "artifact") {
    let path = runPath + (op === "events" ? "/events" : "/result");
    if (op === "artifact") {
      path = runPath + "/artifacts/" + segment(String(rest["ref"] ?? ""));
      delete rest["ref"];
    }
    const query: [string, string][] = [];
    let waitMs = 0;
    for (const name of ["after", "limit", "wait_ms", "offset"]) {
      if (!Object.hasOwn(rest, name)) continue;
      const value = rest[name];
      delete rest[name];
      query.push([name, queryInteger(name, value)]);
      if (name === "wait_ms") waitMs = Number(value);
    }
    const left = Object.keys(rest);
    if (left.length > 0) throw new TypeError(`reins: the members ${JSON.stringify(left.sort())} of ${op} have no place in its HTTP request`);
    return { method: "GET", path, query, body: undefined, waitMs };
  }
  if (op === "resolve") {
    const request = String(rest["request"] ?? "");
    delete rest["request"];
    return { method: "POST", path: runPath + "/requests/" + segment(request) + "/resolve", query: [], body: rest, waitMs: 0 };
  }
  if (op === "signal" || op === "cancel" || op === "resume") return { method: "POST", path: `${runPath}/${op}`, query: [], body: rest, waitMs: 0 };
  throw new ReinsError("unsupported_op", `the operation ${op} has no HTTP request`, { data: { op } });
}

function copyObject(object: TreeObject): TreeObject {
  const copy: TreeObject = Object.create(null);
  for (const key of Object.keys(object)) copy[key] = object[key]!;
  return copy;
}

/** How many ended event streams a client remembers, as many as the reference runtime does on a pipe. */
const MAX_ENDED_STREAMS = 4096;

/**
 * The host side of an HTTP endpoint: what Client does over HTTP instead of writing lines. Host
 * operations are requests; a subscription is an event stream (Follow); unsubscribe is local.
 */
export class HttpHost {
  readonly endpoint: Endpoint;
  readonly reconnectTimeoutMs: number;
  readonly streamIdleMs: number;
  readonly served: Served;
  private readonly logSink: (message: string) => void;
  private failure: Error | undefined;
  private readonly streams = new Map<string, Follow>();
  /**
   * The IDs of the last MAX_ENDED_STREAMS event streams that ended or were unsubscribed, oldest
   * first: unsubscribing one succeeds, as the runtime answers on a pipe (section 8.5).
   */
  private readonly ended = new Set<string>();
  private nextSub = 0;
  leaser: Leaser | undefined;
  worker = "";
  serving = false;

  constructor(endpoint: Endpoint, served: Served, options: { log: (message: string) => void; streamIdleMs: number; reconnectTimeoutMs: number }) {
    this.endpoint = endpoint;
    this.served = served;
    this.logSink = options.log;
    this.streamIdleMs = options.streamIdleMs;
    this.reconnectTimeoutMs = options.reconnectTimeoutMs;
  }

  log(message: string): void {
    try {
      this.logSink(message);
    } catch {
      // a failing log sink is ignored
    }
  }

  /** A host operation (op and params as on a pipe); sub is the subscription of subscribe. */
  async call(op: string, params: unknown, options: { signal?: AbortSignal | undefined }, sub?: Subscription): Promise<Tree> {
    if (this.failure !== undefined) throw this.failure;
    const members = params as Record<string, unknown>;
    if (op === "subscribe") return this.subscribe(members, sub!, options.signal);
    if (op === "unsubscribe") {
      const id = String(members["sub"]);
      const follow = this.streams.get(id);
      if (follow === undefined) {
        if (this.ended.has(id)) return Object.create(null) as TreeObject;
        throw new ReinsError("not_found", `no subscription ${JSON.stringify(id)} is open on this client`, { data: { sub: id } });
      }
      this.streams.delete(id);
      this.rememberEnded(id);
      follow.stop();
      return Object.create(null) as TreeObject;
    }
    if (op === "hello") throw new ReinsError("unsupported_op", "there is no hello for hosts over HTTP (protocol section 11.1)", { data: { op: "hello" } });
    const request = hostRequest(op, members);
    let body = request.body;
    if (op === "start" && this.serving && body !== undefined) body = this.rewriteStart(body);
    let answer: Answer;
    try {
      answer = await this.endpoint.send(request.method, request.path, {
        query: request.query,
        body,
        waitMs: request.waitMs,
        waiting: request.waitMs > 0,
        signal: options.signal,
      });
    } catch (error) {
      if (error instanceof ClosedError && this.failure !== undefined) throw this.failure;
      throw error;
    }
    const what = `${request.method} ${request.path}`;
    if (answer.status !== 200) throw new TransportError(`${what}: HTTP ${answer.status} is not an answer of ${op}`);
    return this.endpoint.result(what, answer, def("host.schema.json", REPLY_DEFINITIONS[op]!), true);
  }

  /**
   * A controller of kind host that this client serves becomes the remote worker's, and workers
   * names the remote worker (section 11.6). A policy of kind host is sent as it is, and the
   * runtime refuses it (section 11.4): a run names a policy the remote worker serves as
   * workerPolicy(worker, name) itself.
   */
  private rewriteStart(body: Record<string, unknown>): Record<string, unknown> {
    const config = body["config"];
    if (!isTreeObject(config)) return body;
    const copy = copyObject(config);
    const controller = config["controller"];
    if (
      isTreeObject(controller) &&
      controller["kind"] === "host" &&
      typeof controller["name"] === "string" &&
      this.served.controllers.has(controller["name"])
    ) {
      const rewritten = copyObject(controller);
      rewritten["kind"] = "worker";
      rewritten["worker"] = this.worker;
      copy["controller"] = rewritten;
    }
    const workers: TreeObject = isTreeObject(config["workers"]) ? copyObject(config["workers"]) : Object.create(null);
    if (!Object.hasOwn(workers, this.worker)) {
      const remote: TreeObject = Object.create(null);
      remote["kind"] = "remote";
      workers[this.worker] = remote;
    }
    copy["workers"] = workers;
    return { ...body, config: copy };
  }

  private async subscribe(params: Record<string, unknown>, subscription: Subscription, signal: AbortSignal | undefined): Promise<Tree> {
    const run = String(params["run"] ?? "");
    const after = Number(queryInteger("after", params["after"] ?? 0));
    const follow = new Follow(this, subscription, run, after);
    await follow.openFirst(signal);
    if (this.failure !== undefined) {
      follow.stop();
      throw this.failure;
    }
    const id = `sse-${++this.nextSub}`;
    follow.id = id;
    this.streams.set(id, follow);
    subscription.start(id);
    follow.begin();
    const result: TreeObject = Object.create(null);
    result["sub"] = id;
    return result;
  }

  /** The subscription no longer wants events (it overflowed or closed): its stream ends. */
  forget(sub: string, subscription: Subscription): void {
    const follow = this.streams.get(sub);
    if (follow !== undefined && follow.subscription === subscription) {
      this.streams.delete(sub);
      this.rememberEnded(sub);
      follow.stop();
    }
  }

  /** @internal A stream that ended on its own. */
  drop(follow: Follow): void {
    if (follow.id !== undefined && this.streams.get(follow.id) === follow) {
      this.streams.delete(follow.id);
      this.rememberEnded(follow.id);
    }
  }

  /** An event stream of this client is over: unsubscribing it succeeds from now on. */
  private rememberEnded(id: string): void {
    if (this.ended.has(id)) return;
    if (this.ended.size >= MAX_ENDED_STREAMS) {
      const oldest = this.ended.values().next();
      if (oldest.done !== true) this.ended.delete(oldest.value);
    }
    this.ended.add(id);
  }

  /** Ends every subscription with cause and aborts every request in flight. */
  fail(cause: Error): void {
    if (this.failure !== undefined) return;
    this.failure = cause;
    const streams = [...this.streams.values()];
    this.streams.clear();
    for (const follow of streams) {
      follow.stop();
      follow.subscription.finish(cause, false);
    }
    this.endpoint.close();
  }

  /** Stops the leases of what the client serves; whether every handler returned within limit ms. */
  async shutdown(limit: number): Promise<boolean> {
    return this.leaser === undefined ? true : this.leaser.stop(limit);
  }
}

interface ReadOutcome {
  retry?: number;
  done?: boolean;
  error?: Error;
  received?: boolean;
  clean?: boolean;
}

/**
 * A subscription over HTTP: an event stream (section 11.5) reconnected with Last-Event-ID until
 * the run's final event, unsubscribe or a failure. Durable events arrive at least once across
 * reconnections; those at or before the last seq are dropped.
 */
class Follow {
  readonly host: HttpHost;
  readonly subscription: Subscription;
  readonly run: string;
  id: string | undefined;
  private last: number;
  private stopped = false;
  private readonly abort = new AbortController();
  /** Open streams, in private fields: their requests' headers carry the token. */
  #first: Stream | undefined;
  #current: Stream | undefined;

  constructor(host: HttpHost, subscription: Subscription, run: string, after: number) {
    this.host = host;
    this.subscription = subscription;
    this.run = run;
    this.last = after;
  }

  private get path(): string {
    return `/v1/runs/${segment(this.run)}/events`;
  }

  async openFirst(signal: AbortSignal | undefined): Promise<void> {
    this.#first = await this.host.endpoint.stream(this.path, [["after", String(this.last)]], undefined, signal);
  }

  begin(): void {
    void this.follow();
  }

  stop(): void {
    if (this.stopped) return;
    this.stopped = true;
    this.abort.abort(new DOMException("the subscription stopped", "AbortError"));
    this.#first?.request.destroy();
    this.#current?.request.destroy();
  }

  private async follow(): Promise<void> {
    const endpoint = this.host.endpoint;
    let delay = 1000;
    let failingSince: number | undefined;
    let next = this.#first;
    this.#first = undefined;
    try {
      while (!this.stopped && next !== undefined) {
        this.#current = next;
        const outcome = await this.read(next);
        next.request.destroy();
        this.#current = undefined;
        if (outcome.retry !== undefined) delay = outcome.retry;
        if (outcome.done === true || this.stopped) return;
        if (outcome.error !== undefined) {
          this.subscription.finish(outcome.error, false);
          return;
        }
        if (outcome.received === true) failingSince = undefined;
        if (outcome.clean === true && outcome.received !== true && (await this.ended())) {
          this.subscription.finish(undefined, true);
          return;
        }
        next = undefined;
        while (next === undefined) {
          failingSince ??= Date.now();
          await sleep(delay, this.abort.signal);
          try {
            next = await endpoint.stream(this.path, [], this.last, this.abort.signal);
          } catch (error) {
            if (this.stopped) return;
            if (error instanceof TransportError) {
              if (Date.now() - failingSince > this.host.reconnectTimeoutMs) {
                this.subscription.finish(new TransportError(`the event stream of ${this.run} could not be reconnected: ${error.message}`), false);
                return;
              }
              this.host.log(`reins: reconnecting the event stream of ${this.run} failed: ${error.message}`);
              continue;
            }
            if (!(error instanceof ClosedError)) this.subscription.finish(error as Error, false);
            return;
          }
        }
      }
    } catch {
      // stopped while it waited to reconnect
    } finally {
      this.#current?.request.destroy();
      this.host.drop(this);
    }
  }

  /** Whether the run ended with no durable event after the last one: the stream that closed at once was its end. */
  private async ended(): Promise<boolean> {
    try {
      const page = (await this.host.call("events", { run: this.run, after: this.last, limit: 1 }, { signal: this.abort.signal })) as TreeObject;
      return page["done"] === true && Array.isArray(page["events"]) && page["events"].length === 0;
    } catch {
      return false;
    }
  }

  private read(stream: Stream): Promise<ReadOutcome> {
    const response = stream.response;
    return new Promise((resolve) => {
      const outcome: ReadOutcome = {};
      const retry = retryAfter(response.headers);
      if (retry !== undefined) outcome.retry = retry;
      const decoder = new TextDecoder("utf-8");
      let buffer = "";
      let eventId: string | undefined;
      let eventType = "";
      let data: string[] = [];
      let dataSize = 0;
      const tooLong = new ReinsError("invalid_message", `an event of the stream of ${this.run} is longer than ${MAX_BODY} bytes`);
      let settled = false;
      let cancelIdle = () => {};
      const settle = () => {
        if (settled) return;
        settled = true;
        cancelIdle();
        resolve(outcome);
      };
      const arm = () => {
        cancelIdle();
        cancelIdle = fireAt(Date.now() + this.host.streamIdleMs, settle);
      };
      arm();
      response.on("data", (chunk: Buffer) => {
        if (settled) return;
        arm();
        buffer += decoder.decode(chunk, { stream: true });
        for (;;) {
          const lf = buffer.indexOf("\n");
          if (lf < 0) break;
          let line = buffer.slice(0, lf);
          buffer = buffer.slice(lf + 1);
          if (line.endsWith("\r")) line = line.slice(0, -1);
          if (line === "") {
            if (data.length > 0) {
              outcome.received = true;
              const dispatched = this.dispatch(eventId, eventType, data.join("\n"));
              if (dispatched.done === true || dispatched.error !== undefined) {
                if (dispatched.done === true) outcome.done = true;
                if (dispatched.error !== undefined) outcome.error = dispatched.error;
                settle();
                return;
              }
            }
            eventId = undefined;
            eventType = "";
            data = [];
            dataSize = 0;
            continue;
          }
          if (line.startsWith(":")) continue;
          const colon = line.indexOf(":");
          const field = colon < 0 ? line : line.slice(0, colon);
          let value = colon < 0 ? "" : line.slice(colon + 1);
          if (value.startsWith(" ")) value = value.slice(1);
          if (field === "id") eventId = value;
          else if (field === "event") eventType = value;
          else if (field === "data") {
            // One event is one line of JSON (section 11.5): data lines that add up to more than a
            // message may hold are not buffered without bound.
            dataSize += Buffer.byteLength(value, "utf8") + 1;
            if (dataSize > MAX_BODY + 1) {
              outcome.error = tooLong;
              settle();
              return;
            }
            data.push(value);
          }
          else if (field === "retry" && delayValue(value) !== undefined) outcome.retry = delayValue(value);
        }
        if (buffer.length > MAX_BODY + "data: \r".length) {
          outcome.error = tooLong;
          settle();
        }
      });
      response.on("end", () => {
        outcome.clean = true;
        settle();
      });
      response.on("error", settle);
      response.on("close", settle);
    });
  }

  private dispatch(eventId: string | undefined, eventType: string, data: string): { done?: boolean; error?: Error } {
    const bad = (text: string) => new ReinsError("invalid_message", `an event of the stream of ${this.run} ${text}`);
    let message: TreeObject;
    let surrogate: string | undefined;
    try {
      ({ message, surrogate } = parseMessage(data));
    } catch (error) {
      return { error: bad(`is not a JSON object: ${(error as Error).message}`) };
    }
    const notification: TreeObject = Object.create(null);
    notification["v"] = new JsonNumber("1");
    notification["op"] = "event";
    notification["sub"] = "sse";
    notification["event"] = message;
    const problem = validator().validate(def("host.schema.json", "EventNotification"), notification);
    if (problem !== undefined) return { error: invalid(problem, `an event of the stream of ${this.run} does not validate: `) };
    if (surrogate !== undefined) return { error: surrogateError(surrogate) };
    const type = message["type"] as string;
    if (type !== eventType) return { error: bad(`has the type ${JSON.stringify(type)} but the message names ${JSON.stringify(eventType)}`) };
    if (message["run"] !== this.run) return { error: bad(`belongs to the run ${JSON.stringify(message["run"])}`) };
    const size = Buffer.byteLength(data, "utf8");
    const event = toPlain(message) as unknown as ReinsEvent;
    if (message["ephemeral"] === true) {
      if (eventId !== undefined) return { error: bad(`is ephemeral but carries the id ${JSON.stringify(eventId)}`) };
      this.subscription.push(event, size);
      return {};
    }
    const seqText = (message["seq"] as JsonNumber).text;
    if (eventId !== seqText) return { error: bad(`has seq ${seqText} but the message id ${JSON.stringify(eventId ?? null)}`) };
    const seq = Number(seqText);
    if (seq <= this.last) return {}; // delivered at least once across reconnections (section 11.5)
    if (seq !== this.last + 1) {
      // Durable events have no gaps (section 8.13): one was lost on the way.
      return { error: bad(`has seq ${seq}, but the last durable event delivered has seq ${this.last}: the stream skipped durable events`) };
    }
    this.last = seq;
    this.subscription.push(event, size);
    // The consumer fell behind: the subscription forgot this stream and opens another after the
    // last event it holds once the consumer caught up.
    if (this.stopped) return { done: true };
    if (FINAL_EVENTS.has(type)) {
      this.subscription.finish(undefined, true);
      return { done: true };
    }
    return {};
  }
}

/**
 * A lease this worker holds. The Responder handles its request under the lease ID, which is
 * unique where request IDs are not (call IDs are unique within a run only); what is posted to the
 * lease carries the request's own id.
 */
interface Held {
  lease: string;
  request: string;
  run: string;
  expires: number;
  replied: boolean;
  ended: boolean;
  /**
   * What waits to be posted, in the order the handler wrote it: deltas only, and the reply last;
   * bounded by WAITING_DELTAS and WAITING_DELTA_BYTES (see Leaser.route).
   */
  queue: { body: string; delta: boolean; size: number }[];
  /** The bytes of the deltas in queue. */
  deltaBytes: number;
  /** Whether a drain posts what is queued. */
  posting: boolean;
  /** Deltas were dropped since the last one the runtime took (logged once). */
  dropping: boolean;
  abort: AbortController;
}

/**
 * The announcement of a remote worker (section 11.6): what it serves and `capabilities` with the
 * worker capability durable_leases (revision 1.4), which the Leaser always honours: it keeps a
 * lease's work through a transport failure and sends the step again until the lease would have
 * expired, so a runtime that restarts restores the lease and takes the reply. With served
 * policies it also lists the worker capability policies; provides.policies is announced only
 * with `policies`, in the second announcement, once the runtime's answer to the first lists it.
 * A worker lists provide when something it serves needs it (a controller that declares its
 * capabilities, a model that declares chat features, a context builder or an observer), which
 * provides carries only with `extended` (the second announcement), and artifacts when it serves a
 * tool or a controller (the lease steps artifact_put and artifact_read). Host capabilities are
 * never listed.
 */
export function announcement(
  served: Served,
  name: string,
  version: string,
  capabilities: readonly string[],
  policies = false,
  extended = false,
): Record<string, unknown> {
  const provides = servedProvides(served, policies, extended);
  const leftOut = [DURABLE_LEASES, POLICIES, PROVIDE, ARTIFACTS, REMOTE_WORKERS, WORKER_POLICIES];
  const listed = capabilities.filter((capability) => !leftOut.includes(capability));
  listed.push(DURABLE_LEASES);
  if (served.policies.size > 0) listed.push(POLICIES);
  if (needsProvide(served)) listed.push(PROVIDE);
  if (served.tools.size > 0 || served.controllers.size > 0) listed.push(ARTIFACTS);
  return { protocol: { min: 1, max: 1 }, worker: { name, version }, capabilities: listed, provides };
}

/** Whether an error's data.path points into a member of an announcement that needs the worker capability provide. */
function provideMember(path: unknown): boolean {
  return typeof path === "string" && /(^|\/)provides\/(controllers\/\d+\/capabilities|models\/\d+\/features|context_builders|observers)(\/|$)/.test(path);
}

/** What a remote worker announces itself as. */
export interface WorkerPeer {
  name: string;
  version: string;
  capabilities: readonly string[];
}

/**
 * Serves handlers as the remote worker `worker`: announces them, leases their requests one long
 * poll at a time while fewer than `leases` are held, and hands each request to a Responder that
 * runs the same handler code as on a pipe. Deltas and the reply go to the request's lease; a
 * renewal at half the lease time keeps it, and one that fails (the request was cancelled, its
 * deadline passed) aborts the handler as a cancel notification would.
 */
export class Leaser {
  readonly endpoint: Endpoint;
  readonly worker: string;
  readonly path: string;
  onAnnounce: ((result: TreeObject) => void) | undefined;
  /** The last announcement the runtime took. */
  announced: Record<string, unknown> | undefined;
  private readonly served: Served;
  private readonly peer: WorkerPeer;
  /** Announcements one at a time (announce, update and the lease loop's announce again). */
  private announcing: Promise<unknown> = Promise.resolve();
  private readonly logSink: (message: string) => void;
  private readonly responder: Responder;
  /** By lease ID. */
  private readonly held = new Map<string, Held>();
  /** By run and request ID. */
  private readonly requests = new Map<string, Held>();
  private slots: number;
  private readonly waiting: (() => void)[] = [];
  private readonly loop = new AbortController();
  private stopping = false;
  private running: Promise<void> | undefined;

  constructor(endpoint: Endpoint, served: Served, worker: string, peer: WorkerPeer, log: (message: string) => void, leases: number) {
    if (!Number.isSafeInteger(leases) || leases < 1) throw new TypeError("reins: leases must be a positive integer");
    this.endpoint = endpoint;
    this.worker = worker;
    this.path = "/v1/workers/" + segment(worker);
    this.served = served;
    this.peer = { name: peer.name, version: peer.version, capabilities: [...peer.capabilities] };
    this.logSink = log;
    this.slots = leases;
    this.responder = new Responder(served, { write: (line) => this.route(line), closed: () => this.stopping, log: (message) => this.say(message) }, "worker");
    this.responder.callArtifacts = (lease, message, create) => this.leaseArtifacts(lease, message, create);
  }

  private body(policies: boolean, extended: boolean): Record<string, unknown> {
    return announcement(this.served, this.peer.name, this.peer.version, this.peer.capabilities, policies, extended);
  }

  private say(message: string): void {
    try {
      this.logSink(message);
    } catch {
      // a failing log sink is ignored
    }
  }

  /**
   * Announces the worker; returns the runtime's answer (HostHelloResult). With served policies
   * the first announcement goes without provides.policies; once the answer lists the worker
   * capability policies a second one provides them (section 11.6), and only then are policy
   * queries answered. The same second announcement carries what needs the worker capability
   * provide (controllers' capabilities, models' chat features, context builders and observers)
   * once the answer lists it; a runtime that refuses those members (invalid_message pointing into
   * one) gets the announcement without them.
   */
  announce(signal?: AbortSignal): Promise<TreeObject> {
    const run = this.announcing.then(
      () => this.announceNow(signal),
      () => this.announceNow(signal),
    );
    this.announcing = run.catch(() => undefined);
    return run;
  }

  private async announceNow(signal: AbortSignal | undefined): Promise<TreeObject> {
    this.responder.policiesListed = false;
    let body = this.body(false, false);
    let result = await this.announceOnce(body, signal);
    const listed = Array.isArray(result["capabilities"]) ? result["capabilities"] : [];
    const policies = this.served.policies.size > 0 && listed.includes(POLICIES);
    const extended = needsProvide(this.served) && listed.includes(PROVIDE);
    if (policies || extended) {
      body = this.body(policies, extended);
      try {
        result = await this.announceOnce(body, signal);
      } catch (error) {
        if (
          !extended ||
          !(error instanceof ReinsError) ||
          error instanceof TransportError ||
          error.code !== "invalid_message" ||
          !provideMember(error.data?.["path"])
        ) {
          throw error;
        }
        this.say(`reins: the runtime refused the provide members of the remote worker ${this.worker} (${error.message}); it is announced without them`);
        body = this.body(policies, false);
        result = await this.announceOnce(body, signal);
      }
    }
    this.responder.policiesListed = policies;
    this.announced = body;
    this.onAnnounce?.(result);
    return result;
  }

  /**
   * Changes what the worker announces (section 11.6, revision 1.4: over HTTP a remote worker
   * announces again instead of provide): the served items that provision names are announced
   * again, the names of withdrawal no longer. The handlers of what provision names must be served
   * (a name that is not is not_found); its items' other members are ignored, the handlers' own
   * are announced. Returns the names the worker announces afterwards, per kind.
   */
  async update(provision?: Provision, withdrawal?: Withdrawal, signal?: AbortSignal): Promise<ProvidedNames> {
    const named = selectionOf(provision);
    for (const [kind, names] of Object.entries(named) as [Kind, string[]][]) {
      for (const name of names) {
        if (!servedOf(this.served, kind).has(name)) {
          throw new ReinsError("not_found", `the remote worker serves no ${kind} item ${JSON.stringify(name)}`, { data: { kind, name } });
        }
      }
    }
    release(this.served, named);
    withhold(this.served, withdrawal);
    try {
      await this.announce(signal);
    } catch (error) {
      withhold(this.served, named); // the runtime may not know them: an agent that needs them announces them again
      throw error;
    }
    const provides = (this.announced?.["provides"] ?? {}) as Record<string, { name: string }[] | undefined>;
    const names = {} as ProvidedNames;
    for (const kind of KINDS) names[kind] = (provides[kind] ?? []).map((item) => item.name).sort();
    return names;
  }

  /**
   * The artifacts of a leased request: the lease steps artifact_put and artifact_read of its
   * lease (section 11.6), whose ID the Responder gets as the request's id.
   */
  private leaseArtifacts(lease: string, message: TreeObject, create: boolean): CallArtifacts {
    const run = typeof message["run"] === "string" ? message["run"] : "";
    const steps = `${this.path}/leases/${segment(lease)}/artifacts`;
    const signal = () => this.held.get(lease)?.abort.signal;
    return new CallArtifacts(
      lease,
      run,
      create,
      async (put) => {
        const answer = await this.endpoint.send("POST", steps, { body: put, signal: signal() });
        return toPlain(this.endpoint.result(`POST ${steps}`, answer, def("common.schema.json", "ArtifactRef"), false));
      },
      async (params) => {
        const query: [string, string][] = [];
        if (params.offset !== undefined) query.push(["offset", queryInteger("offset", params.offset)]);
        if (params.limit !== undefined) query.push(["limit", queryInteger("limit", params.limit)]);
        if (params.run !== undefined) query.push(["run", segment(params.run)]);
        const path = `${steps}/${segment(params.ref)}`;
        const answer = await this.endpoint.send("GET", path, { query, signal: signal() });
        return toPlain(this.endpoint.result(`GET ${path}`, answer, def("host.schema.json", "ArtifactResult"), false));
      },
    );
  }

  private async announceOnce(body: Record<string, unknown>, signal: AbortSignal | undefined): Promise<TreeObject> {
    const what = `POST ${this.path}/hello`;
    const answer = await this.endpoint.send("POST", this.path + "/hello", { body, signal });
    if (answer.status !== 200) throw new TransportError(`${what}: HTTP ${answer.status} is not an answer of announce`);
    const result = this.endpoint.result(what, answer, def("host.schema.json", "HostHelloResult"), false) as TreeObject;
    const protocol = result["protocol"];
    if (!(protocol instanceof JsonNumber && protocol.text === "1")) {
      throw new ReinsError("unsupported_version", `the runtime chose protocol version ${stringify(protocol ?? null)} for the remote worker`);
    }
    return result;
  }

  /** Starts the lease loop. */
  start(): void {
    this.running = this.run();
  }

  private async acquire(): Promise<void> {
    if (this.slots > 0) {
      this.slots--;
      return;
    }
    await new Promise<void>((resolve) => this.waiting.push(resolve));
  }

  private release(): void {
    const next = this.waiting.shift();
    if (next !== undefined) next();
    else this.slots++;
  }

  private async run(): Promise<void> {
    let backoff = 50;
    let failingSince: number | undefined;
    while (!this.stopping) {
      await this.acquire();
      if (this.stopping) return;
      let leased: boolean;
      try {
        leased = await this.leaseOne();
      } catch (error) {
        this.release();
        if (this.stopping || error instanceof ClosedError) return;
        let failure = error as Error;
        if (
          failure instanceof ReinsError &&
          !(failure instanceof TransportError) &&
          failure.code === "conflict" &&
          failure.data?.["reason"] === "hello_required"
        ) {
          try {
            await this.announce(this.loop.signal);
            this.say(`reins: announced the remote worker ${this.worker} again`);
            continue;
          } catch (again) {
            if (this.stopping) return;
            failure = again as Error;
          }
        }
        failingSince ??= Date.now();
        if (Date.now() - failingSince > 60_000) {
          this.say(`reins: the lease loop of the remote worker ${this.worker} keeps failing: ${failure.message}`);
          failingSince = Date.now();
        }
        try {
          await sleep(backoff, this.loop.signal);
        } catch {
          return;
        }
        backoff = Math.min(backoff * 2, 2000);
        continue;
      }
      backoff = 50;
      failingSince = undefined;
      if (!leased) this.release();
    }
  }

  private async leaseOne(): Promise<boolean> {
    const what = `POST ${this.path}/lease`;
    const answer = await this.endpoint.send("POST", this.path + "/lease", { body: { wait_ms: 30_000 }, waitMs: 30_000, waiting: true, signal: this.loop.signal });
    if (answer.status === 204) {
      const retry = retryAfter(answer.headers);
      if (retry !== undefined) await sleep(retry, this.loop.signal);
      return false;
    }
    const { value, surrogate } = this.endpoint.decode(what, answer, def("adapter.schema.json", "Lease"), false);
    const lease = value as TreeObject;
    const request = lease["request"] as TreeObject;
    const id = request["id"] as string;
    const run = typeof request["run"] === "string" ? request["run"] : "";
    const expiresMs = Number((lease["expires_in_ms"] as JsonNumber).text);
    const held: Held = {
      lease: lease["lease"] as string,
      request: id,
      run,
      // The lease's time counts from its answer, not from when the answer had been read and checked.
      expires: answer.received + expiresMs,
      replied: false,
      ended: false,
      queue: [],
      deltaBytes: 0,
      posting: false,
      dropping: false,
      abort: new AbortController(),
    };
    const key = JSON.stringify([run, id]);
    const previous = this.requests.get(key);
    this.held.set(held.lease, held);
    this.requests.set(key, held);
    // The request was leased again (its earlier lease expired here unnoticed): the earlier handler stops.
    if (previous !== undefined) this.end(previous, false);
    void this.renew(held, expiresMs, answer.received);
    const inner = surrogate !== undefined && surrogate.startsWith("/request") ? surrogate.slice("/request".length) : undefined;
    const op = typeof request["op"] === "string" ? request["op"] : "";
    this.responder.request(request, held.lease, op, Object.hasOwn(request, "op"), inner);
    return true;
  }

  /** A line the Responder wrote (a delta or the reply): posted to the lease of its request. */
  private route(line: string): boolean {
    if (this.stopping) return false;
    const text = line.endsWith("\n") ? line.slice(0, -1) : line;
    let message: TreeObject;
    try {
      ({ message } = parseMessage(text));
    } catch (error) {
      this.say(`reins: the served handlers wrote a line that is not a message: ${(error as Error).message}`);
      return true;
    }
    const id = message["id"];
    // The Responder answers under the lease ID; the runtime expects the leased request's own id.
    const held = typeof id === "string" ? this.held.get(id) : undefined;
    if (held === undefined || held.ended || held.replied) return true;
    message["id"] = held.request;
    const body = stringify(message);
    const delta = Object.hasOwn(message, "delta");
    const size = Buffer.byteLength(body, "utf8");
    if (!delta) {
      held.replied = true;
    } else {
      // While the runtime does not take the deltas, the backlog stays bounded: the oldest waiting
      // deltas make room for this one. Only deltas wait before the reply, which ends what is routed.
      let dropped = false;
      while (held.queue.length > 0 && (held.queue.length >= WAITING_DELTAS || held.deltaBytes + size > WAITING_DELTA_BYTES)) {
        held.deltaBytes -= held.queue.shift()!.size;
        dropped = true;
      }
      if (dropped && !held.dropping) {
        held.dropping = true;
        this.say(
          `reins: the runtime does not take the deltas of ${held.request}: the oldest waiting deltas are dropped ` +
            `(at most ${WAITING_DELTAS} deltas or ${WAITING_DELTA_BYTES} bytes wait)`,
        );
      }
      held.deltaBytes += size;
    }
    held.queue.push({ body, delta, size });
    if (!held.posting) {
      held.posting = true;
      void this.drain(held);
    }
    return true;
  }

  /** Posts what is queued for the lease, in order, until the queue is empty. */
  private async drain(held: Held): Promise<void> {
    try {
      for (let next = held.queue.shift(); next !== undefined; next = held.queue.shift()) {
        if (next.delta) held.deltaBytes -= next.size;
        await this.post(held, next.body, next.delta);
      }
    } catch (error) {
      this.say(`reins: posting to the lease of ${held.request} failed: ${(error as Error).message}`);
    } finally {
      held.posting = false;
    }
  }

  private end(held: Held, answered: boolean): void {
    if (held.ended) return;
    held.ended = true;
    if (this.held.get(held.lease) === held) this.held.delete(held.lease);
    const key = JSON.stringify([held.run, held.request]);
    if (this.requests.get(key) === held) this.requests.delete(key);
    if (!answered && !held.replied) this.responder.cancel(held.lease);
    held.queue.length = 0;
    held.deltaBytes = 0;
    held.abort.abort();
    this.release();
  }

  private async post(held: Held, body: string, delta: boolean): Promise<void> {
    if (held.ended) return;
    const step = delta ? "delta" : "reply";
    const path = `${this.path}/leases/${segment(held.lease)}/${step}`;
    let pause = RESEND_FIRST_MS;
    for (;;) {
      try {
        const answer = await this.endpoint.send("POST", path, { raw: body, signal: held.abort.signal });
        this.endpoint.result(`POST ${path}`, answer, def("common.schema.json", "Empty"), false);
      } catch (error) {
        if (held.abort.signal.aborted || error instanceof ClosedError) return;
        if (error instanceof TransportError) {
          // The outcome is unknown (the runtime may be restarting): the step is sent again after a
          // growing pause until the lease would have expired (durable_leases); a duplicate reply is
          // answered "answered". Deltas stay in order: the next one waits for this one.
          const left = held.expires - Date.now();
          if (left <= 0) {
            if (delta) {
              this.say(`reins: a delta of ${held.request} was lost: ${error.message}`);
              return;
            }
            this.say(`reins: the reply to ${held.request} could not be delivered before its lease expired: ${error.message}`);
            this.end(held, true);
            return;
          }
          try {
            await sleep(Math.min(pause, left), held.abort.signal);
          } catch {
            return;
          }
          pause = Math.min(pause * 2, RESEND_MOST_MS);
          continue;
        }
        const failure = error instanceof ReinsError ? error : new ReinsError("internal", String(error));
        if (delta && failure.code === "invalid_message") {
          this.say(`reins: the runtime refused a delta of ${held.request}: ${failure.message}`);
          return;
        }
        const answered = failure.code === "lease_expired" && failure.data?.["reason"] === "answered";
        if (!answered) this.say(`reins: the ${step} of ${held.request} was not taken: ${failure.message}`);
        this.end(held, !delta || answered);
        return;
      }
      if (!delta) this.end(held, true);
      else held.dropping = false;
      return;
    }
  }

  /**
   * Renews the lease when half of its time is left, but at most every MIN_RENEW_WAIT_MS; a renewal
   * that has no answer once the lease expired (or within MIN_RENEW_TIMEOUT_MS) is a transport
   * failure. After a transport failure the handler keeps working and the renewal is sent again,
   * after a pause that grows from RESEND_FIRST_MS to RESEND_MOST_MS, until the lease would have
   * expired by its last renewal (durable_leases): a runtime that restarted has restored it.
   *
   * The lease's time counts from the answer that granted it (received) or renewed it last: the
   * first renewal is due half a lease after the lease's answer arrived, and at once if reading a
   * large request took longer than that.
   */
  private async renew(held: Held, expiresMs: number, received: number): Promise<void> {
    let wait = Math.max(Math.max(expiresMs / 2, MIN_RENEW_WAIT_MS) - (Date.now() - received), 0);
    let pause = RESEND_FIRST_MS;
    const path = `${this.path}/leases/${segment(held.lease)}/renew`;
    for (;;) {
      try {
        await sleep(wait, held.abort.signal);
      } catch {
        return;
      }
      try {
        const timeoutMs = Math.max(held.expires - Date.now(), MIN_RENEW_TIMEOUT_MS);
        const answer = await this.endpoint.send("POST", path, { body: {}, signal: held.abort.signal, timeoutMs });
        const renewal = this.endpoint.result(`POST ${path}`, answer, def("adapter.schema.json", "LeaseRenewal"), false) as TreeObject;
        const next = Number((renewal["expires_in_ms"] as JsonNumber).text);
        held.expires = answer.received + next;
        wait = Math.max(next / 2, MIN_RENEW_WAIT_MS);
        pause = RESEND_FIRST_MS;
      } catch (error) {
        if (held.abort.signal.aborted || error instanceof ClosedError) return;
        if (error instanceof TransportError) {
          const left = held.expires - Date.now();
          if (left <= 0) {
            if (!held.replied) this.end(held, false);
            return;
          }
          wait = Math.min(pause, left);
          pause = Math.min(pause * 2, RESEND_MOST_MS);
          continue;
        }
        // cancelled, deadline_exceeded or lease_expired: the request is closed for this worker.
        if (!held.replied) this.end(held, false);
        return;
      }
    }
  }

  /** Stops leasing and aborts the handlers of leased requests (their leases expire unanswered); whether every handler returned within limit ms. */
  async stop(limit: number): Promise<boolean> {
    this.stopping = true;
    this.loop.abort(new DOMException("the remote worker stopped", "AbortError"));
    for (const resolve of this.waiting.splice(0)) resolve();
    await this.running?.catch(() => undefined);
    for (const held of this.held.values()) held.abort.abort();
    this.held.clear();
    this.responder.abortAll(new DOMException("the remote worker stopped", "AbortError"));
    return this.responder.waitHandlers(Math.max(100, limit));
  }
}
