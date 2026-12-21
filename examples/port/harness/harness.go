// Package harness is the Go-to-Rust migration harness of the Reins example examples/port: a Go
// host that composes an agent with the Go binding, serves the migration controller (written in
// Go as a script) and a scripted editor model on its connection, lets the runtime start the
// Python parity worker for each run, decides approvals in code, and applies the verified diff
// of a finished run to a copy of the project.
//
// What runs where:
//
//   - this package, in the host process: the controller (Controller), the scripted editor
//     (ScriptedEditor), the approval decisions (Drive, ApproveCrateEdits) and the delivery of
//     the result (Deliver, with the binding's verified-diff applier);
//   - reins-runtime, a child process of the host: the engine, the store (memory or SQLite),
//     the workspaces (a disposable copy of testdata/project and one fork per trial), the
//     built-in tools workspace.read, workspace.list, workspace.fork and workspace.apply_patch,
//     the static policy and the verification gate;
//   - parity/parity_worker.py, a child process of the runtime per run: the tools capture_go and
//     parity, which build and run the Go and the Rust implementation.
package harness

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"io"
	"io/fs"
	"os"
	"os/exec"
	"path"
	"path/filepath"
	"strings"

	reins "github.com/aryehlev/reins/bindings/go"
	"github.com/aryehlev/reins/bindings/go/coding"
	"github.com/aryehlev/reins/bindings/go/tools"
)

// The example's files, relative to its directory.
const (
	ProjectDir   = "testdata/project"
	EditorDir    = "testdata/editor"
	WorkerScript = "parity/parity_worker.py"
	// Package is the Go package the project holds (port.json says the same).
	Package = "ini"
	// Crate is the directory of the Rust crate in the project; proposals and approved patches
	// stay inside it.
	Crate = "rust"
	// DefaultMaxSteps bounds the decisions of a run.
	DefaultMaxSteps = 40
)

// Options configure a harness.
type Options struct {
	// Dir is the example's directory (the one with go.mod); "" means the current directory.
	Dir string
	// Runtime is the reins-runtime executable; "" means REINS_RUNTIME, then PATH.
	Runtime string
	// Store is where the runtime keeps runs: reins.SQLiteStore(path) for runs that another
	// process can resume. The zero value is the runtime's default, memory.
	Store reins.Store
	// StateDir is the runtime's workspace state directory. Set it, with a SQLite store,
	// whenever another process may resume a run: the workspaces live there.
	StateDir string
	// Editor is the model bound to the role "editor". Nil means the scripted editor with the
	// replies attempt1 and attempt2 of testdata/editor; reins.Anthropic(model) uses the
	// runtime's Anthropic adapter, which reads ANTHROPIC_API_KEY from the runtime's environment.
	Editor *reins.ModelBinding
	// MaxAttempts bounds the editor's proposals; 0 means DefaultMaxAttempts.
	MaxAttempts int
	// MaxSteps bounds the decisions of a run; 0 means DefaultMaxSteps.
	MaxSteps int64
	// Python, Go and Cargo are the programs the parity worker uses; "" means the one on PATH.
	Python, Go, Cargo string
	// Stderr receives the runtime's diagnostics; RuntimeArgs are further runtime flags (for
	// example "--log").
	Stderr      io.Writer
	RuntimeArgs []string
}

// Harness is a composed migration agent.
type Harness struct {
	opts    Options
	dir     string
	project string
	agent   *reins.Agent
}

