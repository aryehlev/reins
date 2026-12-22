package conformance

// The compatibility suite of conformance/scenarios for this package, over a pipe and over HTTP. With
// REINS_CONFORMANCE_RESULTS set to a directory it writes go.json there.

import (
	"bufio"
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"sort"
	"strings"
	"sync"
	"syscall"
	"testing"
	"time"
	"unicode/utf8"

	reins "github.com/aryehlev/reins/bindings/go"
	"github.com/aryehlev/reins/bindings/go/internal/httpruntime"
)

// The Go runner of the compatibility suite. It reads ../../../conformance/scenarios and plays
// each scenario through the public API of the reins package (and, for transport "raw", a
// runtime process of its own). REINS_CONFORMANCE_ONLY=name,name limits the run to scenarios
// whose names contain one of the names; REINS_CONFORMANCE_RESULTS=dir writes dir/go.json.

const defaultTimeout = 10 * time.Second

// callTimeout bounds every host operation.
const callTimeout = 30 * time.Second

type scenarioFile struct {
	name   string
	doc    map[string]any
	digest string
}

type verdict struct {
	name      string
	transport string
	digest    string
	outcome   string
	detail    string
}

// nativeTransport is how the package reaches the runtime in a scenario's run other than HTTP.
func nativeTransport(doc map[string]any) string {
	switch doc["transport"] {
	case "fake":
		return "attach"
	case "raw":
		return "raw"
	}
	return "pipes"
}

// notApplicable is the scenario's reason why it cannot be played over the transport ("pipes"
// for its run other than HTTP, "http"), or "".
func notApplicable(doc map[string]any, transport string) string {
	declared, _ := doc["not_applicable"].(map[string]any)
	key := transport
	if transport != "http" {
		key = "pipes"
	}
	reason, _ := declared[key].(string)
	return reason
}

// scenarioDigest is the digest of a scenario file in the results file: the SHA-256 of its text
// with every CR LF turned into LF, in lowercase hex (conformance/README.md). matrix.py marks a
// result whose digest is not the scenario's as stale.
func scenarioDigest(data []byte) string {
	sum := sha256.Sum256(bytes.ReplaceAll(data, []byte("\r\n"), []byte("\n")))
	return hex.EncodeToString(sum[:])
}

func conformanceDir(t testing.TB) string {
	dir, err := filepath.Abs(filepath.Join("..", "..", "..", "conformance"))
	if err != nil {
		t.Fatal(err)
	}
	return dir
}

// locateRuntime finds reins-runtime as the binding's own tests do: REINS_RUNTIME; otherwise a
// cargo build of the workspace's runtime; without cargo, that binary when it exists.
func locateRuntime(t testing.TB) string {
	if path := os.Getenv(reins.RuntimeEnv); path != "" {
		found, err := reins.FindRuntime(path)
		if err != nil {
			t.Fatalf("%s: %v", reins.RuntimeEnv, err)
		}
		return found
	}
	root, err := filepath.Abs(filepath.Join("..", "..", ".."))
	if err != nil {
		t.Fatal(err)
	}
	binary := filepath.Join(root, "target", "debug", runtimeName())
	cargo, err := exec.LookPath("cargo")
	if err != nil {
		if _, statErr := os.Stat(binary); statErr == nil {
			return binary
		}
		t.Skipf("cargo is not available, %s is not set and %s does not exist", reins.RuntimeEnv, binary)
	}
	build := exec.Command(cargo, "build", "--quiet", "-p", "reins-runtime", "--bin", "reins-runtime")
	build.Dir = root
	output, err := build.CombinedOutput()
	if err != nil {
		if _, statErr := os.Stat(binary); statErr == nil {
			t.Logf("cargo build failed (%v); using the existing %s\n%s", err, binary, output)
			return binary
		}
		t.Fatalf("cargo build -p reins-runtime failed: %v\n%s", err, output)
	}
	return binary
}

func loadScenarios(t testing.TB) []scenarioFile {
	dir := filepath.Join(conformanceDir(t), "scenarios")
	paths, err := filepath.Glob(filepath.Join(dir, "*.json"))
	if err != nil || len(paths) == 0 {
		t.Fatalf("no scenarios in %s: %v", dir, err)
	}
	sort.Strings(paths)
	var only []string
	for _, name := range strings.Split(os.Getenv("REINS_CONFORMANCE_ONLY"), ",") {
		if name = strings.TrimSpace(name); name != "" {
			only = append(only, name)
		}
	}
	var scenarios []scenarioFile
	for _, path := range paths {
		data, err := os.ReadFile(path)
		if err != nil {
			t.Fatal(err)
		}
		value, err := decodeJSON(data)
		if err != nil {
			t.Fatalf("%s: %v", path, err)
		}
		doc, ok := value.(map[string]any)
		stem := strings.TrimSuffix(filepath.Base(path), ".json")
		if !ok || doc["name"] != stem {
			t.Fatalf("%s: the scenario's name must be its file's stem", path)
		}
		if format, _ := asInt(doc["format"]); format != 1 {
			t.Fatalf("%s: format %v is not 1", path, doc["format"])
		}
		selected := len(only) == 0
		for _, wanted := range only {
			selected = selected || strings.Contains(stem, wanted)
		}
		if selected {
			scenarios = append(scenarios, scenarioFile{name: stem, doc: doc, digest: scenarioDigest(data)})
		}
	}
	return scenarios
}

