// "reins/coding": the coding controllers built into the Reins runtime (the coding/ crate): the
// default coding loop coding.repair, the read-only reviewer coding.review, the verification gate
// and the repository context builder coding.repo.
//
//     new Agent({
//       model: anthropic("..."),
//       context: coding.repoContext(),
//       tools: tools.combine(tools.editing(), tools.host(lint)),
//       loop: coding.repair({ maxRepairs: 2 }),
//       verify: coding.requireEvidence("parity"),
//       policy: staticPolicy("allow"),
//       grants: ["fs.read", "fs.write", "exec"],
//       maxSteps: 24,
//     })
//
// The options are those of coding/schema/repair-options.schema.json and
// review-options.schema.json; the runtime validates them when a run starts.

import type { Loop } from "./agent.ts";
import { ReinsError } from "./errors.ts";
import { type ContextSettings, type RunConfig, type Verify, builtin } from "./config.ts";

/** The default coding loop. */
export const REPAIR_CONTROLLER = "coding.repair";
/** The read-only reviewer. */
export const REVIEW_CONTROLLER = "coding.review";
/** The repository context builder. */
export const REPO_BUILDER = "coding.repo";
/** The built-in tool a check name resolves to when no tool has its name. */
export const CHECK_TOOL = "check";

/** A check that calls tool with args and expects the evidence named evidence to pass. */
export interface CheckCall {
  evidence: string;
  tool: string;
  args?: Record<string, unknown>;
}

/** A check that calls tool with args (default {}) and expects the evidence named evidence to pass. */
export function checkCall(evidence: string, tool: string, args?: Record<string, unknown>): CheckCall {
  return args === undefined ? { evidence, tool } : { evidence, tool, args };
}

/** Options of both coding controllers. */
export interface LoopOptions {
  /** The model role the loop asks (option model): "coder" for repair and "reviewer" for review by default. AgentConfig.model is bound to it. */
  modelRole?: string;
  /** Replaces the default system prompt. */
  system?: string;
  /** Appended to the system prompt, after a blank line. */
  instructions?: string;
  /** The tools offered to the model (option tools). Each must be a tool of the run. */
  offerTools?: readonly string[];
  /** Bounds the model turns (per attempt for repair, in all for review). */
  maxTurns?: number;
  /** Caps one tool result in the history. */
  maxToolResultBytes?: number;
  /** Caps the conversation. */
  maxHistoryBytes?: number;
  /** max_tokens of every model call. */
  maxTokens?: number;
  /** Options of every chat request, by provider (option model_options). */
  modelOptions?: Readonly<Record<string, Record<string, unknown>>>;
}

/** Options of repair. */
export interface RepairOptions extends LoopOptions {
  /** The number of repair attempts after the first. */
  maxRepairs?: number;
  /** Runs the checks once before the first model call (default: true when there are checks). */
  baseline?: boolean;
  /** The number of denied tool calls after which the loop stops blocked. */
  maxDenials?: number;
  /**
   * Evidence the loop produces after each attempt: a name n runs the tool n with {} when the run
   * has a tool n (other than check), else the tool check with {"name": n}; a checkCall calls its
   * tool with its args.
   */
  checks?: readonly (string | CheckCall)[];
}

/** Options of review. */
export interface ReviewOptions extends LoopOptions {
  /** The number of rounds in which findings with invalid locations go back to the model. */
  maxCorrections?: number;
  /** Effect classes besides fs.read that offered tools may declare (unsafe for a reviewer meant to be read-only). */
  allowEffects?: readonly string[];
}

/** Option name → [wire member, repair, review]. */
const MEMBERS: Readonly<Record<string, readonly [string, boolean, boolean]>> = {
  modelRole: ["model", true, true],
  system: ["system", true, true],
  instructions: ["instructions", true, true],
  offerTools: ["tools", true, true],
  maxTurns: ["max_turns", true, true],
  maxToolResultBytes: ["max_tool_result_bytes", true, true],
  maxHistoryBytes: ["max_history_bytes", true, true],
  maxTokens: ["max_tokens", true, true],
  modelOptions: ["model_options", true, true],
  maxRepairs: ["max_repairs", true, false],
  baseline: ["baseline", true, false],
  maxDenials: ["max_denials", true, false],
  checks: ["checks", true, false],
  maxCorrections: ["max_corrections", false, true],
  allowEffects: ["allow_effects", false, true],
};

interface Check {
  evidence: string;
  tool: string;
  args: Record<string, unknown>;
  explicit: boolean;
}

interface Settings {
  members: Record<string, unknown>;
  role: string;
  checks: Check[];
  error: Error | undefined;
}

function build(controller: string, repair: boolean, options: object | undefined): Settings {
  const settings: Settings = { members: {}, role: "", checks: [], error: undefined };
  if (options === undefined || options === null) return settings;
  if (typeof options !== "object") {
    settings.error = refused(`coding: the options of ${controller} are not an object`);
    return settings;
  }
  for (const [name, value] of Object.entries(options)) {
    if (value === undefined) continue;
    const known = Object.hasOwn(MEMBERS, name) ? MEMBERS[name] : undefined;
    if (known === undefined) {
      settings.error ??= refused(`coding: ${name} is not an option of ${controller}`);
      continue;
    }
    const [member, forRepair, forReview] = known;
    if ((repair && !forRepair) || (!repair && !forReview)) {
      settings.error ??= refused(`coding: ${member} is not an option of ${controller}`);
      continue;
    }
    switch (name) {
      case "modelRole":
        settings.members[member] = value;
        settings.role = String(value);
        break;
      case "offerTools":
      case "allowEffects":
        settings.members[member] = [...(value as readonly string[])];
        break;
      case "modelOptions":
        settings.members[member] = { ...(value as Record<string, unknown>) };
        break;
      case "checks":
        for (const item of value as readonly (string | CheckCall)[]) {
          if (typeof item === "string") addCheck(settings.checks, { evidence: item, tool: "", args: {}, explicit: false });
          else addCheck(settings.checks, { evidence: item.evidence, tool: item.tool, args: { ...item.args }, explicit: true });
        }
        break;
      default:
        settings.members[member] = value;
    }
  }
  return settings;
}

