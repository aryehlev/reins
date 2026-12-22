package reins

import (
	"encoding/json"
	"fmt"
	"path/filepath"
	"regexp"
)

// Status is the state of a run (section 10.1).
type Status string

// Run states. Completed, failed and cancelled are final.
const (
	StatusRunning          Status = "running"
	StatusAwaitingApproval Status = "awaiting_approval"
	StatusAwaitingInput    Status = "awaiting_input"
	StatusCompleted        Status = "completed"
	StatusFailed           Status = "failed"
	StatusCancelled        Status = "cancelled"
)

// Final reports whether the status is completed, failed or cancelled.
func (s Status) Final() bool {
	return s == StatusCompleted || s == StatusFailed || s == StatusCancelled
}

// Protocol capabilities of version 1 (section 3.3).
const (
	CapModel      = "model"
	CapTool       = "tool"
	CapFinish     = "finish"
	CapFail       = "fail"
	CapInput      = "input"
	CapCheckpoint = "checkpoint"
	CapSignal     = "signal"
	CapEmit       = "emit"
	CapChildren   = "children"
	CapVerify     = "verify"
	CapWorkspaces = "workspaces"
	CapBudget     = "budget"
	// CapDeadline is the member deadline_ms of the decide request (revision 1.4): a served
	// controller's context ends when the runtime stops waiting for its reply.
	CapDeadline = "deadline"
)

// Host capabilities (section 3.3): negotiated only in the hello of a host connection, they govern
// what the host may send in its own requests and are never part of the set that governs a run
// (Client.Capabilities leaves them out). Over HTTP every host capability is in effect.
const (
	// CapRemoteWorkers permits worker entries of kind remote (RemoteWorker) on a pipe.
	CapRemoteWorkers = "remote_workers"
	// CapWorkerPolicies permits a policy of kind worker (WorkerPolicy) and provides.policies in a
	// worker entry without a handshake (revision 1.4). A host offers it unless
	// Options.Capabilities says otherwise.
	CapWorkerPolicies = "worker_policies"
)

// CapPolicies is the worker capability policies (section 3.3, revision 1.4): a worker lists
// provides.policies and answers policy queries only when the runtime negotiated it. Package
// worker and the remote worker of ConnectHTTP list it themselves when they serve policies.
const CapPolicies = "policies"

// hostCapability reports whether name is a host capability the binding knows. CapProvide and
// CapArtifacts are host capabilities on a host connection (they are worker capabilities on a
// worker's): neither governs a run.
func hostCapability(name string) bool {
	return name == CapRemoteWorkers || name == CapWorkerPolicies || name == CapProvide || name == CapArtifacts
}

// BaseCapabilities are always negotiated.
var BaseCapabilities = []string{CapModel, CapTool, CapFinish, CapFail}

// AllCapabilities are the capabilities of version 1, which the binding supports; a host offers
// them unless Options.Capabilities says otherwise.
var AllCapabilities = []string{
	CapModel, CapTool, CapFinish, CapFail, CapInput, CapCheckpoint, CapSignal, CapEmit,
	CapChildren, CapVerify, CapWorkspaces, CapBudget, CapDeadline, CapRunInfo,
}

// Side-effect classes that policy reasons about (section 5.2).
const (
	EffectFSRead  = "fs.read"
	EffectFSWrite = "fs.write"
	EffectExec    = "exec"
	EffectNet     = "net"
	EffectModel   = "model"
)

// Isolation levels a tool can require (section 10.12).
const (
	IsolationNone    = "none"
	IsolationProcess = "process"
	IsolationSandbox = "sandbox"
)

// Policy and approval decisions.
const (
	DecisionAllow = "allow"
	DecisionDeny  = "deny"
	DecisionDefer = "defer"
)

// PeerInfo names an implementation, for diagnostics.
type PeerInfo struct {
	Name    string `json:"name"`
	Version string `json:"version"`
}