func TestConformance(t *testing.T) {
	runtimePath := locateRuntime(t)
	scenarios := loadScenarios(t)
	var mu sync.Mutex
	var verdicts []verdict
	t.Cleanup(removeGobin)
	t.Cleanup(func() {
		dir := os.Getenv("REINS_CONFORMANCE_RESULTS")
		if dir == "" {
			return
		}
		if os.Getenv("REINS_CONFORMANCE_ONLY") != "" {
			t.Log("REINS_CONFORMANCE_ONLY is set, so no results file is written")
			return
		}
		writeResults(t, dir, verdicts)
	})
	for _, scenario := range scenarios {
		scenario := scenario
		for _, transport := range []string{nativeTransport(scenario.doc), "http"} {
			transport := transport
			t.Run(scenario.name+"/"+transport, func(t *testing.T) {
				result := verdict{name: scenario.name, transport: transport, digest: scenario.digest, outcome: "passed"}
				if reason := notApplicable(scenario.doc, transport); reason != "" {
					result.outcome, result.detail = "not_applicable", reason
					mu.Lock()
					verdicts = append(verdicts, result)
					mu.Unlock()
					t.Skipf("not applicable over %s: %s", transport, reason)
				}
				played := make(chan error, 1)
				var took time.Duration
				play := func() {
					started := time.Now()
					err := runScenario(scenario.doc, runtimePath, transport == "http")
					took = time.Since(started)
					played <- err
				}
				// One that waits for a lease to be renewed or to expire starts at once: the order of
				// parallel tests is Go's, and at the end it would hold the suite up alone.
				if transport == "http" && waitsForLease(scenario.doc) {
					go play()
					t.Parallel()
				} else {
					t.Parallel()
					play()
				}
				err := <-played
				expectedFailure := knownFailure(scenario.doc, "go")
				switch {
				case err != nil && expectedFailure:
					result.outcome, result.detail = "expected_failure", err.Error()
					t.Logf("expected failure: %v", err)
				case err != nil:
					result.outcome, result.detail = "failed", err.Error()
					t.Error(err)
				case expectedFailure:
					result.outcome, result.detail = "unexpected_pass", "the scenario is marked expected_failure but passed"
					t.Error(result.detail)
				}
				t.Logf("%s in %s", result.outcome, took.Round(time.Millisecond))
				mu.Lock()
				verdicts = append(verdicts, result)
				mu.Unlock()
			})
		}
	}
}

// waitsForLease reports whether the scenario sets http_lease_ms.
func waitsForLease(doc map[string]any) bool {
	spec, _ := doc["runtime"].(map[string]any)
	return spec["http_lease_ms"] != nil
}

// knownFailure reports whether the scenario is marked expected_failure for the runner.
func knownFailure(doc map[string]any, runner string) bool {
	known, ok := doc["expected_failure"].(map[string]any)
	if !ok {
		return false
	}
	runners, listed := known["runners"].([]any)
	if !listed {
		return true
	}
	for _, name := range runners {
		if name == runner {
			return true
		}
	}
	return false
}

func writeResults(t testing.TB, dir string, verdicts []verdict) {
	sort.Slice(verdicts, func(i, j int) bool {
		if verdicts[i].name != verdicts[j].name {
			return verdicts[i].name < verdicts[j].name
		}
		return verdicts[i].transport < verdicts[j].transport
	})
	items := []map[string]any{}
	for _, v := range verdicts {
		item := map[string]any{"name": v.name, "transport": v.transport, "digest": v.digest, "outcome": v.outcome}
		if v.detail != "" {
			item["detail"] = v.detail
		}
		items = append(items, item)
	}
	report := map[string]any{
		"format":     1,
		"runner":     "go",
		"package":    "github.com/aryehlev/reins/bindings/go",
		"version":    reins.Version,
		"language":   "Go " + strings.TrimPrefix(runtime.Version(), "go"),
		"transports": []string{"pipes", "attach", "raw", "http"},
		"scenarios":  items,
	}
	data, err := json.MarshalIndent(report, "", "  ")
	if err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(dir, 0o755); err != nil {
		t.Fatal(err)
	}
	path := filepath.Join(dir, "go.json")
	if err := os.WriteFile(path, append(data, '\n'), 0o644); err != nil {
		t.Fatal(err)
	}
	t.Logf("wrote %s", path)
}

// The Go test workers ({gobin}), built the first time a scenario names {gobin}, and removed
// when TestConformance ends.
var (
	gobinMu    sync.Mutex
	gobinDir   string
	gobinError error
)

// goTool is the go command of the toolchain running the runner, else go on PATH.
func goTool() (string, error) {
	name := "go"
	if runtime.GOOS == "windows" {
		name += ".exe"
	}
	if root := runtime.GOROOT(); root != "" {
		if path := filepath.Join(root, "bin", name); fileExists(path) {
			return path, nil
		}
	}
	return exec.LookPath("go")
}

func fileExists(path string) bool {
	info, err := os.Stat(path)
	return err == nil && !info.IsDir()
}

// gobin builds the Go test workers (bindings/go/worker/internal/testworkers: controller,
// extensions, policies, remote, texttool, words) into a directory of their own: go -C {repo}/bindings/go build -o <dir>/
// ./worker/internal/testworkers/...
func gobin(repo string) (string, error) {
	gobinMu.Lock()
	defer gobinMu.Unlock()
	if gobinDir != "" || gobinError != nil {
		return gobinDir, gobinError
	}
	goCommand, err := goTool()
	if err != nil {
		gobinError = fmt.Errorf("the scenario needs a Go toolchain for {gobin}: %v", err)
		return "", gobinError
	}
	dir, err := os.MkdirTemp("", "reins-conformance-gobin-")
	if err != nil {
		gobinError = err
		return "", err
	}
	build := exec.Command(goCommand, "-C", filepath.Join(repo, "bindings", "go"), "build", "-o", dir+string(filepath.Separator), "./worker/internal/testworkers/...")
	if output, err := build.CombinedOutput(); err != nil {
		_ = os.RemoveAll(dir)
		gobinError = fmt.Errorf("building the Go test workers for {gobin}: %v\n%s", err, output)
		return "", gobinError
	}
	gobinDir = dir
	return dir, nil
}

