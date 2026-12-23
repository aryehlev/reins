package reins_test

// Agents end to end: one that repairs a file in a disposable workspace with coding.Repair, a served model
// and a check of the host, gates that name checks of the run, and run IDs that the host chooses.

import (
	"context"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
	"time"

	reins "github.com/aryehlev/reins/bindings/go"
	"github.com/aryehlev/reins/bindings/go/coding"
	"github.com/aryehlev/reins/bindings/go/internal/jsonx"
	"github.com/aryehlev/reins/bindings/go/internal/schema"
	"github.com/aryehlev/reins/bindings/go/tools"
)

// lintTool is a host tool that reports a passing "lint" evidence.
var lintTool = reins.NewTool(reins.ToolSpec{
	Name:        "lint",
	Description: "Lint the workspace.",
	InputSchema: map[string]any{"type": "object"},
	Effects:     []string{reins.EffectFSRead},
}, func(ctx context.Context, call reins.ToolCall, progress func(any)) (reins.ToolResult, error) {
	return reins.ToolResult{
		Value:    map[string]any{"ok": true},
		Evidence: []reins.Evidence{{Name: "lint", Passed: true, Summary: "clean"}},
	}, nil
})

// configJSON is the run configuration as JSON, validated against the protocol's schema.
func configJSON(t *testing.T, config reins.RunConfig) map[string]any {
	t.Helper()
	data, err := json.Marshal(config)
	if err != nil {
		t.Fatal(err)
	}
	var value map[string]any
	if err := json.Unmarshal(data, &value); err != nil {
		t.Fatal(err)
	}
	tree, err := jsonx.Decode(data)
	if err != nil {
		t.Fatal(err)
	}
	if err := schema.Default().Validate(schema.Def("config.schema.json", "RunConfig"), tree); err != nil {
		t.Fatalf("the composed configuration does not validate: %v\n%s", err, data)
	}
	return value
}

func TestTheComposedConfigurationOfThePlansSketch(t *testing.T) {
	agent := reins.New(reins.Config{
		Model:    reins.Anthropic("model-a"),
		Context:  coding.RepoContext(coding.MaxEntries(200), coding.Rules("AGENTS.md")),
		Tools:    tools.Combine(tools.Editing(), tools.Host(lintTool), tools.Builtin(tools.Check)),
		Loop:     coding.Repair(coding.MaxRepairs(2), coding.Checks("lint")),
		Verify:   coding.Require("parity"),
		Policy:   reins.StaticPolicy(reins.DecisionAllow),
		Grants:   []string{reins.EffectFSRead, reins.EffectFSWrite, reins.EffectExec},
		MaxSteps: 24,
	})
	config, err := agent.RunConfig()
	if err != nil {
		t.Fatal(err)
	}
	value := configJSON(t, config)
	controller := value["controller"].(map[string]any)
	if controller["kind"] != "builtin" || controller["name"] != "coding.repair" {
		t.Fatalf("controller %v", controller)
	}
	options := controller["options"].(map[string]any)
	// The loop's own check comes first, then the gate's name: "parity" resolves to the tool
	// check, which the run has, so it becomes a check of the loop (Repair::configure).
	if !reflect.DeepEqual(options["checks"], []any{"lint", "parity"}) || options["max_repairs"] != float64(2) {
		t.Fatalf("options %v", options)
	}
	if verify := value["verify"].(map[string]any)["require"]; !reflect.DeepEqual(verify, []any{"parity", "lint"}) {
		t.Fatalf("verify %v", verify)
	}
	if models := value["models"].(map[string]any); models["coder"].(map[string]any)["provider"] != "anthropic" {
		t.Fatalf("models %v", models)
	}
	if budget := value["budget"].(map[string]any); budget["max_steps"] != float64(24) {
		t.Fatalf("budget %v", budget)
	}
	wantTools := []any{"workspace.read", "workspace.list", "workspace.search", "workspace.diff", "git.status",
		"git.diff", "git.log", "git.show", "check.list", "workspace.write", "workspace.apply_patch", "check", "lint"}
	if !reflect.DeepEqual(value["tools"], wantTools) {
		t.Fatalf("tools %v", value["tools"])
	}
	contextSettings := value["context"].(map[string]any)
	if contextSettings["builder"] != "coding.repo" ||
		!reflect.DeepEqual(contextSettings["options"], map[string]any{"repo_context": map[string]any{
			"max_entries": float64(200), "rules": []any{"AGENTS.md"}}}) {
		t.Fatalf("context %v", contextSettings)
	}
	if got := tools.Grants(tools.Combine(tools.ReadOnly(), tools.Host(lintTool))); !reflect.DeepEqual(got, []string{"exec", "fs.read"}) {
		t.Fatalf("grants %v", got)
	}
}