// New composes the agent. It checks that the example's files and the programs are there; the
// runtime starts on first use.
func New(opts Options) (*Harness, error) {
	dir, err := filepath.Abs(opts.Dir)
	if err != nil {
		return nil, err
	}
	project := filepath.Join(dir, filepath.FromSlash(ProjectDir))
	worker := filepath.Join(dir, filepath.FromSlash(WorkerScript))
	for _, need := range []string{filepath.Join(project, "port.json"), worker} {
		if _, err := os.Stat(need); err != nil {
			return nil, fmt.Errorf("harness: %s is not the examples/port directory: %w", dir, err)
		}
	}
	programs := map[string]string{}
	for _, program := range []struct{ name, given string }{{"python3", opts.Python}, {"go", opts.Go}, {"cargo", opts.Cargo}} {
		chosen := program.given
		if chosen == "" {
			chosen = program.name
		}
		found, err := exec.LookPath(chosen)
		if err != nil {
			return nil, fmt.Errorf("harness: the parity worker needs %s: %w", program.name, err)
		}
		if found, err = filepath.Abs(found); err != nil {
			return nil, err
		}
		programs[program.name] = found
	}
	editor := opts.Editor
	if editor == nil {
		replies, err := LoadEditorReplies(filepath.Join(dir, filepath.FromSlash(EditorDir)), "attempt1", "attempt2")
		if err != nil {
			return nil, err
		}
		binding := reins.ServedModel(EditorProvider, NewScriptedEditor(replies...))
		editor = &binding
	}
	maxSteps := opts.MaxSteps
	if maxSteps == 0 {
		maxSteps = DefaultMaxSteps
	}

	// The worker gets the programs' paths and the toolchains' own settings, nothing else of this
	// process's environment (section 9: workers inherit only a fixed baseline).
	env := map[string]reins.EnvValue{
		"PORT_GO":    reins.EnvLiteral(programs["go"]),
		"PORT_CARGO": reins.EnvLiteral(programs["cargo"]),
	}
	for _, name := range toolchainVariables {
		if os.Getenv(name) != "" {
			env[name] = reins.EnvFrom(name)
		}
	}
	if opts.StateDir != "" {
		env["PORT_CACHE"] = reins.EnvLiteral(filepath.Join(opts.StateDir, "parity-records"))
	}
	parity := reins.Worker{Command: []string{programs["python3"], "-I", worker}, Env: env}

	args := append([]string(nil), opts.RuntimeArgs...)
	if opts.StateDir != "" {
		args = append(args, "--state-dir", opts.StateDir)
	}
	// The runtime copies a variable of its environment into a worker only when its settings
	// allow it. Every process that may resume a run allows the same names.
	for _, name := range toolchainVariables {
		args = append(args, "--allow-env-from", name)
	}
	toolSet := tools.Combine(
		tools.Builtin(tools.Read, tools.List, tools.Fork, tools.ApplyPatch),
		tools.Worker("parity", parity, CaptureTool, ParityTool),
	)
	agent := reins.New(reins.Config{
		Runtime: reins.Options{
			Runtime:      opts.Runtime,
			Args:         args,
			Capabilities: reins.ScriptCapabilities,
			Stderr:       opts.Stderr,
		},
		Store: opts.Store,
		Model: *editor,
		Tools: toolSet,
		Loop: reins.Loop{
			Controller: reins.Hosted(ControllerName),
			Serve:      map[string]reins.Controller{ControllerName: Controller()},
			ModelRole:  EditorRole,
		},
		Verify:    coding.Require(ParityTool),
		Policy:    Policy(),
		Grants:    []string{reins.EffectFSRead, reins.EffectFSWrite, reins.EffectExec},
		MaxSteps:  maxSteps,
		Deadlines: &reins.Deadlines{ToolMS: 600_000},
	})
	return &Harness{opts: opts, dir: dir, project: project, agent: agent}, nil
}

// toolchainVariables are the toolchains' own settings, which the parity worker gets with
// {"from": NAME} when they are set: none of them is a secret. The second line is where the
// toolchains find their caches and the linker on Windows.
var toolchainVariables = []string{
	"GOCACHE", "GOPATH", "GOMODCACHE", "CARGO_HOME", "RUSTUP_HOME",
	"USERPROFILE", "LOCALAPPDATA", "APPDATA", "ProgramData", "ProgramFiles", "SystemDrive",
}

