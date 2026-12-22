package reins_test

// The promises of README.md and docs/reference/go.md: the quick start prints what the README shows, every Go
// block is code of a file that the suite runs, and the functions of readme_examples_test.go do what the text
// says. The live model adapters talk to a server of this file on a loopback port that answers as they do.

import (
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"runtime"
	"strings"
	"sync"
	"testing"
	"time"

	reins "github.com/aryehlev/reins/bindings/go"
	"github.com/aryehlev/reins/bindings/go/coding"
	"github.com/aryehlev/reins/bindings/go/internal/httpruntime"
	"github.com/aryehlev/reins/bindings/go/tools"
)

const readmePage = "README.md"

var referencePage = filepath.Join("..", "..", "docs", "reference", "go.md")

// unixText is a file with the line ends of Unix, whatever the checkout did.
func unixText(t *testing.T, path string) string {
	t.Helper()
	content, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	return strings.ReplaceAll(string(content), "\r\n", "\n")
}

// blocks are the fenced code blocks of a language in a page.
func blocks(t *testing.T, page, language string) []string {
	t.Helper()
	var found []string
	fence := regexp.MustCompile("(?ms)^```" + language + "\n(.*?)^```$")
	for _, match := range fence.FindAllStringSubmatch(unixText(t, page), -1) {
		found = append(found, match[1])
	}
	return found
}

// isExcerpt reports whether the block's lines are consecutive lines of the source, all indented by the same
// number of tabs more.
func isExcerpt(block, source string) bool {
	for indent := range 6 {
		lines := strings.SplitAfter(block, "\n")
		for i, line := range lines {
			if strings.TrimSpace(line) != "" {
				lines[i] = strings.Repeat("\t", indent) + line
			}
		}
		if strings.Contains("\n"+source, "\n"+strings.Join(lines, "")) {
			return true
		}
	}
	return false
}

func TestEveryGoBlockOfThePagesIsTestedCode(t *testing.T) {
	var sources []string
	for _, path := range []string{
		filepath.Join("examples", "quickstart", "main.go"),
		filepath.Join("examples", "worker", "main.go"),
		"readme_examples_test.go",
		"reference_examples_test.go",
	} {
		sources = append(sources, unixText(t, path))
	}
	for _, page := range []string{readmePage, referencePage} {
		found := blocks(t, page, "go")
		if len(found) < 5 {
			t.Errorf("%s has %d Go blocks", page, len(found))
		}
		for _, block := range found {
			if !isExcerpt(block, sources[0]) && !isExcerpt(block, sources[1]) &&
				!isExcerpt(block, sources[2]) && !isExcerpt(block, sources[3]) {
				t.Errorf("%s: not an excerpt of a tested file:\n%s", page, block)
			}
		}
	}
}

var seconds = regexp.MustCompile(`in \d+\.\d s`)

func TestTheQuickStartPrintsWhatTheReadmeShows(t *testing.T) {
	needRuntime(t)
	if _, err := exec.LookPath("cargo"); err != nil {
		t.Skip("the example's check is `cargo test`, and there is no cargo")
	}
	ctx, cancel := context.WithTimeout(context.Background(), 4*time.Minute)
	defer cancel()
	command := exec.CommandContext(ctx, "go", "run", "./examples/quickstart")
	command.Env = append(os.Environ(), reins.RuntimeEnv+"="+runtimePath)
	built, err := filepath.Abs(filepath.Join("..", "..", "target", "debug", runtimeName()))
	if err == nil && built == runtimePath {
		// As a newcomer runs it: the example finds the runtime of the repository by itself.
		command.Env = append(os.Environ(), reins.RuntimeEnv+"=")
	}
	var diagnostics strings.Builder
	command.Stderr = &diagnostics
	output, err := command.Output()
	if err != nil {
		t.Fatalf("%v\n%s", err, diagnostics.String())
	}
	printed := seconds.ReplaceAllString(strings.ReplaceAll(string(output), "\r\n", "\n"), "in N s")
	shown := blocks(t, readmePage, "text")
	if len(shown) == 0 {
		t.Fatal("the README does not show the output")
	}
	if want := seconds.ReplaceAllString(shown[0], "in N s"); !strings.HasPrefix(printed, want+"\n") {
		t.Fatalf("printed\n%s\nthe README shows\n%s", printed, want)
	}
	if !strings.Contains(printed, "    a + b\n") || strings.Contains(printed, "    a - b\n") {
		t.Fatalf("the diff was not applied to the project:\n%s", printed)
	}
}