// TestTheLanguageServerToolsAreBuiltInButInNoSet: they run programs, and exist only when the
// runtime's settings name a server. A set that is used without knowing the settings must not hold
// them, or the runtime refuses the run.
func TestTheLanguageServerToolsAreBuiltInButInNoSet(t *testing.T) {
	code := []string{tools.CodeDefinition, tools.CodeDiagnostics, tools.CodeReferences, tools.CodeSymbols}
	var listed []string
	for _, name := range tools.Builtins() {
		if strings.HasPrefix(name, "code.") {
			listed = append(listed, name)
		}
	}
	if !reflect.DeepEqual(listed, code) {
		t.Fatalf("built-in tools %v", listed)
	}
	if got := tools.Grants(tools.Builtin(code...)); !reflect.DeepEqual(got, []string{"exec", "fs.read"}) {
		t.Fatalf("grants %v", got)
	}
	for _, name := range code {
		if tools.Editing().Has(name) {
			t.Fatalf("tools.Editing() holds %s", name)
		}
	}
}

// TestRepairWithOnlyChecks composes coding.Repair whose only options are checks, given to the
// loop or by the gate: the controller's options hold just the checks.
func TestRepairWithOnlyChecks(t *testing.T) {
	for name, config := range map[string]reins.Config{
		"loop": {Tools: tools.Combine(tools.Editing(), tools.Builtin(tools.Check)), Loop: coding.Repair(coding.Checks("check"))},
		"gate": {Tools: tools.Combine(tools.Editing(), tools.Builtin(tools.Check)), Loop: coding.Repair(), Verify: coding.Require("unit")},
	} {
		composed, err := reins.New(config).RunConfig()
		if err != nil {
			t.Fatalf("%s: %v", name, err)
		}
		value := configJSON(t, composed)
		options := value["controller"].(map[string]any)["options"]
		want := map[string]any{"checks": []any{"check"}}
		wantVerify := []any{"check"}
		if name == "gate" {
			want = map[string]any{"checks": []any{"unit"}}
			wantVerify = []any{"unit"}
		}
		if !reflect.DeepEqual(options, want) {
			t.Fatalf("%s: options %v", name, options)
		}
		if verify := value["verify"].(map[string]any)["require"]; !reflect.DeepEqual(verify, wantVerify) {
			t.Fatalf("%s: verify %v", name, verify)
		}
	}
}

