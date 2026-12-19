//go:build darwin || freebsd || netbsd || openbsd || dragonfly

package worker

import "syscall"

// stderrOntoStdout makes descriptor 1 a copy of descriptor 2.
func stderrOntoStdout() error { return syscall.Dup2(2, 1) }