// provider answers as the two live providers do, with one text, and keeps the requests.
type provider struct {
	*httptest.Server
	mu   sync.Mutex
	seen []providerRequest
}

type providerRequest struct {
	path   string
	header http.Header
	model  string
}

func newProvider(t *testing.T) *provider {
	t.Helper()
	for _, name := range []string{"ANTHROPIC_AUTH_TOKEN", "OPENAI_API_KEY"} {
		t.Setenv(name, "") // restored after the test
		os.Unsetenv(name)
	}
	for _, name := range []string{"NO_PROXY", "no_proxy"} {
		t.Setenv(name, "127.0.0.1")
	}
	p := &provider{}
	p.Server = httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var body struct {
			Model string `json:"model"`
		}
		if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
			http.Error(w, err.Error(), http.StatusBadRequest)
			return
		}
		p.mu.Lock()
		p.seen = append(p.seen, providerRequest{path: r.URL.Path, header: r.Header.Clone(), model: body.Model})
		p.mu.Unlock()
		w.Header().Set("Content-Type", "text/event-stream")
		if r.URL.Path == "/v1/messages" {
			io.WriteString(w, anthropicAnswer)
		} else {
			io.WriteString(w, openAIAnswer)
		}
	}))
	t.Cleanup(p.Close)
	return p
}

func (p *provider) requests() []providerRequest {
	p.mu.Lock()
	defer p.mu.Unlock()
	return append([]providerRequest(nil), p.seen...)
}

const anthropicAnswer = `event: message_start
data: {"type":"message_start","message":{"id":"m1","type":"message","role":"assistant","model":"MODEL","content":[],"usage":{"input_tokens":3,"output_tokens":1}}}

event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Done."}}

event: content_block_stop
data: {"type":"content_block_stop","index":0}

event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}

event: message_stop
data: {"type":"message_stop"}

`

const openAIAnswer = `data: {"id":"r1","object":"chat.completion.chunk","model":"MODEL","choices":[{"index":0,"delta":{"role":"assistant","content":"Done."},"finish_reason":null}]}

data: {"id":"r1","object":"chat.completion.chunk","model":"MODEL","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}

data: [DONE]

`

// answers is a served model that plays back its answers; it supports structured answers.
type answers struct {
	mu   sync.Mutex
	left []reins.ChatOutput
}

func (a *answers) Features() []reins.ChatFeature { return []reins.ChatFeature{reins.FeatureStructured} }

func (a *answers) Call(ctx context.Context, call reins.ModelCall, delta func(any)) (any, error) {
	a.mu.Lock()
	defer a.mu.Unlock()
	if len(a.left) == 0 {
		return nil, reins.NewError(reins.CodeModelFailed, "the test has no further answer")
	}
	next := a.left[0]
	a.left = a.left[1:]
	return next, nil
}

func playing(outputs ...reins.ChatOutput) reins.ModelBinding {
	return reins.ServedModel("scripted", &answers{left: outputs})
}

var done = reins.ChatOutput{Text: "Done.", Stop: reins.StopEnd}

func patchOf(path, before, after string) string {
	return fmt.Sprintf("--- a/%s\n+++ b/%s\n@@ -1 +1 @@\n-%s\n+%s\n", path, path, before, after)
}

func proposes(path, before, after string) reins.ChatOutput {
	args, err := json.Marshal(map[string]string{"patch": patchOf(path, before, after)})
	if err != nil {
		panic(err)
	}
	return reins.ChatOutput{
		ToolCalls: []reins.ProposedCall{{ID: "patch_" + strings.TrimSuffix(path, ".go"), Name: tools.ApplyPatch, Args: args}},
		Stop:      reins.StopToolCalls,
	}
}

