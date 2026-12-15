// The host-facing events of version 1 (section 8.14). Events arrive as plain objects with every
// member they carry; events of a type this binding does not know are kept, not dropped (hosts
// must ignore them and still advance their cursor past them).

import type { ErrorObject } from "./errors.ts";
import type { JsonObject, JsonValue } from "./json.ts";
import type { BoundEvidence, DiffRef, ModelUsage, PendingRequest, RunStatus, Usage } from "./types.ts";

/** The event types of version 1. */
export const EventType = {
  RunStarted: "run.started",
  RunStatus: "run.status",
  RunResumed: "run.resumed",
  RunCompleted: "run.completed",
  RunFailed: "run.failed",
  RunCancelled: "run.cancelled",
  StepDecided: "step.decided",
  ModelStarted: "model.started",
  ModelDelta: "model.delta",
  ModelCompleted: "model.completed",
  ModelFailed: "model.failed",
  ToolStarted: "tool.started",
  ToolProgress: "tool.progress",
  ToolCompleted: "tool.completed",
  ToolFailed: "tool.failed",
  PolicyDecided: "policy.decided",
  ApprovalRequested: "approval.requested",
  ApprovalResolved: "approval.resolved",
  ApprovalExpired: "approval.expired",
  ApprovalInvalidated: "approval.invalidated",
  InputRequested: "input.requested",
  InputResolved: "input.resolved",
  InputExpired: "input.expired",
  SignalAccepted: "signal.accepted",
  SignalDelivered: "signal.delivered",
  CheckpointSaved: "checkpoint.saved",
  EvidenceRecorded: "evidence.recorded",
  ContextAssembled: "context.assembled",
  EffectReconciled: "effect.reconciled",
  BudgetExceeded: "budget.exceeded",
  ChildStarted: "child.started",
  ChildFinished: "child.finished",
  Custom: "custom",
} as const;

/** Every event type of version 1. */
export const EVENT_TYPES: readonly string[] = Object.values(EventType);

const known = new Set<string>(EVENT_TYPES);

/** The members every event has. Extension members (`x_...`) and members of later versions are kept. */
export interface EventHeader {
  type: string;
  run: string;
  seq: number;
  ts?: string;
  ephemeral?: boolean;
  [member: string]: unknown;
}

/** The summary of an action in step.decided. */
export interface ActionSummary {
  type: string;
  name?: string;
}

/** One candidate item of context.assembled. */
export interface ContextItem {
  source: string;
  ref?: string;
  bytes: number;
  tokens?: number;
  selected: boolean;
  reason?: string;
}

export interface RunStarted extends EventHeader {
  type: "run.started";
  controller: string;
  workspace?: string;
  workspace_revision?: string;
  parent?: string;
}

export interface RunStatusChanged extends EventHeader {
  type: "run.status";
  status: "running" | "awaiting_approval" | "awaiting_input";
  previous?: "running" | "awaiting_approval" | "awaiting_input";
}

export interface RunResumed extends EventHeader {
  type: "run.resumed";
  revision: number;
  status: RunStatus;
  pending: PendingRequest[];
}

export interface RunCompleted extends EventHeader {
  type: "run.completed";
  output?: JsonValue;
  diffs: DiffRef[];
  evidence: BoundEvidence[];
  usage: Usage;
}

export interface RunFailed extends EventHeader {
  type: "run.failed";
  error: ErrorObject;
  usage: Usage;
}

export interface RunCancelled extends EventHeader {
  type: "run.cancelled";
  reason?: string;
  usage: Usage;
}

export interface StepDecided extends EventHeader {
  type: "step.decided";
  revision: number;
  effect: string;
  action: ActionSummary;
}

export interface ModelStarted extends EventHeader {
  type: "model.started";
  call: string;
  effect: string;
  name: string;
  provider: string;
  model?: string;
  attempt?: number;
}

export interface ModelDelta extends EventHeader {
  type: "model.delta";
  ephemeral: true;
  call: string;
  name: string;
  delta: JsonValue;
  coalesced?: number;
}

export interface ModelCompleted extends EventHeader {
  type: "model.completed";
  call: string;
  effect: string;
  name: string;
  provider?: string;
  model?: string;
  usage?: ModelUsage;
  stop?: string;
  value?: JsonValue;
  value_ref?: string;
  duration_ms?: number;
}

export interface ModelFailed extends EventHeader {
  type: "model.failed";
  call: string;
  effect: string;
  name: string;
  provider?: string;
  model?: string;
  error: ErrorObject;
  fallback?: string;
}

export interface ToolStarted extends EventHeader {
  type: "tool.started";
  call: string;
  effect: string;
  tool: string;
  args?: JsonObject;
  args_ref?: string;
  workspace?: string;
  workspace_revision?: string;
}

export interface ToolProgress extends EventHeader {
  type: "tool.progress";
  ephemeral: true;
  call: string;
  tool: string;
  delta: JsonValue;
  coalesced?: number;
}