// removeGobin removes the Go test workers, if they were built; a later scenario builds them
// again.
func removeGobin() {
	gobinMu.Lock()
	defer gobinMu.Unlock()
	if gobinDir != "" {
		_ = os.RemoveAll(gobinDir)
	}
	gobinDir, gobinError = "", nil
}

// placeholders are the values of the placeholders a scenario uses: {tmp} (the scenario
// directory), {repo} (the repository's root), the interpreters {python} and {node}, looked up
// on PATH only when the scenario names them, and {gobin}, the Go test workers built once.
func placeholders(doc map[string]any, tmp string) (*strings.Replacer, error) {
	text := string(mustJSON(doc))
	repo, err := filepath.Abs(filepath.Join("..", "..", ".."))
	if err == nil {
		repo, err = filepath.EvalSymlinks(repo)
	}
	if err != nil {
		return nil, err
	}
	pairs := []string{"{tmp}", tmp, "{repo}", repo}
	for _, interpreter := range []struct{ placeholder, program, what string }{
		{"{python}", "python3", "a Python 3.10 or later"},
		{"{node}", "node", "a Node.js 22.18 or later"},
	} {
		if !strings.Contains(text, interpreter.placeholder) {
			continue
		}
		found, err := exec.LookPath(interpreter.program)
		if err != nil {
			return nil, fmt.Errorf("the scenario needs %s for %s: %v", interpreter.what, interpreter.placeholder, err)
		}
		if found, err = filepath.Abs(found); err != nil {
			return nil, err
		}
		pairs = append(pairs, interpreter.placeholder, found)
	}
	if strings.Contains(text, "{gobin}") {
		dir, err := gobin(repo)
		if err != nil {
			return nil, err
		}
		pairs = append(pairs, "{gobin}", dir)
	}
	return strings.NewReplacer(pairs...), nil
}

// substitute replaces the placeholders in every string.
func substitute(value any, replacer *strings.Replacer) any {
	switch value := value.(type) {
	case string:
		return replacer.Replace(value)
	case []any:
		items := make([]any, len(value))
		for index, item := range value {
			items[index] = substitute(item, replacer)
		}
		return items
	case map[string]any:
		object := make(map[string]any, len(value))
		for key, item := range value {
			object[key] = substitute(item, replacer)
		}
		return object
	}
	return value
}

// runner plays one scenario.
type runner struct {
	runtime string
	tmp     string
	args    []string
	host    *host
	saved   vars

	client *reins.Client
	stderr *bytes.Buffer
	raw    *rawConn
	fake   *fakeRuntime

	// Over HTTP: the runtime serving the endpoint, the clients of the other principals, the
	// subscriptions of background subscribe steps and the remote worker processes.
	http   bool
	remote map[string]any
	// httpSettings is the settings' http object.
	httpSettings map[string]any
	server       *httpruntime.Server
	principals   map[string]*reins.Client
	background   map[string]*collector
	workers      []*remoteWorker
}

func runScenario(doc map[string]any, runtimePath string, overHTTP bool) (err error) {
	tmp, err := os.MkdirTemp("", "reins-conformance-")
	if err != nil {
		return err
	}
	defer os.RemoveAll(tmp)
	if tmp, err = filepath.EvalSymlinks(tmp); err != nil {
		return err
	}
	replacer, err := placeholders(doc, tmp)
	if err != nil {
		return err
	}
	doc = substitute(doc, replacer).(map[string]any)
	files, _ := doc["files"].(map[string]any)
	for path, content := range files {
		target := filepath.Join(tmp, filepath.FromSlash(path))
		if err := os.MkdirAll(filepath.Dir(target), 0o755); err != nil {
			return err
		}
		if err := os.WriteFile(target, []byte(content.(string)), 0o644); err != nil {
			return err
		}
	}
	r := &runner{runtime: runtimePath, tmp: tmp, saved: vars{}, http: overHTTP,
		principals: map[string]*reins.Client{}, background: map[string]*collector{}}
	r.remote, _ = doc["remote_workers"].(map[string]any)
	runtimeSpec, _ := doc["runtime"].(map[string]any)
	args, _ := runtimeSpec["args"].([]any)
	for _, arg := range args {
		r.args = append(r.args, arg.(string))
	}
	r.httpSettings = httpSettings(runtimeSpec)
	hostSpec, _ := doc["host"].(map[string]any)
	r.host = newHost(hostSpec)
	defer func() {
		if closeErr := r.finish(); err == nil {
			err = closeErr
		}
		if err == nil {
			err = r.host.firstProblem()
		}
	}()
	return r.play(doc)
}

func (r *runner) play(doc map[string]any) error {
	transport, _ := doc["transport"].(string)
	connect, expectConnectError := doc["connect"].(map[string]any)
	var connectErr error
	switch transport {
	case "raw":
		raw, err := startRaw(r.runtime, r.args, r.tmp)
		if err != nil {
			return err
		}
		r.raw = raw
	case "fake":
		transcript, _ := doc["fake"].([]any)
		r.client, r.fake, connectErr = r.startFake(transcript)
	default:
		r.client, connectErr = r.connect()
	}
	if transport != "raw" {
		switch {
		case connectErr == nil && expectConnectError:
			return errors.New("connecting succeeded, but the scenario expects it to fail")
		case connectErr != nil && expectConnectError:
			failure, ok := protocolErrorOf(connectErr)
			if !ok {
				return fmt.Errorf("connecting failed without a protocol error: %v", connectErr)
			}
			if err := check(connect["error"], failure, true, ""); err != nil {
				return fmt.Errorf("connecting failed differently: %v", err)
			}
		case connectErr != nil:
			return fmt.Errorf("connecting failed: %v", connectErr)
		}
	}
	steps, _ := doc["steps"].([]any)
	for index, item := range steps {
		step := item.(map[string]any)
		op, _ := step["op"].(string)
		if err := r.step(step, op, transport == "raw"); err != nil {
			if r.fake != nil && op != "transcript" {
				if failure := r.fake.failure(); failure != nil {
					return fmt.Errorf("step %d (%s): %v; %v", index, op, err, failure)
				}
			}
			return fmt.Errorf("step %d (%s): %v", index, op, err)
		}
		if err := r.host.firstProblem(); err != nil {
			return fmt.Errorf("after step %d (%s): %v", index, op, err)
		}
	}
	return nil
}