// projectOf is a directory with the files, one line each, and a task on a copy of it.
func projectOf(t *testing.T, files map[string]string) (string, reins.Task) {
	t.Helper()
	project := t.TempDir()
	for name, line := range files {
		if err := os.WriteFile(filepath.Join(project, name), []byte(line+"\n"), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	return project, reins.Task{
		Goal:      "Fix it.",
		Workspace: reins.Disposable(project, reins.EffectFSRead, reins.EffectFSWrite, reins.EffectExec),
	}
}

// useRuntime lets the examples find the runtime as the README says: they name none.
func useRuntime(t *testing.T) {
	t.Helper()
	needRuntime(t)
	t.Setenv(reins.RuntimeEnv, runtimePath)
}

// finish starts the task and waits for the end of the run.
func finish(t *testing.T, agent *reins.Agent, task reins.Task) reins.RunResult {
	t.Helper()
	defer agent.Close()
	ctx := timeout(t)
	run, err := agent.Start(ctx, task)
	if err != nil {
		t.Fatal(err)
	}
	result, err := run.Wait(ctx)
	if err != nil {
		t.Fatal(err)
	}
	return result
}

func completed(t *testing.T, result reins.RunResult) {
	t.Helper()
	if result.Status != reins.StatusCompleted {
		t.Fatalf("the run is %s: %v", result.Status, result.Error)
	}
}

// printed is what f writes to standard output.
func printed(t *testing.T, f func()) string {
	t.Helper()
	file, err := os.CreateTemp(t.TempDir(), "stdout")
	if err != nil {
		t.Fatal(err)
	}
	defer file.Close()
	stdout := os.Stdout
	os.Stdout = file
	defer func() { os.Stdout = stdout }()
	f()
	content, err := os.ReadFile(file.Name())
	if err != nil {
		t.Fatal(err)
	}
	return string(content)
}

func TestTheAnthropicModelReadsItsKeyFromTheEnvironment(t *testing.T) {
	useRuntime(t)
	server := newProvider(t)
	t.Setenv("ANTHROPIC_BASE_URL", server.URL)
	t.Setenv("ANTHROPIC_API_KEY", "test-key")
	completed(t, finish(t, anthropicAgent(), reins.Task{Goal: "Say something."}))
	seen := server.requests()
	if len(seen) != 1 || seen[0].path != "/v1/messages" || seen[0].model != "MODEL" || seen[0].header.Get("X-Api-Key") != "test-key" {
		t.Fatalf("requests %+v", seen)
	}
}

func TestAKeyGoesOnlyToTheAddressItWasAllowedFor(t *testing.T) {
	useRuntime(t)
	server := newProvider(t)
	t.Setenv("LLM_KEY", "test-key")
	url := server.URL + "/v1"
	completed(t, finish(t, gatewayAgent(url), reins.Task{Goal: "Say something."}))
	seen := server.requests()
	if len(seen) != 1 || seen[0].path != "/v1/chat/completions" || seen[0].model != "MODEL" ||
		seen[0].header.Get("Authorization") != "Bearer test-key" {
		t.Fatalf("requests %+v", seen)
	}
	// Without the permission the run does not start.
	refused := reins.New(reins.Config{
		Model: reins.ModelBinding{Provider: "openai", Model: "MODEL", Options: map[string]any{"base_url": url, "api_key_env": "LLM_KEY"}},
		Loop:  coding.Repair(),
	})
	defer refused.Close()
	if _, err := refused.Start(timeout(t), reins.Task{Goal: "Say something."}); !reins.IsCode(err, reins.CodeDenied) {
		t.Fatalf("a model at an address that is not allowed: %v", err)
	}
	if again := server.requests(); len(again) != 1 {
		t.Fatalf("requests %+v", again)
	}
}

func TestAModelOfTheProgram(t *testing.T) {
	useRuntime(t)
	result := finish(t, ownModelAgent(), reins.Task{Goal: "Say something."})
	completed(t, result)
	if !strings.Contains(string(result.Output), "I was asked: Say something.") {
		t.Fatalf("output %s", result.Output)
	}
}

// A run waits for an approval when its process stops; another one picks it up, answers and applies the change.
func TestFollowingPickingUpAndApplying(t *testing.T) {
	useRuntime(t)
	ctx := timeout(t)
	dir := t.TempDir()
	project, task := projectOf(t, map[string]string{"app.go": "package a // 1", "other.go": "package a // 1"})
	other, app := proposes("other.go", "package a // 1", "package a // 2"), proposes("app.go", "package a // 1", "package a // 2")

	first := durableAgent(dir, playing(other))
	defer first.Close()
	started, err := first.Start(ctx, task)
	if err != nil {
		t.Fatal(err)
	}
	if waiting, err := started.Wait(ctx); err != nil || waiting.Status != reins.StatusAwaitingApproval {
		t.Fatalf("%+v %v", waiting, err)
	}
	// The loops of the runtime do not take messages.
	if _, err := started.Signal(ctx, "Keep the public API."); !reins.IsCode(err, reins.CodeUnsupportedCapability) {
		t.Fatalf("a signal to coding.Repair: %v", err)
	}
	if err := first.Close(); err != nil {
		t.Fatal(err)
	}

	second := durableAgent(dir, playing(app, done))
	defer second.Close()
	var result reins.RunResult
	output := printed(t, func() { result, err = pickUp(ctx, second, started.ID, 0) })
	if err != nil {
		t.Fatal(err)
	}
	completed(t, result)
	order := regexp.MustCompile(`(?s)\d+ approve workspace\.apply_patch \[other\.go\]\n.*\d+ approve workspace\.apply_patch \[app\.go\]\n\d+ done workspace\.apply_patch\n`)
	if !order.MatchString(output) {
		t.Fatalf("follow printed\n%s", output)
	}

	// Following again after an event of the log prints only what came later.
	run, err := second.Run(ctx, started.ID)
	if err != nil {
		t.Fatal(err)
	}
	events, _, err := run.Events(ctx, 0, reins.Limit(1000))
	if err != nil {
		t.Fatal(err)
	}
	var last int64
	for _, event := range events {
		if event.Type == reins.EventToolCompleted {
			last = event.Seq
		}
	}
	if again := printed(t, func() { _, err = follow(ctx, run, last) }); err != nil || again != "" {
		t.Fatalf("followed after %d: %v\n%s", last, err, again)
	}
	// From the start it meets the first request again, which has its answer.
	if _ = printed(t, func() { _, err = follow(ctx, run, 0) }); !reins.IsCode(err, reins.CodeAlreadyResolved) {
		t.Fatalf("a second answer: %v", err)
	}

	diff, err := run.VerifiedDiff(ctx, result.Diffs[0])
	if err != nil {
		t.Fatal(err)
	}
	if applied, err := apply(diff, project); err != nil || !applied {
		t.Fatalf("%v %v", applied, err)
	}
	if changed, kept := unixText(t, filepath.Join(project, "app.go")), unixText(t, filepath.Join(project, "other.go")); changed != "package a // 2\n" || kept != "package a // 1\n" {
		t.Fatalf("app.go %q, other.go %q", changed, kept)
	}
	twice := printed(t, func() {
		if applied, err := apply(diff, project); err != nil || applied {
			t.Errorf("applied twice: %v %v", applied, err)
		}
	})
	if !strings.Contains(twice, "app.go") {
		t.Fatalf("a changed project: %s", twice)
	}
}

func TestAnsweringAQuestionAndStopping(t *testing.T) {
	useRuntime(t)
	ctx := timeout(t)
	agent := reins.New(reins.Config{Loop: reins.HostLoop("asks", reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) {
		answer, err := ctx.Input("May I?")
		if err != nil {
			return reins.Outcome{}, err
		}
		return ctx.Success(answer)
	}))})
	defer agent.Close()
	run, err := agent.Start(ctx, reins.Task{Goal: "Ask."})
	if err != nil {
		t.Fatal(err)
	}
	var result reins.RunResult
	output := printed(t, func() { result, err = follow(ctx, run, 0) })
	if err != nil || string(result.Output) != `"yes"` || !strings.HasSuffix(output, " answer May I?\n") {
		t.Fatalf("%+v %v\n%s", result, err, output)
	}
	waiting, err := agent.Start(ctx, reins.Task{Goal: "Ask."})
	if err != nil {
		t.Fatal(err)
	}
	if err := stop(ctx, waiting); err != nil {
		t.Fatal(err)
	}
	if result, err := waiting.Wait(ctx); err != nil || result.Status != reins.StatusCancelled {
		t.Fatalf("%+v %v", result, err)
	}
}

