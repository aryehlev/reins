// Command port is the Go host of the Reins migration example: it ports the Go package of
// testdata/project to Rust with a controller written in Go, a Python parity checker and a
// scripted (or, opt-in, a live) editor model, and writes the verified result to a copy of the
// project. It is headless: no prompts, no terminal; it prints one JSON object on standard output.
//
//	port [-dir DIR] [-runtime PATH] [-store memory|sqlite:PATH] [-state-dir DIR] [-run ID]
//	     [-out DIR] [-max-attempts N] [-live MODEL] [-log]
//	port ... -stop-at-approval [-hold]     start, stop at the first approval request
//	port ... -resume -run ID [-out DIR]    resume a run another process started
//	port ... -lease-ms N                   the runtime's ownership lease of active runs
//
// Without -stop-at-approval and -resume it starts a run and approves patches of the crate in
// code. With -stop-at-approval it starts a run, prints the first pending approval request and
// exits (with -hold it waits to be killed instead). With -resume it resumes the run -run names
// from the store and its state directory, approves patches of the crate and finishes it. With
// -out a completed run's verified diff is applied to a copy of the project in that directory.
// A run whose host died while it was running stays owned by that host until its lease ends
// (-lease-ms of the dead host's runtime); -resume waits for that, within -timeout.
package main

import (
	"context"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"io"
	"os"
	"os/signal"
	"path/filepath"
	"syscall"
	"time"

	reins "github.com/aryehlev/reins/bindings/go"
	"github.com/aryehlev/reins/examples/port/harness"
)

func main() {
	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()
	os.Exit(run(ctx, os.Args[1:], os.Stdout, os.Stderr))
}

// Summary is what the command prints.
type Summary struct {
	Run    string          `json:"run"`
	Status reins.Status    `json:"status"`
	Output any             `json:"output,omitempty"`
	Error  *reins.Error    `json:"error,omitempty"`
	Usage  *reins.Usage    `json:"usage,omitempty"`
	Diffs  []reins.DiffRef `json:"diffs,omitempty"`
	// Evidence is the evidence bound to the candidate revision.
	Evidence []reins.BoundEvidence `json:"evidence,omitempty"`
	// Pending is the request the command stopped at (-stop-at-approval).
	Pending *reins.PendingRequest `json:"pending,omitempty"`
	// Delivered is where the verified diff was applied (-out).
	Delivered *harness.Delivery `json:"delivered,omitempty"`
}

// ownedPoll is how long resumeWhenFree waits before it resumes again while another process owns
// the run and the runtime does not say for how long; minOwnedWait is the shortest wait.
const (
	ownedPoll    = 250 * time.Millisecond
	minOwnedWait = 10 * time.Millisecond
)

// ownedWait is how long to wait before resuming again after err; false unless another live
// process owns the run (conflict, run_owned). The wait is the runtime's data.retry_after_ms when
// it gives one (revision 1.4: until the owner's lease expires, at most reins.MaxRetryAfter, at
// least minOwnedWait), else ownedPoll.
func ownedWait(err error) (time.Duration, bool) {
	if !reins.IsRunOwned(err) {
		return 0, false
	}
	if wait, ok := reins.RetryAfter(err); ok {
		return max(wait, minOwnedWait), true
	}
	return ownedPoll, true
}

// resumeWhenFree resumes the run. A process that died while the run was running (killed, or its
// machine lost) still holds the run's ownership lease until it expires, unless the store can
// prove the process has ended; the store then answers conflict (run_owned), and the resume is
// tried again when the lease should have expired (ownedWait) until it succeeds or ctx ends.
func resumeWhenFree(ctx context.Context, handle *reins.Run, stderr io.Writer) error {
	waiting := false
	for {
		_, err := handle.Resume(ctx)
		wait, owned := ownedWait(err)
		if !owned {
			return err
		}
		if !waiting {
			fmt.Fprintf(stderr, "port: another process owns the run; waiting for its lease to end (trying again in %s)\n", wait)
			waiting = true
		}
		select {
		case <-ctx.Done():
			return fmt.Errorf("%w (%v)", err, ctx.Err())
		case <-time.After(wait):
		}
	}
}