func TestCompositionErrors(t *testing.T) {
	cases := []struct {
		name   string
		config reins.Config
		want   string
	}{
		{"no loop", reins.Config{}, "Config.Loop is empty"},
		{"a check tool the run lacks", reins.Config{
			Tools: tools.ReadOnly(),
			Loop:  coding.Repair(coding.CheckCall("fmt", "exec.run", nil)),
		}, "the loop uses the tool exec.run"},
		{"an offered tool the run lacks", reins.Config{
			Tools: tools.ReadOnly(),
			Loop:  coding.Review(coding.OfferTools(tools.Read, tools.Write)),
		}, "the loop uses the tool workspace.write"},
		{"a repair option given to the reviewer", reins.Config{
			Tools: tools.ReadOnly(),
			Loop:  coding.Review(coding.MaxRepairs(1)),
		}, "max_repairs is not an option of coding.review"},
		{"a review option given to the loop", reins.Config{
			Tools: tools.ReadOnly(),
			Loop:  coding.Repair(coding.MaxCorrections(1)),
		}, "max_corrections is not an option of coding.repair"},
		{"two host tools of one name", reins.Config{
			Tools: tools.Combine(tools.Host(lintTool), tools.Host(reins.NewTool(lintTool.Spec(), nil))),
			Loop:  reins.BuiltinLoop("one-pass", nil),
		}, `two different host tools are named "lint"`},
		{"a role bound twice", reins.Config{
			Model:  reins.Replay("recorded"),
			Models: map[string]reins.ModelBinding{"coder": reins.Replay("other")},
			Loop:   coding.Repair(),
		}, `the model role "coder" is bound by Config.Model and Config.Models`},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			_, err := reins.New(tc.config).RunConfig()
			if err == nil || !strings.Contains(err.Error(), tc.want) {
				t.Fatalf("got %v, want an error with %q", err, tc.want)
			}
			// Composition errors are validation_failed in every binding.
			if !reins.IsCode(err, reins.CodeValidationFailed) {
				t.Fatalf("%v is not validation_failed", err)
			}
		})
	}
	// The same host tool given twice is one tool.
	set := tools.Combine(tools.Host(lintTool), tools.Host(lintTool))
	if set.Err() != nil || len(set.Served()) != 1 {
		t.Fatalf("%v %d", set.Err(), len(set.Served()))
	}
	// The reviewer's role defaults to "reviewer".
	config, err := reins.New(reins.Config{
		Model: reins.Replay("recorded"), Tools: tools.ReadOnly(), Loop: coding.Review(coding.MaxCorrections(1)),
	}).RunConfig()
	if err != nil {
		t.Fatal(err)
	}
	if _, ok := config.Models["reviewer"]; !ok {
		t.Fatalf("models %v", config.Models)
	}
	configJSON(t, config)
}

func TestAnAgentRejectsAStoreForAGivenClient(t *testing.T) {
	client, _ := connect(t, reins.Options{})
	agent := reins.New(reins.Config{
		Client: client,
		Store:  reins.MemoryStore(),
		Loop:   reins.BuiltinLoop("one-pass", nil),
	})
	if _, err := agent.Start(timeout(t), reins.Task{Goal: "x"}); err == nil || !strings.Contains(err.Error(), "Config.Store") ||
		!reins.IsCode(err, reins.CodeValidationFailed) {
		t.Fatalf("got %v", err)
	}
	// A connection that did not negotiate the host capability provide cannot add the
	// controller the loop needs, so the agent refuses it.
	plain, _ := connect(t, reins.Options{Capabilities: []string{reins.CapModel, reins.CapTool, reins.CapFinish, reins.CapFail}})
	agent = reins.New(reins.Config{Client: plain, Loop: reins.HostLoop("finisher", finisher)})
	if _, err := agent.Start(timeout(t), reins.Task{Goal: "x"}); err == nil ||
		!strings.Contains(err.Error(), "controller finisher") || !reins.IsCode(err, reins.CodeValidationFailed) {
		t.Fatalf("got %v", err)
	}
	if err := agent.Close(); err != nil {
		t.Fatal(err)
	}
	if client.Err() != nil || plain.Err() != nil {
		t.Fatalf("the agent closed a client it did not open: %v %v", client.Err(), plain.Err())
	}
}