func hasPassed(result reins.RunResult, name string) bool {
	for _, evidence := range result.Evidence {
		if evidence.Name == name && evidence.Passed {
			return true
		}
	}
	return false
}

func TestAToolOfTheProgramIsACheck(t *testing.T) {
	useRuntime(t)
	_, task := projectOf(t, map[string]string{"app.go": "package a // TODO"})
	// The first answer changes nothing: the check fails and the loop asks again.
	model := playing(done, proposes("app.go", "package a // TODO", "package a"), done)
	result := finish(t, todoAgent(model), task)
	completed(t, result)
	if !hasPassed(result, "todos") {
		t.Fatalf("evidence %+v", result.Evidence)
	}
}

func TestALoopOfTheProgram(t *testing.T) {
	useRuntime(t)
	_, task := projectOf(t, map[string]string{"app.go": "package a // TODO", "other.go": "package a // TODO: b"})
	structured := func(path, before, after string) reins.ChatOutput {
		answer, err := json.Marshal(map[string]string{"patch": patchOf(path, before, after)})
		if err != nil {
			t.Fatal(err)
		}
		return reins.ChatOutput{Structured: answer, Stop: reins.StopEnd}
	}
	result := finish(t, scriptAgent(playing(
		structured("app.go", "package a // TODO", "package a"),
		structured("other.go", "package a // TODO: b", "package a"),
	)), task)
	completed(t, result)
	if string(result.Output) != `{"attempts":1}` {
		t.Fatalf("output %s", result.Output)
	}
}

