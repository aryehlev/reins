package harness

import (
	"encoding/json"
	"fmt"
	"path"
	"sort"
	"strings"

	reins "github.com/aryehlev/reins/bindings/go"
	"github.com/aryehlev/reins/bindings/go/tools"
)

// Names the harness uses on the wire.
const (
	// ControllerName is the name this host serves the migration controller under.
	ControllerName = "port.package"
	// EditorRole is the model role the controller asks for ports.
	EditorRole = "editor"
	// ProposeTool is the tool the editor is offered to propose a port. It is a proposal only:
	// the controller turns it into a patch, applies it in a trial and checks parity.
	ProposeTool = "propose_port"
	// CaptureTool and ParityTool are the tools of the Python parity worker.
	CaptureTool = "capture_go"
	ParityTool  = "parity"
	// ParityChecked is the custom event published after each parity check.
	ParityChecked = "parity.checked"
	// DefaultMaxAttempts bounds the proposals of a run unless the task says otherwise.
	DefaultMaxAttempts = 3
	// maxProposedBytes bounds the content of one proposed file.
	maxProposedBytes = 512 << 10
)

// TaskInput is the controller's input: the task as the host states it.
type TaskInput struct {
	// Task is the goal, for the editor.
	Task string `json:"task"`
	// Package names the Go package (port.json of the workspace names the same).
	Package string `json:"package"`
	// MaxAttempts bounds the editor's proposals; 0 means DefaultMaxAttempts.
	MaxAttempts int `json:"max_attempts,omitempty"`
}

// Output is the output of a run that ported the package.
type Output struct {
	Package  string `json:"package"`
	Attempts int    `json:"attempts"`
	Compared int    `json:"compared"`
	Baseline string `json:"baseline"`
	// Workspace is the trial that holds the candidate revision.
	Workspace string `json:"workspace"`
}

// Report is the value of the parity tool.
type Report struct {
	Passed           bool            `json:"passed"`
	Compared         int             `json:"compared"`
	Matched          int             `json:"matched"`
	Mismatched       []string        `json:"mismatched"`
	SmallestMismatch json.RawMessage `json:"smallest_mismatch"`
	Baseline         string          `json:"baseline"`
}

// manifest is port.json of the workspace.
type manifest struct {
	Package string `json:"package"`
	Go      struct {
		Module string `json:"module"`
	} `json:"go"`
	Rust struct {
		Crate string `json:"crate"`
	} `json:"rust"`
	Corpus string `json:"corpus"`
}

// readResult is the value of workspace.read.
type readResult struct {
	Content   string `json:"content"`
	Encoding  string `json:"encoding"`
	Truncated bool   `json:"truncated"`
}

// Controller is the migration harness, written as straight-line Go: capture the Go behaviour,
// then, up to MaxAttempts times, ask the editor for a port, apply it in a fresh trial forked
// from the same base revision, check parity there and feed the smallest mismatch back, until
// parity holds (finish in the trial, which the verification gate checks) or the attempts run
// out (fail with blocked and the unresolved mismatches). It runs as a script: deterministic
// replay of its journal, so any process that serves it can continue a run.
func Controller() *reins.ScriptController {
	return reins.Script(portPackage).WithJournalLimit(JournalLimit)
}

// JournalLimit bounds the controller's journal. The journal holds the baseline, which carries
// the Go command's output for every corpus input (up to 1 MiB each), so the script's default of
// 1 MiB would fail a run on a corpus with a few large outputs. 6 MiB keeps a decide request (the
// journal plus the newest outcome) under the protocol's 16 MiB line.
const JournalLimit = 6 << 20

// parityArgs are the arguments of a parity check: the baseline's reference when capture_go put it
// as an artifact, the baseline itself otherwise.
func parityArgs(pkg, ref string, baseline json.RawMessage) map[string]any {
	if ref != "" {
		return map[string]any{"package": pkg, "baseline_ref": ref}
	}
	return map[string]any{"package": pkg, "baseline": baseline}
}

