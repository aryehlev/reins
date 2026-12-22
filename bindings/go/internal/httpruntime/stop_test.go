package httpruntime

// How the runtime of the HTTP tests is stopped: by a signal on Unix, by the end of its input on Windows.

import (
	"errors"
	"net/http"
	"os"
	"path/filepath"
	"runtime"
	"slices"
	"testing"
	"time"
)

// TestStopPlan: Windows asks the runtime to stop by closing its input, every other system with
// SIGTERM (WIN-BINDINGS).
func TestStopPlan(t *testing.T) {
	for goos, want := range map[string]stopMethod{
		"windows": stopCloseInput, "linux": stopSIGTERM, "darwin": stopSIGTERM, "freebsd": stopSIGTERM,
	} {
		if got := stopPlan(goos); got != want {
			t.Errorf("stopPlan(%q) = %s, want %s", goos, got, want)
		}
	}
}

// TestStopRequestTakesThePlannedBranch: each platform's branch, injected and run here, calls its
// own action only and passes its error up.
func TestStopRequestTakesThePlannedBranch(t *testing.T) {
	var calls []stopMethod
	failure := errors.New("already closed")
	actions := stopActions{
		sigterm:    func() error { calls = append(calls, stopSIGTERM); return nil },
		closeInput: func() error { calls = append(calls, stopCloseInput); return failure },
	}
	if err := actions.request("linux"); err != nil || !slices.Equal(calls, []stopMethod{stopSIGTERM}) {
		t.Fatalf("linux: %v, calls %v", err, calls)
	}
	calls = nil
	if err := actions.request("windows"); !errors.Is(err, failure) || !slices.Equal(calls, []stopMethod{stopCloseInput}) {
		t.Fatalf("windows: %v, calls %v", err, calls)
	}
}

// runtimeBinary is $REINS_RUNTIME or the repository's target/debug/reins-runtime; the test is
// skipped without one.
func runtimeBinary(t *testing.T) string {
	t.Helper()
	if path := os.Getenv("REINS_RUNTIME"); path != "" {
		if _, err := os.Stat(path); err != nil {
			t.Fatalf("REINS_RUNTIME=%s: %v", path, err)
		}
		return path
	}
	name := "reins-runtime"
	if runtime.GOOS == "windows" {
		name += ".exe"
	}
	path, err := filepath.Abs(filepath.Join("..", "..", "..", "..", "target", "debug", name))
	if err == nil {
		if _, err = os.Stat(path); err == nil {
			return path
		}
	}
	t.Skipf("no runtime: REINS_RUNTIME is not set and %s does not exist (cargo build -p reins-runtime)", path)
	return ""
}

// TestEachStopPlanStopsARealRuntime runs the stop plan of each system against the real runtime
// on this one (where it can run): the Windows plan starts it serving the pipe as well (--stdio) on an input that
// is never written, and Stop closes that input; the runtime serves HTTP meanwhile and exits
// with status 0 well within the grace period, as it does on SIGTERM.
func TestEachStopPlanStopsARealRuntime(t *testing.T) {
	binary := runtimeBinary(t)
	plans := []string{"windows"}
	if runtime.GOOS != "windows" {
		// Windows has no SIGTERM to send.
		plans = append(plans, "linux")
	}
	for _, goos := range plans {
		t.Run(goos, func(t *testing.T) {
			server, err := start(Options{Runtime: binary, Dir: t.TempDir(), Principals: []Principal{{Name: "host", Host: true}}}, goos)
			if err != nil {
				t.Fatal(err)
			}
			t.Cleanup(server.Kill)
			if stdio := slices.Contains(server.cmd.Args, "--stdio"); stdio != (goos == "windows") {
				t.Fatalf("the runtime's arguments %v", server.cmd.Args)
			}
			response, err := http.Get(server.Endpoint + "/v1/runs")
			if err != nil {
				t.Fatalf("the runtime does not serve HTTP: %v", err)
			}
			_ = response.Body.Close()
			if response.StatusCode != http.StatusUnauthorized {
				t.Fatalf("a request without a token got %s", response.Status)
			}
			began := time.Now()
			if err := server.Stop(); err != nil {
				t.Fatalf("Stop: %v", err)
			}
			if took := time.Since(began); took > stopGrace/2 {
				t.Fatalf("Stop took %s", took)
			}
			if err := server.Stop(); err != nil {
				t.Fatalf("Stop of a stopped runtime: %v", err)
			}
		})
	}
}
