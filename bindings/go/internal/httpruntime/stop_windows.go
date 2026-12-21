//go:build windows

package httpruntime

import (
	"os/exec"
	"syscall"
)

// generateConsoleCtrlEvent is kernel32's GenerateConsoleCtrlEvent, called through the standard
// library's DLL loader (no cgo, no unsafe). kernel32.dll is a known DLL: Windows loads it from
// the system directory whatever the search path.
var generateConsoleCtrlEvent = syscall.NewLazyDLL("kernel32.dll").NewProc("GenerateConsoleCtrlEvent")

// ctrlBreakEvent is CTRL_BREAK_EVENT.
const ctrlBreakEvent = 1

// newProcessGroup starts the command in a process group of its own, so that a Ctrl-Break event
// for that group reaches the runtime and not the test process.
func newProcessGroup(cmd *exec.Cmd) {
	if cmd.SysProcAttr == nil {
		cmd.SysProcAttr = &syscall.SysProcAttr{}
	}
	cmd.SysProcAttr.CreationFlags |= syscall.CREATE_NEW_PROCESS_GROUP
}

// sendCtrlBreak sends a Ctrl-Break event to the process group pid (the runtime's, since it was
// started with newProcessGroup).
func sendCtrlBreak(pid int) error {
	if ok, _, err := generateConsoleCtrlEvent.Call(ctrlBreakEvent, uintptr(pid)); ok == 0 {
		return err
	}
	return nil
}