// NamedItem is a controller, model or policy a peer provides.
type NamedItem struct {
	Name        string `json:"name"`
	Description string `json:"description,omitempty"`
}

// ToolSpec declares a tool: typed input, typed output and side effects (section 5.2).
// InputSchema and OutputSchema are JSON Schema documents: a map, a json.RawMessage or any value
// that encodes to an object (or a boolean). PathArgs (protocol 1.3) are JSON Pointers into the
// arguments, each to a string or an array of strings holding a workspace-relative path the call
// touches; with them, policy rules with paths match the tool's calls and its approval requests
// carry the paths. Without them the runtime cannot tell which paths a call touches.
type ToolSpec struct {
	Name         string   `json:"name"`
	Description  string   `json:"description"`
	InputSchema  any      `json:"input_schema"`
	OutputSchema any      `json:"output_schema,omitempty"`
	Effects      []string `json:"effects"`
	Idempotent   bool     `json:"idempotent"`
	Isolation    string   `json:"isolation,omitempty"`
	PathArgs     []string `json:"path_args,omitempty"`
}

// normalized fills in what the wire requires: an empty effects list and the trivial input
// schema when none is given.
func (s ToolSpec) normalized() ToolSpec {
	if s.Effects == nil {
		s.Effects = []string{}
	}
	if s.InputSchema == nil {
		s.InputSchema = map[string]any{"type": "object"}
	}
	return s
}

// Evidence is an observation a tool returns (section 5.3). The engine binds it.
type Evidence struct {
	Name    string `json:"name"`
	Passed  bool   `json:"passed"`
	Summary string `json:"summary,omitempty"`
	Data    any    `json:"data,omitempty"`
}

// BoundEvidence is evidence after the engine bound it to a call and a workspace revision.
type BoundEvidence struct {
	Name      string          `json:"name"`
	Passed    bool            `json:"passed"`
	Summary   string          `json:"summary,omitempty"`
	Data      json.RawMessage `json:"data,omitempty"`
	Call      string          `json:"call"`
	Effect    string          `json:"effect"`
	Tool      string          `json:"tool"`
	Workspace string          `json:"workspace,omitempty"`
	Revision  string          `json:"revision,omitempty"`
}

// Usage is what a run consumed so far (section 5.1).
type Usage struct {
	Steps        int64   `json:"steps"`
	InputTokens  int64   `json:"input_tokens"`
	OutputTokens int64   `json:"output_tokens"`
	CostUSD      float64 `json:"cost_usd"`
	ElapsedMS    int64   `json:"elapsed_ms"`
}

// ModelUsage is what one model call consumed.
type ModelUsage struct {
	InputTokens      int64    `json:"input_tokens"`
	OutputTokens     int64    `json:"output_tokens"`
	CacheReadTokens  *int64   `json:"cache_read_tokens,omitempty"`
	CacheWriteTokens *int64   `json:"cache_write_tokens,omitempty"`
	ReasoningTokens  *int64   `json:"reasoning_tokens,omitempty"`
	CostUSD          *float64 `json:"cost_usd,omitempty"`
}

// ArtifactRef describes an artifact stored by the runtime (section 5.4).
type ArtifactRef struct {
	Ref       string `json:"ref"`
	Kind      string `json:"kind"`
	Bytes     int64  `json:"bytes"`
	MediaType string `json:"media_type,omitempty"`
	Digest    string `json:"digest,omitempty"`
}

// FileChange is one file a diff touches.
type FileChange struct {
	Path   string `json:"path"`
	Change string `json:"change"`
	From   string `json:"from,omitempty"`
}

// DiffRef references a unified diff that turns BaseRevision into Revision.
type DiffRef struct {
	Ref          string       `json:"ref"`
	Workspace    string       `json:"workspace"`
	BaseRevision string       `json:"base_revision"`
	Revision     string       `json:"revision"`
	Bytes        *int64       `json:"bytes,omitempty"`
	Digest       string       `json:"digest,omitempty"`
	Files        []FileChange `json:"files,omitempty"`
}