// G2: a given client that negotiated the host capability provide does not serve the loop's
// controller; the agent provides it on that connection instead of refusing the client, and the
// run is decided by it.
func TestAnAgentProvidesWhatAGivenClientLacks(t *testing.T) {
	client, tr := connect(t, reins.Options{})
	if !client.HasCapability(reins.CapProvide) {
		t.Fatalf("the connection did not negotiate provide: %v", client.Capabilities())
	}
	agent := reins.New(reins.Config{Client: client, Loop: reins.HostLoop("finisher", finisher)})
	ctx := timeout(t)
	run, err := agent.Start(ctx, reins.Task{Goal: "echo"})
	if err != nil {
		t.Fatalf("Start: %v", err)
	}
	result, err := run.Wait(ctx)
	if err != nil || result.Status != reins.StatusCompleted {
		t.Fatalf("%+v %v", result, err)
	}
	if !tr.sent("provide") {
		t.Fatalf("no provide was sent:\n%s", strings.Join(tr.transcript(), "\n"))
	}
	// The second agent finds the controller served and provides nothing more.
	again := reins.New(reins.Config{Client: client, Loop: reins.HostLoop("finisher", finisher)})
	if _, err := again.Start(ctx, reins.Task{Goal: "echo"}); err != nil {
		t.Fatalf("Start: %v", err)
	}
}

// A name says which implementation decides a run: an agent refuses a client that serves something else under a
// name it needs, or its runs would get the other agent's.
func TestAnAgentRefusesANameThatTheClientServesSomethingElseUnder(t *testing.T) {
	client, _ := connect(t, reins.Options{})
	script := func() reins.Controller {
		return reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) { return ctx.Success("done") })
	}
	model := func(context.Context, reins.ModelCall, func(any)) (any, error) { return "a", nil }
	policy := func(context.Context, reins.PolicyQuery) (reins.PolicyDecision, error) {
		return reins.PolicyDecision{Decision: "allow"}, nil
	}
	lint := reins.NewTool(reins.ToolSpec{Name: "lint"}, nil)
	config := reins.Config{
		Client: client,
		Loop:   reins.HostLoop("mine", script()),
		Model:  reins.ServedModel("m", reins.ModelFunc(model)),
		Tools:  tools.Host(lint),
		Policy: reins.ServedPolicy("gate", reins.PolicyFunc(policy)),
	}
	connected := func(change func(*reins.Config)) error {
		mine := config
		change(&mine)
		_, err := reins.New(mine).Connect(timeout(t))
		return err
	}
	for name, change := range map[string]func(*reins.Config){
		"the same parts": func(*reins.Config) {},
		"the functions once more": func(c *reins.Config) {
			c.Model = reins.ServedModel("m", reins.ModelFunc(model))
			c.Policy = reins.ServedPolicy("gate", reins.PolicyFunc(policy))
		},
		"other names": func(c *reins.Config) { c.Loop = reins.HostLoop("yours", script()) },
	} {
		if err := connected(change); err != nil {
			t.Errorf("%s: %v", name, err)
		}
	}
	for item, change := range map[string]func(*reins.Config){
		"controller mine": func(c *reins.Config) { c.Loop = reins.HostLoop("mine", script()) },
		"model m": func(c *reins.Config) {
			c.Model = reins.ServedModel("m", reins.ModelFunc(func(context.Context, reins.ModelCall, func(any)) (any, error) { return "b", nil }))
		},
		"tool lint":   func(c *reins.Config) { c.Tools = tools.Host(reins.NewTool(reins.ToolSpec{Name: "lint"}, nil)) },
		"policy gate": func(c *reins.Config) { c.Policy = reins.ServedPolicy("gate", &strict{}) },
	} {
		if err := connected(change); !reins.IsCode(err, reins.CodeValidationFailed) ||
			!strings.Contains(err.Error(), "something else under the same name (["+item+"])") {
			t.Errorf("%s: %v", item, err)
		}
	}
}

type strict struct{ calls int }

func (*strict) Decide(context.Context, reins.PolicyQuery) (reins.PolicyDecision, error) {
	return reins.PolicyDecision{Decision: "deny"}, nil
}