// Policy is the static policy of the runs: reads are allowed, the parity worker's tools are
// allowed, a patch is deferred to the host when every path it touches is in the crate, and
// everything else (another patch, any other write or command) is denied.
func Policy() *reins.PolicyConfig {
	return reins.StaticPolicy(reins.DecisionDeny,
		reins.PolicyRule{Effect: reins.EffectFSRead, Decision: reins.DecisionAllow},
		reins.PolicyRule{Tool: CaptureTool, Decision: reins.DecisionAllow},
		reins.PolicyRule{Tool: ParityTool, Decision: reins.DecisionAllow},
		reins.PolicyRule{Tool: tools.ApplyPatch, Paths: []string{Crate + "/**"}, Decision: reins.DecisionDefer},
	)
}

// Project is the directory the runs' workspaces are copied from.
func (h *Harness) Project() string { return h.project }

// Agent is the composed agent.
func (h *Harness) Agent() *reins.Agent { return h.agent }

// Task is the task of a run: port the package, on a disposable copy of the project.
func (h *Harness) Task() reins.Task {
	input := map[string]any{"package": Package}
	if h.opts.MaxAttempts > 0 {
		input["max_attempts"] = h.opts.MaxAttempts
	}
	return reins.Task{
		Goal:      "Port the Go package " + Package + " to Rust: the crate in " + Crate + "/ must behave exactly like the Go command.",
		Input:     input,
		Workspace: reins.Disposable(h.project, reins.EffectFSRead, reins.EffectFSWrite, reins.EffectExec),
	}
}

// Start starts a run with the given ID ("" lets the runtime choose).
func (h *Harness) Start(ctx context.Context, id string) (*reins.Run, error) {
	return h.agent.StartWith(ctx, h.Task(), reins.StartOptions{Run: id})
}

// Run is a handle for a run started earlier, perhaps by another process.
func (h *Harness) Run(ctx context.Context, id string) (*reins.Run, error) {
	return h.agent.Run(ctx, id)
}

// Close stops the runtime the harness started.
func (h *Harness) Close() error { return h.agent.Close() }

// Approver decides a pending request: the response, or stop to leave it pending and return.
type Approver func(request reins.PendingRequest) (response reins.Response, stop bool)

// ErrStopped is returned by Drive when the approver stopped.
var ErrStopped = errors.New("harness: stopped at a pending request")

// ApproveCrateEdits is the host's approval in code: it allows a workspace.apply_patch whose
// every path is inside the crate, denies every other approval request, and stops at an input
// request (the controller asks for none). A path is inside the crate when it is a clean,
// relative, slash-separated path under it, outside its build output: "rust/../go/ini.go",
// "rust//src", "/rust/x" and "rust/target/x" are not.
func ApproveCrateEdits(request reins.PendingRequest) (reins.Response, bool) {
	if request.Kind != reins.PendingApproval {
		return reins.Response{}, true
	}
	if request.Tool != tools.ApplyPatch || len(request.Paths) == 0 {
		return reins.Deny().WithReason("only patches of the crate are approved"), false
	}
	for _, file := range request.Paths {
		if !InCrate(file) {
			return reins.Deny().WithReason(fmt.Sprintf("%q is not a file of the crate", file)), false
		}
	}
	return reins.Allow().WithReason("the patch changes only the crate").WithIdentity("host:port-example"), false
}

// InCrate reports whether a workspace path names a file of the crate (see ApproveCrateEdits).
func InCrate(file string) bool {
	return strings.HasPrefix(file, Crate+"/") && path.Clean(file) == file && !strings.ContainsAny(file, "\\\x00") &&
		!strings.HasPrefix(file, Crate+"/target/") && file != Crate+"/target"
}

// StopAtApproval stops at the first pending request.
func StopAtApproval(reins.PendingRequest) (reins.Response, bool) { return reins.Response{}, true }

