// Reins: the TypeScript binding of the Reins runtime.
//
// A host starts a reins-runtime process and drives runs over its standard input and output
// (Client), or connects to a runtime's HTTP endpoint (Client.connectHTTP), serves controllers,
// tools, model providers and policies on that connection (over HTTP as its remote worker), writes
// controllers as scripts (script), and composes agents from the runtime's building blocks
// (Agent, tools, coding). Workers, processes the runtime starts for a run, use "reins/worker".

export * from "./errors.ts";
export * from "./types.ts";
export * from "./events.ts";
export * from "./config.ts";
export * from "./served.ts";
export * from "./extensions.ts";
export {
  DEFAULT_JOURNAL_LIMIT,
  DEFAULT_MCP_ROUNDS,
  MAX_JOURNAL_LIMIT,
  MAX_MCP_ROUNDS,
  MIN_JOURNAL_LIMIT,
  Outcome,
  SCRIPT_CAPABILITIES,
  SCRIPT_ERROR_REASONS,
  ScriptContext,
  ScriptController,
  ScriptErrorReason,
  type ScriptFunction,
  type ScriptWorkspaces,
  ToolOutcome,
  Trial,
  TrialDiff,
  actionDigest,
  journalSize,
  script,
  scriptErrorReason,
} from "./script.ts";
export { JsonNumber, type JsonObject, type JsonValue, type Tree, type TreeObject, jsonEqual, parseTree, stringify, toPlain, toTree } from "./json.ts";
export { MAX_QUEUED_BYTES, MAX_QUEUED_EPHEMERAL, MAX_QUEUED_EVENTS, Subscription } from "./subscription.ts";
export {
  MAX_VERIFIED_FILE,
  MAX_VERIFIED_LITERAL,
  VerifiedDiff,
  VerifiedDiffReason,
  type VerifiedFile,
  VerifiedMode,
  parseVerifiedDiff,
} from "./vdiff.ts";
export { type HttpClientOptions, type HttpTlsOptions, segment, statusOf } from "./http.ts";
export {
  Agent,
  type AgentConfig,
  type Loop,
  Run,
  type StartOptions,
  type Store,
  ToolSet,
  builtinLoop,
  builtinTools,
  hostLoop,
  hostTools,
  memoryStore,
  sqliteStore,
  workerLoop,
  workerTools,
} from "./agent.ts";
export {
  Client,
  type CallOptions,
  type ClientOptions,
  type EventsPage,
  RUNTIME_ENV,
  type RuntimeFlags,
  type StartParams,
  type Task,
  controllerInput,
  findRuntime,
  runtimeArgs,
} from "./client.ts";
