//go:build windows

package worker

import (
	"io"
	"os"
	"syscall"
)

// protectStdout keeps the original standard output as the protocol's writer and makes os.Stdout
// and syscall.Stdout refer to standard error, so that nothing written in Go (fmt.Println, a child
// process given os.Stdout) reaches the protocol. os/exec gives every child explicit standard
// handles and never passes on the standard output by itself. The process's own standard output
// handle stays as it is, because changing it needs a foreign call: C code linked into the worker
// that asks Windows for that handle still writes into the protocol.
func protectStdout() (io.WriteCloser, error) {
	protocol := os.Stdout
	os.Stdout = os.Stderr
	syscall.Stdout = syscall.Stderr
	return protocol, nil
}