// Agents on one client that need the same controller take turns: until the runtime took the provide of
// the first, the second starts nothing, because the runtime would refuse its run; and a provide that
// failed is sent again.
func TestAgentsOnAGivenClientWaitForItsProvide(t *testing.T) {
	client, fake := attachWireListing(t, reins.Options{}, reins.CapProvide)
	start := func(ctx context.Context) error {
		agent := reins.New(reins.Config{Client: client, Loop: reins.HostLoop("finisher", finisher)})
		_, err := agent.Start(ctx, reins.Task{Goal: "echo"})
		return err
	}
	refuse := func(request map[string]any, code reins.Code) {
		fake.send(map[string]any{"v": 1, "id": request["id"], "error": map[string]any{"code": code, "message": "no"}})
	}
	first := make(chan error, 1)
	go func() { first <- start(timeout(t)) }()
	request, index := fake.await(0, 10*time.Second, op("provide"))
	short, cancel := context.WithTimeout(context.Background(), 100*time.Millisecond)
	defer cancel()
	if err := start(short); !errors.Is(err, context.DeadlineExceeded) {
		t.Fatalf("the second agent did not wait: %v", err)
	}
	if sent := fake.all(); len(sent) != index+1 {
		t.Fatalf("the second agent sent %v", sent[index+1:])
	}
	refuse(request, reins.CodeInternal)
	if err := <-first; !reins.IsCode(err, reins.CodeInternal) {
		t.Fatalf("the provide failed, and Start answered %v", err)
	}

	go func() { first <- start(timeout(t)) }()
	request, index = fake.await(index+1, 10*time.Second, op("provide"))
	fake.send(map[string]any{"v": 1, "id": request["id"], "result": map[string]any{"provides": map[string]any{
		"controllers": []string{"finisher"}, "tools": []string{}, "models": []string{},
		"policies": []string{}, "context_builders": []string{}, "observers": []string{},
	}}})
	request, _ = fake.await(index+1, 10*time.Second, op("start"))
	refuse(request, reins.CodeConflict)
	if err := <-first; !reins.IsCode(err, reins.CodeConflict) {
		t.Fatalf("Start answered %v", err)
	}
}

// A model that only a fallback names is served like a primary one, and two different models of one name are
// refused wherever they are bound.
func TestAnAgentServesTheModelsOfItsFallbacks(t *testing.T) {
	needRuntime(t)
	down := reins.ServedModel("down", reins.ModelFunc(func(context.Context, reins.ModelCall, func(any)) (any, error) {
		return nil, &reins.Error{Code: reins.CodeModelFailed, Message: "down"}
	}))
	backup := reins.ServedModel("backup", reins.ModelFunc(func(_ context.Context, call reins.ModelCall, _ func(any)) (any, error) {
		return reins.ChatOutput{Text: "answered by " + call.Provider, Stop: reins.StopEnd}, nil
	}))
	down.Fallback = []reins.ModelTarget{backup.Target()}
	start := func(models map[string]reins.ModelBinding) (reins.RunResult, error) {
		agent := reins.New(reins.Config{
			Runtime: reins.Options{Runtime: runtimePath, Logf: t.Logf, Stderr: testWriter{t}},
			Model:   down, Models: models, Loop: reins.BuiltinLoop("one-pass", nil),
		})
		defer agent.Close()
		run, err := agent.Start(timeout(t), reins.Task{Goal: "x"})
		if err != nil {
			return reins.RunResult{}, err
		}
		return run.Wait(timeout(t))
	}
	// The same model as the binding of another role is one model.
	for name, models := range map[string]map[string]reins.ModelBinding{"fallback only": nil, "another role": {"critic": backup}} {
		result, err := start(models)
		if err != nil || result.Status != reins.StatusCompleted || !strings.Contains(string(result.Output), "answered by backup") {
			t.Fatalf("%s: %+v %s %v", name, result, result.Output, err)
		}
	}
	other := reins.ServedModel("backup", reins.ModelFunc(func(context.Context, reins.ModelCall, func(any)) (any, error) {
		return nil, errors.New("another model")
	}))
	critic := reins.Replay("recorded")
	critic.Fallback = []reins.ModelTarget{other.Target()}
	for name, binding := range map[string]reins.ModelBinding{"primary": other, "fallback": critic} {
		_, err := start(map[string]reins.ModelBinding{"critic": binding})
		if !reins.IsCode(err, reins.CodeValidationFailed) || !strings.Contains(err.Error(), `two different served models are named "backup"`) {
			t.Fatalf("%s: %v", name, err)
		}
	}
}