func portPackage(ctx *reins.ScriptContext) (reins.Outcome, error) {
	var input TaskInput
	if err := ctx.DecodeTask(&input); err != nil || input.Package == "" {
		return ctx.Blocked("the task input is not a port task", map[string]any{"reason": "bad_input"})
	}
	attempts := input.MaxAttempts
	if attempts <= 0 {
		attempts = DefaultMaxAttempts
	}

	// The Go behaviour first, before any model work.
	captured, err := ctx.Tool(CaptureTool, map[string]any{"package": input.Package})
	if err != nil {
		return blockedBy(ctx, "capturing the Go behaviour failed", "baseline_failed", err)
	}
	var baseline struct {
		Digest string `json:"digest"`
		// Ref is the baseline as an artifact, when the parity worker negotiated the worker
		// capability artifacts (protocol section 7.10): parity then reads it by reference.
		Ref   string `json:"ref"`
		Cases []struct {
			Name string `json:"name"`
		} `json:"cases"`
	}
	if err := captured.Decode(&baseline); err != nil {
		return ctx.Blocked("the baseline cannot be read", map[string]any{"reason": "bad_baseline"})
	}

	// What the editor reads: the Go module and the Rust crate, as port.json lays them out.
	layout, err := readText(ctx, "port.json")
	if err != nil {
		return blockedBy(ctx, "port.json cannot be read", "no_manifest", err)
	}
	var m manifest
	if err := json.Unmarshal([]byte(layout), &m); err != nil || m.Go.Module == "" || m.Rust.Crate == "" {
		return ctx.Blocked("port.json does not describe the package", map[string]any{"reason": "bad_manifest"})
	}
	listed, err := ctx.Tool(tools.List, map[string]any{})
	if err != nil {
		return blockedBy(ctx, "the workspace cannot be listed", "no_listing", err)
	}
	var listing struct {
		Files []string `json:"files"`
	}
	if err := listed.Decode(&listing); err != nil {
		return ctx.Blocked("the listing cannot be read", map[string]any{"reason": "bad_listing"})
	}
	goFiles, rustFiles := map[string]string{}, map[string]string{}
	goPrefix, rustPrefix := m.Go.Module+"/", m.Rust.Crate+"/"
	for _, file := range listing.Files {
		var into map[string]string
		switch {
		case strings.HasPrefix(file, goPrefix):
			into = goFiles
		case strings.HasPrefix(file, rustPrefix):
			into = rustFiles
		default:
			continue
		}
		content, err := readText(ctx, file)
		if err != nil {
			return blockedBy(ctx, "a source file cannot be read", "unreadable_source", err)
		}
		into[file] = content
	}

	var turns []turn
	var last Report
	for attempt := 1; ; attempt++ {
		request := editorRequest(input, m, goFiles, rustFiles, len(baseline.Cases), turns)
		answer, err := ctx.Model(EditorRole, request)
		if err != nil {
			return blockedBy(ctx, "the editor failed", "editor_failed", err)
		}
		var chat reins.ChatOutput
		if err := json.Unmarshal(answer, &chat); err != nil {
			return ctx.Blocked("the editor's answer is not a chat output", map[string]any{"reason": "bad_answer"})
		}
		current := turn{answer: chat}
		files, problem := proposal(chat, rustPrefix)
		current.call = proposalCall(chat)
		var patch string
		if problem == "" {
			patch = WholeFilePatch(rustFiles, files)
			if patch == "" {
				problem = "The proposal does not change the crate."
			}
		}
		if problem == "" {
			forked, err := ctx.Tool(tools.Fork, map[string]any{})
			if err != nil {
				return blockedBy(ctx, "a trial workspace cannot be created", "no_trial", err)
			}
			var trial struct {
				Workspace string `json:"workspace"`
			}
			if err := forked.Decode(&trial); err != nil || trial.Workspace == "" {
				return ctx.Blocked("the trial workspace has no identifier", map[string]any{"reason": "bad_trial"})
			}
			if _, err := ctx.ToolIn(trial.Workspace, tools.ApplyPatch, map[string]any{"patch": patch}); err != nil {
				code := reins.CodeOf(err)
				if code == reins.CodeDenied || code == reins.CodeRequestExpired || code == reins.CodeRequestInvalidated {
					// The host or the policy said no: that is final for this run.
					return blockedBy(ctx, "the patch was not approved", "patch_not_approved", err)
				}
				problem = "The patch could not be applied: " + err.Error()
			} else {
				checked, err := ctx.ToolIn(trial.Workspace, ParityTool, parityArgs(input.Package, baseline.Ref, captured.Value))
				if err != nil {
					return blockedBy(ctx, "the parity check failed to run", "parity_unavailable", err)
				}
				if err := checked.Decode(&last); err != nil {
					return ctx.Blocked("the parity report cannot be read", map[string]any{"reason": "bad_report"})
				}
				ctx.Emit(ParityChecked, map[string]any{
					"attempt":    attempt,
					"passed":     last.Passed,
					"compared":   last.Compared,
					"matched":    last.Matched,
					"mismatched": last.Mismatched,
				})
				if last.Passed {
					return ctx.SuccessIn(trial.Workspace, Output{
						Package:   input.Package,
						Attempts:  attempt,
						Compared:  last.Compared,
						Baseline:  baseline.Digest,
						Workspace: trial.Workspace,
					})
				}
				problem = describeMismatch(last)
			}
		}
		current.feedback = problem
		turns = append(turns, current)
		if attempt >= attempts {
			data := map[string]any{"reason": "parity_failed", "attempts": attempt, "feedback": problem}
			if last.Compared > 0 || last.SmallestMismatch != nil {
				// The unresolved exceptions: what still differs, and the smallest case.
				data["unresolved"] = last.Mismatched
				data["smallest_mismatch"] = last.SmallestMismatch
			}
			return ctx.Blocked(fmt.Sprintf("parity still fails after %d attempts", attempt), data)
		}
	}
}