func (r *runner) connect() (*reins.Client, error) {
	if r.http {
		return r.connectHTTP()
	}
	opts, err := r.host.options()
	if err != nil {
		return nil, err
	}
	r.stderr = &bytes.Buffer{}
	opts.Runtime = r.runtime
	opts.Args = r.args
	opts.Dir = r.tmp
	opts.Stderr = &lockedWriter{buffer: r.stderr}
	ctx, cancel := context.WithTimeout(context.Background(), callTimeout)
	defer cancel()
	return reins.Connect(ctx, opts)
}

type lockedWriter struct {
	mu     sync.Mutex
	buffer *bytes.Buffer
}

func (w *lockedWriter) Write(p []byte) (int, error) {
	w.mu.Lock()
	defer w.mu.Unlock()
	return w.buffer.Write(p)
}

// protocolErrorOf is the protocol error object an operation failed with, in wire form.
func protocolErrorOf(err error) (any, bool) {
	var failure *reins.Error
	if !errors.As(err, &failure) {
		return nil, false
	}
	value, encodeErr := toJSON(failure)
	return value, encodeErr == nil
}

func timeoutOf(step map[string]any) time.Duration {
	if value, ok := step["timeout_ms"]; ok {
		if ms, err := asInt(value); err == nil {
			return time.Duration(ms) * time.Millisecond
		}
	}
	return defaultTimeout
}

// outcome is a step's result: value, or the protocol error object in failure. err is a
// failure of the runner itself.
type outcome struct {
	value   any
	failure any
	none    bool
}

func (r *runner) step(raw map[string]any, op string, rawTransport bool) error {
	expanded, err := expand(raw, r.saved, nil)
	if err != nil {
		return err
	}
	step := expanded.(map[string]any)
	var result outcome
	if rawTransport {
		result, err = r.rawStep(op, step)
	} else {
		result, err = r.bindingStep(op, step)
	}
	if err != nil {
		return err
	}
	if result.none {
		return nil
	}
	pattern, wantError := step["error"]
	switch {
	case wantError && result.failure != nil:
		if err := check(pattern, result.failure, true, ""); err != nil {
			return fmt.Errorf("the error does not match: %v; it was %s", err, short(result.failure))
		}
		return nil
	case wantError:
		return fmt.Errorf("expected an error like %s, but the step succeeded: %s", short(pattern), short(result.value))
	case result.failure != nil:
		return fmt.Errorf("failed: %s", short(result.failure))
	}
	if expect, ok := step["expect"]; ok {
		if err := check(expect, result.value, true, ""); err != nil {
			return fmt.Errorf("%v; the outcome was %s", err, short(result.value))
		}
	}
	if types, ok := step["types"]; ok {
		actual := []any{}
		object, _ := result.value.(map[string]any)
		events, _ := object["events"].([]any)
		for _, event := range events {
			members, _ := event.(map[string]any)
			if members["ephemeral"] == true {
				continue
			}
			actual = append(actual, members["type"])
		}
		if !equal(types, actual) {
			return fmt.Errorf("the event types are %s, expected %s", short(actual), short(types))
		}
	}
	if save, ok := step["save"].(map[string]any); ok {
		for name, path := range save {
			value, found := pointer(result.value, path.(string))
			if !found {
				return fmt.Errorf("save %s: the outcome has nothing at %q", name, path)
			}
			r.saved[name] = value
		}
	}
	return nil
}

// result turns what a binding call returned into an outcome.
func result(value any, err error) (outcome, error) {
	if err != nil {
		if failure, ok := protocolErrorOf(err); ok {
			return outcome{failure: failure}, nil
		}
		return outcome{}, err
	}
	encoded, err := toJSON(value)
	if err != nil {
		return outcome{}, err
	}
	return outcome{value: encoded}, nil
}

func callContext() (context.Context, context.CancelFunc) {
	return context.WithTimeout(context.Background(), callTimeout)
}

func stringOf(step map[string]any, member string) string {
	value, _ := step[member].(string)
	return value
}

func (r *runner) needClient() error {
	if r.client == nil {
		return errors.New("there is no connection")
	}
	return nil
}

