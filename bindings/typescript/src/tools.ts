// "reins/tools": the tools built into the Reins runtime, and the ToolSet of an agent made of
// them, of tools this host serves and of tools of worker processes:
//
//     new Agent({ tools: tools.combine(tools.editing(), tools.host(lint)), ... })
//
// The built-in tools are those of the runtime (docs/reference/tools.md, "Tools"); exec.run exists only
// when the runtime's settings list commands under tools.exec, and the code.* tools
// (docs/reference/lsp.md) only when they name a language server under lsp.servers.

import { ToolSet, builtinTools, hostTools, workerTools } from "./agent.ts";
import type { Worker } from "./config.ts";
import type { Tool } from "./served.ts";
import { Effect } from "./types.ts";

/** Reads a file of the workspace (fs.read). */
export const READ = "workspace.read";
/** Lists a directory of the workspace (fs.read). */
export const LIST = "workspace.list";
/** Searches the workspace's files (fs.read). */
export const SEARCH = "workspace.search";
/** The change of the workspace against its base (fs.read). */
export const DIFF = "workspace.diff";
/** Writes a file (fs.write). */
export const WRITE = "workspace.write";
/** Applies a unified diff (fs.write). */
export const APPLY_PATCH = "workspace.apply_patch";
/** Forks the workspace into a new one (fs.read). */
export const FORK = "workspace.fork";
/**
 * Discards the workspace it runs in, a fork or another workspace that is not the run's default; a
 * later use of it is not_found (fs.write; protocol revision 1.4).
 */
export const DISCARD = "workspace.discard";
/** git status of the workspace (fs.read, exec). */
export const GIT_STATUS = "git.status";
/** git diff (fs.read, exec). */
export const GIT_DIFF = "git.diff";
/** git log (fs.read, exec). */
export const GIT_LOG = "git.log";
/** git show (fs.read, exec). */
export const GIT_SHOW = "git.show";
/** Runs a check profile (build, tests, ...) and returns its evidence (fs.read, exec). */
export const CHECK = "check";
/** Lists the check profiles of the workspace (fs.read). */
export const CHECK_LIST = "check.list";
/** Runs a command the runtime's settings allow (fs.read, fs.write, exec). */
export const EXEC_RUN = "exec.run";
/** Finds where a symbol is defined, with a language server (fs.read, exec). */
export const CODE_DEFINITION = "code.definition";
/** Finds every use of a symbol, with a language server (fs.read, exec). */
export const CODE_REFERENCES = "code.references";
/** Lists the symbols of a file or finds them by name, with a language server (fs.read, exec). */
export const CODE_SYMBOLS = "code.symbols";
/** The errors and warnings a language server sees; a hint, not evidence (fs.read, exec). */
export const CODE_DIAGNOSTICS = "code.diagnostics";

const EFFECTS: ReadonlyMap<string, readonly string[]> = new Map([
  [READ, [Effect.FSRead]],
  [LIST, [Effect.FSRead]],
  [SEARCH, [Effect.FSRead]],
  [DIFF, [Effect.FSRead]],
  [WRITE, [Effect.FSWrite]],
  [APPLY_PATCH, [Effect.FSWrite]],
  [FORK, [Effect.FSRead]],
  [DISCARD, [Effect.FSWrite]],
  [GIT_STATUS, [Effect.FSRead, Effect.Exec]],
  [GIT_DIFF, [Effect.FSRead, Effect.Exec]],
  [GIT_LOG, [Effect.FSRead, Effect.Exec]],
  [GIT_SHOW, [Effect.FSRead, Effect.Exec]],
  [CHECK, [Effect.FSRead, Effect.Exec]],
  [CHECK_LIST, [Effect.FSRead]],
  [EXEC_RUN, [Effect.FSRead, Effect.FSWrite, Effect.Exec]],
  [CODE_DEFINITION, [Effect.FSRead, Effect.Exec]],
  [CODE_REFERENCES, [Effect.FSRead, Effect.Exec]],
  [CODE_SYMBOLS, [Effect.FSRead, Effect.Exec]],
  [CODE_DIAGNOSTICS, [Effect.FSRead, Effect.Exec]],
]);

/** The names of every tool built into the runtime, sorted. */
export function builtins(): string[] {
  return [...EFFECTS.keys()].sort();
}

/** Whether name is a tool built into the runtime. */
export function isBuiltin(name: string): boolean {
  return EFFECTS.has(name);
}

/** The effect classes a built-in tool declares; [] for any other name. */
export function effects(name: string): string[] {
  return [...(EFFECTS.get(name) ?? [])];
}

/** Built-in tools by name. */
export function builtin(...names: string[]): ToolSet {
  return builtinTools(...names);
}

/** The built-in tools that only read: the workspace's files, its diff, git and the list of checks. */
export function readOnly(): ToolSet {
  return builtinTools(READ, LIST, SEARCH, DIFF, GIT_STATUS, GIT_DIFF, GIT_LOG, GIT_SHOW, CHECK_LIST);
}

/** The tools of the default coding loop: readOnly, writing, patching and check. */
export function editing(): ToolSet {
  return readOnly().with(builtinTools(WRITE, APPLY_PATCH, CHECK));
}

/** Tools this host serves on its connection. */
export function host(...tools: Tool[]): ToolSet {
  return hostTools(...tools);
}

/** Tools of the worker process name, by their names. */
export function worker(name: string, config: Worker, ...names: string[]): ToolSet {
  return workerTools(name, config, ...names);
}

/** Joins tool sets; a name in several is listed once, and two different host tools of one name are an error the agent reports. */
export function combine(...sets: ToolSet[]): ToolSet {
  let combined = new ToolSet();
  for (const set of sets) combined = combined.with(set);
  return combined;
}

/**
 * The effect classes the built-in and host tools of the set declare, sorted: what
 * AgentConfig.grants must hold for all of them to run. Worker tools are not included, since their
 * specifications are known only to the worker.
 */
export function grants(set: ToolSet): string[] {
  const classes = new Set<string>();
  for (const name of set.names) for (const effect of EFFECTS.get(name) ?? []) classes.add(effect);
  for (const tool of set.served) for (const effect of tool.spec.effects ?? []) classes.add(effect);
  return [...classes].sort();
}

export { ToolSet };
