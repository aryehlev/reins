package reins_test

// What the tests of this package share: finding or building the runtime, connecting to it, and checking
// every line the package sends against the protocol's schemas.

import (
	"bytes"
	"context"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"sync"
	"testing"
	"time"

	reins "github.com/aryehlev/reins/bindings/go"
	"github.com/aryehlev/reins/bindings/go/internal/jsonx"
	"github.com/aryehlev/reins/bindings/go/internal/schema"
)

// runtimePath is the reins-runtime the tests use; empty when there is none.
var runtimePath string

// runtimeMissing says why there is none.
var runtimeMissing string

// runtimeBroken is set when cargo is there but could not build the runtime: the tests that
// need it then fail rather than skip.
var runtimeBroken bool

// TestMain finds the runtime: REINS_RUNTIME when set; otherwise it builds the workspace's
// reins-runtime with cargo (target/debug/reins-runtime). Without cargo it uses that binary if it
// exists. Tests that need a runtime skip, with the reason, only when there is no cargo and no
// binary.
func TestMain(m *testing.M) {
	runtimePath, runtimeMissing = locateRuntime()
	if runtimePath == "" {
		fmt.Fprintf(os.Stderr, "reins tests: %s\n", runtimeMissing)
	}
	os.Exit(m.Run())
}

func locateRuntime() (string, string) {
	if path := os.Getenv(reins.RuntimeEnv); path != "" {
		if _, err := os.Stat(path); err != nil {
			runtimeBroken = true
			return "", fmt.Sprintf("%s=%s does not exist: %v", reins.RuntimeEnv, path, err)
		}
		return path, ""
	}
	root, err := filepath.Abs(filepath.Join("..", ".."))
	if err != nil {
		return "", err.Error()
	}
	if _, err := os.Stat(filepath.Join(root, "runtime", "Cargo.toml")); err != nil {
		return "", "the Rust workspace is not at ../.. and " + reins.RuntimeEnv + " is not set"
	}
	binary := filepath.Join(root, "target", "debug", runtimeName())
	cargo, err := exec.LookPath("cargo")
	if err != nil {
		if _, statErr := os.Stat(binary); statErr == nil {
			return binary, ""
		}
		return "", "cargo is not available, " + reins.RuntimeEnv + " is not set and " + binary +
			" does not exist; the tests that need a runtime are skipped"
	}
	var output bytes.Buffer
	build := exec.Command(cargo, "build", "--quiet", "-p", "reins-runtime", "--bin", "reins-runtime")
	build.Dir = root
	build.Stdout = &output
	build.Stderr = &output
	if err := build.Run(); err != nil {
		if _, statErr := os.Stat(binary); statErr == nil {
			fmt.Fprintf(os.Stderr, "reins tests: cargo build failed (%v); using the existing %s\n%s\n", err, binary, output.String())
			return binary, ""
		}
		runtimeBroken = true
		return "", fmt.Sprintf("cargo build -p reins-runtime failed: %v\n%s", err, output.String())
	}
	return binary, ""
}

// needRuntime skips the test when there is no runtime because cargo is not available, and
// fails it when cargo could not build one.
func needRuntime(t testing.TB) {
	t.Helper()
	if runtimeBroken {
		t.Fatal(runtimeMissing)
	}
	if runtimePath == "" {
		t.Skip(runtimeMissing)
	}
}

// tracer validates every line the binding sends against the protocol's schemas and keeps a
// transcript.
type tracer struct {
	t     testing.TB
	mu    sync.Mutex
	lines []string
	bad   []string
	// invalid are fragments of lines a test sends on purpose although they do not validate.
	invalid []string
}

// allowInvalid lets lines that contain fragment fail validation.
func (tr *tracer) allowInvalid(fragment string) {
	tr.mu.Lock()
	defer tr.mu.Unlock()
	tr.invalid = append(tr.invalid, fragment)
}

func newTracer(t testing.TB) *tracer { return &tracer{t: t} }

func (tr *tracer) trace(direction string, line []byte) {
	tr.mu.Lock()
	defer tr.mu.Unlock()
	tr.lines = append(tr.lines, direction+" "+string(line))
	if direction != "send" {
		return
	}
	if err := validateOutbound(line); err != nil {
		for _, fragment := range tr.invalid {
			if strings.Contains(string(line), fragment) {
				return
			}
		}
		tr.bad = append(tr.bad, fmt.Sprintf("%v: %s", err, line))
	}
}