func run(ctx context.Context, args []string, stdout, stderr io.Writer) int {
	flags := flag.NewFlagSet("port", flag.ContinueOnError)
	flags.SetOutput(stderr)
	dir := flags.String("dir", ".", "the examples/port directory")
	runtimePath := flags.String("runtime", "", "the reins-runtime executable (default: REINS_RUNTIME, then PATH)")
	store := flags.String("store", "memory", "where runs are kept: memory or sqlite:PATH")
	stateDir := flags.String("state-dir", "", "the runtime's workspace state directory (needed to resume in another process)")
	runID := flags.String("run", "", "the run ID: of the new run, or of the run to resume")
	out := flags.String("out", "", "apply the verified diff of a completed run to a copy of the project in this directory, which must not exist")
	maxAttempts := flags.Int("max-attempts", 0, "the editor's proposals at most (default 3)")
	live := flags.String("live", "", "use this model through the runtime's Anthropic adapter instead of the scripted editor (reads ANTHROPIC_API_KEY)")
	stopAtApproval := flags.Bool("stop-at-approval", false, "stop at the first approval request: print it and exit")
	hold := flags.Bool("hold", false, "with -stop-at-approval: wait to be stopped instead of exiting")
	resume := flags.Bool("resume", false, "resume the run named by -run")
	logs := flags.Bool("log", false, "pass the runtime's diagnostics to standard error")
	leaseMS := flags.Int("lease-ms", 0, "the runtime's ownership lease of active runs in milliseconds (default: the runtime's)")
	timeout := flags.Duration("timeout", 10*time.Minute, "give up after this long")
	if err := flags.Parse(args); err != nil {
		return 2
	}
	if flags.NArg() != 0 || (*resume && (*runID == "" || *stopAtApproval)) || (*hold && !*stopAtApproval) {
		fmt.Fprintln(stderr, "port: bad arguments: -resume needs -run and excludes -stop-at-approval; -hold needs -stop-at-approval")
		return 2
	}
	opts := harness.Options{Dir: *dir, Runtime: *runtimePath, StateDir: *stateDir, MaxAttempts: *maxAttempts}
	switch {
	case *store == "memory":
		opts.Store = reins.MemoryStore()
	case len(*store) > len("sqlite:") && (*store)[:len("sqlite:")] == "sqlite:":
		path := (*store)[len("sqlite:"):]
		// The runtime opens the file but does not create its directory.
		if err := os.MkdirAll(filepath.Dir(path), 0o700); err != nil {
			fmt.Fprintln(stderr, "port: -store:", err)
			return 1
		}
		opts.Store = reins.SQLiteStore(path)
	default:
		fmt.Fprintf(stderr, "port: -store %s: use memory or sqlite:PATH\n", *store)
		return 2
	}
	// Checked before the run starts: a run that completes and then cannot be delivered is lost
	// with the memory store.
	if *out != "" {
		if _, err := os.Lstat(*out); err == nil {
			fmt.Fprintf(stderr, "port: -out %s already exists; name a directory that does not\n", *out)
			return 2
		}
	}
	if *live != "" {
		binding := reins.Anthropic(*live)
		opts.Editor = &binding
	}
	if *logs {
		opts.Stderr = stderr
		opts.RuntimeArgs = append(opts.RuntimeArgs, "--log")
	}
	if *leaseMS < 0 {
		fmt.Fprintln(stderr, "port: -lease-ms must not be negative")
		return 2
	}
	if *leaseMS > 0 {
		opts.RuntimeArgs = append(opts.RuntimeArgs, "--lease-ms", fmt.Sprint(*leaseMS))
	}
	h, err := harness.New(opts)
	if err != nil {
		fmt.Fprintln(stderr, "port:", err)
		return 1
	}
	defer h.Close()
	ctx, cancel := context.WithTimeout(ctx, *timeout)
	defer cancel()

	var handle *reins.Run
	if *resume {
		if handle, err = h.Run(ctx, *runID); err == nil {
			err = resumeWhenFree(ctx, handle, stderr)
		}
	} else {
		handle, err = h.Start(ctx, *runID)
	}
	if err != nil {
		fmt.Fprintln(stderr, "port:", err)
		return 1
	}
	approve := harness.Approver(harness.ApproveCrateEdits)
	if *stopAtApproval {
		approve = harness.StopAtApproval
	}
	result, err := harness.Drive(ctx, handle, approve)
	summary := Summary{Run: handle.ID, Status: result.Status, Error: result.Error, Diffs: result.Diffs, Evidence: result.Evidence}
	if result.Output != nil {
		summary.Output = result.Output
	}
	if result.Status.Final() {
		usage := result.Usage
		summary.Usage = &usage
	}
	switch {
	case errors.Is(err, harness.ErrStopped):
		summary.Pending = &result.Pending[0]
	case err != nil:
		fmt.Fprintln(stderr, "port:", err)
		return 1
	case *out != "" && result.Status == reins.StatusCompleted:
		delivery, err := harness.Deliver(ctx, handle, result, h.Project(), *out)
		if err != nil {
			fmt.Fprintln(stderr, "port:", err)
			return 1
		}
		summary.Delivered = &delivery
	}
	if err := json.NewEncoder(stdout).Encode(summary); err != nil {
		return 1
	}
	if *hold {
		// Wait to be stopped: a test kills this process (and the runtime) while the run waits.
		<-ctx.Done()
	}
	if result.Status == reins.StatusFailed || result.Status == reins.StatusCancelled {
		return 3
	}
	return 0
}