func (r *runner) bindingStep(op string, step map[string]any) (outcome, error) {
	switch op {
	case "restart", "transcript", "files", "calls", "release":
	default:
		if err := r.needClient(); err != nil {
			return outcome{}, err
		}
	}
	ctx, cancel := callContext()
	defer cancel()
	run := stringOf(step, "run")
	client := r.client
	if principal := stringOf(step, "principal"); principal != "" {
		other, err := r.principalClient(principal)
		if err != nil {
			return outcome{}, err
		}
		client = other
	}
	switch op {
	case "hello":
		hello, err := toJSON(r.client.Hello())
		if err != nil {
			return outcome{}, err
		}
		hello.(map[string]any)["negotiated"], _ = toJSON(r.client.Capabilities())
		return outcome{value: hello}, nil
	case "start":
		var task struct {
			Input      json.RawMessage      `json:"input"`
			Workspace  *reins.WorkspaceSpec `json:"workspace"`
			Controller string               `json:"controller"`
		}
		if err := json.Unmarshal(mustJSON(step["task"]), &task); err != nil {
			return outcome{}, fmt.Errorf("the binding cannot express the task: %v", err)
		}
		var config reins.RunConfig
		if err := json.Unmarshal(mustJSON(step["config"]), &config); err != nil {
			return outcome{}, fmt.Errorf("the binding cannot express the configuration: %v", err)
		}
		return result(client.Start(ctx, reins.StartParams{
			Task:   reins.Task{Input: task.Input, Workspace: task.Workspace, Controller: task.Controller},
			Config: config,
			Run:    run,
		}))
	case "events":
		after, _ := asInt(step["after"])
		var options []reins.CallOption
		if limit, ok := step["limit"]; ok {
			n, _ := asInt(limit)
			options = append(options, reins.Limit(int(n)))
		}
		if wait, ok := step["wait_ms"]; ok {
			ms, _ := asInt(wait)
			options = append(options, reins.Wait(time.Duration(ms)*time.Millisecond))
		}
		return result(client.EventsPage(ctx, run, after, options...))
	case "subscribe":
		if name := stringOf(step, "background"); name != "" {
			return r.subscribeBackground(run, name, step)
		}
		return r.subscribe(run, step)
	case "collect":
		return r.collect(step)
	case "signal":
		return result(client.Signal(ctx, run, json.RawMessage(mustJSON(step["input"]))))
	case "resolve":
		response, err := responseOf(step["response"])
		if err != nil {
			return outcome{}, err
		}
		return result(client.Resolve(ctx, run, fmt.Sprint(step["request"]), response))
	case "cancel":
		var options []reins.CallOption
		if reason, ok := step["reason"].(string); ok {
			options = append(options, reins.Reason(reason))
		}
		return result(client.Cancel(ctx, run, options...))
	case "resume":
		return r.resume(client, run, step)
	case "result":
		var options []reins.CallOption
		if wait, ok := step["wait_ms"]; ok {
			ms, _ := asInt(wait)
			options = append(options, reins.Wait(time.Duration(ms)*time.Millisecond))
		}
		return result(client.Result(ctx, run, options...))
	case "artifact":
		var options []reins.CallOption
		if offset, ok := step["offset"]; ok {
			n, _ := asInt(offset)
			options = append(options, reins.Offset(n))
		}
		if limit, ok := step["limit"]; ok {
			n, _ := asInt(limit)
			options = append(options, reins.Limit(int(n)))
		}
		return result(client.Artifact(ctx, run, fmt.Sprint(step["ref"]), options...))
	case "read_artifact":
		data, descriptor, err := client.ReadArtifact(ctx, run, fmt.Sprint(step["ref"]))
		if err != nil {
			return result(nil, err)
		}
		members := map[string]any{"artifact": descriptor, "size": len(data), "text": nil}
		if utf8.Valid(data) {
			members["text"] = string(data)
			if parsed, err := decodeJSON(data); err == nil {
				members["json"] = parsed
			}
		}
		return result(members, nil)
	case "await":
		return r.await(run, step)
	case "provide":
		add, err := r.host.named(step["provides"])
		if err != nil {
			return outcome{}, err
		}
		var withdraw reins.Withdrawal
		if members, ok := step["withdraw"]; ok {
			if err := json.Unmarshal(mustJSON(members), &withdraw); err != nil {
				return outcome{}, fmt.Errorf("the binding cannot express the withdrawal: %v", err)
			}
		}
		names, err := r.client.Update(ctx, add, withdraw)
		if err != nil {
			return result(nil, err)
		}
		return result(map[string]any{"provides": names}, nil)
	case "calls":
		view, err := r.host.wait(stringOf(step, "kind"), stringOf(step, "name"), step["expect"], timeoutOf(step))
		if err != nil {
			return outcome{}, err
		}
		return outcome{value: view}, nil
	case "restart":
		return outcome{none: true}, r.restart(stringOf(step, "mode"))
	case "release":
		r.host.release(stringOf(step, "hold"))
		return outcome{none: true}, nil
	case "files":
		files := map[string]any{}
		expect, _ := step["expect"].(map[string]any)
		for path := range expect {
			data, err := os.ReadFile(filepath.Join(r.tmp, filepath.FromSlash(path)))
			switch {
			case errors.Is(err, os.ErrNotExist):
				files[path] = nil
			case err != nil:
				return outcome{}, err
			default:
				files[path] = string(data)
			}
		}
		return outcome{value: files}, nil
	case "transcript":
		if r.fake == nil {
			return outcome{}, errors.New("there is no fake runtime")
		}
		return outcome{none: true}, r.fake.wait(timeoutOf(step))
	}
	return outcome{}, fmt.Errorf("unknown step %q", op)
}

// responseOf builds a resolve response from its wire form.
func responseOf(value any) (reins.Response, error) {
	members, _ := value.(map[string]any)
	var response reins.Response
	if decision, ok := members["decision"].(string); ok {
		switch decision {
		case reins.DecisionAllow:
			response = reins.Allow()
		case reins.DecisionDeny:
			response = reins.Deny()
		default:
			return response, fmt.Errorf("the binding cannot express the decision %q", decision)
		}
		if reason, ok := members["reason"].(string); ok {
			response = response.WithReason(reason)
		}
	} else if v, ok := members["value"]; ok {
		response = reins.Value(json.RawMessage(mustJSON(v)))
	} else {
		return response, fmt.Errorf("the binding cannot express the response %s", short(value))
	}
	if identity, ok := members["identity"].(string); ok {
		response = response.WithIdentity(identity)
	}
	return response, nil
}

