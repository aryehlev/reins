//go:build linux || darwin || freebsd || netbsd || openbsd || dragonfly

package worker_test

// The noise that protect_test.go makes on Unix.

import (
	"os/exec"
	"syscall"
)

// echoCommand is a child process that prints text.
func echoCommand(text string) *exec.Cmd { return exec.Command("sh", "-c", "echo "+text) }

// writeStandardOutput writes to descriptor 1 without os.Stdout, as C code would.
func writeStandardOutput(text string) error {
	_, err := syscall.Write(1, []byte(text))
	return err
}