export interface ToolCompleted extends EventHeader {
  type: "tool.completed";
  call: string;
  effect: string;
  tool: string;
  value?: JsonValue;
  value_ref?: string;
  workspace_revision?: string;
  duration_ms?: number;
}

export interface ToolFailed extends EventHeader {
  type: "tool.failed";
  call?: string;
  effect: string;
  tool: string;
  error: ErrorObject;
  duration_ms?: number;
}

export interface PolicyDecided extends EventHeader {
  type: "policy.decided";
  effect: string;
  tool: string;
  decision: string;
  reason?: string;
  rule?: number;
  request?: string;
}

export interface ApprovalRequested extends EventHeader {
  type: "approval.requested";
  id: string;
  tool: string;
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
  expires_at?: string;
  reason?: string;
}

export interface ApprovalResolved extends EventHeader {
  type: "approval.resolved";
  id: string;
  decision: string;
  identity?: string;
  reason?: string;
  tool?: string;
  effect?: string;
}

export interface ApprovalExpired extends EventHeader {
  type: "approval.expired";
  id: string;
  tool?: string;
  effect?: string;
}

export interface ApprovalInvalidated extends EventHeader {
  type: "approval.invalidated";
  id: string;
  tool?: string;
  effect?: string;
  paths?: string[];
  workspace_revision?: string;
  reason?: string;
}

export interface InputRequested extends EventHeader {
  type: "input.requested";
  id: string;
  prompt: string;
  schema?: JsonValue;
  expires_at?: string;
  effect?: string;
}

export interface InputResolved extends EventHeader {
  type: "input.resolved";
  id: string;
  identity?: string;
}

export interface InputExpired extends EventHeader {
  type: "input.expired";
  id: string;
}

export interface SignalAccepted extends EventHeader {
  type: "signal.accepted";
  signal: string;
}

export interface SignalDelivered extends EventHeader {
  type: "signal.delivered";
  signal: string;
  revision: number;
}

export interface CheckpointSaved extends EventHeader {
  type: "checkpoint.saved";
  revision: number;
  label?: string;
  effect?: string;
}

export interface EvidenceRecorded extends EventHeader {
  type: "evidence.recorded";
  evidence: BoundEvidence;
}

export interface ContextAssembled extends EventHeader {
  type: "context.assembled";
  effect: string;
  name: string;
  builder?: string;
  items: ContextItem[];
  bytes: number;
  tokens?: number;
}

export interface EffectReconciled extends EventHeader {
  type: "effect.reconciled";
  effect: string;
  tool: string;
  outcome: "applied" | "not_applied" | "unknown";
}

export interface BudgetExceeded extends EventHeader {
  type: "budget.exceeded";
  limit: "max_steps" | "max_tokens" | "max_elapsed_ms" | "max_cost_usd";
  max: number;
  used: number;
}

export interface ChildStarted extends EventHeader {
  type: "child.started";
  child: string;
  key: string;
  effect?: string;
}

export interface ChildFinished extends EventHeader {
  type: "child.finished";
  child: string;
  key: string;
  status: RunStatus;
}

export interface CustomEvent extends EventHeader {
  type: "custom";
  name: string;
  data?: JsonValue;
  revision?: number;
}

/** An event of a type version 1 defines. */
export type KnownEvent =
  | RunStarted
  | RunStatusChanged
  | RunResumed
  | RunCompleted
  | RunFailed
  | RunCancelled
  | StepDecided
  | ModelStarted
  | ModelDelta
  | ModelCompleted
  | ModelFailed
  | ToolStarted
  | ToolProgress
  | ToolCompleted
  | ToolFailed
  | PolicyDecided
  | ApprovalRequested
  | ApprovalResolved
  | ApprovalExpired
  | ApprovalInvalidated
  | InputRequested
  | InputResolved
  | InputExpired
  | SignalAccepted
  | SignalDelivered
  | CheckpointSaved
  | EvidenceRecorded
  | ContextAssembled
  | EffectReconciled
  | BudgetExceeded
  | ChildStarted
  | ChildFinished
  | CustomEvent;

/** The event of each known type. */
export type EventOf<T extends KnownEvent["type"]> = Extract<KnownEvent, { type: T }>;

/**
 * Any event: one of a known type, or one of a type this binding does not know (an EventHeader
 * with whatever members it has). Narrow with isKnownEvent or isEvent.
 */
export type ReinsEvent = KnownEvent | EventHeader;

/** Whether the event's type is one of version 1. */
export function isKnownEvent(event: ReinsEvent): event is KnownEvent {
  return known.has(event.type);
}

/** Whether the event has the type, typed accordingly. */
export function isEvent<T extends KnownEvent["type"]>(event: ReinsEvent, type: T): event is EventOf<T> {
  return event.type === type;
}

/** Whether the event is ephemeral (model.delta, tool.progress): not stored, not replayed. */
export function isEphemeral(event: ReinsEvent): boolean {
  return event.ephemeral === true;
}