func (r *runner) subscribe(run string, step map[string]any) (outcome, error) {
	ctx, cancel := callContext()
	defer cancel()
	after, _ := asInt(step["after"])
	count := int64(-1)
	if value, ok := step["count"]; ok {
		count, _ = asInt(value)
	}
	sub, err := r.client.Subscribe(ctx, run, after)
	if err != nil {
		return result(nil, err)
	}
	timer := time.NewTimer(timeoutOf(step))
	defer timer.Stop()
	durable, ephemeral := []any{}, []any{}
	ended := false
	for count < 0 || int64(len(durable)) < count {
		select {
		case event, ok := <-sub.Events():
			if !ok {
				if !sub.Ended() {
					// Ended by the binding with an error (an invalid notification, a fault of
					// the connection): the step's outcome is that error.
					if failure, ok := protocolErrorOf(sub.Err()); ok {
						return outcome{failure: failure}, nil
					}
					return outcome{}, fmt.Errorf("the subscription closed without an end: %v", sub.Err())
				}
				ended = true
				goto collected
			}
			raw, err := decodeJSON(event.Raw)
			if err != nil {
				return outcome{}, err
			}
			if event.Ephemeral {
				ephemeral = append(ephemeral, raw)
			} else {
				durable = append(durable, raw)
			}
		case <-timer.C:
			_ = sub.Close()
			return outcome{}, fmt.Errorf("the subscription delivered %d durable events and no end within %s", len(durable), timeoutOf(step))
		}
	}
collected:
	if !ended {
		if err := sub.Close(); err != nil {
			return result(nil, err)
		}
	}
	return outcome{value: map[string]any{"events": durable, "ephemeral": ephemeral, "ended": ended}}, nil
}

// resume resumes the run through the step's client (the host's, or its principal's), retrying a
// conflict run_owned until retry_ms has passed.
func (r *runner) resume(client *reins.Client, run string, step map[string]any) (outcome, error) {
	retry := time.Duration(0)
	if value, ok := step["retry_ms"]; ok {
		ms, _ := asInt(value)
		retry = time.Duration(ms) * time.Millisecond
	}
	deadline := time.Now().Add(retry)
	for {
		ctx, cancel := callContext()
		snapshot, err := client.Resume(ctx, run)
		cancel()
		var failure *reins.Error
		owned := errors.As(err, &failure) && failure.Code == reins.CodeConflict && failure.DataString("reason") == "run_owned"
		if !owned || !time.Now().Before(deadline) {
			return result(snapshot, err)
		}
		time.Sleep(50 * time.Millisecond)
	}
}

func (r *runner) await(run string, step map[string]any) (outcome, error) {
	timeout := timeoutOf(step)
	deadline := time.Now().Add(timeout)
	if status, ok := step["status"].(string); ok {
		for {
			wait := time.Until(deadline)
			if wait > time.Second {
				wait = time.Second
			}
			ctx, cancel := callContext()
			current, err := r.client.Result(ctx, run, reins.Wait(wait))
			cancel()
			if err != nil {
				return outcome{}, fmt.Errorf("result failed: %v", err)
			}
			if string(current.Status) == status {
				return result(current, nil)
			}
			if current.Status.Final() || !time.Now().Before(deadline) {
				encoded, _ := toJSON(current)
				return outcome{}, fmt.Errorf("the run did not become %s (it is %s): %s", status, current.Status, short(encoded))
			}
			if current.Status != reins.StatusRunning {
				time.Sleep(20 * time.Millisecond)
			}
		}
	}
	wanted := step["event"]
	after := int64(0)
	seen := []any{}
	for {
		wait := time.Until(deadline)
		if wait > time.Second {
			wait = time.Second
		}
		if wait < 0 {
			wait = 0
		}
		ctx, cancel := callContext()
		page, err := r.client.EventsPage(ctx, run, after, reins.Limit(1000), reins.Wait(wait))
		cancel()
		if err != nil {
			return outcome{}, fmt.Errorf("events failed: %v", err)
		}
		for _, event := range page.Events {
			raw, err := decodeJSON(event.Raw)
			if err != nil {
				return outcome{}, err
			}
			if check(wanted, raw, true, "") == nil {
				return outcome{value: raw}, nil
			}
			seen = append(seen, event.Type)
		}
		after = page.Next
		if page.Done || !time.Now().Before(deadline) {
			return outcome{}, fmt.Errorf("no event matches %s; the run has %s", short(wanted), short(seen))
		}
	}
}

func (r *runner) restart(mode string) error {
	if r.raw != nil {
		if err := r.raw.close(); err != nil {
			return err
		}
		raw, err := startRaw(r.runtime, r.args, r.tmp)
		r.raw = raw
		return err
	}
	if r.http {
		return r.restartHTTP(mode)
	}
	if r.client == nil {
		return errors.New("there is no runtime to restart")
	}
	var err error
	if mode == "kill" {
		err = r.client.Kill()
	} else {
		err = r.client.Close()
	}
	r.client = nil
	if err != nil {
		return fmt.Errorf("stopping the runtime: %v", err)
	}
	client, err := r.connect()
	if err != nil {
		return fmt.Errorf("the new runtime: %v", err)
	}
	r.client = client
	return nil
}

func (r *runner) finish() error {
	var first error
	if r.http {
		first = r.finishHTTP()
	}
	if r.fake != nil {
		r.fake.closeOutput()
	}
	if r.client != nil {
		if err := r.client.Close(); err != nil && r.fake == nil {
			first = fmt.Errorf("closing the runtime: %v", err)
		}
		r.client = nil
	}
	if r.fake != nil {
		r.fake.join()
	}
	if r.raw != nil {
		if err := r.raw.close(); err != nil && first == nil {
			first = err
		}
		r.raw = nil
	}
	return first
}

// fakeRuntime plays a transcript on the runtime's side of a connection made with Attach.
type fakeRuntime struct {
	writer *io.PipeWriter
	mu     sync.Mutex
	done   chan struct{}
	err    error
	exited chan struct{}
}