// Two closures of one function literal are two models, although they share their code: an agent refuses them
// under one name instead of serving only the first. One pointer in two bindings is one model.
func TestTwoClosuresAreTwoModels(t *testing.T) {
	needRuntime(t)
	var saying []reins.ModelBinding
	for _, text := range []string{"a", "b"} { // a loop: a function that returns a closure may be inlined, with its code
		saying = append(saying, reins.ServedModel("mine", reins.ModelFunc(func(context.Context, reins.ModelCall, func(any)) (any, error) {
			return reins.ChatOutput{Text: text, Stop: reins.StopEnd}, nil
		})))
	}
	connect := func(coder, critic reins.ModelBinding) error {
		agent := reins.New(reins.Config{
			Runtime: reins.Options{Runtime: runtimePath, Logf: t.Logf, Stderr: testWriter{t}},
			Model:   coder, Models: map[string]reins.ModelBinding{"critic": critic}, Loop: reins.BuiltinLoop("one-pass", nil),
		})
		defer agent.Close()
		_, err := agent.Connect(timeout(t))
		return err
	}
	err := connect(saying[0], saying[1])
	if !reins.IsCode(err, reins.CodeValidationFailed) || !strings.Contains(err.Error(), "the value of one ServedModel call for all roles") {
		t.Fatalf("two closures: %v", err)
	}
	pointer := &answers{}
	for name, bindings := range map[string][2]reins.ModelBinding{
		"one binding": {saying[0], saying[0]},
		"one pointer": {reins.ServedModel("mine", pointer), reins.ServedModel("mine", pointer)},
	} {
		if err := connect(bindings[0], bindings[1]); err != nil {
			t.Fatalf("%s: %v", name, err)
		}
	}
}

// A fallback has no fallbacks of its own: the runtime refuses a binding that has some instead of a run that
// never tries them.
func TestAFallbackWithFallbacksIsRefused(t *testing.T) {
	needRuntime(t)
	second := reins.Replay("second")
	second.Fallback = []reins.ModelTarget{reins.Replay("third").Target()}
	first := reins.Replay("first")
	first.Fallback = []reins.ModelTarget{second.Target()}
	agent := reins.New(reins.Config{
		Runtime: reins.Options{Runtime: runtimePath, Logf: t.Logf, Stderr: testWriter{t}},
		Model:   first, Loop: reins.BuiltinLoop("one-pass", nil),
	})
	defer agent.Close()
	_, err := agent.Start(timeout(t), reins.Task{Goal: "x"})
	var failure *reins.Error
	if !errors.As(err, &failure) || failure.Code != reins.CodeInvalidMessage ||
		failure.Data["path"] != "/params/config/models/coder/fallback/0/fallback" {
		t.Fatalf("Start: %v", err)
	}
}

// Over HTTP an agent serves what its configuration needs under the worker name of the client. The error for a
// client without one says so.
func TestAnAgentNeedsAWorkerNameOverHTTP(t *testing.T) {
	server := startHTTP(t, nil)
	client, _ := connectHTTP(t, server, reins.HTTPOptions{})
	agent := reins.New(reins.Config{
		Client: client,
		Model:  playing(),
		Tools:  tools.Host(lintTool),
		Loop:   reins.HostLoop("finisher", finisher),
	})
	_, err := agent.Start(timeout(t), reins.Task{Goal: "x"})
	if !reins.IsCode(err, reins.CodeValidationFailed) || !strings.Contains(err.Error(), "HTTPOptions.Worker") ||
		!strings.Contains(err.Error(), "[controller finisher model scripted tool lint]") || strings.Contains(err.Error(), "capability provide") {
		t.Fatalf("Start: %v", err)
	}
}

