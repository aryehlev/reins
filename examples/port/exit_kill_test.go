//go:build unix

package main

import (
	"bytes"
	"context"
	"fmt"
	"os"
	"path/filepath"
	"reflect"
	"runtime"
	"strings"
	"syscall"
	"testing"
	"time"

	reins "github.com/aryehlev/reins/bindings/go"
	"github.com/aryehlev/reins/bindings/go/tools"
	"github.com/aryehlev/reins/examples/port/harness"
	"github.com/aryehlev/reins/examples/port/internal/porttest"
)

// stallingProgram puts a stand-in for a program (go or cargo) first on a PATH. The first time it
// runs it records its process ID in pidFile and sleeps, so that a test can kill a host while the
// parity worker waits for it; later it runs the real program. The run configuration keeps the
// programs' paths that the starting host found, so every later process of the run uses the
// stand-in too. It returns the PATH variable to give the starting host.
func stallingProgram(t *testing.T, name, real string) (pathVariable, pidFile string) {
	t.Helper()
	dir := t.TempDir()
	pidFile = filepath.Join(dir, name+".pid")
	script := "#!/bin/sh\nif [ ! -e '" + pidFile + "' ]; then\n  echo $$ > '" + pidFile + ".tmp'\n  mv '" + pidFile + ".tmp' '" + pidFile + "'\n" +
		"  exec sleep 600\nfi\nexec '" + real + "' \"$@\"\n"
	if err := os.WriteFile(filepath.Join(dir, name), []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	return "PATH=" + dir + string(os.PathListSeparator) + os.Getenv("PATH"), pidFile
}

// waitForPID waits for a stand-in's process ID.
func waitForPID(t *testing.T, path string) int {
	t.Helper()
	deadline := time.Now().Add(3 * time.Minute)
	for {
		if content, err := os.ReadFile(path); err == nil {
			var pid int
			if _, err := fmt.Sscan(string(content), &pid); err == nil && pid > 0 {
				return pid
			}
		}
		if time.Now().After(deadline) {
			t.Fatalf("%s was not written", path)
		}
		time.Sleep(20 * time.Millisecond)
	}
}

// processGone reports whether a process no longer runs (a zombie counts as gone).
func processGone(pid int) bool {
	if syscall.Kill(pid, 0) != nil {
		return true
	}
	stat, err := os.ReadFile(fmt.Sprintf("/proc/%d/stat", pid))
	if err != nil {
		return false
	}
	fields := strings.Fields(string(stat[bytes.LastIndexByte(stat, ')')+1:]))
	return len(fields) > 0 && (fields[0] == "Z" || fields[0] == "X")
}

// killHost kills a host with its process group (the host and its runtime) and checks that
// nothing of it is left: not the parity worker, which runs in a process group of its own that
// the kill does not reach (the kernel kills it when its runtime dies), and not the stand-in
// program it was waiting for, which the worker runs in a session of its own.
func killHost(t *testing.T, h *host, standIn int) {
	t.Helper()
	tree := descendants(h.cmd.Process.Pid)
	requireParityWorker(t, h.name, tree)
	if err := syscall.Kill(-h.cmd.Process.Pid, syscall.SIGKILL); err != nil {
		t.Fatal(err)
	}
	if err := h.wait(); err == nil || !strings.Contains(err.Error(), "killed") {
		t.Fatalf("%s: %v, want killed", h.name, err)
	}
	waitGroupGone(t, h.cmd.Process.Pid)
	waitProcessesGone(t, h.name, tree)
	if runtime.GOOS != "linux" {
		syscall.Kill(standIn, syscall.SIGKILL)
		return
	}
	deadline := time.Now().Add(10 * time.Second)
	for !processGone(standIn) {
		if time.Now().After(deadline) {
			syscall.Kill(standIn, syscall.SIGKILL)
			t.Fatalf("the stand-in %d that %s's parity worker started outlived it", standIn, h.name)
		}
		time.Sleep(20 * time.Millisecond)
	}
}

// TestKillTheHostAtOtherPoints complements TestResumeInAnotherProcess, which ends process A at
// the approval request: here a host is killed with its process group while the parity worker
// builds, before any approval was requested (A, during the capture of the Go behaviour), and in
// the middle of a resume (B, during the first parity check, after it approved and applied the
// first patch). The next process resumes the run from the SQLite store and completes it. In
// every case each patch effect is started and completed exactly once, the delivered crate is
// the second proposal, and no process of a killed host is left.
func TestKillTheHostAtOtherPoints(t *testing.T) {
	porttest.Need(t)
	porttest.Runtime(t)
	for _, scenario := range []string{"before the approval request", "during the resume"} {
		t.Run(scenario, func(t *testing.T) {
			dir, runtimePath := porttest.Dir(t), porttest.Runtime(t)
			base := t.TempDir()
			db, state, out := filepath.Join(base, "runs.db"), filepath.Join(base, "state"), filepath.Join(base, "ported")
			common := []string{"-dir", dir, "-runtime", runtimePath, "-store", "sqlite:" + db, "-state-dir", state, "-run", runID, "-log", "-timeout", "5m", "-lease-ms", "3000"}
			resume := append(append([]string(nil), common...), "-resume", "-out", out)
			hosts := 0

			programs := porttest.Need(t)
			if scenario == "before the approval request" {
				path, pidFile := stallingProgram(t, "go", programs.Go)
				a := startHostWith(t, "process A", common, []string{path})
				killHost(t, a, waitForPID(t, pidFile))
				hosts++
			} else {
				// A starts the run with the stand-in cargo (it builds nothing before the approval)
				// and ends cleanly at the approval request; B resumes, approves, applies the first
				// patch and is killed in the first parity check's build.
				path, pidFile := stallingProgram(t, "cargo", programs.Cargo)
				a := startHostWith(t, "process A", append(append([]string(nil), common...), "-stop-at-approval"), []string{path})
				if summary := a.summary(t); summary.Status != reins.StatusAwaitingApproval {
					t.Fatalf("process A stopped at %+v", summary)
				}
				if err := a.wait(); err != nil {
					t.Fatalf("process A: %v", err)
				}
				b := startHost(t, "process B", resume)
				killHost(t, b, waitForPID(t, pidFile))
				hosts += 2
			}

			last := startHost(t, "the last process", resume)
			summary := last.summary(t)
			if err := last.wait(); err != nil {
				t.Fatalf("the last process: %v", err)
			}
			if summary.Status != reins.StatusCompleted || summary.Delivered == nil ||
				!reflect.DeepEqual(summary.Delivered.Files, []string{"rust/src/lib.rs"}) {
				t.Fatalf("the last process ended with %+v", summary)
			}
			attempt2 := readFile(t, filepath.Join(dir, "testdata", "editor", "attempt2.rs"))
			if got := readFile(t, filepath.Join(out, "rust", "src", "lib.rs")); !bytes.Equal(got, attempt2) {
				t.Fatal("the delivered crate is not the second proposal")
			}

			// The run as the store has it.
			ctx, cancel := context.WithTimeout(context.Background(), 2*time.Minute)
			defer cancel()
			log := &porttest.Log{}
			log.Attach(t, "inspecting runtime diagnostics")
			h, err := harness.New(harness.Options{
				Dir: dir, Runtime: runtimePath, Store: reins.SQLiteStore(db), StateDir: state,
				Python: programs.Python, Go: programs.Go, Cargo: programs.Cargo, Stderr: log, RuntimeArgs: []string{"--log"},
			})
			if err != nil {
				t.Fatal(err)
			}
			defer h.Close()
			handle, err := h.Run(ctx, runID)
			if err != nil {
				t.Fatal(err)
			}
			events := readEvents(t, ctx, handle)
			resumed, approvals, allowed := 0, 0, 0
			started, completed := map[any]int{}, map[any]int{}
			for _, event := range events {
				switch event["type"] {
				case reins.EventRunResumed:
					resumed++
				case reins.EventApprovalRequested:
					approvals++
				case reins.EventApprovalResolved:
					if event["decision"] == "allow" {
						allowed++
					}
				case reins.EventToolStarted:
					if event["tool"] == tools.ApplyPatch {
						started[event["effect"]]++
					}
				case reins.EventToolCompleted:
					if event["tool"] == tools.ApplyPatch {
						completed[event["effect"]]++
					}
				}
			}
			if resumed != hosts || approvals != 2 || allowed != 2 || len(started) != 2 || !reflect.DeepEqual(started, completed) {
				t.Fatalf("%d resumes (want %d), %d approval requests, %d allowed, patches started %v and completed %v:\n%s",
					resumed, hosts, approvals, allowed, started, completed, eventTypes(events))
			}
			for effect, n := range started {
				if n != 1 {
					t.Fatalf("the patch effect %v started %d times:\n%s", effect, n, eventTypes(events))
				}
			}
			// The effect records, rebuilt from the events and audited for exactly-once execution
			// (section 10.3), and what the killed process left: the events before the next
			// process's resume.
			records := audit(t, events)
			if patches := toolRecords(records, tools.ApplyPatch); len(patches) != 2 {
				t.Fatalf("%d patch effects, want 2: %+v", len(patches), patches)
			}
			at := resumes(events)
			if scenario == "before the approval request" {
				if patches := toolRecords(audit(t, events[:at[0]]), tools.ApplyPatch); len(patches) != 0 {
					t.Fatalf("patch effects before any approval: %+v", patches)
				}
			} else {
				patches := toolRecords(audit(t, events[:at[1]]), tools.ApplyPatch)
				if len(patches) != 1 || len(patches[0].Started) != 1 || patches[0].Result == nil {
					t.Fatalf("after process B the patch effects are %+v, want one, completed", patches)
				}
			}
		})
	}
}