// turn is one earlier attempt: the editor's answer and what came of it.
type turn struct {
	answer   reins.ChatOutput
	call     string
	feedback string
}

func blockedBy(ctx *reins.ScriptContext, message, reason string, err error) (reins.Outcome, error) {
	data := map[string]any{"reason": reason}
	if failure, ok := err.(*reins.Error); ok {
		data["cause"] = failure
	} else {
		data["cause"] = map[string]any{"code": string(reins.CodeInternal), "message": err.Error()}
	}
	return ctx.Blocked(message, data)
}

func readText(ctx *reins.ScriptContext, file string) (string, error) {
	read, err := ctx.Tool(tools.Read, map[string]any{"path": file, "max_bytes": 1 << 20})
	if err != nil {
		return "", err
	}
	var result readResult
	if err := read.Decode(&result); err != nil {
		return "", err
	}
	if result.Encoding != "utf-8" || result.Truncated {
		return "", fmt.Errorf("%s is not a text file of at most 1 MiB", file)
	}
	return result.Content, nil
}

// proposal reads the editor's proposed files. Everything in a model's answer is untrusted: a
// proposal must name files inside the crate, each once, with text content of bounded size.
func proposal(chat reins.ChatOutput, crate string) ([]ProposedFile, string) {
	var call *reins.ProposedCall
	for i := range chat.ToolCalls {
		if chat.ToolCalls[i].Name == ProposeTool {
			call = &chat.ToolCalls[i]
			break
		}
	}
	if call == nil {
		return nil, "No proposal: call " + ProposeTool + " with the complete content of each file you change."
	}
	var args struct {
		Files []ProposedFile `json:"files"`
	}
	if err := json.Unmarshal(call.Args, &args); err != nil || len(args.Files) == 0 {
		return nil, "The " + ProposeTool + " arguments must be {\"files\": [{\"path\", \"content\"}, ...]} with at least one file."
	}
	seen := map[string]bool{}
	for _, file := range args.Files {
		clean := path.Clean(file.Path)
		if clean != file.Path || !strings.HasPrefix(file.Path, crate) || strings.Contains(file.Path, "..") ||
			strings.HasPrefix(file.Path, crate+"target/") || strings.ContainsAny(file.Path, "\\\x00") {
			return nil, fmt.Sprintf("The path %q is not a file of the crate: propose files under %s only.", file.Path, crate)
		}
		if seen[file.Path] {
			return nil, fmt.Sprintf("The path %q is proposed twice.", file.Path)
		}
		seen[file.Path] = true
		if len(file.Content) > maxProposedBytes {
			return nil, fmt.Sprintf("The content of %s is larger than %d bytes.", file.Path, maxProposedBytes)
		}
	}
	return args.Files, ""
}

