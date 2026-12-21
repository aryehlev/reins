//go:build windows

package httpruntime

import (
	"os/exec"
	"syscall"
	"testing"
)

// TestNewProcessGroupOnWindows: the runtime is created with CREATE_NEW_PROCESS_GROUP, which a
// Ctrl-Break event for its PID needs, and the flags already set are kept.
func TestNewProcessGroupOnWindows(t *testing.T) {
	cmd := exec.Command("reins-runtime-that-is-not-started")
	cmd.SysProcAttr = &syscall.SysProcAttr{HideWindow: true}
	newProcessGroup(cmd)
	if cmd.SysProcAttr.CreationFlags&syscall.CREATE_NEW_PROCESS_GROUP == 0 || !cmd.SysProcAttr.HideWindow {
		t.Fatalf("SysProcAttr %+v", cmd.SysProcAttr)
	}
}