/** Adds a check unless one with its evidence name is there, as Repair::check does. */
function addCheck(checks: Check[], check: Check): void {
  if (!checks.some((known) => known.evidence === check.evidence)) checks.push(check);
}

function checkValue(check: Check): unknown {
  return check.explicit ? { evidence: check.evidence, tool: check.tool, args: check.args } : check.evidence;
}

function resolvedTool(check: Check, known: Set<string>): string {
  if (check.explicit) return check.tool;
  if (check.evidence !== CHECK_TOOL && known.has(check.evidence)) return check.evidence;
  return CHECK_TOOL;
}

function usesKnownTools(members: Record<string, unknown>, checks: Check[], known: Set<string>): void {
  const used: string[] = Array.isArray(members["tools"]) ? [...(members["tools"] as string[])] : [];
  for (const check of checks) used.push(resolvedTool(check, known));
  for (const name of used) {
    if (!known.has(name)) throw refused(`coding: the loop uses the tool ${name}, which the agent configuration does not have`);
  }
}

/** How a loop refuses its options or the agent's configuration: validation_failed, as the agent does. */
function refused(message: string): ReinsError {
  return new ReinsError("validation_failed", message);
}

function copyMembers(members: Record<string, unknown>): Record<string, unknown> {
  const copied: Record<string, unknown> = {};
  for (const [name, value] of Object.entries(members)) {
    copied[name] = name === "model_options" ? { ...(value as Record<string, unknown>) } : value;
  }
  return copied;
}

/**
 * The default coding loop (coding.repair) as an agent's loop. When the agent's configuration is
 * composed it mirrors the Rust Repair::configure: every name of the verification gate whose check
 * tool is a tool of the run becomes a check of the loop, every tool the loop offers or checks
 * with must be a tool of the run, and the evidence names of the checks join the gate. A problem
 * with the options is thrown by Agent.runConfig.
 */
export function repair(options?: RepairOptions): Loop {
  const settings = build(REPAIR_CONTROLLER, true, options);
  return {
    controller: builtin(REPAIR_CONTROLLER),
    modelRole: settings.role || "coder",
    prepare(config: RunConfig): void {
      if (settings.error !== undefined) throw settings.error;
      const known = new Set(config.tools ?? []);
      const checks = [...settings.checks];
      for (const name of config.verify?.require ?? []) {
        const check: Check = { evidence: name, tool: "", args: {}, explicit: false };
        if (known.has(resolvedTool(check, known))) addCheck(checks, check);
      }
      usesKnownTools(settings.members, checks, known);
      const members = copyMembers(settings.members);
      if (checks.length > 0) {
        members["checks"] = checks.map(checkValue);
        const require = [...(config.verify?.require ?? [])];
        for (const check of checks) if (!require.includes(check.evidence)) require.push(check.evidence);
        config.verify = { require };
      }
      config.controller = builtin(REPAIR_CONTROLLER, Object.keys(members).length > 0 ? members : undefined);
    },
  };
}

/** The read-only reviewer (coding.review) as an agent's loop. Every tool it offers must be a tool of the run. */
export function review(options?: ReviewOptions): Loop {
  const settings = build(REVIEW_CONTROLLER, false, options);
  return {
    controller: builtin(REVIEW_CONTROLLER),
    modelRole: settings.role || "reviewer",
    prepare(config: RunConfig): void {
      if (settings.error !== undefined) throw settings.error;
      usesKnownTools(settings.members, [], new Set(config.tools ?? []));
      const members = copyMembers(settings.members);
      config.controller = builtin(REVIEW_CONTROLLER, Object.keys(members).length > 0 ? members : undefined);
    },
  };
}

/**
 * The verification gate: the run completes only with passing evidence of each name. With repair,
 * a name whose check tool is a tool of the run also becomes a check of the loop. (The Go
 * binding's coding.Require.)
 */
export function requireEvidence(...names: string[]): Verify {
  return { require: [...names] };
}

/** Options of the repository context builder (context.options.repo_context). */
export interface RepoContextOptions {
  /** Bounds the entries of the repository map. */
  maxEntries?: number;
  /** Bounds the size of the repository map. */
  maxMapBytes?: number;
  /** Bounds the size of each rules file. */
  maxRuleBytes?: number;
  /** The project rules files read, in order (default AGENTS.md, CLAUDE.md, .reins/rules.md). */
  rules?: readonly string[];
}

/**
 * Selects the context builder coding.repo: a map of the repository and its rules files in the
 * system prompt of every chat request.
 */
export function repoContext(options: RepoContextOptions = {}): ContextSettings {
  const members: Record<string, unknown> = {};
  if (options.maxEntries !== undefined) members["max_entries"] = options.maxEntries;
  if (options.maxMapBytes !== undefined) members["max_map_bytes"] = options.maxMapBytes;
  if (options.maxRuleBytes !== undefined) members["max_rule_bytes"] = options.maxRuleBytes;
  if (options.rules !== undefined) members["rules"] = [...options.rules];
  return Object.keys(members).length === 0 ? { builder: REPO_BUILDER } : { builder: REPO_BUILDER, options: { repo_context: members } };
}