func TestAToolOfAWorker(t *testing.T) {
	useRuntime(t)
	program := filepath.Join(t.TempDir(), "checks")
	if runtime.GOOS == "windows" {
		program += ".exe"
	}
	if output, err := exec.Command("go", "build", "-o", program, "./examples/worker").CombinedOutput(); err != nil {
		t.Fatalf("%v\n%s", err, output)
	}
	_, task := projectOf(t, map[string]string{"app.go": "package ("})
	toolSet := withWorker(program)
	result := finish(t, reins.New(reins.Config{
		Model:  playing(done, proposes("app.go", "package (", "package a"), done),
		Tools:  toolSet,
		Loop:   coding.Repair(),
		Verify: coding.Require("syntax"),
		Policy: reins.StaticPolicy(reins.DecisionAllow),
		Grants: tools.Grants(toolSet),
	}), task)
	completed(t, result)
	if !hasPassed(result, "syntax") {
		t.Fatalf("evidence %+v", result.Evidence)
	}
}

func TestConnectingOverHTTP(t *testing.T) {
	useRuntime(t)
	server, err := httpruntime.Start(httpruntime.Options{
		Runtime:    runtimePath,
		Dir:        t.TempDir(),
		Principals: []httpruntime.Principal{{Name: "app", Host: true, Workers: []string{"app"}}},
	})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = server.Stop() })
	ctx := timeout(t)
	model := reins.ServedModel("mine", reins.ModelFunc(myModel))
	run, err := overHTTP(ctx, server.Endpoint, server.Tokens["app"], model, reins.Task{Goal: "Say something."})
	if err != nil {
		t.Fatal(err)
	}
	defer run.Client.Close()
	result, err := run.Wait(ctx)
	if err != nil {
		t.Fatal(err)
	}
	completed(t, result)
}

func TestWaitingForTheProcessThatOwnsARun(t *testing.T) {
	useRuntime(t)
	ctx := timeout(t)
	dir := t.TempDir()
	asked := make(chan struct{})
	never := reins.ServedModel("scripted", reins.ModelFunc(func(ctx context.Context, call reins.ModelCall, delta func(any)) (any, error) {
		close(asked)
		<-ctx.Done()
		return nil, ctx.Err()
	}))
	agent := func(model reins.ModelBinding) *reins.Agent {
		return reins.New(reins.Config{Runtime: reins.Options{Args: durable(dir, "--lease-ms", "1500")}, Model: model, Loop: coding.Repair()})
	}
	owner, other := agent(never), agent(playing(done))
	defer owner.Close()
	defer other.Close()
	started, err := owner.Start(ctx, reins.Task{Goal: "Wait."})
	if err != nil {
		t.Fatal(err)
	}
	<-asked
	run, err := other.Run(ctx, started.ID)
	if err != nil {
		t.Fatal(err)
	}
	_, err = run.Resume(ctx)
	if _, known := reins.RetryAfter(err); !reins.IsRunOwned(err) || !known {
		t.Fatalf("a run of another process: %v", err)
	}
	free := make(chan error, 1)
	go func() { free <- resumeWhenFree(ctx, run) }()
	select {
	case err := <-free:
		t.Fatalf("resumed while the other process owns the run: %v", err)
	case <-time.After(100 * time.Millisecond):
	}
	client, err := owner.Connect(ctx)
	if err != nil {
		t.Fatal(err)
	}
	if err := client.Kill(); err != nil {
		t.Fatal(err)
	}
	if err := <-free; err != nil {
		t.Fatal(err)
	}
	result, err := run.Wait(ctx)
	if err != nil {
		t.Fatal(err)
	}
	completed(t, result)
}
