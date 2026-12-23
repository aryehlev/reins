// Package tools names the tools built into the Reins runtime and combines them with tools a
// Go host serves and tools of worker processes into the reins.ToolSet of an agent:
//
//	reins.New(reins.Config{
//		Tools: tools.Combine(tools.Editing(), tools.Host(lint)),
//		...
//	})
//
// The built-in tools are those of the runtime's toolbox (docs/reference/tools.md); exec.run exists
// only when the runtime's settings list commands under tools.exec, and the code.* tools
// (docs/reference/lsp.md) only when they name a language server under lsp.servers.
package tools

import (
	"sort"

	reins "github.com/aryehlev/reins/bindings/go"
)

// The tools built into the runtime.
const (
	// Read reads a file of the workspace (fs.read).
	Read = "workspace.read"
	// List lists a directory of the workspace (fs.read).
	List = "workspace.list"
	// Search searches the workspace's files (fs.read).
	Search = "workspace.search"
	// Diff is the change of the workspace against its base (fs.read).
	Diff = "workspace.diff"
	// Write writes a file (fs.write).
	Write = "workspace.write"
	// ApplyPatch applies a unified diff (fs.write).
	ApplyPatch = "workspace.apply_patch"
	// Fork forks the workspace into a new one (fs.read).
	Fork = "workspace.fork"
	// Discard discards the workspace it runs in, a fork or another workspace that is not the
	// run's default; a later use of it is not_found (fs.write; protocol revision 1.4).
	Discard = "workspace.discard"
	// GitStatus is git status of the workspace (fs.read, exec).
	GitStatus = "git.status"
	// GitDiff is git diff (fs.read, exec).
	GitDiff = "git.diff"
	// GitLog is git log (fs.read, exec).
	GitLog = "git.log"
	// GitShow is git show (fs.read, exec).
	GitShow = "git.show"
	// Check runs a check profile (build, tests, ...) and returns its evidence (fs.read, exec).
	Check = "check"
	// CheckList lists the check profiles of the workspace (fs.read).
	CheckList = "check.list"
	// ExecRun runs a command the runtime's settings allow (fs.read, fs.write, exec).
	ExecRun = "exec.run"
	// CodeDefinition finds where a symbol is defined, with a language server (fs.read, exec).
	CodeDefinition = "code.definition"
	// CodeReferences finds every use of a symbol, with a language server (fs.read, exec).
	CodeReferences = "code.references"
	// CodeSymbols lists the symbols of a file or finds them by name, with a language server
	// (fs.read, exec).
	CodeSymbols = "code.symbols"
	// CodeDiagnostics are the errors and warnings a language server sees; a hint, not evidence
	// (fs.read, exec).
	CodeDiagnostics = "code.diagnostics"
)

// effects are the effect classes the built-in tools declare.
var effects = map[string][]string{
	Read:       {reins.EffectFSRead},
	List:       {reins.EffectFSRead},
	Search:     {reins.EffectFSRead},
	Diff:       {reins.EffectFSRead},
	Write:      {reins.EffectFSWrite},
	ApplyPatch: {reins.EffectFSWrite},
	Fork:       {reins.EffectFSRead},
	Discard:    {reins.EffectFSWrite},
	GitStatus:  {reins.EffectFSRead, reins.EffectExec},
	GitDiff:    {reins.EffectFSRead, reins.EffectExec},
	GitLog:     {reins.EffectFSRead, reins.EffectExec},
	GitShow:    {reins.EffectFSRead, reins.EffectExec},
	Check:      {reins.EffectFSRead, reins.EffectExec},
	CheckList:  {reins.EffectFSRead},
	ExecRun:    {reins.EffectFSRead, reins.EffectFSWrite, reins.EffectExec},

	CodeDefinition:  {reins.EffectFSRead, reins.EffectExec},
	CodeReferences:  {reins.EffectFSRead, reins.EffectExec},
	CodeSymbols:     {reins.EffectFSRead, reins.EffectExec},
	CodeDiagnostics: {reins.EffectFSRead, reins.EffectExec},
}

// Builtins are the names of every tool built into the runtime, sorted.
func Builtins() []string {
	names := make([]string, 0, len(effects))
	for name := range effects {
		names = append(names, name)
	}
	sort.Strings(names)
	return names
}

// IsBuiltin reports whether name is a tool built into the runtime.
func IsBuiltin(name string) bool {
	_, ok := effects[name]
	return ok
}

// Effects are the effect classes a built-in tool declares; nil for any other name.
func Effects(name string) []string {
	return append([]string(nil), effects[name]...)
}

// Builtin are built-in tools by name.
func Builtin(names ...string) reins.ToolSet { return reins.BuiltinTools(names...) }

// ReadOnly are the built-in tools that only read: the workspace's files, its diff, git and the
// list of checks.
func ReadOnly() reins.ToolSet {
	return reins.BuiltinTools(Read, List, Search, Diff, GitStatus, GitDiff, GitLog, GitShow, CheckList)
}

// Editing are the tools of the default coding loop: ReadOnly, writing, patching and check.
func Editing() reins.ToolSet {
	return ReadOnly().With(reins.BuiltinTools(Write, ApplyPatch, Check))
}

// Host are tools this host serves on its connection.
func Host(tools ...reins.Tool) reins.ToolSet { return reins.HostTools(tools...) }

// Worker are tools of the worker process name, by their names.
func Worker(name string, worker reins.Worker, names ...string) reins.ToolSet {
	return reins.WorkerTools(name, worker, names...)
}

// Combine joins tool sets; a name in several is listed once, and two different host tools of
// one name are an error the agent reports.
func Combine(sets ...reins.ToolSet) reins.ToolSet {
	var combined reins.ToolSet
	for _, set := range sets {
		combined = combined.With(set)
	}
	return combined
}

// Grants are the effect classes the built-in and host tools of the set declare, sorted: what
// reins.Config.Grants must hold for all of them to run. Worker tools are not included, since
// their specifications are known only to the worker.
func Grants(set reins.ToolSet) []string {
	classes := map[string]bool{}
	for _, name := range set.Names() {
		for _, class := range effects[name] {
			classes[class] = true
		}
	}
	for _, tool := range set.Served() {
		for _, class := range tool.Spec().Effects {
			classes[class] = true
		}
	}
	grants := make([]string, 0, len(classes))
	for class := range classes {
		grants = append(grants, class)
	}
	sort.Strings(grants)
	return grants
}