func (r *runner) startFake(transcript []any) (*reins.Client, *fakeRuntime, error) {
	hostReader, fakeWriter := io.Pipe()
	fakeReader, hostWriter := io.Pipe()
	fake := &fakeRuntime{writer: fakeWriter, done: make(chan struct{}), exited: make(chan struct{})}
	go fake.play(transcript, fakeReader)
	opts, err := r.host.options()
	if err != nil {
		return nil, fake, err
	}
	opts.ShutdownTimeout = 2 * time.Second
	ctx, cancel := callContext()
	defer cancel()
	client, err := reins.Attach(ctx, hostReader, hostWriter, opts)
	if err != nil {
		_ = hostWriter.Close()
	}
	return client, fake, err
}

func (f *fakeRuntime) play(transcript []any, reader io.Reader) {
	defer close(f.exited)
	lines := bufio.NewReader(reader)
	var last any
	fail := func(err error) {
		f.mu.Lock()
		f.err = err
		f.mu.Unlock()
		close(f.done)
		// The binding sees the end of the connection, so its calls fail at once.
		_ = f.writer.Close()
		_, _ = io.Copy(io.Discard, lines)
	}
	// Messages of the binding that no recv took yet: the binding's requests and replies may
	// interleave with the steps' requests in any order.
	var unmatched []any
	for index, entry := range transcript {
		item := entry.(map[string]any)
		if wanted, ok := item["recv"]; ok {
			found := false
			for position, message := range unmatched {
				if check(wanted, message, true, "") == nil {
					last = message
					unmatched = append(unmatched[:position], unmatched[position+1:]...)
					found = true
					break
				}
			}
			for !found {
				line, err := lines.ReadBytes('\n')
				if err != nil && len(line) == 0 {
					fail(fmt.Errorf("fake transcript item %d: the binding ended the connection without a message like %s; unmatched: %s",
						index, short(wanted), short(unmatched)))
					return
				}
				message, err := decodeJSON(line)
				if err != nil {
					fail(fmt.Errorf("fake transcript item %d: the binding sent a line that is not JSON (%v): %s", index, err, line))
					return
				}
				if check(wanted, message, true, "") == nil {
					last = message
					found = true
				} else {
					unmatched = append(unmatched, message)
				}
			}
			continue
		}
		var line []byte
		if message, ok := item["send"]; ok {
			expanded, err := expand(message, nil, last)
			if err != nil {
				fail(fmt.Errorf("fake transcript item %d: %v", index, err))
				return
			}
			line = mustJSON(expanded)
		} else {
			line = []byte(item["send_line"].(string))
		}
		if _, err := f.writer.Write(append(line, '\n')); err != nil {
			fail(fmt.Errorf("fake transcript item %d: the fake runtime could not write: %v", index, err))
			return
		}
	}
	close(f.done)
	_, _ = io.Copy(io.Discard, lines)
	// The host's output ended: end the fake's output too, as a runtime does at the end of its input.
	_ = f.writer.Close()
}

func (f *fakeRuntime) wait(timeout time.Duration) error {
	select {
	case <-f.done:
		f.mu.Lock()
		defer f.mu.Unlock()
		return f.err
	case <-time.After(timeout):
		return fmt.Errorf("the fake runtime's transcript did not end within %s", timeout)
	}
}

// failure is how the transcript failed, if it has failed.
func (f *fakeRuntime) failure() error {
	select {
	case <-f.done:
		f.mu.Lock()
		defer f.mu.Unlock()
		return f.err
	default:
		return nil
	}
}

func (f *fakeRuntime) closeOutput() { _ = f.writer.Close() }

func (f *fakeRuntime) join() {
	select {
	case <-f.exited:
	case <-time.After(5 * time.Second):
	}
}

// rawConn is a runtime process the runner writes lines to itself.
type rawConn struct {
	cmd   *exec.Cmd
	stdin io.WriteCloser
	// inputBroken is set once a write found the runtime no longer reading (see rawStep "send").
	inputBroken bool
	lines       chan rawLine
	buffer      []any
	eof         bool
	stderr      *lockedWriter
	exited      chan struct{}
	exitErr     error
}

type rawLine struct {
	message   any
	malformed string
	end       bool
}

func startRaw(runtimePath string, args []string, dir string) (*rawConn, error) {
	cmd := exec.Command(runtimePath, args...)
	cmd.Dir = dir
	stdin, err := cmd.StdinPipe()
	if err != nil {
		return nil, err
	}
	stdout, err := cmd.StdoutPipe()
	if err != nil {
		return nil, err
	}
	conn := &rawConn{cmd: cmd, stdin: stdin, lines: make(chan rawLine, 1024),
		stderr: &lockedWriter{buffer: &bytes.Buffer{}}, exited: make(chan struct{})}
	cmd.Stderr = conn.stderr
	if err := cmd.Start(); err != nil {
		return nil, err
	}
	go func() {
		reader := bufio.NewReader(stdout)
		for {
			line, err := reader.ReadBytes('\n')
			if len(line) > 0 {
				text := strings.TrimRight(string(line), "\r\n")
				if message, decodeErr := decodeJSON([]byte(text)); decodeErr == nil {
					if _, ok := message.(map[string]any); ok {
						conn.lines <- rawLine{message: message}
						continue
					}
				}
				conn.lines <- rawLine{malformed: text}
			}
			if err != nil {
				conn.lines <- rawLine{end: true}
				return
			}
		}
	}()
	go func() {
		conn.exitErr = cmd.Wait()
		close(conn.exited)
	}()
	return conn, nil
}