// The runtime may be on another system than this process: only a path that is relative by the rules of both
// kinds of systems is taken from the current directory.
func TestAWorkspaceTakesARelativeDirectory(t *testing.T) {
	t.Chdir(t.TempDir())
	here, err := os.Getwd()
	if err != nil {
		t.Fatal(err)
	}
	for root, want := range map[string]string{
		"project":         filepath.Join(here, "project"),
		"path/to/project": filepath.Join(here, "path", "to", "project"),
		"../project":      filepath.Join(filepath.Dir(here), "project"),
		".":               here,
		"/srv/project":    "/srv/project",
		`C:\project`:      `C:\project`,
		"c:/project":      "c:/project",
		`\\server\share`:  `\\server\share`,
		`\\?\C:\project`:  `\\?\C:\project`,
		"C:project":       "C:project", // the runtime refuses this and the next two
		`\project`:        `\project`,
		"":                "",
	} {
		disposable, local := reins.Disposable(root, reins.EffectFSRead), reins.Local(root)
		if disposable.Root != want || disposable.Kind != "disposable" || local.Root != want || local.Kind != "local" {
			t.Errorf("%q: %+v %+v, want %q", root, disposable, local, want)
		}
	}
}

// declaring is the finisher with the capabilities it declares.
type declaring struct {
	reins.ControllerFunc
	capabilities []string
}

func (d declaring) Capabilities() []string { return d.capabilities }

// The base capabilities always apply (section 3.2): a controller need not declare them, and only an optional
// one that it leaves out is a reason to refuse a connection.
func TestAnAgentTakesAControllerThatLeavesOutTheBaseCapabilities(t *testing.T) {
	client, _ := connect(t, reins.Options{})
	for controller, capabilities := range map[string][]string{"base": {}, "signal": {reins.CapSignal}} {
		loop := reins.HostLoop(controller, declaring{finisher, capabilities})
		for name, config := range map[string]reins.Config{
			"its own runtime": {Runtime: reins.Options{Runtime: runtimePath, Logf: t.Logf, Stderr: testWriter{t}}, Loop: loop},
			"a given client":  {Client: client, Loop: loop},
		} {
			agent := reins.New(config)
			run, err := agent.Start(timeout(t), reins.Task{Goal: "echo"})
			if err != nil {
				t.Fatalf("%s, %v: %v", name, capabilities, err)
			}
			if result, err := run.Wait(timeout(t)); err != nil || result.Status != reins.StatusCompleted {
				t.Fatalf("%s, %v: %+v %v", name, capabilities, result, err)
			}
			if err := agent.Close(); err != nil {
				t.Fatal(err)
			}
		}
	}
	// Without provide the connection's set governs the controller.
	agent := reins.New(reins.Config{
		Runtime: reins.Options{Runtime: runtimePath, Capabilities: []string{reins.CapSignal, reins.CapEmit}, Logf: t.Logf, Stderr: testWriter{t}},
		Loop:    reins.HostLoop("finisher", declaring{finisher, []string{reins.CapSignal}}),
	})
	if _, err := agent.Connect(timeout(t)); !reins.IsCode(err, reins.CodeValidationFailed) || !strings.Contains(err.Error(), "negotiated [emit],") {
		t.Fatalf("got %v", err)
	}
}