func (tr *tracer) check() {
	tr.t.Helper()
	tr.mu.Lock()
	defer tr.mu.Unlock()
	for _, bad := range tr.bad {
		tr.t.Errorf("the binding sent a line that does not validate: %s", bad)
	}
}

func (tr *tracer) transcript() []string {
	tr.mu.Lock()
	defer tr.mu.Unlock()
	return append([]string(nil), tr.lines...)
}

// sent reports whether the binding sent a host request with the op.
func (tr *tracer) sent(op string) bool {
	tr.mu.Lock()
	defer tr.mu.Unlock()
	for _, line := range tr.lines {
		if strings.HasPrefix(line, "send ") && strings.Contains(line, `"op":"`+op+`"`) {
			return true
		}
	}
	return false
}

// validateOutbound checks a line the host sent: a host request, a decide reply, an invoke
// reply, a delta or an error reply.
func validateOutbound(line []byte) error {
	message, err := jsonx.ParseMessage(line)
	if err != nil {
		return err
	}
	validator := schema.Default()
	var definition string
	_, hasOp := message["op"]
	_, hasError := message["error"]
	_, hasAction := message["action"]
	_, hasValue := message["value"]
	_, hasDelta := message["delta"]
	switch {
	case hasOp:
		definition = schema.Def("host.schema.json", map[string]string{
			"hello": "HostHelloRequest", "start": "StartRequest", "events": "EventsRequest",
			"subscribe": "SubscribeRequest", "unsubscribe": "UnsubscribeRequest", "signal": "SignalRequest",
			"resolve": "ResolveRequest", "cancel": "CancelRequest", "resume": "ResumeRequest",
			"result": "ResultRequest", "artifact": "ArtifactRequest", "provide": "ProvideRequest",
			"put_artifact": "PutArtifactRequest",
		}[fmt.Sprint(message["op"])])
		if params, _ := message["params"].(map[string]any); message["op"] == "artifact" && params["invoke"] != nil {
			// A worker's read of an artifact of its call in flight (section 7.10).
			definition = schema.Def("adapter.schema.json", "WorkerArtifactRequest")
		}
	case hasError:
		definition = schema.Def("common.schema.json", "ErrorReply")
	case hasAction:
		definition = schema.Def("controller.schema.json", "DecideReply")
	case hasValue:
		definition = schema.Def("adapter.schema.json", "InvokeReply")
	case hasDelta:
		definition = schema.Def("adapter.schema.json", "InvokeDelta")
	default:
		return fmt.Errorf("an outbound message of no known class")
	}
	return validator.Validate(definition, message)
}

// connect starts a runtime with the options and closes it when the test ends.
func connect(t testing.TB, opts reins.Options) (*reins.Client, *tracer) {
	t.Helper()
	needRuntime(t)
	tr := newTracer(t)
	opts.Runtime = runtimePath
	if opts.Trace == nil {
		opts.Trace = tr.trace
	}
	if opts.Logf == nil {
		opts.Logf = t.Logf
	}
	if opts.Stderr == nil {
		opts.Stderr = testWriter{t}
	}
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	client, err := reins.Connect(ctx, opts)
	if err != nil {
		t.Fatalf("Connect: %v", err)
	}
	t.Cleanup(func() {
		if err := client.Close(); err != nil {
			t.Errorf("Close: %v", err)
		}
		tr.check()
		if t.Failed() {
			lines := tr.transcript()
			if len(lines) > 80 {
				lines = lines[len(lines)-80:]
			}
			t.Logf("the end of the transcript:\n%s", strings.Join(lines, "\n"))
		}
	})
	return client, tr
}

// testWriter sends the runtime's diagnostics to the test log.
type testWriter struct{ t testing.TB }

func (w testWriter) Write(p []byte) (int, error) {
	text := strings.TrimRight(string(p), "\n")
	if text != "" {
		w.t.Log("runtime: " + text)
	}
	return len(p), nil
}

// timeout is a context for one test step.
func timeout(t testing.TB) context.Context {
	t.Helper()
	ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
	t.Cleanup(cancel)
	return ctx
}

// runtimeName is the file name of the runtime's binary on this system.
func runtimeName() string {
	if runtime.GOOS == "windows" {
		return "reins-runtime.exe"
	}
	return "reins-runtime"
}
