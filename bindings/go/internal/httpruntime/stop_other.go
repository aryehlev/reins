//go:build !windows

package httpruntime

import (
	"errors"
	"os/exec"
)

// newProcessGroup does nothing outside Windows: SIGTERM goes to the runtime's own PID.
func newProcessGroup(*exec.Cmd) {}

// sendCtrlBreak fails outside Windows, which has no console control events.
func sendCtrlBreak(int) error {
	return errors.New("console control events exist only on Windows")
}