func (c *rawConn) receive(wanted any, timeout time.Duration) (any, error) {
	for index, message := range c.buffer {
		if check(wanted, message, true, "") == nil {
			c.buffer = append(c.buffer[:index], c.buffer[index+1:]...)
			return message, nil
		}
	}
	timer := time.NewTimer(timeout)
	defer timer.Stop()
	for {
		if c.eof {
			return nil, fmt.Errorf("the runtime ended its output without a message like %s", short(wanted))
		}
		select {
		case line := <-c.lines:
			switch {
			case line.end:
				c.eof = true
			case line.malformed != "":
				return nil, fmt.Errorf("the runtime wrote a line that is not a message: %s", line.malformed)
			case check(wanted, line.message, true, "") == nil:
				return line.message, nil
			default:
				c.buffer = append(c.buffer, line.message)
			}
		case <-timer.C:
			return nil, fmt.Errorf("no message like %s within %s", short(wanted), timeout)
		}
	}
}

// exitCode waits for the process to exit; -1 when it was killed by a signal.
func (c *rawConn) exitCode(timeout time.Duration) (int, error) {
	select {
	case <-c.exited:
	case <-time.After(timeout):
		_ = c.cmd.Process.Kill()
		<-c.exited
		return 0, fmt.Errorf("the runtime did not exit within %s and was killed", timeout)
	}
	return c.cmd.ProcessState.ExitCode(), nil
}

func (c *rawConn) close() error {
	_ = c.stdin.Close()
	_, err := c.exitCode(defaultTimeout)
	return err
}

// inputGone reports whether a write to the runtime failed because the runtime no longer reads
// its input: a broken pipe or a reset, or a pipe already closed on this side.
func inputGone(err error) bool {
	// Windows: ERROR_BROKEN_PIPE and ERROR_NO_DATA ("the pipe is being closed").
	var code syscall.Errno
	if runtime.GOOS == "windows" && errors.As(err, &code) && (code == 109 || code == 232) {
		return true
	}
	return errors.Is(err, syscall.EPIPE) || errors.Is(err, syscall.ECONNRESET) ||
		errors.Is(err, os.ErrClosed) || errors.Is(err, io.ErrClosedPipe)
}

func TestARunnerSetsNoLeaseOfItsOwn(t *testing.T) {
	if lease, set := httpSettings(nil)["lease_ms"]; set {
		t.Errorf("a scenario without http_lease_ms has the lease %v, not the runtime's default", lease)
	}
	if lease := httpSettings(map[string]any{"http_lease_ms": 10000})["lease_ms"]; lease != 10000 {
		t.Errorf("a scenario with http_lease_ms 10000 has the lease %v", lease)
	}
}

func TestInputGoneOnABrokenPipe(t *testing.T) {
	reader, writer, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	defer writer.Close()
	_ = reader.Close()
	if _, err := writer.Write([]byte("x\n")); !inputGone(err) {
		t.Fatalf("a write to a pipe nobody reads: %v is not taken as the input gone", err)
	}
	if inputGone(errors.New("disk full")) || inputGone(nil) {
		t.Fatal("an unrelated error is taken as the input gone")
	}
}

func (r *runner) rawStep(op string, step map[string]any) (outcome, error) {
	if op == "restart" {
		return outcome{none: true}, r.restart("close")
	}
	c := r.raw
	switch op {
	case "send":
		var data []byte
		if line, ok := step["line"].(string); ok {
			data = []byte(line)
		} else if message, ok := step["message"]; ok {
			data = mustJSON(message)
		} else {
			decoded, err := base64.StdEncoding.DecodeString(stringOf(step, "base64"))
			if err != nil {
				return outcome{}, err
			}
			data = decoded
		}
		if newline, ok := step["newline"].(bool); !ok || newline {
			data = append(data, '\n')
		}
		if c.inputBroken {
			return outcome{none: true}, nil
		}
		if _, err := c.stdin.Write(data); err != nil {
			if !inputGone(err) {
				return outcome{}, fmt.Errorf("writing to the runtime: %v", err)
			}
			// The runtime stopped reading, as it does after a connection fault
			// (conformance/README.md: "the runtime stops reading and exits 0"), before it read
			// all of this (a line of 16 MiB and one byte, say). What it did not read is dropped;
			// the next step (closed, receive) says whether that was right. The Python and
			// TypeScript runners do the same.
			c.inputBroken = true
		}
		return outcome{none: true}, nil
	case "close_input":
		return outcome{none: true}, c.stdin.Close()
	case "receive":
		wanted, ok := step["match"]
		if !ok {
			wanted = map[string]any{}
		}
		message, err := c.receive(wanted, timeoutOf(step))
		if err != nil {
			return outcome{}, err
		}
		return outcome{value: message}, nil
	case "closed":
		timeout := timeoutOf(step)
		deadline := time.Now().Add(timeout)
		for !c.eof {
			select {
			case line := <-c.lines:
				switch {
				case line.end:
					c.eof = true
				case line.malformed != "":
					return outcome{}, fmt.Errorf("the runtime wrote a line that is not a message: %s", line.malformed)
				default:
					c.buffer = append(c.buffer, line.message)
				}
			case <-time.After(time.Until(deadline)):
				return outcome{}, errors.New("the runtime did not end its output")
			}
		}
		code, err := c.exitCode(time.Until(deadline))
		if err != nil {
			return outcome{}, err
		}
		if expected, ok := step["exit_code"]; ok {
			if want, _ := asInt(expected); int64(code) != want {
				c.stderr.mu.Lock()
				diagnostics := c.stderr.buffer.String()
				c.stderr.mu.Unlock()
				return outcome{}, fmt.Errorf("the runtime exited with %d, expected %d: %s", code, want, diagnostics)
			}
		}
		if len(c.buffer) > 0 {
			return outcome{}, fmt.Errorf("messages no step received: %s", short(c.buffer))
		}
		return outcome{none: true}, nil
	}
	return outcome{}, fmt.Errorf("unknown raw step %q", op)
}

// runtimeName is the file name of the runtime's binary on this system.
func runtimeName() string {
	if runtime.GOOS == "windows" {
		return "reins-runtime.exe"
	}
	return "reins-runtime"
}
