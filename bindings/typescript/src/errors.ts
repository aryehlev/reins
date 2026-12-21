// The structured error of the protocol (section 4) and the error registry of version 1.

import type { JsonObject, JsonValue } from "./json.ts";

/**
 * The error registry of protocol version 1 (section 4.2), by name. Programs branch on the code,
 * never on the message.
 */
export const Code = {
  InvalidMessage: "invalid_message",
  UnsupportedVersion: "unsupported_version",
  UnsupportedOp: "unsupported_op",
  UnsupportedAction: "unsupported_action",
  UnsupportedCapability: "unsupported_capability",
  MismatchedReply: "mismatched_reply",
  NotFound: "not_found",
  Conflict: "conflict",
  StaleRevision: "stale_revision",
  RequestNotPending: "request_not_pending",
  AlreadyResolved: "already_resolved",
  RequestExpired: "request_expired",
  RequestInvalidated: "request_invalidated",
  Denied: "denied",
  BudgetExceeded: "budget_exceeded",
  DeadlineExceeded: "deadline_exceeded",
  Cancelled: "cancelled",
  IsolationUnavailable: "isolation_unavailable",
  ValidationFailed: "validation_failed",
  VerificationFailed: "verification_failed",
  ToolFailed: "tool_failed",
  ModelFailed: "model_failed",
  ControllerFailed: "controller_failed",
  UnknownOutcome: "unknown_outcome",
  LeaseExpired: "lease_expired",
  Unauthorized: "unauthorized",
  Blocked: "blocked",
  Internal: "internal",
} as const;

/** A code of the registry of version 1. */
export type RegisteredCode = (typeof Code)[keyof typeof Code];

/** An error code: a code of the registry or an application-defined code (`x_...`). */
export type ErrorCode = RegisteredCode | `x_${string}`;

/** The closed registry of version 1, in the order of section 4.2. */
export const CODES: readonly RegisteredCode[] = Object.values(Code);

const registered = new Set<string>(CODES);

/** The syntax of an application-defined code (section 4.4). */
export const APPLICATION_CODE = /^x_[a-z0-9_]{1,62}$/;

/** Whether a code is in the registry of version 1. */
export function isRegisteredCode(code: string): code is RegisteredCode {
  return registered.has(code);
}

/** Whether a code is a well-formed application-defined code (`x_...`). */
export function isApplicationCode(code: string): boolean {
  return APPLICATION_CODE.test(code);
}

/** The error object of the wire (section 4.1). */
export interface ErrorObject {
  code: string;
  message: string;
  retryable?: boolean;
  data?: JsonObject;
}

/** Options of a ReinsError. */
export interface ReinsErrorOptions {
  /** True when repeating the same request may succeed. An explicit false is kept. */
  retryable?: boolean;
  /** Machine-readable details (section 4.3: `path`, `reason`, `cause`, ...). */
  data?: Record<string, unknown>;
  /** The JavaScript cause, for diagnostics; it is not sent. */
  cause?: unknown;
}

/**
 * The structured error of the protocol (section 4.1): the error reply of an operation, the error
 * of a failed run, the error a controller, tool or model returns. `message` is for people and
 * `code` for programs.
 */
export class ReinsError extends Error {
  readonly code: string;
  readonly retryable: boolean | undefined;
  readonly data: JsonObject | undefined;

  constructor(code: string, message: string, options: ReinsErrorOptions = {}) {
    super(message, options.cause === undefined ? undefined : { cause: options.cause });
    this.name = "ReinsError";
    this.code = code;
    this.retryable = options.retryable;
    this.data = options.data === undefined || options.data === null ? undefined : (options.data as JsonObject);
  }

  /** Reads an error object of the wire. */
  static fromObject(object: ErrorObject): ReinsError {
    return new ReinsError(object.code, object.message, {
      ...(object.retryable === undefined ? {} : { retryable: object.retryable }),
      ...(object.data === undefined || object.data === null ? {} : { data: object.data }),
    });
  }

  /** Whether the code is in the registry of version 1. */
  get registered(): boolean {
    return isRegisteredCode(this.code);
  }

  /** Whether the code is an application-defined code (`x_...`). */
  get application(): boolean {
    return isApplicationCode(this.code);
  }

  /** Whether repeating the request may succeed (false when unset). */
  get isRetryable(): boolean {
    return this.retryable === true;
  }

  /**
   * `data.cause` read as an error, when there is one (`controller_failed`, `tool_failed`,
   * `model_failed` and `blocked` carry the error that caused them).
   */
  get errorCause(): ReinsError | undefined {
    const cause = this.data?.["cause"];
    if (typeof cause !== "object" || cause === null || Array.isArray(cause)) return undefined;
    const object = cause as Record<string, JsonValue>;
    if (typeof object["code"] !== "string" || typeof object["message"] !== "string") return undefined;
    return ReinsError.fromObject(object as unknown as ErrorObject);
  }

  /** A copy with data[key] set to value. */
  withData(key: string, value: unknown): ReinsError {
    return new ReinsError(this.code, this.message, {
      ...(this.retryable === undefined ? {} : { retryable: this.retryable }),
      data: { ...this.data, [key]: value },
    });
  }

  /** The error object of the wire: code, message, and retryable and data when set. */
  toJSON(): ErrorObject {
    const object: ErrorObject = { code: this.code, message: this.message };
    if (this.retryable !== undefined) object.retryable = this.retryable;
    if (this.data !== undefined) object.data = this.data;
    return object;
  }