// Drive follows the run until it is final, answering each pending request with approve. When
// approve stops, it returns the result as it stands and ErrStopped.
func Drive(ctx context.Context, run *reins.Run, approve Approver) (reins.RunResult, error) {
	for {
		result, err := run.Wait(ctx)
		if err != nil {
			return result, err
		}
		if result.Status.Final() {
			return result, nil
		}
		if len(result.Pending) == 0 {
			return result, fmt.Errorf("harness: the run is %s with no pending request", result.Status)
		}
		for _, request := range result.Pending {
			response, stop := approve(request)
			if stop {
				return result, ErrStopped
			}
			if _, err := run.Resolve(ctx, request.ID, response); err != nil && !reins.IsCode(err, reins.CodeAlreadyResolved) {
				return result, err
			}
		}
	}
}

// Delivery is what Deliver did.
type Delivery struct {
	// Diff is the verified diff of the result.
	Diff reins.DiffRef `json:"diff"`
	// Dir is the copy of the project the diff was applied to.
	Dir string `json:"dir"`
	// Files are the paths the diff changed there.
	Files []string `json:"files"`
}

// Deliver is the host's side of the plan's "the host receives the verified diff and chooses
// whether to apply it": it reads the verified diff of a completed run with the binding
// (reins.Run.VerifiedDiff, which checks the digest, size and revisions the result states),
// copies the project to dest (which must not exist) and applies the diff there with the
// binding's applier of protocol section 5.6 (reins.VerifiedDiff.ApplyTo): every path is checked
// against its base digest and mode, and the result against its own, before anything is
// written. The project itself is never changed.
func Deliver(ctx context.Context, run *reins.Run, result reins.RunResult, project, dest string) (Delivery, error) {
	if result.Status != reins.StatusCompleted || len(result.Diffs) != 1 {
		return Delivery{}, fmt.Errorf("harness: nothing to deliver: the run is %s with %d diffs", result.Status, len(result.Diffs))
	}
	ref := result.Diffs[0]
	diff, err := run.VerifiedDiff(ctx, ref)
	if err != nil {
		return Delivery{}, fmt.Errorf("harness: the diff %s: %w", ref.Ref, err)
	}
	if _, err := os.Lstat(dest); err == nil {
		return Delivery{}, fmt.Errorf("harness: %s already exists", dest)
	}
	if err := CopyTree(project, dest); err != nil {
		return Delivery{}, err
	}
	if err := diff.ApplyTo(dest); err != nil {
		return Delivery{}, err
	}
	files := make([]string, 0, len(diff.Files))
	for _, file := range diff.Files {
		files = append(files, file.Path)
	}
	return Delivery{Diff: ref, Dir: dest, Files: files}, nil
}

// Digest is the "sha256:<hex>" digest of content, as verification lines and artifact
// descriptors state it.
func Digest(content []byte) string {
	sum := sha256.Sum256(content)
	return "sha256:" + hex.EncodeToString(sum[:])
}

// CopyTree copies the directories and regular files of source to dest, leaving out build
// output (target) and anything else.
func CopyTree(source, dest string) error {
	return filepath.WalkDir(source, func(path string, entry fs.DirEntry, err error) error {
		if err != nil {
			return err
		}
		relative, err := filepath.Rel(source, path)
		if err != nil {
			return err
		}
		target := filepath.Join(dest, relative)
		switch {
		case entry.IsDir() && entry.Name() == "target" && path != source:
			return filepath.SkipDir
		case entry.IsDir():
			return os.MkdirAll(target, 0o755)
		case entry.Type().IsRegular():
			info, err := entry.Info()
			if err != nil {
				return err
			}
			content, err := os.ReadFile(path)
			if err != nil {
				return err
			}
			return os.WriteFile(target, content, info.Mode().Perm())
		default:
			return nil
		}
	})
}
