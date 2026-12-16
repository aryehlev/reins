package main

import (
	"os/exec"
	"syscall"
)

// dieWithParent makes the kernel send SIGTERM to the started process when this one ends, also when it
// is killed with SIGKILL and cannot stop it itself.
func dieWithParent(cmd *exec.Cmd) {
	cmd.SysProcAttr = &syscall.SysProcAttr{Pdeathsig: syscall.SIGTERM}
}