// Over HTTP a host serves nothing itself: Start names the policy that the client serves, like the controller,
// as its remote worker's. A policy that the client does not serve stays the host's, and is refused.
func TestAnAgentServesItsPolicyOverHTTP(t *testing.T) {
	server := startHTTP(t, nil)
	client, _ := connectHTTP(t, server, reins.HTTPOptions{Worker: "go-host"})
	asked := make(chan string, 2)
	gate := reins.PolicyFunc(func(_ context.Context, query reins.PolicyQuery) (reins.PolicyDecision, error) {
		asked <- query.Tool
		if query.Tool == "lint" {
			return reins.PolicyAllow("fine"), nil
		}
		return reins.PolicyDeny("only lint"), nil
	})
	erase := reins.NewTool(reins.ToolSpec{Name: "erase", Description: "Erase.", InputSchema: map[string]any{"type": "object"}, Effects: []string{}},
		func(context.Context, reins.ToolCall, func(any)) (reins.ToolResult, error) {
			t.Error("a denied tool ran")
			return reins.ToolResult{}, nil
		})
	config := reins.Config{
		Client: client,
		Tools:  tools.Host(lintTool, erase),
		Loop: reins.HostLoop("both", reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) {
			if _, err := ctx.Tool("lint", map[string]any{}); err != nil {
				return reins.Outcome{}, err
			}
			_, err := ctx.Tool("erase", map[string]any{})
			return ctx.Success(reins.IsCode(err, reins.CodeDenied))
		})),
		Policy: reins.ServedPolicy("gate", gate),
		Grants: []string{reins.EffectFSRead},
	}
	run, err := reins.New(config).Start(timeout(t), reins.Task{Workspace: reins.Disposable(t.TempDir(), reins.EffectFSRead)})
	if err != nil {
		t.Fatalf("Start: %v", err)
	}
	result, err := run.Wait(timeout(t))
	if err != nil || result.Status != reins.StatusCompleted || string(result.Output) != "true" {
		t.Fatalf("%+v %s %v", result, result.Output, err)
	}
	if first, second := <-asked, <-asked; first != "lint" || second != "erase" {
		t.Fatalf("the policy was asked about %s and %s", first, second)
	}
	config.Policy = reins.HostPolicy("elsewhere")
	_, err = reins.New(config).Start(timeout(t), reins.Task{})
	var failure *reins.Error
	if !errors.As(err, &failure) || failure.Code != reins.CodeValidationFailed || failure.Data["path"] != "/config/policy/kind" {
		t.Fatalf("a policy nobody serves: %v", err)
	}
}

// StartWith starts a run with the ID the host chose; the same ID again is run_exists and starts
// nothing, so a host that lost a start reply can send it again.
func TestAgentStartsARunWithTheHostsID(t *testing.T) {
	needRuntime(t)
	tr := newTracer(t)
	agent := reins.New(reins.Config{
		Runtime: reins.Options{Runtime: runtimePath, Trace: tr.trace, Logf: t.Logf, Stderr: testWriter{t}},
		Loop:    reins.HostLoop("finisher", finisher),
	})
	t.Cleanup(func() {
		if err := agent.Close(); err != nil {
			t.Errorf("Close: %v", err)
		}
		tr.check()
	})
	ctx := timeout(t)
	run, err := agent.StartWith(ctx, reins.Task{Goal: "echo"}, reins.StartOptions{Run: "chosen-1"})
	if err != nil || run.ID != "chosen-1" {
		t.Fatalf("StartWith: %+v, %v", run, err)
	}
	result, err := run.Wait(ctx)
	if err != nil || result.Status != reins.StatusCompleted {
		t.Fatalf("%+v %v", result, err)
	}
	_, err = agent.StartWith(ctx, reins.Task{Goal: "echo"}, reins.StartOptions{Run: "chosen-1"})
	var failure *reins.Error
	if !errors.As(err, &failure) || failure.Code != reins.CodeConflict || failure.DataString("reason") != "run_exists" {
		t.Fatalf("the same ID again: %v", err)
	}
	other, err := agent.Start(ctx, reins.Task{Goal: "echo"})
	if err != nil || other.ID == "" || other.ID == "chosen-1" {
		t.Fatalf("Start: %+v, %v", other, err)
	}
}
