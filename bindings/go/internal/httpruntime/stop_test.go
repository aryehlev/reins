package httpruntime

import (
	"errors"
	"os/exec"
	"runtime"
	"testing"
)

// TestStopPlan: Windows asks the runtime to stop with a Ctrl-Break event, every other system
// with SIGTERM (WIN-BINDINGS).
func TestStopPlan(t *testing.T) {
	for goos, want := range map[string]stopMethod{
		"windows": stopCtrlBreak, "linux": stopSIGTERM, "darwin": stopSIGTERM, "freebsd": stopSIGTERM,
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
	failure := errors.New("no console")
	actions := stopActions{
		sigterm:   func() error { calls = append(calls, stopSIGTERM); return nil },
		ctrlBreak: func() error { calls = append(calls, stopCtrlBreak); return failure },
	}
	if err := actions.request("linux"); err != nil || len(calls) != 1 || calls[0] != stopSIGTERM {
		t.Fatalf("linux: %v, calls %v", err, calls)
	}
	calls = nil
	if err := actions.request("windows"); !errors.Is(err, failure) || len(calls) != 1 || calls[0] != stopCtrlBreak {
		t.Fatalf("windows: %v, calls %v", err, calls)
	}
}

// TestProcessStopActionsOfThisPlatform: the command's actions reach this system's primitives.
// Outside Windows the process group is left alone and the Ctrl-Break action fails, so Stop
// would kill; on Windows the runtime gets a process group of its own.
func TestProcessStopActionsOfThisPlatform(t *testing.T) {
	cmd := exec.Command("reins-runtime-that-is-not-started")
	newProcessGroup(cmd)
	switch runtime.GOOS {
	case "windows":
		if cmd.SysProcAttr == nil {
			t.Fatal("the runtime is not started in a process group of its own")
		}
	default:
		if cmd.SysProcAttr != nil {
			t.Fatalf("SysProcAttr %+v", cmd.SysProcAttr)
		}
		if err := sendCtrlBreak(1); err == nil {
			t.Fatal("a console control event was sent outside Windows")
		}
	}
}