// WorkspaceSpec is the workspace a host attaches to a task (section 10.10).
type WorkspaceSpec struct {
	// Kind is "local" (in place), "disposable" (a private copy) or an "x_" kind.
	Kind string `json:"kind"`
	// Root is the absolute path of the directory; required for local and disposable.
	Root string `json:"root,omitempty"`
	// Grants are the side-effect classes permitted on the workspace. None when empty.
	Grants []string `json:"grants,omitempty"`
	// Options configure the workspace implementation.
	Options map[string]any `json:"options,omitempty"`
}

// Disposable is a workspace that works on a private copy of root; the original is never
// changed. A relative root is taken from the current directory of this process.
func Disposable(root string, grants ...string) *WorkspaceSpec {
	return &WorkspaceSpec{Kind: "disposable", Root: absolute(root), Grants: grants}
}

// Local is a workspace that works in place on root. A relative root is taken from the current
// directory of this process.
func Local(root string, grants ...string) *WorkspaceSpec {
	return &WorkspaceSpec{Kind: "local", Root: absolute(root), Grants: grants}
}

var notRelative = regexp.MustCompile(`^(?:[/\\]|[A-Za-z]:|$)`)

// absolute is a relative path against the current directory. The runtime may be on another system,
// so a path that is absolute by the rules of POSIX or of Windows stays as it is. So does one with a
// drive or a leading backslash that is not absolute (`C:x`, `\x`), and an empty one: the runtime
// refuses them, where a guess could mean another directory.
func absolute(root string) string {
	if notRelative.MatchString(root) {
		return root
	}
	path, err := filepath.Abs(root)
	if err != nil {
		return root // there is no current directory: the runtime refuses the path
	}
	return path
}

// WorkspaceHandle is the scoped handle an adapter receives for one call (section 5.5).
type WorkspaceHandle struct {
	ID       string   `json:"id"`
	Kind     string   `json:"kind"`
	Root     string   `json:"root,omitempty"`
	Revision string   `json:"revision"`
	Grants   []string `json:"grants"`
}

// Budget holds the limits of a run. A zero member means no limit, except MaxCostUSD, which is
// absent when nil.
type Budget struct {
	MaxSteps       int64    `json:"max_steps,omitempty"`
	MaxTokens      int64    `json:"max_tokens,omitempty"`
	MaxElapsedMS   int64    `json:"max_elapsed_ms,omitempty"`
	MaxCostUSD     *float64 `json:"max_cost_usd,omitempty"`
	MaxConcurrency int64    `json:"max_concurrency,omitempty"`
}

// BudgetRemaining is what is left of each configured limit (capability budget).
type BudgetRemaining struct {
	Steps     *int64   `json:"steps,omitempty"`
	Tokens    *int64   `json:"tokens,omitempty"`
	ElapsedMS *int64   `json:"elapsed_ms,omitempty"`
	CostUSD   *float64 `json:"cost_usd,omitempty"`
}

// Signal is a correction or a new constraint the host supplied, as a controller receives it.
type Signal struct {
	ID    string          `json:"id"`
	Input json.RawMessage `json:"input"`
}

// raw encodes a Go value for a free-form slot. A json.RawMessage is passed through when it is
// JSON; one that is not is an error here rather than a line that cannot be encoded later.
func raw(value any) (json.RawMessage, error) {
	switch value := value.(type) {
	case json.RawMessage:
		if value == nil {
			return json.RawMessage("null"), nil
		}
		if !json.Valid(value) {
			return nil, fmt.Errorf("the raw message %.40q is not JSON", value)
		}
		return value, nil
	}
	data, err := json.Marshal(value)
	if err != nil {
		return nil, err
	}
	return data, nil
}

// decodeRaw decodes a free-form payload into v; an absent payload decodes as null.
func decodeRaw(data json.RawMessage, v any) error {
	if len(data) == 0 {
		data = json.RawMessage("null")
	}
	return json.Unmarshal(data, v)
}