func proposalCall(chat reins.ChatOutput) string {
	for _, call := range chat.ToolCalls {
		if call.Name == ProposeTool {
			return call.ID
		}
	}
	return ""
}

// describeMismatch is the feedback for the editor: the smallest input on which the Rust and the
// Go implementation differ, with both outputs.
func describeMismatch(report Report) string {
	var mismatch struct {
		Kind      string `json:"kind"`
		Case      string `json:"case"`
		Input     string `json:"input"`
		Encoding  string `json:"input_encoding"`
		Truncated bool   `json:"input_truncated"`
		Offset    *int   `json:"offset"`
		Expected  struct {
			ExitCode  int    `json:"exit_code"`
			Stdout    string `json:"stdout"`
			Truncated bool   `json:"truncated"`
		} `json:"expected"`
		Actual struct {
			ExitCode  *int   `json:"exit_code"`
			Stdout    string `json:"stdout"`
			Stderr    string `json:"stderr"`
			Killed    string `json:"killed"`
			Truncated bool   `json:"truncated"`
		} `json:"actual"`
		Log string `json:"log"`
	}
	if err := json.Unmarshal(report.SmallestMismatch, &mismatch); err != nil {
		return "Parity failed, and the report cannot be read."
	}
	if mismatch.Kind == "build" {
		return "The Rust crate does not build:\n" + mismatch.Log
	}
	var out strings.Builder
	fmt.Fprintf(&out, "Parity failed: %d of %d corpus outputs match. The smallest mismatched input is %s",
		report.Matched, report.Compared, mismatch.Case)
	if mismatch.Offset != nil {
		fmt.Fprintf(&out, " (byte %d of the output differs)", *mismatch.Offset)
	}
	out.WriteString(".\n\nInput")
	if mismatch.Encoding == "base64" {
		out.WriteString(" (base64)")
	}
	fmt.Fprintf(&out, "%s:\n%s\nExpected output of the Go command (exit status %d)%s:\n%s\nOutput of the Rust command",
		cut(mismatch.Truncated), fence(mismatch.Input), mismatch.Expected.ExitCode, cut(mismatch.Expected.Truncated), fence(mismatch.Expected.Stdout))
	switch {
	case mismatch.Actual.ExitCode != nil:
		fmt.Fprintf(&out, " (exit status %d)", *mismatch.Actual.ExitCode)
	case mismatch.Actual.Killed != "":
		fmt.Fprintf(&out, " (stopped: %s)", mismatch.Actual.Killed)
	}
	fmt.Fprintf(&out, "%s:\n%s", cut(mismatch.Actual.Truncated), fence(mismatch.Actual.Stdout))
	if mismatch.Actual.Stderr != "" {
		fmt.Fprintf(&out, "Its standard error:\n%s", fence(mismatch.Actual.Stderr))
	}
	if len(report.Mismatched) > 1 {
		fmt.Fprintf(&out, "Other mismatched inputs: %s.\n", strings.Join(report.Mismatched[1:], ", "))
	}
	return out.String()
}