  override toString(): string {
    return `${this.code}: ${this.message}`;
  }
}

/** The code of a ReinsError, or undefined for anything else. */
export function codeOf(error: unknown): string | undefined {
  return error instanceof ReinsError ? error.code : undefined;
}

/** Whether error is a ReinsError with the code. */
export function isCode(error: unknown, code: string): boolean {
  return codeOf(error) === code;
}

/** The longest wait retryAfterMs reports, in milliseconds (one hour). */
export const MAX_RETRY_AFTER_MS = 3_600_000;

/**
 * Whether error is a conflict with data.reason run_owned: another live process owns the run
 * (section 10.3); retryAfterMs says how long its lease may still last.
 */
export function isRunOwned(error: unknown): boolean {
  if (!(error instanceof ReinsError) || error.code !== Code.Conflict) return false;
  const data = error.data;
  return typeof data === "object" && data !== null && !Array.isArray(data) && data["reason"] === "run_owned";
}

/**
 * How long, in milliseconds, until the lease of the process that owns the run expires, after
 * which a resume can take the run over: data.retry_after_ms of a run_owned conflict (sections 4.3
 * and 10.3, revision 1.4), as the runtime that answered sees it. undefined for any other error,
 * and when the member is absent (the runtime does not know, or predates revision 1.4) or is not a
 * non-negative integer. The value is at most MAX_RETRY_AFTER_MS. A runtime may take a run over
 * sooner (it may prove the owner has ended), so this is the longest sensible wait, not the
 * shortest:
 *
 *     try {
 *       await client.resume(run);
 *     } catch (error) {
 *       const wait = retryAfterMs(error);
 *       if (wait === undefined) throw error;
 *       await new Promise((resolve) => setTimeout(resolve, wait)); // another process owns the run
 *     }
 */
export function retryAfterMs(error: unknown): number | undefined {
  if (!isRunOwned(error)) return undefined;
  const value: unknown = (error as ReinsError).data!["retry_after_ms"];
  let millis: number;
  if (typeof value === "bigint") {
    if (value < 0n) return undefined;
    millis = value > BigInt(MAX_RETRY_AFTER_MS) ? MAX_RETRY_AFTER_MS : Number(value);
  } else if (typeof value === "number") {
    if (!Number.isInteger(value) || value < 0) return undefined;
    millis = value + 0; // -0 reads as 0
  } else {
    return undefined;
  }
  return Math.min(millis, MAX_RETRY_AFTER_MS);
}

/**
 * The error of an operation on a connection that ended: Close or Kill was called, the runtime
 * exited or closed its output, or the connection faulted. `cause` says why.
 */
export class ClosedError extends Error {
  constructor(message: string, options?: { cause?: unknown }) {
    super(message, options);
    this.name = "ClosedError";
  }
}

/**
 * The error of an operation over HTTP that got no answer of the protocol (section 11.3): the
 * connection failed or closed, the request timed out, or the answer was not one the protocol
 * defines (a status the section does not use, a body that is not application/json, a status that
 * does not belong to the error code it carries). The outcome of the operation is unknown, as for a
 * lost reply on a pipe: repeat it under the rules of section 10.3. Its code is internal; the client
 * stays usable.
 */
export class TransportError extends ReinsError {
  constructor(message: string, options?: { cause?: unknown }) {
    super("internal", message, options?.cause === undefined ? {} : { cause: options.cause });
    this.name = "TransportError";
  }
}

/**
 * The error a handler's thrown value is reported as. A ReinsError is kept when its code is in the
 * registry or an application code; with any other code it would not be a valid message, so it
 * gets the fallback code and the message names the code. An AbortError becomes cancelled, a
 * TimeoutError deadline_exceeded, and anything else the fallback code with its message.
 */
export function errorFor(error: unknown, fallback: string, what = "the handler"): ReinsError {
  try {
    if (error instanceof ReinsError && error.code !== "") {
      if (isRegisteredCode(error.code) || isApplicationCode(error.code)) return error;
      return new ReinsError(
        fallback,
        `${error.message} (the code ${JSON.stringify(error.code)} is neither in the registry nor an application code)`,
        { ...(error.retryable === undefined ? {} : { retryable: error.retryable }), ...(error.data === undefined ? {} : { data: error.data }) },
      );
    }
    if (error instanceof Error && (error.name === "AbortError" || error.name === "TimeoutError")) {
      if (error.name === "TimeoutError") return new ReinsError("deadline_exceeded", describeThrown(error) || `${what} passed its deadline`);
      return new ReinsError("cancelled", describeThrown(error) || `${what} was cancelled`);
    }
  } catch {
    // A value whose prototype chain or members throw when read (a hostile Proxy) is described below.
  }
  const message = describeThrown(error);
  return new ReinsError(fallback, message === "" ? `${what} failed` : message);
}

/**
 * A text for any thrown value: the message of an Error, String(value) otherwise ("" for undefined
 * and null), and a description of the value when even that throws (an object without a prototype,
 * a toString that throws), so that reporting a failure never fails itself.
 */
export function describeThrown(value: unknown): string {
  try {
    if (value instanceof Error) return String(value.message);
    return value === undefined || value === null ? "" : String(value);
  } catch {
    let kind = typeof value as string;
    try {
      kind = Object.prototype.toString.call(value).slice(8, -1);
    } catch {
      // the kind stays the typeof
    }
    return `a thrown ${kind} that cannot be converted to a string`;
  }
}

