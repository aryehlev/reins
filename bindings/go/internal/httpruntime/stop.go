package httpruntime

import (
	"os/exec"
	"syscall"
)

// How Stop asks the runtime to end (WIN-BINDINGS). On Unix it sends SIGTERM. Windows has no
// SIGTERM a process can send to another (Go's Process.Signal returns an error there), so the
// runtime is started in its own process group and gets a console Ctrl-Break event, which it
// handles as a stop request (protocol section 10.2). Ctrl-Break needs a console the two
// processes share; a process without one (a console-less CI service) cannot send it, and Stop
// then kills the runtime.

// stopMethod is how a stop is requested.
type stopMethod string

const (
	stopSIGTERM   stopMethod = "sigterm"
	stopCtrlBreak stopMethod = "ctrl_break"
)

// stopPlan is the stop method of the operating system goos (a runtime.GOOS value).
func stopPlan(goos string) stopMethod {
	if goos == "windows" {
		return stopCtrlBreak
	}
	return stopSIGTERM
}

// stopActions are the ways to ask one process to stop; injected in tests.
type stopActions struct {
	sigterm   func() error
	ctrlBreak func() error
}

// request asks the process to stop as stopPlan(goos) says.
func (a stopActions) request(goos string) error {
	if stopPlan(goos) == stopCtrlBreak {
		return a.ctrlBreak()
	}
	return a.sigterm()
}

// processStopActions are the stop actions of a started command.
func processStopActions(cmd *exec.Cmd) stopActions {
	return stopActions{
		sigterm:   func() error { return cmd.Process.Signal(syscall.SIGTERM) },
		ctrlBreak: func() error { return sendCtrlBreak(cmd.Process.Pid) },
	}
}
