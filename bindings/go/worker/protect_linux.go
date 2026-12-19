//go:build linux

package worker

import "syscall"

// stderrOntoStdout makes descriptor 1 a copy of descriptor 2. Linux on arm64 and riscv64 has
// no dup2, so it uses dup3.
func stderrOntoStdout() error { return syscall.Dup3(2, 1, 0) }