// cut notes that the parity worker sent only the beginning of a text.
func cut(truncated bool) string {
	if truncated {
		return ", its beginning only"
	}
	return ""
}

func fence(text string) string {
	return "```\n" + text + "\n```\n"
}

const editorSystem = `You port Go packages to Rust. The Rust crate must behave exactly like the Go command for every input: the same standard output byte for byte and the same exit status. A parity checker runs both over a corpus of inputs and reports the smallest input on which they differ.

Answer by calling ` + ProposeTool + ` once, with the complete new content of every file of the Rust crate you change. Change only files of the crate; never change the Go code or the corpus. The crate has no dependencies and must stay that way.`

// proposeSchema is the input schema of the propose_port tool the editor is offered.
var proposeSchema = map[string]any{
	"type": "object",
	"properties": map[string]any{
		"files": map[string]any{
			"type": "array",
			"items": map[string]any{
				"type": "object",
				"properties": map[string]any{
					"path":    map[string]any{"type": "string", "description": "Workspace-relative path of a file of the Rust crate."},
					"content": map[string]any{"type": "string", "description": "The complete new content of the file."},
				},
				"required":             []string{"path", "content"},
				"additionalProperties": false,
			},
			"minItems": 1,
		},
	},
	"required":             []string{"files"},
	"additionalProperties": false,
}

// editorRequest is the canonical chat request for the next attempt: the sources, then each
// earlier proposal and its feedback as a tool result.
func editorRequest(input TaskInput, m manifest, goFiles, rustFiles map[string]string, cases int, turns []turn) reins.ChatRequest {
	var first strings.Builder
	task := input.Task
	if task == "" {
		task = "Port the Go package " + input.Package + " to Rust."
	}
	fmt.Fprintf(&first, "%s\n\nThe Go module is in %s/ and the Rust crate in %s/. The parity checker compares the two commands on %d corpus inputs in %s/.\n",
		task, m.Go.Module, m.Rust.Crate, cases, m.Corpus)
	for _, group := range []map[string]string{goFiles, rustFiles} {
		names := make([]string, 0, len(group))
		for name := range group {
			names = append(names, name)
		}
		sort.Strings(names)
		for _, name := range names {
			fmt.Fprintf(&first, "\n%s:\n%s", name, fence(group[name]))
		}
	}
	messages := []reins.Message{reins.UserText(first.String())}
	for _, t := range turns {
		var blocks []reins.ContentBlock
		if strings.TrimSpace(t.answer.Text) != "" {
			blocks = append(blocks, reins.TextBlock(t.answer.Text))
		}
		if t.call != "" {
			for _, call := range t.answer.ToolCalls {
				if call.ID == t.call {
					blocks = append(blocks, reins.ContentBlock{Type: reins.BlockToolUse, ID: call.ID, Name: call.Name, Input: call.Args})
				}
			}
		}
		if len(blocks) == 0 {
			blocks = append(blocks, reins.TextBlock("(no answer)"))
		}
		messages = append(messages, reins.Message{Role: reins.RoleAssistant, Blocks: blocks})
		if t.call != "" {
			messages = append(messages, reins.Message{Role: reins.RoleUser, Blocks: []reins.ContentBlock{
				reins.ToolResultBlock(t.call, t.feedback, true),
			}})
		} else {
			messages = append(messages, reins.UserText(t.feedback))
		}
	}
	return reins.ChatRequest{
		System:    editorSystem,
		Messages:  messages,
		Tools:     []reins.ChatTool{{Name: ProposeTool, Description: "Propose the complete new content of files of the Rust crate.", InputSchema: proposeSchema}},
		MaxTokens: 16000,
	}
}
