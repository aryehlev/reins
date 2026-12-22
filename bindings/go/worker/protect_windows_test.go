//go:build windows

package worker_test

// The noise that protect_test.go makes on Windows.

import (
	"os/exec"
	"syscall"
)

// echoCommand is a child process that prints text.
func echoCommand(text string) *exec.Cmd { return exec.Command("cmd", "/c", "echo "+text) }

// writeStandardOutput writes to Go's standard output handle without os.Stdout.
func writeStandardOutput(text string) error {
	_, err := syscall.Write(syscall.Stdout, []byte(text))
	return err
}
